//! Native Windows media playback: Media Foundation video decode (D3D11 hardware with software
//! fallback), a live multi-track audio mixer and WASAPI output. UI agnostic: frames are handed
//! out as [`VideoFrame`]s and the view is told to refresh through the `on_frame` callback.

mod audio;
mod clock;
pub mod mix;
#[cfg(test)]
mod tests;
mod video;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nexory_encode::ComGuard;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup};
use windows::core::{Error, Result};

pub use mix::{MixConfig, TrackMix, mix_audio_block};

use audio::Audio;
use clock::Clock;
use video::{Decoded, VideoDecoder, error};

/// One decoded video frame.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// Top-down, tightly packed BGRA8888 with opaque alpha: `width * height * 4` bytes.
    pub bgra: Vec<u8>,
    /// Presentation time in seconds.
    pub pts: f64,
}

impl VideoFrame {
    /// The same pixels in RGBA8888 order, for `image::RgbaImage::from_raw`.
    pub fn rgba(&self) -> Vec<u8> {
        let mut rgba = self.bgra.clone();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        rgba
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaybackSnapshot {
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    pub speed: f32,
    pub width: u32,
    pub height: u32,
    pub audio_track_count: usize,
    pub ended: bool,
    pub error: Option<String>,
}

enum Command {
    Play,
    Pause,
    Toggle,
    /// The target waits in [`Shared::seek`] so rapid scrubbing coalesces to the latest one.
    Seek,
    Step(i32),
    Speed(f32),
    /// Coalesced in [`Shared::mix`] so rapid trim drags never queue a backlog.
    Mix,
    MaxSize(u32, u32),
    Quit,
}

struct Shared {
    frame: Mutex<Option<Arc<VideoFrame>>>,
    snapshot: Mutex<PlaybackSnapshot>,
    seek: Mutex<Option<f64>>,
    mix: Mutex<Option<MixConfig>>,
    quit: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Handle to a dedicated playback thread. Dropping it stops playback and joins the thread.
pub struct Player {
    commands: Sender<Command>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    /// Opens `path` and decodes its first frame before returning, so a paused view is never blank.
    /// `track_labels` name the audio tracks in timeline order; `track_order_version` is the
    /// library entry's value (0 = legacy reversed order). `on_frame` runs on the playback
    /// thread whenever a new frame or state is ready and must not block.
    pub fn open(
        path: &Path,
        track_labels: &[String],
        track_order_version: u8,
        on_frame: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_with_max_size(
            path,
            track_labels,
            track_order_version,
            (1920, 1080),
            on_frame,
        )
    }

    /// Like [`Self::open`], configuring GPU downscaling to `max_size` before decoding frame 0.
    pub fn open_with_max_size(
        path: &Path,
        track_labels: &[String],
        track_order_version: u8,
        max_size: (u32, u32),
        on_frame: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let shared = Arc::new(Shared {
            frame: Mutex::new(None),
            snapshot: Mutex::new(PlaybackSnapshot::default()),
            seek: Mutex::new(None),
            mix: Mutex::new(None),
            quit: AtomicBool::new(false),
        });
        let (commands, receiver) = mpsc::channel();
        let (ready, opened) = mpsc::sync_channel(1);
        let has_combined_mix = track_labels
            .first()
            .is_some_and(|label| label == "Combined Mix");
        let max_size = (max_size.0.max(1), max_size.1.max(1));
        let worker_shared = Arc::clone(&shared);
        let path = path.to_path_buf();
        let thread = std::thread::Builder::new()
            .name("nexory-player".into())
            .spawn(move || {
                let options = Options {
                    path,
                    legacy_reversed: track_order_version == 0,
                    has_combined_mix,
                    max_size,
                };
                run(options, worker_shared, Box::new(on_frame), receiver, ready);
            })
            .map_err(|spawn| error(&format!("Cannot start the player thread: {spawn}")))?;
        let result = opened
            .recv()
            .unwrap_or_else(|_| Err(error("The player thread exited while opening")));
        match result {
            Ok(()) => Ok(Self {
                commands,
                shared,
                thread: Some(thread),
            }),
            Err(error) => {
                let _ = thread.join();
                Err(error)
            }
        }
    }

    fn send(&self, command: Command) {
        // The worker only exits on Quit or a dropped handle, so a failed send means it is gone.
        let _ = self.commands.send(command);
    }

    pub fn play(&self) {
        self.send(Command::Play);
    }

    pub fn pause(&self) {
        self.send(Command::Pause);
    }

    pub fn toggle_play(&self) {
        self.send(Command::Toggle);
    }

    pub fn seek(&self, seconds: f64) {
        if !seconds.is_finite() {
            return;
        }
        if lock(&self.shared.seek).replace(seconds).is_none() {
            self.send(Command::Seek);
        }
    }

    /// Steps by whole frames; pauses playback first.
    pub fn step_frame(&self, delta: i32) {
        self.send(Command::Step(delta));
    }

    /// Clamped to `0.25..=2.0`.
    pub fn set_speed(&self, speed: f32) {
        self.send(Command::Speed(speed));
    }

    /// Applies to the live audio mix immediately.
    pub fn set_mix(&self, mix: MixConfig) {
        if lock(&self.shared.mix).replace(mix).is_none() {
            self.send(Command::Mix);
        }
    }

    /// Frames larger than this are downscaled, keeping the aspect ratio. Defaults to 1920x1080.
    pub fn set_max_preview_size(&self, max_width: u32, max_height: u32) {
        self.send(Command::MaxSize(max_width, max_height));
    }

    pub fn latest_frame(&self) -> Option<Arc<VideoFrame>> {
        lock(&self.shared.frame).clone()
    }

    /// Takes ownership of the newest unpublished frame without cloning its pixel buffer.
    pub fn take_latest_frame(&self) -> Option<VideoFrame> {
        let arc = lock(&self.shared.frame).take()?;
        Some(Arc::try_unwrap(arc).unwrap_or_else(|shared| (*shared).clone()))
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        lock(&self.shared.snapshot).clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Release);
        self.send(Command::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct MfGuard;

impl MfGuard {
    fn new() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

struct Options {
    path: PathBuf,
    legacy_reversed: bool,
    has_combined_mix: bool,
    max_size: (u32, u32),
}

fn run(
    options: Options,
    shared: Arc<Shared>,
    on_frame: Box<dyn Fn() + Send + Sync>,
    commands: Receiver<Command>,
    ready: mpsc::SyncSender<Result<()>>,
) {
    // Declared first so they drop last, after every COM object the worker owns.
    let guards = ComGuard::init_mta().and_then(|com| Ok((com, MfGuard::new()?)));
    let worker = guards
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|_| Worker::open(&options, shared, on_frame));
    let mut worker = match worker {
        Ok(worker) => {
            let _ = ready.send(Ok(()));
            worker
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    worker.run(&commands);
    drop(worker);
    drop(guards);
}

struct Worker {
    shared: Arc<Shared>,
    on_frame: Box<dyn Fn() + Send + Sync>,
    video: VideoDecoder,
    audio: Option<Audio>,
    clock: Clock,
    state: PlaybackSnapshot,
    mix: MixConfig,
    max: (u32, u32),
    /// Decoded ahead, shown once the clock reaches it.
    next: Option<Decoded>,
    video_ended: bool,
    shown_pts: f64,
    frame_changed: bool,
    notified: Instant,
}

impl Worker {
    fn open(
        options: &Options,
        shared: Arc<Shared>,
        on_frame: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let info = nexory_encode::media_info(&options.path)?;
        let max = options.max_size;
        let (video, first) = VideoDecoder::open(&options.path, (info.width, info.height), max)?;
        let mut error = None;
        let audio = Audio::open(&options.path, options.legacy_reversed)
            .inspect_err(|audio| error = Some(format!("Audio unavailable: {audio}")))
            .ok();
        let audio_track_count = audio.as_ref().map_or(0, Audio::track_count);
        let mix = MixConfig {
            has_combined_mix: options.has_combined_mix,
            tracks: vec![TrackMix::default(); audio_track_count],
            ..MixConfig::default()
        };
        let mut worker = Self {
            shared,
            on_frame,
            video,
            audio,
            clock: Clock::new(),
            state: PlaybackSnapshot {
                duration: info.duration,
                speed: 1.0,
                width: info.width,
                height: info.height,
                audio_track_count,
                error,
                ..PlaybackSnapshot::default()
            },
            mix,
            max,
            next: None,
            video_ended: false,
            shown_pts: 0.0,
            frame_changed: false,
            notified: Instant::now(),
        };
        worker.set_mix(worker.mix.clone());
        worker.show(&first)?;
        worker.publish();
        Ok(worker)
    }

    fn next_wait(&self) -> Duration {
        let mut ms: f64 = 20.0;
        if let Some(next) = &self.next {
            let delta = (next.pts - self.position()) / f64::from(self.state.speed.max(0.25));
            if delta.is_finite() {
                ms = ms.min((delta * 1000.0).max(1.0));
            }
        }
        Duration::from_micros((ms.clamp(1.0, 20.0) * 1000.0) as u64)
    }

    fn run(&mut self, commands: &Receiver<Command>) {
        loop {
            let command = if self.state.playing {
                commands.recv_timeout(self.next_wait())
            } else {
                commands.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            let mut command = match command {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            while let Some(current) = command {
                if matches!(current, Command::Quit) {
                    return;
                }
                if let Err(error) = self.handle(current) {
                    self.fail(error);
                }
                command = commands.try_recv().ok();
            }
            if self.state.playing
                && let Err(error) = self.tick()
            {
                self.fail(error);
            }
            self.publish();
        }
    }

    fn handle(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Play => self.play(),
            Command::Pause => self.pause(),
            Command::Toggle if self.state.playing => self.pause(),
            Command::Toggle => self.play(),
            Command::Seek => {
                let target = lock(&self.shared.seek).take();
                target.map_or(Ok(()), |target| self.seek(target))
            }
            Command::Step(delta) => {
                self.pause()?;
                // Aim at the middle of the target frame so rounding never lands on a neighbour.
                let duration = self.video.frame_duration;
                let target = self.shown_pts + (f64::from(delta) + 0.5) * duration;
                self.seek(target.clamp(0.0, self.state.duration))?;
                self.state.position = self.shown_pts;
                Ok(())
            }
            Command::Speed(speed) => {
                let position = self.position();
                self.state.speed = speed.clamp(0.25, 2.0);
                self.restart_audio(position)
            }
            Command::Mix => {
                let mix = lock(&self.shared.mix).take();
                if let Some(mix) = mix {
                    self.set_mix(mix);
                }
                Ok(())
            }
            Command::MaxSize(width, height) => {
                let next = (width.max(1), height.max(1));
                if next == self.max {
                    return Ok(());
                }
                self.max = next;
                self.video.configure(self.max)?;
                self.reseek_video(self.position())
            }
            Command::Quit => Ok(()),
        }
    }

    fn set_mix(&mut self, mut mix: MixConfig) {
        let duration = self.state.duration;
        mix.trim_start = mix.trim_start.clamp(0.0, duration);
        mix.trim_end = if mix.trim_end > mix.trim_start {
            mix.trim_end.min(duration)
        } else {
            duration
        };
        self.mix = mix;
    }

    fn position(&self) -> f64 {
        if !self.state.playing {
            return self.state.position;
        }
        self.audio
            .as_ref()
            .and_then(|audio| audio.position(self.state.speed))
            .unwrap_or_else(|| self.clock.now())
    }

    fn play(&mut self) -> Result<()> {
        if self.state.playing {
            return Ok(());
        }
        if self.state.ended || self.state.position >= self.mix.trim_end - 1e-3 {
            self.seek(self.mix.trim_start)?;
        }
        self.state.playing = true;
        self.state.ended = false;
        self.restart_audio(self.state.position)
    }

    fn pause(&mut self) -> Result<()> {
        if !self.state.playing {
            return Ok(());
        }
        self.state.position = self.position();
        self.state.playing = false;
        self.clock.stop();
        self.audio.as_mut().map_or(Ok(()), Audio::pause)
    }

    fn seek(&mut self, target: f64) -> Result<()> {
        let target = target.clamp(0.0, self.state.duration);
        self.reseek_video(target)?;
        self.state.ended = false;
        if self.state.playing {
            self.restart_audio(target)
        } else {
            self.state.position = target;
            Ok(())
        }
    }

    fn reseek_video(&mut self, target: f64) -> Result<()> {
        let pending = Arc::clone(&self.shared);
        let frame = self.video.seek(target, || {
            lock(&pending.seek).is_some() || pending.quit.load(Ordering::Acquire)
        })?;
        self.next = None;
        self.video_ended = false;
        if let Some(frame) = frame {
            self.show(&frame)?;
        }
        Ok(())
    }

    /// Repositions audio and the wall clock at `position`, resuming if playing.
    fn restart_audio(&mut self, position: f64) -> Result<()> {
        self.state.position = position;
        if let Some(audio) = &mut self.audio {
            audio.seek(position)?;
        }
        if self.state.playing {
            self.clock.start(position, self.state.speed);
            if let Some(audio) = &mut self.audio
                && let Err(error) = audio.play(&self.mix, self.state.speed)
            {
                eprintln!("Audio output failed, playing on the wall clock: {error}");
                audio.drop_output();
            }
        }
        Ok(())
    }

    fn tick(&mut self) -> Result<()> {
        if let Some(audio) = &mut self.audio
            && let Err(error) = audio.fill(&self.mix, self.state.speed)
        {
            eprintln!("Audio output failed, playing on the wall clock: {error}");
            audio.drop_output();
            self.clock.start(self.state.position, self.state.speed);
        }
        let position = self.position();
        if position >= self.mix.trim_end {
            self.pause()?;
            self.state.position = self.mix.trim_end;
            self.state.ended = true;
            return Ok(());
        }
        self.state.position = position;
        let mut due = None;
        loop {
            if self.next.is_none() && !self.video_ended {
                self.next = self.video.read()?;
                self.video_ended = self.next.is_none();
            }
            match self.next.take() {
                Some(next) if next.pts <= position => due = Some(next),
                next => {
                    self.next = next;
                    break;
                }
            }
        }
        if let Some(frame) = due {
            self.show(&frame)?;
        }
        Ok(())
    }

    fn show(&mut self, frame: &Decoded) -> Result<()> {
        // Recycle an unconsumed frame's BGRA allocation if the UI hasn't pulled it yet.
        let recycled = lock(&self.shared.frame)
            .take()
            .and_then(|arc| Arc::try_unwrap(arc).ok())
            .map(|old| old.bgra)
            .unwrap_or_default();
        let frame = self.video.convert_with_buf(frame, self.max, recycled)?;
        self.shown_pts = frame.pts;
        *lock(&self.shared.frame) = Some(Arc::new(frame));
        self.frame_changed = true;
        Ok(())
    }

    fn fail(&mut self, error: Error) {
        let _ = self.pause();
        self.state.error = Some(error.message());
    }

    /// Publishes state and wakes the view at most once per ~30 ms unless a frame changed.
    fn publish(&mut self) {
        *lock(&self.shared.snapshot) = self.state.clone();
        if !self.state.playing
            || self.frame_changed
            || self.notified.elapsed() >= Duration::from_millis(30)
        {
            self.frame_changed = false;
            self.notified = Instant::now();
            (self.on_frame)();
        }
    }
}
