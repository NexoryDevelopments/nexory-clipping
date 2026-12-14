use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::Receiver;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nexory_capture::{DisplayTarget, recording_monitors};
use nexory_core::{Action, AudioMode, Config, Library, Result};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindowVisible};

use crate::detection::{Detector, Foreground, Game, ProcessWait, Rules};

use super::*;

pub(super) fn audio_changed(active: &Config, next: &Config) -> bool {
    active.microphone != next.microphone
        || active.audio_mode != next.audio_mode
        || match next.audio_mode {
            AudioMode::AllAudio => active.game_audio != next.game_audio,
            AudioMode::SelectedApps => active.audio_apps != next.audio_apps,
        }
}

pub(super) struct WorkerRetry {
    pub(super) game: Game,
    pub(super) attempt: usize,
    pub(super) due: Option<Instant>,
}

impl WorkerRetry {
    pub(super) fn matches(&self, game: &Game) -> bool {
        self.game.pid == game.pid && self.game.created == game.created
    }

    pub(super) fn schedule(&mut self, now: Instant) -> Option<u64> {
        let seconds = [1, 2, 4].get(self.attempt).copied();
        self.due = seconds.map(|seconds| now + Duration::from_secs(seconds));
        self.attempt += usize::from(seconds.is_some());
        seconds
    }
}

pub(super) fn worker_failed(
    recovery: &mut Option<WorkerRetry>,
    game: Game,
    reset: bool,
    reason: &str,
    events: &Events,
) {
    if reset || recovery.as_ref().is_none_or(|retry| !retry.matches(&game)) {
        *recovery = Some(WorkerRetry {
            game,
            attempt: 0,
            due: None,
        });
    }
    let Some(retry) = recovery.as_mut() else {
        return;
    };
    let next = match retry.schedule(Instant::now()) {
        Some(seconds) => format!("Retrying in {seconds}s."),
        None => "Automatic retries stopped. Use a capture shortcut to try again.".into(),
    };
    let problem = format!("{} capture worker {reason}. {next}", retry.game.name);
    eprintln!("{problem}");
    let _ = events.send(Event::CaptureProblem(problem));
}

/// Everything the recorder thread owns or borrows for its lifetime.
pub(super) struct EngineParams<'a> {
    pub(super) config: Config,
    pub(super) settings_ready: bool,
    pub(super) spool: &'a Path,
    pub(super) rules_path: PathBuf,
    pub(super) foreground: &'a Foreground,
    pub(super) commands: &'a Receiver<Message>,
    pub(super) events: &'a Events,
    pub(super) stopping: &'a Arc<AtomicBool>,
}

pub(super) fn run(params: EngineParams<'_>) -> Result<()> {
    let EngineParams {
        mut config,
        mut settings_ready,
        spool,
        rules_path,
        foreground,
        commands,
        events,
        stopping,
    } = params;
    nexory_buffer::clean_abandoned_spools(spool);
    let mut recovery_cancel = Arc::new(AtomicBool::new(false));
    let mut recovery_worker =
        spawn_recording_recovery(&config, events, stopping, &recovery_cancel);
    let (mut rules, rules_problem) = Rules::load(rules_path);
    let mut detector = Detector::default();
    let mut active: Option<GameCapture> = None;
    let mut desktop: Option<CaptureWorker> = None;
    let mut idle_screenshot: Option<JoinHandle<()>> = None;
    let mut worker_retry: Option<WorkerRetry> = None;
    let mut last = None;
    let mut pending_foreground: Option<(usize, Instant)> = None;
    let mut command_burst = 0;
    let _ = events.send(Event::Idle);
    if let Some(problem) = rules_problem {
        let _ = events.send(Event::CaptureProblem(problem));
    }
    while !stopping.load(Relaxed) {
        if desktop
            .as_mut()
            .is_some_and(CaptureWorker::recording_finished)
        {
            desktop.take();
        }
        // Hand off work already accepted by the supervisor before tearing down the old game.
        let queued = if command_burst >= ENGINE_QUEUE {
            command_burst = 0;
            None
        } else {
            commands.try_recv().ok()
        };
        let message = if let Some(message) = queued {
            command_burst += 1;
            message
        } else if active.as_ref().is_some_and(|game| game.watch.exited()) {
            Message::Exited
        } else if let Some(reason) = active.as_mut().and_then(|game| game.worker.failure()) {
            Message::WorkerEnded(reason)
        } else if active.is_none()
            && worker_retry
                .as_ref()
                .and_then(|retry| retry.due)
                .is_some_and(|due| Instant::now() >= due)
        {
            Message::RetryWorker
        } else if let Some(hwnd) = foreground.take() {
            Message::Foreground(hwnd)
        } else if let Some((hwnd, deadline)) = pending_foreground
            && Instant::now() >= deadline
        {
            pending_foreground = None;
            if unsafe { GetForegroundWindow() }.0 as usize != hwnd {
                continue;
            }
            Message::ForegroundSettled(hwnd)
        } else if let Ok(message) = commands.try_recv() {
            command_burst = 1;
            message
        } else {
            command_burst = 0;
            let needs_poll = active
                .as_ref()
                .is_some_and(|game| !game.watch.is_event_driven())
                || desktop.as_ref().is_some_and(|recording| {
                    recording.closing.is_some() || recording.pipe_failed.load(Relaxed)
                });
            let worker_poll = needs_poll.then(|| Instant::now() + ENGINE_POLL);
            let worker_retry = worker_retry
                .as_ref()
                .and_then(|retry| retry.due)
                .filter(|_| active.is_none());
            let deadline = [
                worker_poll,
                worker_retry,
                pending_foreground.map(|(_, deadline)| deadline),
            ]
            .into_iter()
            .flatten()
            .min();
            match deadline {
                Some(deadline) => {
                    thread::park_timeout(deadline.saturating_duration_since(Instant::now()))
                }
                None => thread::park(),
            }
            continue;
        };
        if stopping.load(Relaxed) {
            break;
        }
        let mut candidate = None;
        match message {
            Message::Configure(next, reply) => {
                let next = *next;
                let output_changed = config.output != next.output;
                let restart = audio_changed(&config, &next) || output_changed;
                let result = (|| -> Result<bool> {
                    if output_changed {
                        if let Some(task) = idle_screenshot.take() {
                            let _ = task.join();
                        }
                        recovery_cancel.store(true, Relaxed);
                        if let Some(worker) = recovery_worker.take() {
                            let _ = worker.join();
                        }
                    }
                    if (restart || !next.recording_enabled)
                        && let Some(recording) = &mut desktop
                    {
                        recording.stop()?;
                        desktop.take();
                    }
                    let mut resume = None;
                    if let Some(running) = &mut active {
                        if restart || running.worker.input.is_none() {
                            running.worker.stop()?;
                            resume = Some(running.game.clone());
                            active.take();
                            let _ = events.send(Event::Idle);
                        } else {
                            running
                                .worker
                                .send(CaptureCommand::Configure(next.clone()))?;
                        }
                    }
                    config = next;
                    settings_ready = true;
                    if output_changed {
                        recovery_cancel = Arc::new(AtomicBool::new(false));
                        recovery_worker =
                            spawn_recording_recovery(&config, events, stopping, &recovery_cancel);
                    }
                    if let Some(target) = resume {
                        if !stopping.load(Relaxed) {
                            match config.prepare_output().and_then(|()| {
                                GameCapture::start(target.clone(), &config, spool, events)
                            }) {
                                Ok(running) => active = Some(running),
                                Err(error) => {
                                    worker_failed(
                                        &mut worker_retry,
                                        target,
                                        true,
                                        &format!("could not restart: {error}"),
                                        events,
                                    );
                                    return Err(
                                        format!("Capture could not restart: {error}").into()
                                    );
                                }
                            }
                        }
                        return Ok(true);
                    }
                    if active.is_none() {
                        let hwnd = last.as_ref().map_or(0, |game: &Game| game.hwnd);
                        candidate = detector.inspect(hwnd, &config.window);
                    }
                    Ok(false)
                })();
                let _ = reply.send(result);
            }
            Message::Foreground(hwnd)
                if hwnd != 0 && !unsafe { IsWindowVisible(HWND(hwnd as *mut _)).as_bool() } =>
            {
                // A window can receive focus before it becomes visible. Retry this event once.
                pending_foreground = Some((hwnd, Instant::now() + Duration::from_millis(300)));
            }
            Message::Foreground(hwnd) | Message::ForegroundSettled(hwnd) => {
                pending_foreground = None;
                if let Some(game) = detector.inspect(hwnd, &config.window) {
                    if let Some(retry) = worker_retry.as_mut().filter(|retry| retry.matches(&game))
                    {
                        retry.game = game.clone();
                    }
                    last = Some(game.clone());
                    candidate = Some(game);
                }
            }
            Message::Exited => {
                let Some(running) = active.as_mut() else {
                    continue;
                };
                if let Err(error) = running.worker.stop() {
                    eprintln!("Finishing the capture worker: {error}");
                    continue;
                }
                active.take();
                worker_retry = None;
                let _ = events.send(Event::Idle);
                let hwnd = unsafe { GetForegroundWindow() }.0 as usize;
                candidate = detector.inspect(hwnd, &config.window);
            }
            Message::WorkerEnded(reason) => {
                let Some(running) = active.as_mut() else {
                    continue;
                };
                if let Err(error) = running.worker.stop() {
                    eprintln!("Finishing the failed capture worker: {error}");
                    continue;
                }
                let Some(running) = active.take() else {
                    continue;
                };
                let _ = events.send(Event::Idle);
                if running.watch.exited() {
                    worker_retry = None;
                    let hwnd = unsafe { GetForegroundWindow() }.0 as usize;
                    candidate = detector.inspect(hwnd, &config.window);
                } else {
                    worker_failed(
                        &mut worker_retry,
                        running.game,
                        running.started.elapsed() >= Duration::from_secs(30),
                        &reason,
                        events,
                    );
                }
            }
            Message::RetryWorker => {
                let Some(retry) = worker_retry.as_mut() else {
                    continue;
                };
                retry.due = None;
                let hwnd = unsafe { GetForegroundWindow() }.0 as usize;
                let game = detector
                    .inspect(hwnd, &config.window)
                    .filter(|game| retry.matches(game))
                    .or_else(|| {
                        detector
                            .inspect(retry.game.hwnd, &config.window)
                            .filter(|game| retry.matches(game))
                    });
                if let Some(game) = game.filter(|game| rules.accepts(game, &config.window)) {
                    match config
                        .prepare_output()
                        .and_then(|()| GameCapture::start(game.clone(), &config, spool, events))
                    {
                        Ok(running) => active = Some(running),
                        Err(error) => worker_failed(
                            &mut worker_retry,
                            game,
                            false,
                            &format!("could not start: {error}"),
                            events,
                        ),
                    }
                } else if ProcessWait::start(&retry.game).is_ok_and(|watch| !watch.exited()) {
                    let game = retry.game.clone();
                    worker_failed(
                        &mut worker_retry,
                        game,
                        false,
                        "could not find an eligible game window",
                        events,
                    );
                } else {
                    worker_retry = None;
                }
            }
            Message::AddGame(hwnd, pid, reply) => {
                let result = (|| {
                    let game = detector
                        .inspect(hwnd, &config.window)
                        .filter(|game| game.pid == pid)
                        .ok_or(
                            "That window is no longer available. Refresh the list and try again.",
                        )?;
                    rules.save(&game, true)?;
                    worker_retry = None;
                    candidate = Some(game);
                    Ok(())
                })();
                let _ = reply.send(result);
            }
            Message::Rule(allow) => {
                if let Some(game) = &last {
                    match rules.save(game, allow) {
                        Ok(()) => {
                            status(
                                events,
                                format!(
                                    "{} {}",
                                    if allow { "Always capture" } else { "Ignore" },
                                    game.name
                                ),
                            );
                            if !allow
                                && active.as_ref().is_some_and(|running| {
                                    running.game.pid == game.pid
                                        && running.game.created == game.created
                                })
                                && let Some(running) = active.as_mut()
                            {
                                match running.worker.stop() {
                                    Ok(()) => {
                                        active.take();
                                        let _ = events.send(Event::Idle);
                                    }
                                    Err(error) => {
                                        status(events, format!("Finishing capture: {error}"))
                                    }
                                }
                            }
                            if !allow
                                && worker_retry
                                    .as_ref()
                                    .is_some_and(|retry| retry.matches(game))
                            {
                                worker_retry = None;
                            }
                            if allow {
                                worker_retry = None;
                                candidate = detector
                                    .inspect(game.hwnd, &config.window)
                                    .filter(|candidate| candidate.created == game.created);
                            }
                        }
                        Err(error) => status(events, format!("Could not save game rule: {error}")),
                    }
                } else {
                    status(events, "Focus an app before adding a game rule");
                }
            }
            Message::InspectReplay => {
                if let Some(game) = &mut active {
                    let _ = game.worker.send(CaptureCommand::InspectReplay);
                }
            }
            Message::Action(action @ (Action::Record | Action::RecordDisplay(_))) => {
                if !config.recording_enabled {
                    continue;
                }
                if let Some(recording) = &mut desktop {
                    recording.close_input();
                    status(events, "Finishing desktop recording…");
                } else if settings_ready {
                    match recording_monitors() {
                        Ok(monitors) => match action {
                            Action::Record if monitors.len() > 1 => {
                                let _ = events.send(Event::ChooseRecordingMonitor(monitors));
                            }
                            _ => {
                                let target = match action {
                                    Action::RecordDisplay(number) => monitors
                                        .into_iter()
                                        .find(|monitor| monitor.display_number == Some(number)),
                                    _ => monitors.into_iter().next(),
                                };
                                if let Some(monitor) = target {
                                    desktop = start_desktop(monitor.target, &config, spool, events);
                                } else {
                                    let message = match action {
                                        Action::RecordDisplay(number) => {
                                            format!("Monitor {number} is disconnected.")
                                        }
                                        _ => "No recording monitors are available.".into(),
                                    };
                                    let _ = events.send(Event::ActionFailed(format!(
                                        "Desktop recording: {message}"
                                    )));
                                }
                            }
                        },
                        Err(error) => {
                            let _ = events.send(Event::ActionFailed(format!(
                                "Desktop recording could not list monitors: {error}"
                            )));
                        }
                    }
                }
            }
            Message::RecordMonitor(display) => {
                if settings_ready && config.recording_enabled && desktop.is_none() {
                    desktop = start_desktop(display, &config, spool, events);
                }
            }
            Message::Action(action) => {
                if !config.action_enabled(action) {
                    continue;
                }
                if settings_ready
                    && matches!(action, Action::Clip | Action::Replay(_))
                    && let Some(running) = &mut active
                {
                    let hwnd = unsafe { GetForegroundWindow() }.0 as usize;
                    if hwnd != running.game.hwnd
                        && let Some(game) = detector.inspect(hwnd, &config.window)
                        && game.pid == running.game.pid
                        && game.created == running.game.created
                        && running.worker.send(CaptureCommand::Connect(hwnd)).is_ok()
                    {
                        running.game = game;
                    }
                }
                if active.is_none()
                    && settings_ready
                    && matches!(action, Action::Clip | Action::Replay(_))
                {
                    // A game can replace its window without a usable foreground event.
                    let hwnd = unsafe { GetForegroundWindow() }.0 as usize;
                    if let Some(game) = detector
                        .inspect(hwnd, &config.window)
                        .filter(|game| rules.accepts(game, &config.window))
                    {
                        worker_retry = None;
                        match config
                            .prepare_output()
                            .and_then(|()| GameCapture::start(game, &config, spool, events))
                        {
                            Ok(running) => active = Some(running),
                            Err(error) => {
                                let _ = events.send(Event::ActionFailed(format!(
                                    "Capture could not start: {error}"
                                )));
                                continue;
                            }
                        }
                    }
                }
                let result = match &mut active {
                    Some(game) => game.worker.send(CaptureCommand::Action(action)),
                    None if settings_ready && matches!(action, Action::Screenshot) => (|| {
                        if idle_screenshot
                            .as_ref()
                            .is_some_and(|worker| !worker.is_finished())
                        {
                            return Err("A screenshot is already being saved".into());
                        }
                        if let Some(worker) = idle_screenshot.take() {
                            let _ = worker.join();
                        }
                        let config = config.clone();
                        let events = events.clone();
                        idle_screenshot = Some(
                            thread::Builder::new()
                                .name("nexory-display-screenshot".into())
                                .spawn(move || {
                                    let result = (|| -> Result<()> {
                                        config.prepare_output()?;
                                        let image = nexory_capture::screenshot_display()?;
                                        let saved = save_still(&config, image, "Screenshot")?;
                                        publish_saved(&events, saved, SavedAs::Screenshot);
                                        Ok(())
                                    })();
                                    if let Err(error) = result {
                                        report_storage_block(&events, &*error);
                                        let _ = events.send(Event::ActionFailed(save_error(
                                            &*error,
                                            &config.output,
                                        )));
                                    }
                                })?,
                        );
                        Ok(())
                    })(
                    ),
                    None => Err("No game is being captured".into()),
                };
                if let Err(error) = result {
                    report_storage_block(events, &*error);
                    report_action_failure(events, &*error, &config.output);
                }
            }
        }
        if let Some(game) = candidate {
            match &mut active {
                Some(running)
                    if running.game.pid == game.pid && running.game.created == game.created =>
                {
                    if running
                        .worker
                        .send(CaptureCommand::Connect(game.hwnd))
                        .is_ok()
                    {
                        running.game = game;
                    }
                }
                None if settings_ready
                    && rules.accepts(&game, &config.window)
                    && worker_retry
                        .as_ref()
                        .is_none_or(|retry| !retry.matches(&game)) =>
                {
                    match config
                        .prepare_output()
                        .and_then(|()| GameCapture::start(game.clone(), &config, spool, events))
                    {
                        Ok(running) => {
                            worker_retry = None;
                            active = Some(running);
                        }
                        Err(error) => {
                            let _ = events.send(Event::Idle);
                            worker_failed(
                                &mut worker_retry,
                                game,
                                true,
                                &format!("could not start: {error}"),
                                events,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // Let both processes drain in parallel before joining their pipe threads.
    if let Some(recording) = &mut desktop {
        recording.close_input();
    }
    if let Some(game) = &mut active {
        game.worker.close_input();
    }
    if let Some(worker) = idle_screenshot {
        worker
            .join()
            .map_err(|_| "Display screenshot worker panicked")?;
    }
    if let Some(worker) = recovery_worker {
        worker
            .join()
            .map_err(|_| "Recording recovery worker panicked")?;
    }
    Ok(())
}

pub(super) struct GameCapture {
    pub(super) worker: CaptureWorker,
    pub(super) watch: ProcessWait,
    pub(super) game: Game,
    pub(super) started: Instant,
}

impl GameCapture {
    pub(super) fn start(
        game: Game,
        config: &Config,
        spool: &Path,
        events: &Events,
    ) -> Result<Self> {
        let wake = thread::current();
        let watch = ProcessWait::start_with_wake(&game, wake.clone())?;
        let target = GameTarget {
            hwnd: game.hwnd,
            pid: game.pid,
            created: game.created,
            name: game.name.clone(),
            exe: game.executable().into(),
        };
        let worker = CaptureWorker::start(Some(target), None, config, spool, events, wake)?;
        Ok(Self {
            worker,
            watch,
            game,
            started: Instant::now(),
        })
    }
}

pub(super) fn start_desktop(
    display: DisplayTarget,
    config: &Config,
    spool: &Path,
    events: &Events,
) -> Option<CaptureWorker> {
    let start = config.prepare_output().and_then(|()| {
        if Library::open(config.output.clone()).storage_remaining(config.storage_limit_gb)?
            == Some(0)
        {
            return Err(StorageLimit(RECORDING_HEADER_RESERVE).into());
        }
        CaptureWorker::start(
            None,
            Some(display),
            config,
            spool,
            events,
            thread::current(),
        )
    });
    match start {
        Ok(recording) => Some(recording),
        Err(error) => {
            report_storage_block(events, &*error);
            let _ = events.send(Event::ActionFailed(format!(
                "Desktop recording could not start: {error}"
            )));
            None
        }
    }
}
