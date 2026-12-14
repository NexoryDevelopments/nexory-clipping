use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nexory_capture::{DisplayTarget, Session, WakeEvent};
use nexory_core::{Action, BufferMode, Config, Result};
use nexory_encode::{Format, MediaFoundation};
use serde::{Deserialize, Serialize};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTimePrecise;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::PCWSTR;

use super::*;

pub(super) struct CaptureWorker {
    pub(super) child: Child,
    pub(super) input: Option<SyncSender<CaptureCommand>>,
    pub(super) writer: Option<JoinHandle<()>>,
    pub(super) pipe_failed: Arc<AtomicBool>,
    pub(super) pipe_failed_at: Option<Instant>,
    pub(super) output: Option<JoinHandle<()>>,
    pub(super) job: Option<OwnedHandle>,
    pub(super) events: Events,
    pub(super) stopped: bool,
    pub(super) closing: Option<Instant>,
    pub(super) desktop: bool,
}

impl CaptureWorker {
    pub(super) fn start(
        game: Option<GameTarget>,
        display: Option<DisplayTarget>,
        config: &Config,
        spool: &Path,
        events: &Events,
        wake_recorder: thread::Thread,
    ) -> Result<Self> {
        let desktop = game.is_none();
        // SAFETY: CreateJobObjectW returns an owned handle, and the limit struct is initialized.
        let job = unsafe {
            let handle = CreateJobObjectW(None, PCWSTR::null())?;
            let job = OwnedHandle::from_raw_handle(handle.0);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )?;
            job
        };
        let child = Command::new(std::env::current_exe()?)
            .arg("--capture-worker")
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut running = Self {
            child,
            input: None,
            writer: None,
            pipe_failed: Arc::new(AtomicBool::new(false)),
            pipe_failed_at: None,
            output: None,
            job: None,
            events: events.clone(),
            stopped: false,
            closing: None,
            desktop,
        };
        // SAFETY: both borrowed handles stay open for the call. The child waits for Start.
        unsafe {
            AssignProcessToJobObject(
                HANDLE(job.as_raw_handle()),
                HANDLE(running.child.as_raw_handle()),
            )?;
        }
        running.job = Some(job);
        let mut stdin = running
            .child
            .stdin
            .take()
            .ok_or("Missing capture worker input")?;
        let stdout = running
            .child
            .stdout
            .take()
            .ok_or("Missing capture worker output")?;
        let (input, commands) = mpsc::sync_channel(16);
        running.input = Some(input);
        let pipe_failed = running.pipe_failed.clone();
        let writer_events = events.clone();
        let writer_wake = wake_recorder.clone();
        running.writer = Some(
            thread::Builder::new()
                .name("nexory-capture-input".into())
                .spawn(move || {
                    if let Err(error) = write_commands(&mut stdin, commands) {
                        pipe_failed.store(true, Relaxed);
                        writer_wake.unpark();
                        let _ = writer_events.send(Event::ActionFailed(format!(
                            "The capture worker stopped accepting commands. Queued saves may have been cancelled. {error}"
                        )));
                    }
                })?,
        );
        let events = events.clone();
        let pipe_failed = running.pipe_failed.clone();
        running.output = Some(
            thread::Builder::new()
                .name("nexory-capture-events".into())
                .spawn(move || {
                    if let Err(error) = read_json(BufReader::new(stdout), |event| {
                        let _ = events.send(event);
                        true
                    }) {
                        let message = format!("Could not read the capture worker output: {error}");
                        eprintln!("{message}");
                        let _ = events.send(if desktop {
                            Event::ActionFailed(message)
                        } else {
                            Event::CaptureProblem(message)
                        });
                    }
                    pipe_failed.store(true, Relaxed);
                    wake_recorder.unpark();
                })?,
        );
        running.send(CaptureCommand::Start {
            game,
            display,
            config: config.clone(),
            spool: spool.to_owned(),
        })?;
        Ok(running)
    }

    pub(super) fn failure(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(format!("exited with {status}")),
            Ok(None) if self.pipe_failed.load(Relaxed) => {
                Some("closed its command or event pipe".into())
            }
            Ok(None) => None,
            Err(error) => Some(format!("could not be monitored: {error}")),
        }
    }

    pub(super) fn send(&self, command: CaptureCommand) -> Result<()> {
        self.input
            .as_ref()
            .ok_or("Capture worker is stopping")?
            .try_send(command)
            .map_err(|error| match error {
                TrySendError::Full(_) => "Capture worker is busy. Try again.".into(),
                TrySendError::Disconnected(_) => "Capture worker is offline".into(),
            })
    }

    pub(super) fn close_input(&mut self) -> bool {
        if self.input.take().is_none() {
            return false;
        }
        self.closing = Some(Instant::now());
        true
    }

    pub(super) fn recording_finished(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(Some(_)) => true,
            Ok(None) => {
                if self.closing.is_none() && self.pipe_failed.load(Relaxed) {
                    let since = *self.pipe_failed_at.get_or_insert_with(Instant::now);
                    if since.elapsed() >= Duration::from_millis(500) {
                        let _ = self.events.send(Event::ActionFailed(
                            "Desktop recording worker closed its command or event pipe".into(),
                        ));
                        self.close_input();
                    }
                }
                let grace = if self.pipe_failed_at.is_some() {
                    WORKER_GRACE
                } else {
                    DESKTOP_FINALIZE_GRACE
                };
                self.closing.is_some_and(|closing| closing.elapsed() >= grace)
            }
            Err(error) => {
                let _ = self.events.send(Event::ActionFailed(format!(
                    "Could not monitor desktop recording: {error}"
                )));
                true
            }
        }
    }

    pub(super) fn stop(&mut self) -> Result<()> {
        if !self.stopped {
            // Closing the pipe lets the worker finish existing recordings before exiting.
            self.close_input();
            let grace = self.closing.map_or(Duration::ZERO, |time| {
                WORKER_GRACE.saturating_sub(time.elapsed())
            });
            let killed = crate::worker_process::stop(&mut self.child, grace).inspect_err(|_| {
                self.job.take();
            })?;
            if killed {
                let message = "The capture worker was terminated after its shutdown deadline. Queued saves may have been cancelled, and an unfinished save may need recovery.";
                eprintln!("{message}");
                let _ = self.events.send(if self.desktop {
                    Event::ActionFailed(format!("Desktop recording: {message}"))
                } else {
                    Event::CaptureProblem(message.into())
                });
            }
            self.stopped = true;
        }
        // Migration must not start while a final saved event can still arrive from this worker.
        let until = Instant::now() + Duration::from_millis(500);
        for slot in [&mut self.writer, &mut self.output] {
            let Some(thread) = slot.as_ref() else {
                continue;
            };
            while !thread.is_finished() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            if !thread.is_finished() {
                return Err("Capture worker events have not drained yet".into());
            }
            if let Some(thread) = slot.take() {
                thread
                    .join()
                    .map_err(|_| "Capture worker pipe thread panicked")?;
            }
        }
        Ok(())
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("Stopping capture worker: {error}");
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct GameTarget {
    pub(super) hwnd: usize,
    pub(super) pid: u32,
    pub(super) created: u64,
    pub(super) name: String,
    pub(super) exe: String,
}

#[derive(Deserialize, Serialize)]
pub(super) enum CaptureCommand {
    Start {
        game: Option<GameTarget>,
        display: Option<DisplayTarget>,
        config: Config,
        spool: PathBuf,
    },
    Configure(Config),
    Connect(usize),
    Action(Action),
    InspectReplay,
}

pub(super) fn write_json(output: &mut impl Write, message: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    output.write_all(&line)?;
    output.flush()?;
    Ok(())
}

pub(super) fn write_commands(
    output: &mut impl Write,
    commands: Receiver<CaptureCommand>,
) -> Result<()> {
    for command in commands {
        write_json(output, &command)?;
    }
    Ok(())
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(
    input: impl BufRead,
    mut receive: impl FnMut(T) -> bool,
) -> Result<()> {
    for line in input.lines() {
        if !receive(serde_json::from_str(&line?)?) {
            break;
        }
    }
    Ok(())
}

/// How long the capture worker may sleep when nothing signals its wake event.
pub(super) fn worker_wait_timeout(
    now: Instant,
    connected: bool,
    audio_pending: bool,
    retry_at: Instant,
    next_app_scan: Option<Instant>,
) -> Duration {
    if !connected {
        return retry_at
            .saturating_duration_since(now)
            .min(WORKER_IDLE_WAIT);
    }
    let base = if audio_pending {
        WORKER_AUDIO_POLL
    } else {
        WORKER_IDLE_WAIT
    };
    // A past retry_at only gates the stall probe while connected, so only a future one shortens the wait.
    [Some(retry_at).filter(|&at| at > now), next_app_scan]
        .into_iter()
        .flatten()
        .fold(base, |wait, at| wait.min(at.saturating_duration_since(now)))
}

pub fn capture_worker() -> Result<()> {
    let wake = Arc::new(WakeEvent::new()?);
    let (input, commands) = mpsc::sync_channel(16);
    let reader_wake = wake.clone();
    thread::Builder::new()
        .name("nexory-capture-commands".into())
        .spawn(move || {
            if let Err(error) = read_json(std::io::stdin().lock(), |command| {
                let sent = input.send(Ok(command)).is_ok();
                reader_wake.signal();
                sent
            }) {
                let _ = input.send(Err(
                    format!("Could not read a capture command: {error}").into()
                ));
            }
            // Disconnect the channel before waking so the worker observes it.
            drop(input);
            reader_wake.signal();
        })?;
    let CaptureCommand::Start {
        game,
        display,
        config,
        spool,
    } = commands.recv()??
    else {
        return Err("Missing capture settings".into());
    };
    let (events, receiver) = Events::channel();
    let output = thread::Builder::new()
        .name("nexory-capture-output".into())
        .spawn(move || {
            let mut stdout = std::io::stdout().lock();
            for event in receiver {
                if let Err(error) = write_json(&mut stdout, &event) {
                    eprintln!("Writing capture worker event: {error}");
                    break;
                }
            }
        })?;
    let desktop = game.is_none();
    let result = (|| -> Result<()> {
        let _media = MediaFoundation::start()?;
        let mut capture = Active::start(config, &spool, &events, game.as_ref(), wake.clone())?;
        let mut target = game.as_ref().map(|game| game.hwnd);
        let mut retry_at = Instant::now();
        let mut retry_problem = None;
        let mut audio_problem = None;
        let mut sleep_ms = suspended_ms();
        let mut last_housekeeping = Instant::now();
        let mut last_stall_probe = None;
        if let Some(game) = &game {
            let _ = events.send(Event::Capturing(game.name.clone(), game.pid, game.created));
        } else {
            let display = display.as_ref().ok_or("No recording monitor selected")?;
            capture.connect_target(None, Some(display))?;
            capture.manual = Manual::AwaitingKeyframe(capture.config.output.clone());
            status(&events, "Starting desktop recording…");
        }
        let command_error = 'worker: loop {
            let now = Instant::now();
            let do_housekeeping =
                now.saturating_duration_since(last_housekeeping) >= Duration::from_millis(250);
            if do_housekeeping {
                last_housekeeping = now;
                let current_sleep_ms = suspended_ms();
                if current_sleep_ms.saturating_sub(sleep_ms) >= 250 {
                    if desktop {
                        // Finalize what was recorded before sleep instead of failing the recording.
                        let writing = matches!(capture.manual, Manual::Writing { .. });
                        let stopped = capture.request_manual_stop().err();
                        if writing && stopped.is_none() {
                            status(&events, "Recording saved because the PC went to sleep");
                        }
                        break stopped;
                    }
                    sleep_ms = current_sleep_ms;
                    if let Err(error) = capture.disconnect("Windows resumed from sleep", false) {
                        break Some(error);
                    }
                    retry_at = now + RECONNECT_DELAY;
                    last_stall_probe = None;
                }
                capture.reap_save_jobs();
            }
            if let Err(error) = capture.poll_video() {
                if desktop {
                    break Some(error);
                }
                if let Err(error) = capture.disconnect(
                    &error.to_string(),
                    target.is_some_and(|hwnd| capture.game_window_ready(hwnd)),
                ) {
                    break Some(error);
                }
                retry_problem = None;
                retry_at = now + RECONNECT_DELAY;
            }
            if desktop {
                if matches!(capture.manual, Manual::Off) {
                    break None;
                }
                if capture.awaiting_video
                    && capture
                        .connected_at
                        .is_some_and(|at| at.elapsed() >= Duration::from_secs(5))
                {
                    break Some("The selected display did not deliver a recording frame".into());
                }
            } else if do_housekeeping {
                capture.report_stall();
            }
            if do_housekeeping
                && let Some(hwnd) = target
                && capture.session.is_some()
                && capture.stall_reported
                && unsafe { GetForegroundWindow() }.0 as usize == hwnd
                && now >= retry_at
                && (capture.awaiting_video
                    // A quiet scene is normal. Avoid interrupting an active recording on this probe.
                    || (matches!(capture.manual, Manual::Off)
                        && capture
                            .last_video
                            .is_some_and(|frame| frame.elapsed() >= Duration::from_secs(15))
                        && last_stall_probe
                            .is_none_or(|probe: Instant| probe.elapsed() >= STALL_PROBE_INTERVAL)
                        && recent_user_input()))
            {
                last_stall_probe = Some(now);
                if let Err(error) =
                    capture.disconnect("Game window stopped delivering frames", false)
                {
                    break Some(error);
                }
                retry_at = now + RECONNECT_DELAY;
            }
            if capture.session.as_ref().is_some_and(Session::is_finished) {
                if desktop {
                    break Some("The selected display capture ended".into());
                }
                if let Err(error) = capture.disconnect("Video session ended", false) {
                    break Some(error);
                }
                retry_problem = None;
                retry_at = now + RECONNECT_DELAY;
            }
            if do_housekeeping && target.is_some_and(|hwnd| capture.window_video_unavailable(hwnd))
            {
                if let Err(error) = capture.disconnect("Game window is unavailable", false) {
                    break Some(error);
                }
                let _ = events.send(Event::State(
                    "Capture paused · Game window is unavailable".into(),
                ));
                retry_problem = None;
                retry_at = now + RECONNECT_DELAY;
            }
            if let Some(hwnd) = target
                && capture.session.is_none()
                && Instant::now() >= retry_at
            {
                if let Err(error) = capture.connect(target) {
                    let message = format!("Capture paused · {error}");
                    if capture.game_window_ready(hwnd) && retry_problem.as_ref() != Some(&message) {
                        let _ = events.send(Event::CaptureProblem(message.clone()));
                        retry_problem = Some(message);
                    }
                } else {
                    retry_problem = None;
                }
                retry_at = Instant::now() + RECONNECT_DELAY;
            }
            if capture.session.is_some() {
                match capture.poll_audio() {
                    Ok(()) => audio_problem = None,
                    Err(error) => {
                        let message = format!("Capture audio interrupted: {error}");
                        if audio_problem.as_ref() != Some(&message) {
                            let _ = events.send(Event::CaptureProblem(message.clone()));
                            audio_problem = Some(message);
                        }
                    }
                }
            }
            wake.wait(worker_wait_timeout(
                Instant::now(),
                capture.session.is_some(),
                capture.audio_pending(),
                retry_at,
                (!capture.app_audio.is_empty()).then_some(capture.app_scan),
            ));
            loop {
                let command = match commands.try_recv() {
                    Ok(command) => command,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        break 'worker if desktop {
                            capture.request_manual_stop().err()
                        } else {
                            None
                        };
                    }
                };
                let result: Result<()> = match command {
                    Ok(CaptureCommand::Action(action)) => {
                        if let Err(error) = capture.action(action) {
                            report_action_failure(&events, &*error, &capture.config.output);
                        }
                        Ok(())
                    }
                    Ok(CaptureCommand::InspectReplay) if !desktop => {
                        let (Some(game), Some(replay)) = (&game, &capture.replay) else {
                            continue;
                        };
                        let codec = match capture.formats.first() {
                            Some((_, Format::Video(info))) => Some(info.codec.name().into()),
                            _ => None,
                        };
                        let _ = events.send(Event::ReplayInfo(ReplayInfo {
                            game: game.name.clone(),
                            codec,
                            seconds: replay.buffered_seconds(),
                            last_frame_age: capture.last_video.map(|time| time.elapsed().as_secs()),
                            disk_degraded: replay.disk_degraded(),
                            memory_limited: capture.config.buffer_mode == BufferMode::Ram
                                && replay.memory_limited(),
                            live: capture.session.is_some()
                                && !capture.awaiting_video
                                && !capture.stall_reported,
                        }));
                        Ok(())
                    }
                    Ok(CaptureCommand::Connect(hwnd))
                        if !desktop && (target != Some(hwnd) || capture.session.is_none()) =>
                    {
                        if target != Some(hwnd) {
                            if let Err(error) = capture.disconnect("Game window changed", false) {
                                break 'worker Some(error);
                            }
                            last_stall_probe = None;
                        }
                        target = Some(hwnd);
                        retry_at = Instant::now();
                        // Connect before handling later commands, as when they arrived one per pass.
                        wake.signal();
                        break;
                    }
                    Ok(CaptureCommand::Configure(config)) => {
                        capture.config.screenshot = config.screenshot;
                        capture.config.screenshots_enabled = config.screenshots_enabled;
                        capture.config.clip_seconds = config.clip_seconds;
                        capture.config.storage_limit_gb = config.storage_limit_gb;
                        if let Some(replay) = &mut capture.replay {
                            replay.set_seconds(config.buffer_seconds);
                        }
                        capture.config.buffer_seconds = config.buffer_seconds;
                        Ok(())
                    }
                    Ok(_) => continue,
                    Err(error) => break 'worker Some(error),
                };
                if let Err(error) = result {
                    status(&events, save_error(&*error, &capture.config.output));
                }
            }
        };
        let stopped = capture.stop();
        if let Some(error) = command_error {
            return Err(error);
        }
        stopped
    })();
    if let Err(error) = &result {
        let _ = events.send(if desktop {
            Event::ActionFailed(format!("Desktop recording: {error}"))
        } else {
            Event::CaptureProblem(format!("Capture failed: {error}"))
        });
    }
    drop(events);
    let _ = output.join();
    result
}

pub(super) fn suspended_ms() -> u64 {
    let awake_ms = unsafe { QueryUnbiasedInterruptTimePrecise() } / 10_000;
    unsafe { GetTickCount64() }.saturating_sub(awake_ms)
}

pub(super) fn recent_user_input() -> bool {
    let mut input = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        ..Default::default()
    };
    (unsafe { GetLastInputInfo(&mut input).as_bool() })
        && (unsafe { GetTickCount64() } as u32).wrapping_sub(input.dwTime) < 2_000
}
