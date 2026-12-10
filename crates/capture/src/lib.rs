mod audio;
mod process_audio;
mod still;
mod wasapi;

use std::error::Error;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

use image::RgbaImage;
use nexory_encode::{Encoded, MediaFoundation, Mp4, VideoEncoder, VideoSettings};
use serde::{Deserialize, Serialize};
use windows::Graphics::Capture::{GraphicsCaptureAccess, GraphicsCaptureAccessKind};
use windows::Security::Authorization::AppCapabilityAccess::{
    AppCapability, AppCapabilityAccessStatus,
};
use windows::core::HSTRING;
use windows_capture::capture::{
    CaptureControl, CaptureControlError, Context, GraphicsCaptureApiHandler,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

pub use audio::{AudioInput, PCM_RATE, Pcm};
pub use process_audio::{PlaybackApp, ProcessAudio, playback_apps, running_audio_apps};
pub use still::{FrozenDesktop, freeze_desktop, screenshot_display};
pub use wasapi::{MicrophoneHealth, WakeEvent, check_microphone_health};
pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
pub const VIDEO_QUEUE_CAPACITY: usize = 256;
type Snapshot = mpsc::Sender<Result<RgbaImage>>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DisplayTarget {
    handle: usize,
    device: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RecordingMonitor {
    pub number: usize,
    pub display_number: Option<usize>,
    pub width: u32,
    pub height: u32,
    pub target: DisplayTarget,
}

pub fn recording_monitors() -> Result<Vec<RecordingMonitor>> {
    let mut displays = Monitor::enumerate()?;
    displays.sort_by_key(|monitor| monitor.index().unwrap_or(usize::MAX));
    displays
        .into_iter()
        .enumerate()
        .map(|(index, monitor)| {
            Ok(RecordingMonitor {
                number: index + 1,
                display_number: monitor.index().ok(),
                width: monitor.width().unwrap_or(0),
                height: monitor.height().unwrap_or(0),
                target: DisplayTarget {
                    handle: monitor.as_raw_hmonitor() as usize,
                    device: monitor.device_name()?,
                },
            })
        })
        .collect()
}

pub fn window_titles() -> Result<Vec<String>> {
    Ok(Window::enumerate()?
        .iter()
        .filter_map(|w| w.title().ok())
        .filter(|s| !s.is_empty())
        .collect())
}

pub fn capture_windows() -> Result<Vec<(usize, u32, String)>> {
    Ok(Window::enumerate()?
        .into_iter()
        .filter_map(|window| {
            let pid = window.process_id().ok()?;
            let title = window.title().ok()?;
            (pid != std::process::id() && !title.trim().is_empty()).then_some((
                window.as_raw_hwnd() as usize,
                pid,
                title,
            ))
        })
        .collect())
}

fn window_named(title: &str) -> Result<Window> {
    let mut matches = Window::enumerate()?
        .into_iter()
        .filter(|w| w.title().is_ok_and(|name| name == title));
    let window = matches.next().ok_or("Window title not found")?;
    if matches.next().is_some() {
        return Err("Multiple windows have this title".into());
    }
    Ok(window)
}

fn settings<T: TryInto<GraphicsCaptureItemType>, F>(
    item: T,
    flags: F,
    cursor: bool,
) -> Settings<F, T> {
    Settings::new(
        item,
        if cursor {
            CursorCaptureSettings::Default
        } else {
            CursorCaptureSettings::WithoutCursor
        },
        if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
            DrawBorderSettings::WithoutBorder
        } else {
            DrawBorderSettings::Default
        },
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    )
}

/// Returns true when a new grant may require restarting the capture session.
pub fn request_borderless() -> Result<bool> {
    let _com = MediaFoundation::start()?;
    if !GraphicsCaptureApi::is_border_settings_supported()? {
        return Ok(false);
    }
    if AppCapability::Create(&HSTRING::from("graphicsCaptureWithoutBorder"))
        .and_then(|capability| capability.CheckAccess())
        .is_ok_and(|status| status == AppCapabilityAccessStatus::Allowed)
    {
        return Ok(false);
    }
    let access =
        GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)?.join()?;
    Ok(access == AppCapabilityAccessStatus::Allowed)
}

pub struct Session {
    control: CaptureControl<Capture, windows::core::Error>,
    snapshot: Arc<Mutex<Option<Snapshot>>>,
    snapshot_pending: Arc<AtomicBool>,
}

pub fn capture_stop_unconfirmed(error: &(dyn Error + 'static)) -> bool {
    error
        .downcast_ref::<CaptureControlError<windows::core::Error>>()
        .is_some_and(|error| matches!(error, CaptureControlError::FailedToPostThreadMessage))
}

impl Session {
    /// Call from a COM MTA that stays initialized through stop().
    fn start(title: &str, video: VideoSettings, sender: mpsc::SyncSender<Encoded>) -> Result<Self> {
        Self::start_target(window_named(title)?, video, sender, None)
    }

    /// `wake` is signaled when encoded video is queued and when the capture session ends.
    pub fn start_window(
        hwnd: usize,
        video: VideoSettings,
        sender: mpsc::SyncSender<Encoded>,
        wake: Option<Arc<WakeEvent>>,
    ) -> Result<Self> {
        Self::start_target(Window::from_raw_hwnd(hwnd as *mut _), video, sender, wake)
    }

    pub fn start_display(
        display: &DisplayTarget,
        video: VideoSettings,
        sender: mpsc::SyncSender<Encoded>,
        wake: Option<Arc<WakeEvent>>,
    ) -> Result<Self> {
        let monitor = Monitor::enumerate()?.into_iter().find(|monitor| {
            monitor.as_raw_hmonitor() as usize == display.handle
                && monitor.device_name().is_ok_and(|name| name == display.device)
        }).ok_or("The selected monitor is no longer available. Start recording again to choose a monitor.")?;
        Self::start_target(monitor, video, sender, wake)
    }

    fn start_target<T: TryInto<GraphicsCaptureItemType> + Send + 'static>(
        target: T,
        video: VideoSettings,
        sender: mpsc::SyncSender<Encoded>,
        wake: Option<Arc<WakeEvent>>,
    ) -> Result<Self> {
        let snapshot = Arc::new(Mutex::new(None));
        let snapshot_pending = Arc::new(AtomicBool::new(false));
        let flags = Flags {
            video,
            sender,
            snapshot: snapshot.clone(),
            snapshot_pending: snapshot_pending.clone(),
            wake,
        };
        let control = Capture::start_free_threaded(settings(target, flags, true))?;
        Ok(Self {
            control,
            snapshot,
            snapshot_pending,
        })
    }

    pub fn is_finished(&self) -> bool {
        self.control.is_finished()
    }

    /// Pump pending encoder output when WGC has no new frame. Call from the session's MTA.
    pub fn poll_encoder(&self) -> Result<()> {
        let callback = self.control.callback();
        let Some(mut callback) = callback.try_lock() else {
            return Ok(());
        };
        let Capture {
            flags,
            encoder,
            queue_stalled,
        } = &mut *callback;
        if *queue_stalled {
            return Err("Video consumer stalled".into());
        }
        if let Some(encoder) = encoder {
            encoder.poll_output(&mut |item| forward_video(&flags.sender, queue_stalled, item))?;
            if *queue_stalled {
                return Err("Video consumer stalled".into());
            }
        }
        Ok(())
    }

    pub fn request_screenshot(&self) -> mpsc::Receiver<Result<RgbaImage>> {
        let (sender, receiver) = mpsc::channel();
        *self.snapshot.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
        self.snapshot_pending.store(true, Ordering::Release);
        receiver
    }

    pub fn stop(
        self,
        receiver: &mpsc::Receiver<Encoded>,
        mut consume: impl FnMut(Encoded) -> Result<()>,
    ) -> Result<()> {
        let callback = self.control.callback();
        let stopped = if self.control.is_finished() {
            self.control.wait()
        } else {
            self.control.stop()
        };
        let joined = !matches!(
            &stopped,
            Err(CaptureControlError::FailedToPostThreadMessage)
        );
        let limit = if joined {
            usize::MAX
        } else {
            VIDEO_QUEUE_CAPACITY
        };
        let queued = drain_video_queue(receiver, limit, &mut consume);
        let mut result: Result<()> = stopped.map_err(Into::into).and(queued);
        if !joined {
            return result;
        }
        let mut callback = callback.lock();
        let encoder = callback.encoder.take();
        if !callback.queue_stalled
            && let Some(mut encoder) = encoder
        {
            drop(callback);
            let drained = encoder.drain(&mut |item| {
                if let Err(error) = consume(item)
                    && result.is_ok()
                {
                    result = Err(error);
                }
            });
            result = result.and(drained.map_err(Into::into));
        }
        result
    }
}

fn forward_video(sender: &mpsc::SyncSender<Encoded>, stalled: &mut bool, item: Encoded) {
    if !*stalled && sender.try_send(item).is_err() {
        *stalled = true;
    }
}

#[test]
fn video_queue_stall_latches_after_capacity_returns() {
    let (sender, receiver) = mpsc::sync_channel(1);
    let mut stalled = false;
    let packet = |pts| {
        Encoded::Packet(nexory_encode::Packet {
            track: 0,
            pts,
            dts: None,
            duration: 1,
            key: pts == 0,
            data: Arc::default(),
        })
    };
    forward_video(&sender, &mut stalled, packet(0));
    forward_video(&sender, &mut stalled, packet(1));
    assert!(stalled);
    assert!(matches!(receiver.try_recv(), Ok(Encoded::Packet(packet)) if packet.pts == 0));
    forward_video(&sender, &mut stalled, packet(2));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

fn drain_video_queue(
    receiver: &mpsc::Receiver<Encoded>,
    limit: usize,
    consume: &mut impl FnMut(Encoded) -> Result<()>,
) -> Result<()> {
    let mut result = Ok(());
    for item in receiver.try_iter().take(limit) {
        result = result.and(consume(item));
    }
    result
}

#[test]
fn audit_video_shutdown_drains_the_entire_queue_after_a_write_error() {
    let (sender, receiver) = mpsc::sync_channel(VIDEO_QUEUE_CAPACITY);
    for pts in 0..VIDEO_QUEUE_CAPACITY as i64 {
        sender
            .try_send(Encoded::Packet(nexory_encode::Packet {
                track: 0,
                pts,
                dts: None,
                duration: 1,
                key: pts == 0,
                data: Arc::default(),
            }))
            .unwrap_or_else(|_| panic!("queue capacity changed"));
    }
    drop(sender);
    let mut consumed = 0;
    let result = drain_video_queue(&receiver, usize::MAX, &mut |item| {
        let Encoded::Packet(packet) = item else {
            unreachable!()
        };
        assert_eq!(packet.pts, consumed);
        consumed += 1;
        if consumed == 97 {
            Err("injected writer failure".into())
        } else {
            Ok(())
        }
    });
    assert_eq!(consumed, VIDEO_QUEUE_CAPACITY as i64);
    assert_eq!(result.unwrap_err().to_string(), "injected writer failure");
}

struct Flags {
    video: VideoSettings,
    sender: mpsc::SyncSender<Encoded>,
    snapshot: Arc<Mutex<Option<Snapshot>>>,
    snapshot_pending: Arc<AtomicBool>,
    wake: Option<Arc<WakeEvent>>,
}

struct Capture {
    flags: Flags,
    encoder: Option<VideoEncoder>,
    queue_stalled: bool,
}

impl GraphicsCaptureApiHandler for Capture {
    type Flags = Flags;
    type Error = windows::core::Error;

    fn new(ctx: Context<Self::Flags>) -> windows::core::Result<Self> {
        Ok(Self {
            flags: ctx.flags,
            encoder: None,
            queue_stalled: false,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame<'_>,
        _control: InternalCaptureControl,
    ) -> windows::core::Result<()> {
        let result = self.frame_arrived(frame);
        // An error halts the WGC session; wake the consumer so it notices promptly.
        if result.is_err() {
            self.wake();
        }
        result
    }

    fn on_closed(&mut self) -> windows::core::Result<()> {
        self.wake();
        Ok(())
    }
}

impl Capture {
    fn wake(&self) {
        if let Some(wake) = &self.flags.wake {
            wake.signal();
        }
    }

    fn frame_arrived(&mut self, frame: &mut Frame<'_>) -> windows::core::Result<()> {
        if self.queue_stalled {
            return Ok(());
        }
        if self.flags.snapshot_pending.swap(false, Ordering::AcqRel)
            && let Some(sender) = self
                .flags
                .snapshot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            let _ = sender.send(still::read_frame(frame));
        }
        let pts = frame.timestamp()?.Duration;
        let size = (frame.width(), frame.height());
        let mut sent = false;
        let encoder = match self.encoder.take() {
            Some(encoder) => encoder,
            // windows-capture initializes its worker in the same process MTA.
            None => unsafe {
                VideoEncoder::new(
                    frame.device(),
                    frame.device_context(),
                    size,
                    self.flags.video,
                )?
            },
        };
        self.encoder
            .insert(encoder)
            .frame(frame.as_raw_texture(), pts, size, &mut |item| {
                sent = true;
                forward_video(&self.flags.sender, &mut self.queue_stalled, item);
            })?;
        if sent {
            self.wake();
        }
        if self.queue_stalled {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "Video consumer stalled",
            ));
        }
        Ok(())
    }
}

pub fn record_window(
    title: &str,
    path: &Path,
    duration: Duration,
    codec: nexory_encode::VideoCodec,
) -> Result<u64> {
    if title.is_empty() || !(Duration::from_secs(1)..=Duration::from_secs(3600)).contains(&duration)
    {
        return Err("Specify a window title and a duration between 1 and 3600 seconds".into());
    }
    if !path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
    {
        return Err("Output path must end in .mp4".into());
    }
    let path = std::path::absolute(path)?;
    if path.try_exists()? {
        return Err("Output MP4 already exists".into());
    }
    let _mf = MediaFoundation::start()?;
    let (sender, receiver) = mpsc::sync_channel(VIDEO_QUEUE_CAPACITY);
    let session = Session::start(
        title,
        VideoSettings {
            codec,
            fps: 60,
            bitrate: 12_000_000,
            width: 0,
            height: 0,
            vendor: 0,
        },
        sender,
    )?;
    let deadline = Instant::now() + duration;
    let mut format = None;
    let mut mux = None;
    let mut frames = 0;
    let mut consume = |item| -> Result<()> {
        match item {
            Encoded::Video(info) => format = Some(info),
            Encoded::Packet(packet) => {
                if mux.is_none() && packet.key {
                    let ty = format.as_ref().ok_or("Missing video format")?;
                    mux = Some(Mp4::new(&path, &[(0, ty.clone())], packet.pts)?);
                }
                if let Some(mux) = &mut mux {
                    mux.write(&packet)?;
                    frames += 1;
                }
            }
        }
        Ok(())
    };
    let capture = (|| -> Result<()> {
        while Instant::now() < deadline && !session.is_finished() {
            if let Ok(item) = receiver.recv_timeout(Duration::from_millis(20)) {
                consume(item)?;
            }
        }
        Ok(())
    })();
    let stop = session.stop(&receiver, consume);
    capture?;
    stop?;
    mux.ok_or("No encoded keyframes")?.finish()?;
    Ok(frames)
}

static SUPPORTED_VIDEO_CODECS: OnceLock<Vec<nexory_encode::VideoCodec>> = OnceLock::new();

pub fn supported_video_codecs() -> Result<Vec<nexory_encode::VideoCodec>> {
    if let Some(cached) = SUPPORTED_VIDEO_CODECS.get() {
        return Ok(cached.clone());
    }
    let _media = MediaFoundation::start()?;
    let (device, _) = windows_capture::d3d11::create_d3d_device()?;
    let codecs = nexory_encode::supported_video_codecs(&device)?;
    let _ = SUPPORTED_VIDEO_CODECS.set(codecs.clone());
    Ok(codecs)
}
