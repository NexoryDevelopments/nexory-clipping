use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::{DynamicImage, ImageFormat, RgbaImage};
use nexory_buffer::Replay;
use nexory_capture::{
    DisplayTarget, PCM_RATE, Session, VIDEO_QUEUE_CAPACITY, WakeEvent, capture_stop_unconfirmed,
};
use nexory_core::{
    Action, AudioMode, BufferMode, Config, ImageType, Kind, Library, Result, Saved, atomic_create,
    media_path,
};
use nexory_encode::{AudioEncoder, Encoded, Format, Packet, VideoMetadata};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, IsIconic, IsWindowVisible,
};

use crate::audio_mix::{StereoMix, StreamCursor};

use super::*;

pub(super) struct Active<'a> {
    pub(super) config: Config,
    pub(super) game: Option<&'a GameTarget>,
    pub(super) spool: &'a Path,
    pub(super) events: &'a Events,
    pub(super) session: Option<Session>,
    pub(super) video: Receiver<Encoded>,
    pub(super) last_video: Option<Instant>,
    pub(super) connected_at: Option<Instant>,
    pub(super) stall_reported: bool,
    pub(super) awaiting_video: bool,
    pub(super) audio: Vec<Audio>,
    pub(super) app_audio: Vec<AppAudio>,
    pub(super) app_scan: Instant,
    pub(super) mix: Option<(StereoMix, AudioEncoder)>,
    pub(super) mix_scratch: Vec<i16>,
    pub(super) packet_scratch: Vec<Packet>,
    pub(super) formats: Vec<(u8, Format)>,
    pub(super) replay: Option<Replay>,
    pub(super) disk_degraded: bool,
    pub(super) memory_limited: bool,
    pub(super) drain_deadline: Option<Instant>,
    pub(super) manual: Manual,
    pub(super) manual_worker: Option<JoinHandle<()>>,
    pub(super) screenshot_worker: Option<JoinHandle<()>>,
    pub(super) save_jobs: Vec<JoinHandle<()>>,
    /// Signaled by video, audio and command producers to wake the worker loop.
    pub(super) wake: Arc<WakeEvent>,
}

impl<'a> Active<'a> {
    pub(super) fn start(
        config: Config,
        spool: &'a Path,
        events: &'a Events,
        game: Option<&'a GameTarget>,
        wake: Arc<WakeEvent>,
    ) -> Result<Self> {
        let replay = game.map(|_| new_replay(&config, spool)).transpose()?;
        let (_, video) = mpsc::sync_channel(0);
        let mut audio = Vec::new();
        let mut formats = Vec::new();
        let system_audio = if game.is_none() {
            config.audio_mode == AudioMode::SelectedApps || config.game_audio
        } else {
            config.audio_mode == AudioMode::AllAudio && config.game_audio
        };
        for (id, enabled, loopback) in [
            (PLAYBACK_TRACK, system_audio, true),
            (2, config.microphone, false),
        ] {
            if !enabled {
                continue;
            }
            match AudioEncoder::new(id, PCM_RATE, 2) {
                Ok(encoder) => {
                    formats.push((id, encoder.format.clone()));
                    audio.push(Audio {
                        input: None,
                        mix_cursor: StreamCursor::default(),
                        device_id: None,
                        problem: None,
                        encoder,
                        loopback,
                        retry_at: Instant::now(),
                        rejected_qpc_packets: 0,
                        last_qpc_warn: None,
                        silent_since: None,
                        silence_hint_sent: false,
                    });
                }
                Err(error) => capture_problem(
                    events,
                    format!("{} encoder unavailable: {error}", Audio::name(loopback)),
                ),
            }
        }
        let mut app_audio = Vec::new();
        if config.audio_mode == AudioMode::SelectedApps && game.is_some() {
            for (id, name) in
                selected_audio_tracks(&config.audio_apps, game.map(|game| game.exe.as_str()))
            {
                match AudioEncoder::new(id, PCM_RATE, 2) {
                    Ok(encoder) => {
                        formats.push((id, encoder.format.clone()));
                        app_audio.push(AppAudio {
                            name: name.into(),
                            inputs: BTreeMap::new(),
                            mix: StereoMix::default(),
                            encoder,
                            problems: BTreeSet::new(),
                            suppressed: false,
                            scan_failed: false,
                        });
                    }
                    Err(error) => {
                        capture_problem(events, format!("Audio track {name} unavailable: {error}"))
                    }
                }
            }
        }
        let mix = if audio.len() + app_audio.len() > 1 {
            match AudioEncoder::new(MIX_TRACK, PCM_RATE, 2) {
                Ok(encoder) => {
                    formats.insert(0, (MIX_TRACK, encoder.format.clone()));
                    Some((StereoMix::default(), encoder))
                }
                Err(error) => {
                    eprintln!("Playback mix: {error}");
                    let _ = events.send(Event::Issue(crate::diagnostics::Issue::Audio));
                    status(events, "Playback mix unavailable");
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            config,
            game,
            spool,
            events,
            session: None,
            last_video: None,
            connected_at: None,
            stall_reported: false,
            awaiting_video: true,
            video,
            audio,
            app_audio,
            app_scan: Instant::now(),
            mix,
            mix_scratch: Vec::new(),
            packet_scratch: Vec::new(),
            formats,
            replay,
            disk_degraded: false,
            memory_limited: false,
            drain_deadline: None,
            manual: Manual::Off,
            manual_worker: None,
            screenshot_worker: None,
            save_jobs: Vec::new(),
            wake,
        })
    }

    /// True while audio mixes have settled/pending blocks to emit.
    pub(super) fn audio_pending(&self) -> bool {
        self.mix.as_ref().is_some_and(|(mix, _)| mix.pending())
            || self.app_audio.iter().any(|route| route.mix.pending())
    }

    pub(super) fn disconnect(&mut self, reason: &str, notify: bool) -> Result<()> {
        if let Some(session) = self.session.take() {
            self.drain_deadline = Some(Instant::now() + Duration::from_millis(500));
            let video = self.stop_video(session);
            let audio = self.stop_audio(true);
            self.finish_manual();
            self.awaiting_video = true;
            self.drain_deadline = None;
            if let Err(error) = video.and(audio) {
                if capture_stop_unconfirmed(&*error) {
                    // Exit the capture child before starting another native session.
                    return Err(error);
                }
                capture_problem(
                    self.events,
                    format!("Draining capture before reconnect: {error}"),
                );
            }
            if notify {
                let _ = self
                    .events
                    .send(Event::CaptureProblem(format!("Capture paused · {reason}")));
            }
        }
        Ok(())
    }

    pub(super) fn owns_window(&self, hwnd: usize) -> bool {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };
        self.game.is_some_and(|game| pid == game.pid)
    }

    pub(super) fn game_window_ready(&self, hwnd: usize) -> bool {
        let window = HWND(hwnd as *mut _);
        self.owns_window(hwnd)
            && unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() }
    }

    pub(super) fn connect(&mut self, hwnd: Option<usize>) -> Result<()> {
        self.connect_target(hwnd, None)
    }

    pub(super) fn connect_target(
        &mut self,
        hwnd: Option<usize>,
        display: Option<&DisplayTarget>,
    ) -> Result<()> {
        let (sender, video) = mpsc::sync_channel(VIDEO_QUEUE_CAPACITY);
        let session = if let Some(hwnd) = hwnd {
            if !self.game_window_ready(hwnd) {
                return Err("Game window is unavailable".into());
            }
            Session::start_window(hwnd, self.config.video(), sender, Some(self.wake.clone()))?
        } else {
            Session::start_display(
                display.ok_or("No recording monitor selected")?,
                self.config.video(),
                sender,
                Some(self.wake.clone()),
            )?
        };
        self.video = video;
        self.session = Some(session);
        self.connected_at = Some(Instant::now());
        self.stall_reported = false;
        Ok(())
    }

    pub(super) fn window_video_unavailable(&self, hwnd: usize) -> bool {
        self.session.is_some()
            && self
                .last_video
                .filter(|_| !self.awaiting_video)
                .or(self.connected_at)
                .is_some_and(|time| time.elapsed() >= HIDDEN_VIDEO_GRACE)
            && {
                let hwnd = HWND(hwnd as *mut _);
                unsafe { IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() }
            }
    }

    pub(super) fn report_stall(&mut self) {
        if self.session.is_some()
            && !self.stall_reported
            && let Some(time) = self
                .last_video
                .filter(|_| !self.awaiting_video)
                .or(self.connected_at)
            && time.elapsed() >= Duration::from_secs(5)
        {
            self.stall_reported = true;
            let message = format!(
                "No new video for {}s. Replay contains earlier footage.",
                time.elapsed().as_secs()
            );
            // WGC may stop sending frames for an unchanged scene.
            let event = if self.awaiting_video {
                Event::CaptureProblem(message)
            } else {
                Event::State(message)
            };
            let _ = self.events.send(event);
        }
    }

    pub(super) fn poll_video(&mut self) -> Result<()> {
        self.drain_video()?;
        if let Some(session) = &self.session {
            session.poll_encoder()?;
            self.drain_video()?;
        }
        Ok(())
    }

    pub(super) fn drain_video(&mut self) -> Result<()> {
        let mut drained = 0usize;
        for _ in 0..96 {
            match self.video.try_recv() {
                Ok(item) => {
                    drained += 1;
                    self.video(item)?;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        if drained == 96 {
            self.wake.signal();
        }
        Ok(())
    }

    pub(super) fn stop_video(&mut self, session: Session) -> Result<()> {
        let (_, empty) = mpsc::sync_channel(0);
        let video = std::mem::replace(&mut self.video, empty);
        session.stop(&video, |item| self.video(item))
    }

    pub(super) fn video(&mut self, item: Encoded) -> Result<()> {
        match item {
            Encoded::Video(format) => {
                if let Some((0, Format::Video(previous))) = self.formats.first() {
                    if let Format::Video(next) = &format
                        && (previous.width != next.width
                            || previous.height != next.height
                            || previous.codec != next.codec
                            || previous.header != next.header)
                    {
                        self.finish_manual();
                        if let Some(replay) = &mut self.replay {
                            replay.reset();
                        }
                    }
                    self.formats[0] = (0, format);
                } else {
                    self.formats.insert(0, (0, format));
                }
            }
            Encoded::Packet(packet) => {
                self.last_video = Some(Instant::now());
                if self.awaiting_video && !packet.key {
                    return Ok(());
                }
                if self.awaiting_video || self.stall_reported {
                    self.awaiting_video = false;
                    self.stall_reported = false;
                    if self.game.is_some()
                        && let Some((0, Format::Video(info))) = self.formats.first()
                    {
                        let mut codec = if info.codec == self.config.video_codec {
                            info.codec.name().to_owned()
                        } else {
                            format!(
                                "{} ({} unavailable)",
                                info.codec.name(),
                                self.config.video_codec.name()
                            )
                        };
                        if info.software {
                            codec.push_str(" (hardware encoder unavailable)");
                        }
                        let _ = self.events.send(Event::State(format!(
                            "Replay ready · {} · {} · {} × {}",
                            info.adapter, codec, info.width, info.height
                        )));
                    }
                }
                self.packet(packet)?;
            }
        }
        Ok(())
    }

    pub(super) fn packet(&mut self, packet: Packet) -> Result<()> {
        if self.awaiting_video && packet.track != 0 {
            return Ok(());
        }
        if packet.track == 0
            && packet.key
            && !packet.data.is_empty()
            && let Manual::AwaitingKeyframe(root) = &self.manual
            && let Err(error) = self.start_manual(root.clone())
        {
            self.manual = Manual::Off;
            let _ = self.events.send(Event::ActionFailed(format!(
                "Desktop recording could not start: {error}"
            )));
        }
        if let Manual::Writing { sender, stop } = &self.manual
            && let Some(mut pending) = match stop {
                Some(stop) => stop.packet(&packet),
                None => Some(packet.clone()),
            }
        {
            let sent = loop {
                match sender.try_send(pending) {
                    Err(TrySendError::Full(item))
                        if self
                            .drain_deadline
                            .is_some_and(|deadline| Instant::now() < deadline) =>
                    {
                        pending = item;
                        thread::sleep(Duration::from_millis(2));
                    }
                    result => break result,
                }
            };
            match sent {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => {
                    self.manual = Manual::Off;
                    let _ = self
                        .events
                        .send(Event::Issue(crate::diagnostics::Issue::Storage));
                    status(
                        self.events,
                        "Recording stopped because storage fell behind. Saving the queued footage.",
                    );
                }
                Err(TrySendError::Disconnected(_)) => self.manual = Manual::Off,
            }
        }
        let Some(replay) = &mut self.replay else {
            return Ok(());
        };
        let check_replay = packet.track == 0 && packet.key;
        replay.push(packet)?;
        if check_replay {
            let degraded = replay.disk_degraded();
            if degraded && !self.disk_degraded {
                let seconds = replay.buffered_seconds();
                let _ = self.events.send(Event::CaptureProblem(format!(
                    "Replay storage is slow or unavailable. RAM fallback is capped at 128 MiB ({seconds}s available). Spool: {}",
                    self.spool.display()
                )));
            } else if !degraded && self.disk_degraded {
                status(self.events, "Replay storage is back online.");
            }
            self.disk_degraded = degraded;
            let limited = self.config.buffer_mode == BufferMode::Ram && replay.memory_limited();
            if limited && !self.memory_limited {
                status(
                    self.events,
                    format!(
                        "RAM replay reached its {} MiB cap. {}s available.",
                        nexory_buffer::RAM_BUDGET_MIB,
                        replay.buffered_seconds()
                    ),
                );
            }
            self.memory_limited = limited;
        }
        Ok(())
    }

    pub(super) fn action(&mut self, action: Action) -> Result<()> {
        if !self.config.action_enabled(action) {
            return Ok(());
        }
        match action {
            Action::Clip => self.save_clip(self.config.clip_seconds),
            Action::Replay(seconds) => self.save_clip(seconds),
            Action::Screenshot => {
                if self
                    .screenshot_worker
                    .as_ref()
                    .is_some_and(|worker| !worker.is_finished())
                {
                    return Err("A screenshot is already being saved".into());
                }
                let image = self
                    .session
                    .as_ref()
                    .ok_or("Capture unavailable")?
                    .request_screenshot();
                let config = self.config.clone();
                let game = self.game.map(|game| game.name.clone());
                let events = self.events.clone();
                self.screenshot_worker = Some(
                    thread::Builder::new()
                        .name("nexory-screenshot".into())
                        .spawn(move || {
                            let result = crate::crash::catch(|| -> Result<()> {
                                let image = image.recv_timeout(Duration::from_secs(2)).map_err(
                                    |_| "No screenshot frame arrived from the capture target",
                                )??;
                                let mut saved = save_still(&config, image, "Screenshot")?;
                                saved.game = game;
                                publish_saved(&events, saved, SavedAs::Screenshot);
                                Ok(())
                            })
                            .map_err(Into::into)
                            .and_then(|result| result);
                            if let Err(error) = result {
                                report_storage_block(&events, &*error);
                                report_action_failure(&events, &*error, &config.output);
                            }
                        })?,
                );
                Ok(())
            }
            Action::Snip | Action::Record | Action::RecordDisplay(_) => Ok(()),
        }
    }

    pub(super) fn reap_save_jobs(&mut self) {
        for worker in self.save_jobs.extract_if(.., |worker| worker.is_finished()) {
            let _ = worker.join();
        }
    }

    pub(super) fn stop(mut self) -> Result<()> {
        self.drain_deadline = Some(Instant::now() + Duration::from_millis(500));
        let capture = match self.session.take() {
            Some(session) => self.stop_video(session),
            None => Ok(()),
        };
        let audio = self.stop_audio(false);
        self.finish_manual();
        for worker in [self.manual_worker.take(), self.screenshot_worker.take()]
            .into_iter()
            .flatten()
        {
            let _ = worker.join();
        }
        for worker in self.save_jobs {
            let _ = worker.join();
        }
        capture?;
        audio
    }
}

pub fn save_still(config: &Config, image: RgbaImage, label: &str) -> Result<Saved> {
    let (width, height) = image.dimensions();
    let path = media_path(&config.output, label, config.screenshot.extension(), None)?;
    let mut bytes = std::io::Cursor::new(Vec::new());
    let image = DynamicImage::ImageRgba8(image);
    match config.screenshot {
        ImageType::Webp => image.write_to(&mut bytes, ImageFormat::WebP)?,
        ImageType::Png => image.write_to(&mut bytes, ImageFormat::Png)?,
        ImageType::Jpeg => {
            DynamicImage::ImageRgb8(image.to_rgb8()).write_to(&mut bytes, ImageFormat::Jpeg)?
        }
    };
    let bytes = bytes.into_inner();
    Library::open(config.output.clone()).storage_commit(
        config.current_storage_limit(),
        bytes.len() as u64,
        || atomic_create(&path, &bytes),
    )?;
    Ok(Saved {
        root: config.output.clone(),
        path,
        info: VideoMetadata {
            width,
            height,
            duration: 0.0,
            audio_tracks: Vec::new(),
            track_order_version: 0,
        },
        kind: Kind::Screenshot,
        game: game(config),
    })
}
