use std::cell::UnsafeCell;
use std::ptr::{self, addr_of};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nexory_encode::{ComGuard, TICKS};
use windows::Security::Authorization::AppCapabilityAccess::{
    AppCapability, AppCapabilityAccessStatus,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NOT_FOUND, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient,
    IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
    WaitForMultipleObjects, WaitForSingleObjectEx,
};
use windows::core::{GUID, HRESULT, HSTRING, w};

use crate::Result;
use crate::audio::{MicrophoneLowCut, PCM_RATE, Pcm, Resampler, channel_weights};

const SHARED_BUFFER_DURATION_HNS: i64 = 1_000_000; // 100 ms
const WAIT_TIMEOUT_WITH_KEEPALIVE_MS: u32 = 25;
const WAIT_TIMEOUT_NO_KEEPALIVE_MS: u32 = 100;
const TIMESTAMP_ERROR_FALLBACK_THRESHOLD: u32 = 5;

pub(crate) const RING_SLOTS: usize = 64;
pub(crate) const MAX_SLOT_FRAMES: usize = 1024;
pub(crate) const MAX_SLOT_SAMPLES: usize = MAX_SLOT_FRAMES * 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SampleFormat {
    F32,
    F64,
    I16,
    I24Packed,
    I24In32,
    I32,
    U8,
}

impl SampleFormat {
    pub(crate) const fn bytes_per_sample(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::I16 => 2,
            Self::I24Packed => 3,
            Self::F32 | Self::I24In32 | Self::I32 => 4,
            Self::F64 => 8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MixFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub channel_mask: u32,
    pub sample_format: SampleFormat,
    pub block_align: u16,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MicrophoneHealth {
    pub available: bool,
    pub access_denied: bool,
    pub muted: bool,
    pub volume: f32,
}

#[derive(Default)]
pub(crate) struct StreamSignals {
    pub invalidated: AtomicBool,
    pub disconnected: AtomicBool,
    pub xrun: AtomicBool,
    pub dropped: AtomicUsize,
    pub timestamp_fallback: AtomicBool,
    pub peak_rms: AtomicU32,
}

pub(crate) struct PcmRing {
    slots: Box<[UnsafeCell<Pcm>; RING_SLOTS]>,
    write_idx: AtomicUsize,
    read_idx: AtomicUsize,
}

// SAFETY: Slots are accessed exclusively by RingProducer (for slots outside [read, write))
// and RingConsumer (for slots inside [read, write)), synchronized via Acquire/Release atomics.
unsafe impl Sync for PcmRing {}

impl PcmRing {
    pub(crate) fn new_pair() -> (RingProducer, RingConsumer) {
        let slots: Vec<UnsafeCell<Pcm>> = (0..RING_SLOTS)
            .map(|_| {
                UnsafeCell::new(Pcm {
                    samples: Vec::with_capacity(MAX_SLOT_SAMPLES),
                    qpc: 0,
                    discontinuous: false,
                })
            })
            .collect();
        let slots: Box<[UnsafeCell<Pcm>; RING_SLOTS]> = slots
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        let ring = Arc::new(Self {
            slots,
            write_idx: AtomicUsize::new(0),
            read_idx: AtomicUsize::new(0),
        });
        (RingProducer { ring: ring.clone() }, RingConsumer { ring })
    }

    fn is_empty(&self) -> bool {
        self.read_idx.load(Ordering::Acquire) == self.write_idx.load(Ordering::Acquire)
    }
}

pub(crate) struct RingProducer {
    ring: Arc<PcmRing>,
}

// SAFETY: Only one RingProducer exists per PcmRing and Pcm is Send.
unsafe impl Send for RingProducer {}

impl RingProducer {
    /// Writes into the next free pre-allocated slot without allocating.
    /// Returns `Ok(true)` if a packet was published, `Ok(false)` if `fill` produced an empty slot,
    /// or `Err(())` if the ring is full.
    pub(crate) fn try_write(
        &mut self,
        fill: impl FnOnce(&mut Pcm) -> bool,
    ) -> std::result::Result<bool, ()> {
        let write = self.ring.write_idx.load(Ordering::Relaxed);
        let read = self.ring.read_idx.load(Ordering::Acquire);
        if write.wrapping_sub(read) >= RING_SLOTS {
            return Err(());
        }
        let idx = write & (RING_SLOTS - 1);
        // SAFETY: `write - read < RING_SLOTS`, only this RingProducer advances `write_idx`,
        // and RingConsumer does not access `slots[idx]` until `write_idx` is published.
        let slot = unsafe { &mut *self.ring.slots[idx].get() };
        slot.samples.clear();
        slot.qpc = 0;
        slot.discontinuous = false;
        if fill(slot) {
            self.ring
                .write_idx
                .store(write.wrapping_add(1), Ordering::Release);
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

pub(crate) struct RingConsumer {
    ring: Arc<PcmRing>,
}

// SAFETY: Only one RingConsumer exists per PcmRing and Pcm is Send.
unsafe impl Send for RingConsumer {}

impl RingConsumer {
    pub(crate) fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    pub(crate) fn drain<E>(
        &mut self,
        max: usize,
        mut consume: impl FnMut(&Pcm) -> std::result::Result<(), E>,
    ) -> std::result::Result<usize, E> {
        let mut drained = 0;
        while drained < max {
            let read = self.ring.read_idx.load(Ordering::Relaxed);
            let write = self.ring.write_idx.load(Ordering::Acquire);
            if read == write {
                break;
            }
            let idx = read & (RING_SLOTS - 1);
            // SAFETY: `read != write` synchronized with producer's Release store; only this
            // RingConsumer advances `read_idx`, so the producer cannot overwrite `slots[idx]`
            // until `read_idx` is updated below.
            let result = {
                let slot = unsafe { &*self.ring.slots[idx].get() };
                consume(slot)
            };
            self.ring
                .read_idx
                .store(read.wrapping_add(1), Ordering::Release);
            drained += 1;
            result?;
        }
        Ok(drained)
    }
}

struct CoTaskMemGuard<T>(*mut T);

impl<T> CoTaskMemGuard<T> {
    fn new(ptr: *mut T) -> Self {
        Self(ptr)
    }

    fn as_ptr(&self) -> *const T {
        self.0
    }
}

impl<T> Drop for CoTaskMemGuard<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
}

pub(crate) struct EventHandle(HANDLE);

// SAFETY: Win32 kernel event handles are thread-safe to signal and wait on across threads.
unsafe impl Send for EventHandle {}
unsafe impl Sync for EventHandle {}

impl EventHandle {
    fn new(manual_reset: bool) -> windows::core::Result<Self> {
        let handle = unsafe { CreateEventW(None, manual_reset, false, None)? };
        Ok(Self(handle))
    }

    pub(crate) fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Auto-reset event that wakes a consumer when capture data or commands arrive.
pub struct WakeEvent(EventHandle);

impl WakeEvent {
    pub fn new() -> Result<Self> {
        Ok(Self(EventHandle::new(false)?))
    }

    /// Wait-free and allocation-free, so real-time and COM callback threads may call it.
    pub fn signal(&self) {
        self.0.signal();
    }

    /// Returns when signaled or after `timeout`, consuming the signal.
    pub fn wait(&self, timeout: Duration) {
        // u32::MAX is INFINITE; clamp below it so the timeout always applies.
        let ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        unsafe {
            WaitForSingleObjectEx(self.0.raw(), ms, false);
        }
    }
}

struct MmcssGuard(HANDLE);

impl MmcssGuard {
    fn enter_pro_audio() -> Option<Self> {
        let mut task_index = 0u32;
        let handle =
            unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index).ok()? };
        if handle.is_invalid() {
            None
        } else {
            Some(Self(handle))
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}

struct SilentKeepalive {
    client: IAudioClient,
    _renderer: IAudioRenderClient,
}

impl SilentKeepalive {
    /// # Safety
    /// `mix_format` must point to a valid `WAVEFORMATEX` matching `endpoint` for the call duration.
    unsafe fn start(
        endpoint: &IMMDevice,
        mix_format: *const WAVEFORMATEX,
    ) -> windows::core::Result<Self> {
        unsafe {
            let client: IAudioClient = endpoint.Activate(CLSCTX_INPROC_SERVER, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                SHARED_BUFFER_DURATION_HNS,
                0,
                mix_format,
                None,
            )?;
            let buffer_frames = client.GetBufferSize()?;
            let renderer: IAudioRenderClient = client.GetService()?;
            let _buffer = renderer.GetBuffer(buffer_frames)?;
            renderer.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            client.Start()?;
            Ok(Self {
                client,
                _renderer: renderer,
            })
        }
    }
}

impl Drop for SilentKeepalive {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

struct CaptureBufferGuard<'a> {
    capture: &'a IAudioCaptureClient,
    frames: u32,
}

impl<'a> CaptureBufferGuard<'a> {
    fn new(capture: &'a IAudioCaptureClient, frames: u32) -> Self {
        Self { capture, frames }
    }

    fn release(self) -> windows::core::Result<()> {
        let capture = self.capture;
        let frames = self.frames;
        std::mem::forget(self);
        unsafe { capture.ReleaseBuffer(frames) }
    }
}

impl Drop for CaptureBufferGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.capture.ReleaseBuffer(self.frames);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct CaptureTimestamps {
    anchor: Option<i64>,
    frames: u64,
    bad_packets: u32,
    fallback_active: bool,
}

impl CaptureTimestamps {
    pub(crate) fn next(
        &mut self,
        packet_frames: u32,
        raw_qpc: u64,
        timestamp_error: bool,
        discontinuity: bool,
        sample_rate: u32,
        now_qpc: impl FnOnce() -> Option<i64>,
    ) -> (Option<i64>, bool) {
        if packet_frames == 0 || sample_rate == 0 {
            return (None, false);
        }
        if discontinuity {
            self.anchor = None;
            self.frames = 0;
        }
        if !timestamp_error
            && raw_qpc != 0
            && let Ok(qpc) = i64::try_from(raw_qpc)
        {
            self.bad_packets = 0;
            self.fallback_active = false;
            self.anchor = Some(qpc);
            self.frames = u64::from(packet_frames);
            return (Some(qpc), false);
        }
        if let Some(anchor) = self.anchor {
            let time = anchor.saturating_add(frames_to_ticks(self.frames, sample_rate));
            self.frames = self.frames.saturating_add(u64::from(packet_frames));
            return (Some(time), false);
        }
        self.bad_packets = self.bad_packets.saturating_add(1);
        if self.bad_packets > TIMESTAMP_ERROR_FALLBACK_THRESHOLD
            && let Some(now) = now_qpc()
        {
            let duration = frames_to_ticks(u64::from(packet_frames), sample_rate);
            let fallback = now.saturating_sub(duration);
            self.anchor = Some(fallback);
            self.frames = u64::from(packet_frames);
            let newly_triggered = !self.fallback_active;
            self.fallback_active = true;
            return (Some(fallback), newly_triggered);
        }
        (None, false)
    }
}

pub(crate) fn frames_to_ticks(frames: u64, sample_rate: u32) -> i64 {
    if sample_rate == 0 {
        return 0;
    }
    ((i128::from(frames) * i128::from(TICKS)) / i128::from(sample_rate)) as i64
}

fn parse_mix_format(ptr: *const WAVEFORMATEX) -> Result<MixFormat> {
    if ptr.is_null() {
        return Err("WASAPI returned null mix format".into());
    }
    // SAFETY: WAVEFORMATEX and WAVEFORMATEXTENSIBLE are packed C structs; use unaligned reads.
    let (format_tag, channels, sample_rate, block_align, bits_per_sample, cb_size) = unsafe {
        (
            addr_of!((*ptr).wFormatTag).read_unaligned(),
            addr_of!((*ptr).nChannels).read_unaligned(),
            addr_of!((*ptr).nSamplesPerSec).read_unaligned(),
            addr_of!((*ptr).nBlockAlign).read_unaligned(),
            addr_of!((*ptr).wBitsPerSample).read_unaligned(),
            addr_of!((*ptr).cbSize).read_unaligned(),
        )
    };
    if channels == 0 || sample_rate == 0 {
        return Err(
            format!("Invalid WASAPI mix format: {sample_rate} Hz, {channels} channels").into(),
        );
    }

    let (sample_format, channel_mask) = if u32::from(format_tag) == WAVE_FORMAT_PCM {
        (parse_pcm_bits(bits_per_sample, bits_per_sample)?, 0)
    } else if u32::from(format_tag) == WAVE_FORMAT_IEEE_FLOAT {
        (parse_float_bits(bits_per_sample)?, 0)
    } else if u32::from(format_tag) == WAVE_FORMAT_EXTENSIBLE && cb_size >= 22 {
        let ext = ptr.cast::<WAVEFORMATEXTENSIBLE>();
        let (valid_bits, mask, sub_format): (u16, u32, GUID) = unsafe {
            (
                addr_of!((*ext).Samples.wValidBitsPerSample).read_unaligned(),
                addr_of!((*ext).dwChannelMask).read_unaligned(),
                addr_of!((*ext).SubFormat).read_unaligned(),
            )
        };
        let format = if sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            parse_float_bits(bits_per_sample)?
        } else if sub_format == KSDATAFORMAT_SUBTYPE_PCM {
            parse_pcm_bits(bits_per_sample, valid_bits)?
        } else {
            return Err(format!("Unsupported WASAPI extensible subtype {sub_format:?}").into());
        };
        (format, mask)
    } else {
        return Err(format!(
            "Unsupported WASAPI format tag 0x{format_tag:04x} ({bits_per_sample}-bit)"
        )
        .into());
    };

    let expected_align = usize::from(channels) * sample_format.bytes_per_sample();
    if usize::from(block_align) != expected_align {
        return Err(format!(
            "Unexpected WASAPI block alignment {block_align} (expected {expected_align})"
        )
        .into());
    }

    Ok(MixFormat {
        sample_rate,
        channels,
        channel_mask,
        sample_format,
        block_align,
    })
}

fn parse_pcm_bits(container_bits: u16, valid_bits: u16) -> Result<SampleFormat> {
    match container_bits {
        8 => Ok(SampleFormat::U8),
        16 => Ok(SampleFormat::I16),
        24 => Ok(SampleFormat::I24Packed),
        32 => {
            if valid_bits == 24 {
                Ok(SampleFormat::I24In32)
            } else {
                Ok(SampleFormat::I32)
            }
        }
        other => Err(format!("Unsupported WASAPI PCM bit depth {other}").into()),
    }
}

fn parse_float_bits(bits: u16) -> Result<SampleFormat> {
    match bits {
        32 => Ok(SampleFormat::F32),
        64 => Ok(SampleFormat::F64),
        other => Err(format!("Unsupported WASAPI float bit depth {other}").into()),
    }
}

fn is_device_invalidated(err: &windows::core::Error) -> bool {
    matches!(
        err.code(),
        AUDCLNT_E_DEVICE_INVALIDATED
            | AUDCLNT_E_SERVICE_NOT_RUNNING
            | AUDCLNT_E_RESOURCES_INVALIDATED
    )
}

pub fn check_microphone_health() -> MicrophoneHealth {
    let _com = ComGuard::init_mta().ok();
    let access_denied = AppCapability::Create(&HSTRING::from("microphone"))
        .and_then(|capability| capability.CheckAccess())
        .is_ok_and(|status| {
            matches!(
                status,
                AppCapabilityAccessStatus::DeniedByUser | AppCapabilityAccessStatus::DeniedBySystem
            )
        });

    let mut health = MicrophoneHealth {
        available: false,
        access_denied,
        muted: false,
        volume: 0.0,
    };

    unsafe {
        let Ok(enumerator): windows::core::Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)
        else {
            return health;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) else {
            return health;
        };
        health.available = true;
        if let Ok(endpoint_vol) =
            device.Activate::<IAudioEndpointVolume>(CLSCTX_INPROC_SERVER, None)
        {
            health.muted = endpoint_vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            health.volume = endpoint_vol
                .GetMasterVolumeLevelScalar()
                .unwrap_or(1.0)
                .clamp(0.0, 1.0);
        } else {
            health.volume = 1.0;
        }
    }

    health
}

pub(crate) fn compute_pcm_rms(samples: &[i16], microphone_headroom: bool) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for &sample in samples {
        let s = f64::from(sample);
        sum_sq += s * s;
    }
    if sum_sq == 0.0 {
        return 0.0;
    }
    // Microphone capture applies a 0.5 (-6 dB) headroom factor before i16 quantization,
    // so divide by 16384.0 to undo headroom and reach 1.0 at full-scale speech.
    let scale = if microphone_headroom {
        16_384.0
    } else {
        32_768.0
    };
    ((sum_sq / samples.len() as f64).sqrt() as f32 / scale).clamp(0.0, 1.0)
}

pub fn default_device_id(loopback: bool) -> Result<String> {
    let _com = ComGuard::init_mta()?;
    let flow = if loopback { eRender } else { eCapture };
    let missing = if loopback {
        "No default playback device"
    } else {
        "No default microphone"
    };
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
        let device = match enumerator.GetDefaultAudioEndpoint(flow, eConsole) {
            Ok(device) => device,
            Err(err) if err.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => {
                return Err(missing.into());
            }
            Err(err) => return Err(err.into()),
        };
        let pwstr = device.GetId()?;
        let _guard = CoTaskMemGuard::new(pwstr.0);
        if pwstr.is_null() {
            return Err(missing.into());
        }
        Ok(pwstr.to_string()?)
    }
}

pub(crate) struct CaptureSession {
    pub stop_event: Arc<EventHandle>,
    pub thread: Option<JoinHandle<()>>,
    pub consumer: RingConsumer,
    pub signals: Arc<StreamSignals>,
    pub stream_latency_ticks: i64,
}

impl CaptureSession {
    pub(crate) fn open(
        device_id: &str,
        loopback: bool,
        wake: Option<Arc<WakeEvent>>,
    ) -> Result<Self> {
        let stop_event = Arc::new(EventHandle::new(true)?);
        let signals = Arc::new(StreamSignals::default());
        let (producer, consumer) = PcmRing::new_pair();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<i64>>(1);

        let thread_device_id = device_id.to_owned();
        let thread_stop = stop_event.clone();
        let thread_signals = signals.clone();
        let name = if loopback {
            "nexory-wasapi-loopback"
        } else {
            "nexory-wasapi-mic"
        };

        let handle = thread::Builder::new().name(name.into()).spawn(move || {
            capture_thread_main(
                &thread_device_id,
                loopback,
                thread_stop,
                producer,
                thread_signals,
                init_tx,
                wake,
            );
        })?;

        match init_rx.recv() {
            Ok(Ok(stream_latency_ticks)) => Ok(Self {
                stop_event,
                thread: Some(handle),
                consumer,
                signals,
                stream_latency_ticks,
            }),
            Ok(Err(error)) => {
                stop_event.signal();
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                stop_event.signal();
                let _ = handle.join();
                Err("WASAPI capture thread terminated during initialization".into())
            }
        }
    }
}

type CaptureInit = (
    ComGuard,
    EventHandle,
    IAudioClient,
    IAudioCaptureClient,
    Option<SilentKeepalive>,
    MixFormat,
    i64,
);

fn capture_thread_main(
    device_id: &str,
    loopback: bool,
    stop_event: Arc<EventHandle>,
    mut producer: RingProducer,
    signals: Arc<StreamSignals>,
    init_tx: mpsc::SyncSender<Result<i64>>,
    wake: Option<Arc<WakeEvent>>,
) {
    let signal = || {
        if let Some(wake) = &wake {
            wake.signal();
        }
    };
    let init = (|| -> Result<CaptureInit> {
        let com = ComGuard::init_mta()?;
        let sample_event = EventHandle::new(false)?;
        let id = HSTRING::from(device_id);
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)?;
            let endpoint = enumerator.GetDevice(&id)?;
            let client: IAudioClient = endpoint.Activate(CLSCTX_INPROC_SERVER, None)?;
            let mix_ptr = client.GetMixFormat()?;
            let mix_guard = CoTaskMemGuard::new(mix_ptr);
            let format = parse_mix_format(mix_guard.as_ptr())?;

            let stream_flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | if loopback {
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                } else {
                    0
                };
            // Pass the exact WAVEFORMATEX returned by GetMixFormat to preserve dwChannelMask.
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                SHARED_BUFFER_DURATION_HNS,
                0,
                mix_guard.as_ptr(),
                None,
            )?;

            let stream_latency_ticks = client.GetStreamLatency().unwrap_or(0).max(0);
            client.SetEventHandle(sample_event.raw())?;
            let capture: IAudioCaptureClient = client.GetService()?;

            let keepalive = if loopback {
                match SilentKeepalive::start(&endpoint, mix_guard.as_ptr()) {
                    Ok(stream) => Some(stream),
                    Err(err) => {
                        eprintln!("WASAPI loopback silent keepalive unavailable: {err}");
                        None
                    }
                }
            } else {
                None
            };

            client.Start()?;
            Ok((
                com,
                sample_event,
                client,
                capture,
                keepalive,
                format,
                stream_latency_ticks,
            ))
        }
    })();

    // Declaration order guarantees reverse drop order:
    // keepalive -> capture -> client -> sample_event -> _com.
    let (_com, sample_event, client, capture, keepalive, format, stream_latency_ticks) = match init
    {
        Ok(state) => state,
        Err(error) => {
            signals.disconnected.store(true, Ordering::Release);
            let _ = init_tx.send(Err(error));
            return;
        }
    };

    if init_tx.send(Ok(stream_latency_ticks)).is_err() {
        unsafe {
            let _ = client.Stop();
        }
        drop(keepalive);
        drop(capture);
        drop(client);
        drop(sample_event);
        signals.disconnected.store(true, Ordering::Release);
        signal();
        return;
    }

    let _mmcss = MmcssGuard::enter_pro_audio();

    let weights = if format.channels > 2 {
        channel_weights(format.channels, format.channel_mask)
    } else {
        Vec::new()
    };
    let microphone = !loopback;
    let mut resampler = Resampler::new(
        format.sample_rate,
        usize::from(format.channels),
        weights,
        microphone,
    );
    let mut low_cut = microphone.then(MicrophoneLowCut::new);
    let mut timestamps = CaptureTimestamps::default();
    let max_input_frames = max_input_frames_per_slot(format.sample_rate);
    let wait_timeout_ms = if keepalive.is_some() {
        WAIT_TIMEOUT_WITH_KEEPALIVE_MS
    } else {
        WAIT_TIMEOUT_NO_KEEPALIVE_MS
    };
    let wait_handles = [stop_event.raw(), sample_event.raw()];

    'capture: loop {
        let waited = unsafe { WaitForMultipleObjects(&wait_handles, false, wait_timeout_ms) };
        if waited == WAIT_OBJECT_0 {
            break 'capture;
        }
        if waited.0 != WAIT_OBJECT_0.0 + 1 && waited != WAIT_TIMEOUT {
            break 'capture;
        }

        // One wake per drained batch, not per packet.
        let mut published = false;
        loop {
            let next_packet = match unsafe { capture.GetNextPacketSize() } {
                Ok(frames) => frames,
                Err(err) => {
                    if is_device_invalidated(&err) {
                        signals.invalidated.store(true, Ordering::Release);
                    }
                    break 'capture;
                }
            };
            if next_packet == 0 {
                break;
            }

            let mut data_ptr = ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut device_pos = 0u64;
            let mut qpc_pos = 0u64;
            if let Err(err) = unsafe {
                capture.GetBuffer(
                    &mut data_ptr,
                    &mut frames,
                    &mut flags,
                    Some(&mut device_pos),
                    Some(&mut qpc_pos),
                )
            } {
                if is_device_invalidated(&err) {
                    signals.invalidated.store(true, Ordering::Release);
                }
                break 'capture;
            }

            let release_guard = CaptureBufferGuard::new(&capture, frames);
            if frames == 0 {
                if let Err(err) = release_guard.release() {
                    if is_device_invalidated(&err) {
                        signals.invalidated.store(true, Ordering::Release);
                    }
                    break 'capture;
                }
                break;
            }

            let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0) || data_ptr.is_null();
            let timestamp_error = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0;
            // On the first captured packet (device_pos == 0), WASAPI may set DATA_DISCONTINUITY
            // even though no frames were actually dropped.
            let discontinuity =
                device_pos != 0 && (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0);

            let (packet_qpc, fallback_triggered) = timestamps.next(
                frames,
                qpc_pos,
                timestamp_error,
                discontinuity,
                format.sample_rate,
                || nexory_encode::qpc_now().ok(),
            );
            if fallback_triggered {
                signals.timestamp_fallback.store(true, Ordering::Release);
            }

            if let Some(qpc) = packet_qpc {
                let raw_bytes = if silent {
                    None
                } else {
                    let byte_len = frames as usize * usize::from(format.block_align);
                    // SAFETY: `silent` is false so `data_ptr` is non-null and valid for
                    // `frames * block_align` bytes until `release_guard.release()` is called.
                    Some(unsafe { std::slice::from_raw_parts(data_ptr, byte_len) })
                };
                let mut sink = CaptureSink {
                    format,
                    max_input_frames,
                    resampler: &mut resampler,
                    low_cut: &mut low_cut,
                    producer: &mut producer,
                    signals: &signals,
                };
                published |= sink.emit_chunks(raw_bytes, frames as usize, qpc, discontinuity);
            } else {
                signals.xrun.store(true, Ordering::Relaxed);
            }

            if let Err(err) = release_guard.release() {
                if is_device_invalidated(&err) {
                    signals.invalidated.store(true, Ordering::Release);
                }
                break 'capture;
            }
        }
        if published {
            signal();
        }
    }

    unsafe {
        let _ = client.Stop();
    }
    drop(keepalive);
    drop(capture);
    drop(client);
    drop(sample_event);
    signals.disconnected.store(true, Ordering::Release);
    signal();
}

fn max_input_frames_per_slot(input_rate: u32) -> usize {
    if input_rate == PCM_RATE {
        MAX_SLOT_FRAMES
    } else {
        (((MAX_SLOT_FRAMES - 2) as u64 * u64::from(input_rate)) / u64::from(PCM_RATE)).max(1)
            as usize
    }
}

struct CaptureSink<'a> {
    format: MixFormat,
    max_input_frames: usize,
    resampler: &'a mut Resampler,
    low_cut: &'a mut Option<MicrophoneLowCut>,
    producer: &'a mut RingProducer,
    signals: &'a StreamSignals,
}

impl CaptureSink<'_> {
    fn emit_chunks(
        &mut self,
        raw_bytes: Option<&[u8]>,
        total_frames: usize,
        packet_qpc: i64,
        packet_discontinuity: bool,
    ) -> bool {
        let block_align = usize::from(self.format.block_align);
        let mut offset = 0usize;
        let mut wrote_any = false;
        if raw_bytes.is_none() {
            self.signals
                .peak_rms
                .store(0.0f32.to_bits(), Ordering::Relaxed);
        }
        while offset < total_frames {
            let chunk_frames = (total_frames - offset).min(self.max_input_frames);
            let chunk_qpc =
                packet_qpc.saturating_add(frames_to_ticks(offset as u64, self.format.sample_rate));
            let had_xrun = self.signals.xrun.swap(false, Ordering::Relaxed);
            let chunk_discontinuity = (offset == 0 && packet_discontinuity) || had_xrun;

            let mut slot_published = false;
            let write_result = self.producer.try_write(|slot| {
                match raw_bytes {
                    Some(bytes) => {
                        let start = offset * block_align;
                        let end = (offset + chunk_frames) * block_align;
                        self.resampler.process_bytes_into(
                            &bytes[start..end],
                            self.format.sample_format,
                            chunk_frames,
                            chunk_qpc,
                            chunk_discontinuity,
                            slot,
                        );
                    }
                    None => {
                        self.resampler.process_silence_into(
                            chunk_frames,
                            chunk_qpc,
                            chunk_discontinuity,
                            slot,
                        );
                    }
                }
                if let Some(filter) = self.low_cut.as_mut() {
                    filter.apply_pcm(slot);
                }
                if self.low_cut.is_some() && raw_bytes.is_some() && !slot.samples.is_empty() {
                    let rms = compute_pcm_rms(&slot.samples, true);
                    self.signals
                        .peak_rms
                        .store(rms.to_bits(), Ordering::Relaxed);
                }
                slot_published = !slot.samples.is_empty();
                slot_published
            });

            if write_result.is_err() {
                let remaining = total_frames - offset;
                let dropped_frames = ((remaining as u64 * u64::from(PCM_RATE))
                    .div_ceil(u64::from(self.format.sample_rate)))
                    as usize;
                self.signals
                    .dropped
                    .fetch_add(dropped_frames, Ordering::Relaxed);
                self.signals.xrun.store(true, Ordering::Relaxed);
                break;
            }
            wrote_any |= slot_published;
            offset += chunk_frames;
        }
        wrote_any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_event_returns_on_signal_and_times_out_when_idle() {
        let wake = WakeEvent::new().unwrap();
        wake.signal();
        let started = std::time::Instant::now();
        wake.wait(Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_millis(50));
        // Auto-reset: the signal was consumed, so this wait times out.
        let started = std::time::Instant::now();
        wake.wait(Duration::from_millis(20));
        assert!(started.elapsed() >= Duration::from_millis(15));
        // A signal from another thread wakes the waiter.
        let wake = Arc::new(wake);
        let remote = wake.clone();
        let started = std::time::Instant::now();
        let thread = thread::spawn(move || remote.signal());
        wake.wait(Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(1));
        thread.join().unwrap();
    }

    #[test]
    fn capture_timestamps_anchors_reconstructs_and_resets_on_discontinuity() {
        let mut ts = CaptureTimestamps::default();
        let rate = 48_000u32;
        let frames = 480u32; // 10 ms
        let step = TICKS / 100;

        // Valid hardware QPC anchors the stream.
        assert_eq!(
            ts.next(frames, (10 * TICKS) as u64, false, false, rate, || None),
            (Some(10 * TICKS), false)
        );
        // Transient TIMESTAMP_ERROR reconstructs from anchor + elapsed frames.
        assert_eq!(
            ts.next(frames, 0, true, false, rate, || None),
            (Some(10 * TICKS + step), false)
        );
        assert_eq!(
            ts.next(frames, 0, true, false, rate, || None),
            (Some(10 * TICKS + 2 * step), false)
        );
        // Discontinuity clears anchor; valid hardware QPC re-anchors immediately.
        assert_eq!(
            ts.next(frames, (20 * TICKS) as u64, false, true, rate, || None),
            (Some(20 * TICKS), false)
        );
        // Discontinuity + TIMESTAMP_ERROR clears anchor and waits again (bad_packets = 1 <= 5).
        assert_eq!(
            ts.next(frames, 0, true, true, rate, || Some(30 * TICKS)),
            (None, false)
        );
    }

    #[test]
    fn capture_timestamps_falls_back_to_qpc_after_persistent_timestamp_errors() {
        let mut ts = CaptureTimestamps::default();
        let rate = 48_000u32;
        let frames = 480u32; // 10 ms
        let step = TICKS / 100;
        let base_now = 100 * TICKS;

        // Packets 1..=5 wait for a valid hardware timestamp.
        for i in 1..=5 {
            let now = base_now + i * step;
            let (qpc, triggered) = ts.next(frames, 0, true, false, rate, || Some(now));
            assert_eq!(qpc, None, "packet {i} should wait before fallback");
            assert!(!triggered, "packet {i} should not trigger fallback");
        }

        // Packet 6 triggers QPC software fallback anchored at now - packet_duration.
        let now6 = base_now + 6 * step;
        let expected_anchor = now6 - step;
        let (qpc6, triggered6) = ts.next(frames, 0, true, false, rate, || Some(now6));
        assert_eq!(qpc6, Some(expected_anchor));
        assert!(triggered6, "packet 6 must signal fallback_triggered once");

        // Packets 7..=20 advance monotonically without dropping audio or re-triggering fallback.
        for i in 7..=20i64 {
            let now = base_now + i * step;
            let (qpc, triggered) = ts.next(frames, 0, true, false, rate, || Some(now));
            assert_eq!(
                qpc,
                Some(expected_anchor + (i - 6) * step),
                "packet {i} must advance monotonically"
            );
            assert!(!triggered, "packet {i} must not re-trigger fallback");
        }
    }

    #[test]
    fn spsc_ring_fifo_wraparound_overflow_and_zero_reallocation() {
        let (mut producer, mut consumer) = PcmRing::new_pair();
        assert!(consumer.is_empty());

        // Push/pop across > 2x ring capacity to exercise wrap-around and capacity stability.
        let total = RING_SLOTS * 2 + 37;
        for seq in 0..total {
            let ok = producer
                .try_write(|slot| {
                    assert_eq!(slot.samples.capacity(), MAX_SLOT_SAMPLES);
                    slot.qpc = seq as i64;
                    slot.discontinuous = seq % 7 == 0;
                    slot.samples.extend_from_slice(&[seq as i16, -(seq as i16)]);
                    true
                })
                .unwrap();
            assert!(ok);

            let mut seen = None;
            let count = consumer
                .drain::<()>(1, |pcm| {
                    assert_eq!(pcm.samples.capacity(), MAX_SLOT_SAMPLES);
                    seen = Some((pcm.qpc, pcm.discontinuous, pcm.samples.clone()));
                    Ok(())
                })
                .unwrap();
            assert_eq!(count, 1);
            assert_eq!(
                seen,
                Some((seq as i64, seq % 7 == 0, vec![seq as i16, -(seq as i16)]))
            );
        }
        assert!(consumer.is_empty());

        // Fill ring completely, verify next push returns Err(()) without losing queued items.
        for seq in 0..RING_SLOTS {
            assert_eq!(
                producer.try_write(|slot| {
                    slot.qpc = 1000 + seq as i64;
                    slot.samples.extend_from_slice(&[seq as i16, seq as i16]);
                    true
                }),
                Ok(true)
            );
        }
        assert_eq!(
            producer.try_write(|slot| {
                slot.samples.extend_from_slice(&[999, 999]);
                true
            }),
            Err(())
        );

        // Drain all items and confirm exact FIFO order.
        let mut drained_qpcs = Vec::new();
        let count = consumer
            .drain::<()>(usize::MAX, |pcm| {
                assert_eq!(pcm.samples.capacity(), MAX_SLOT_SAMPLES);
                drained_qpcs.push(pcm.qpc);
                Ok(())
            })
            .unwrap();
        assert_eq!(count, RING_SLOTS);
        assert_eq!(
            drained_qpcs,
            (0..RING_SLOTS).map(|s| 1000 + s as i64).collect::<Vec<_>>()
        );
        assert!(consumer.is_empty());
    }

    #[test]
    fn emit_chunks_accounts_for_full_ring_drops_and_splits_oversized_packets() {
        let (mut producer, mut consumer) = PcmRing::new_pair();
        let signals = StreamSignals::default();
        let format = MixFormat {
            sample_rate: PCM_RATE,
            channels: 2,
            channel_mask: 0x3,
            sample_format: SampleFormat::F32,
            block_align: 8,
        };
        let mut resampler = Resampler::new(PCM_RATE, 2, Vec::new(), false);
        let mut low_cut = None;
        let max_in = max_input_frames_per_slot(PCM_RATE);

        let mut sink = CaptureSink {
            format,
            max_input_frames: max_in,
            resampler: &mut resampler,
            low_cut: &mut low_cut,
            producer: &mut producer,
            signals: &signals,
        };

        // An oversized silent packet (> MAX_SLOT_FRAMES) splits cleanly into 2 chunks without reallocating.
        let oversized_frames = MAX_SLOT_FRAMES + 100;
        assert!(sink.emit_chunks(None, oversized_frames, TICKS, true));
        let mut chunks = Vec::new();
        consumer
            .drain::<()>(usize::MAX, |pcm| {
                assert_eq!(pcm.samples.capacity(), MAX_SLOT_SAMPLES);
                chunks.push((pcm.samples.len() / 2, pcm.qpc, pcm.discontinuous));
                Ok(())
            })
            .unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], (MAX_SLOT_FRAMES, TICKS, true));
        assert_eq!(
            chunks[1],
            (
                100,
                TICKS + frames_to_ticks(MAX_SLOT_FRAMES as u64, PCM_RATE),
                false
            )
        );

        // Fill all RING_SLOTS, then emit one more packet and verify drop accounting + xrun latch.
        for i in 0..RING_SLOTS {
            assert!(sink.emit_chunks(None, 480, TICKS + i as i64 * (TICKS / 100), false));
        }
        assert_eq!(signals.dropped.load(Ordering::Relaxed), 0);
        assert!(!signals.xrun.load(Ordering::Relaxed));

        assert!(!sink.emit_chunks(None, 480, TICKS + RING_SLOTS as i64 * (TICKS / 100), false,));
        assert_eq!(signals.dropped.load(Ordering::Relaxed), 480);
        assert!(signals.xrun.load(Ordering::Relaxed));
    }

    #[test]
    fn parse_mix_format_preserves_extensible_channel_mask_and_formats() {
        let ext = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: 6,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 24,
                nBlockAlign: 24,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: 0x60f,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        let parsed = parse_mix_format(addr_of!(ext.Format)).unwrap();
        assert_eq!(parsed.sample_rate, 48_000);
        assert_eq!(parsed.channels, 6);
        assert_eq!(parsed.channel_mask, 0x60f);
        assert_eq!(parsed.sample_format, SampleFormat::F32);
        assert_eq!(parsed.block_align, 24);

        let i24_in_32 = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: 2,
                nSamplesPerSec: 96_000,
                nAvgBytesPerSec: 96_000 * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 24,
            },
            dwChannelMask: 0x3,
            SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
        };
        let parsed = parse_mix_format(addr_of!(i24_in_32.Format)).unwrap();
        assert_eq!(parsed.sample_format, SampleFormat::I24In32);
        assert_eq!(parsed.channel_mask, 0x3);
    }

    #[test]
    fn compute_pcm_rms_handles_empty_silence_and_headroom_scaling() {
        assert_eq!(compute_pcm_rms(&[], false), 0.0);
        assert_eq!(compute_pcm_rms(&[], true), 0.0);

        let zeros = [0i16; 960];
        assert_eq!(compute_pcm_rms(&zeros, false).to_bits(), 0.0f32.to_bits());
        assert_eq!(compute_pcm_rms(&zeros, true).to_bits(), 0.0f32.to_bits());

        // Square wave at +/- 16384: RMS = 16384 -> 0.5 without headroom undo, 1.0 with mic headroom undo.
        let half_scale = [16_384i16, -16_384i16, 16_384i16, -16_384i16];
        let loopback_rms = compute_pcm_rms(&half_scale, false);
        let mic_rms = compute_pcm_rms(&half_scale, true);
        assert!((loopback_rms - 0.5).abs() < 1e-5);
        assert!((mic_rms - 1.0).abs() < 1e-5);

        // Full-scale i16 clamps cleanly to 1.0 even with mic headroom undo.
        let full_scale = [i16::MAX, i16::MIN, i16::MAX, i16::MIN];
        assert!(compute_pcm_rms(&full_scale, false) <= 1.0);
        assert_eq!(compute_pcm_rms(&full_scale, true), 1.0);
    }
}
