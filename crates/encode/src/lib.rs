mod audio;
mod editor;
mod mp4;
mod video;

use std::{
    mem::ManuallyDrop,
    sync::{Arc, OnceLock},
};

use windows::Win32::Foundation::{E_FAIL, RPC_E_CHANGED_MODE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::{Error, GUID, Result};

pub use audio::AudioEncoder;
pub use editor::{
    AudioEdit, TimelineEdit, export_timeline, validate_video_ranges, video_export_ranges,
    video_keyframes, waveforms_ordered,
};
#[cfg(feature = "test-support")]
pub use mp4::test_helpers as test_support;
pub use mp4::{
    CURRENT_TRACK_ORDER_VERSION, Mp4, VideoMetadata, media_info, ordered_audio_streams,
    reader as source_reader, thumbnail_rgba, trim,
};
pub use video::{Encoded, VideoCodec, VideoEncoder, VideoSettings, supported_video_codecs};

pub const TICKS: i64 = 10_000_000;

/// Thread-local COM MTA apartment guard that tolerates an existing STA/MTA apartment.
pub struct ComGuard {
    initialized: bool,
    _not_send: std::marker::PhantomData<*mut ()>,
}

impl ComGuard {
    pub fn init_mta() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                initialized: true,
                _not_send: std::marker::PhantomData,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                initialized: false,
                _not_send: std::marker::PhantomData,
            })
        } else {
            Err(hr.into())
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

pub struct MediaFoundation(std::marker::PhantomData<*mut ()>);

impl MediaFoundation {
    pub fn start() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                CoUninitialize();
                return Err(error);
            }
        }
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

struct EncoderActivation(IMFActivate);

impl Drop for EncoderActivation {
    fn drop(&mut self) {
        // The encoder owner is dropped before its Media Foundation apartment.
        if let Err(error) = unsafe { self.0.ShutdownObject() } {
            eprintln!("Shutting down encoder: {error}");
        }
    }
}

static QPC_FREQUENCY: OnceLock<i64> = OnceLock::new();

pub fn qpc_now() -> Result<i64> {
    let frequency = match QPC_FREQUENCY.get() {
        Some(&frequency) => frequency,
        None => {
            let mut frequency = 0;
            unsafe {
                QueryPerformanceFrequency(&mut frequency)?;
            }
            *QPC_FREQUENCY.get_or_init(|| frequency)
        }
    };
    let mut value = 0;
    unsafe {
        QueryPerformanceCounter(&mut value)?;
    }
    Ok((i128::from(value) * i128::from(TICKS) / i128::from(frequency)) as i64)
}

#[derive(Clone, Debug)]
pub struct Packet {
    pub track: u8,
    pub pts: i64,
    pub dts: Option<i64>,
    pub duration: i64,
    pub key: bool,
    pub data: Arc<[u8]>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum Format {
    Video(VideoInfo),
    Audio(AudioInfo),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct VideoInfo {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub header: Vec<u8>,
    pub adapter: String,
    /// Encoded on the CPU because no hardware encoder could start.
    pub software: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AudioInfo {
    pub rate: u32,
    pub channels: u32,
    pub header: Vec<u8>,
}

fn encoder_error(message: impl AsRef<str>) -> Error {
    Error::new(E_FAIL, message.as_ref())
}

fn blob(store: &IMFAttributes, key: &GUID) -> Result<Vec<u8>> {
    unsafe {
        let mut value = vec![0; store.GetBlobSize(key)? as usize];
        store.GetBlob(key, &mut value, None)?;
        Ok(value)
    }
}

struct BufferUnlock<'a>(&'a IMFMediaBuffer);

impl Drop for BufferUnlock<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Unlock() };
    }
}

fn fill_media_buffer(buffer: &IMFMediaBuffer, bytes: &[u8]) -> Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_| encoder_error("Sample too large"))?;
    unsafe {
        if !bytes.is_empty() {
            let mut pointer = std::ptr::null_mut();
            let mut max_len = 0u32;
            buffer.Lock(&mut pointer, Some(&mut max_len), None)?;
            let _unlock = BufferUnlock(buffer);
            if pointer.is_null() || max_len < len {
                return Err(encoder_error("Media buffer too small for sample"));
            }
            // SAFETY: `Lock` returned a valid non-null writable buffer of at least `max_len >= len` bytes.
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len());
        }
        buffer.SetCurrentLength(len)?;
    }
    Ok(())
}

fn bytes_sample(bytes: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
    let len = u32::try_from(bytes.len()).map_err(|_| encoder_error("Sample too large"))?;
    unsafe {
        let buffer = MFCreateMemoryBuffer(len)?;
        fill_media_buffer(&buffer, bytes)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
        Ok(sample)
    }
}

/// Reuses a single `IMFSample` + `IMFMediaBuffer` for synchronous MFT `ProcessInput` calls.
pub(crate) struct InputSamplePool {
    slot: Option<(IMFSample, IMFMediaBuffer, u32)>,
}

impl InputSamplePool {
    pub(crate) const fn new() -> Self {
        Self { slot: None }
    }

    pub(crate) fn prepare(
        &mut self,
        bytes: &[u8],
        time: i64,
        duration: i64,
        discontinuous: bool,
    ) -> Result<&IMFSample> {
        let len = u32::try_from(bytes.len()).map_err(|_| encoder_error("Sample too large"))?;
        let need_alloc = self.slot.as_ref().is_none_or(|(_, _, cap)| *cap < len);
        if need_alloc {
            let cap = len.max(1);
            unsafe {
                let buffer = MFCreateMemoryBuffer(cap)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                self.slot = Some((sample, buffer, cap));
            }
        }
        let (sample, buffer, _) = self.slot.as_ref().expect("input sample initialized");
        fill_media_buffer(buffer, bytes)?;
        unsafe {
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            if discontinuous {
                sample.SetUINT32(&MFSampleExtension_Discontinuity, 1)?;
            } else {
                let _ = sample.DeleteItem(&MFSampleExtension_Discontinuity);
            }
        }
        Ok(sample)
    }
}

pub fn with_sample_bytes<R>(sample: &IMFSample, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut pointer = std::ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&mut pointer, None, Some(&mut length))?;
        let _unlock = BufferUnlock(&buffer);
        let slice = if length == 0 || pointer.is_null() {
            &[]
        } else {
            // SAFETY: `Lock` guarantees `pointer` is valid for reading `length` contiguous bytes until `_unlock` drops.
            std::slice::from_raw_parts(pointer, length as usize)
        };
        Ok(f(slice))
    }
}

pub(crate) fn sample_bytes(sample: &IMFSample) -> Result<Arc<[u8]>> {
    with_sample_bytes(sample, |slice| {
        if slice.is_empty() {
            Arc::from([])
        } else {
            Arc::from(slice)
        }
    })
}

fn encoded_packet(sample: &IMFSample, track: u8) -> Result<Packet> {
    unsafe {
        Ok(Packet {
            track,
            pts: sample.GetSampleTime()?,
            dts: sample
                .GetUINT64(&MFSampleExtension_DecodeTimestamp)
                .ok()
                .map(|time| time as i64),
            duration: sample.GetSampleDuration().unwrap_or_default(),
            key: sample
                .GetUINT32(&MFSampleExtension_CleanPoint)
                .unwrap_or_default()
                != 0,
            data: sample_bytes(sample)?,
        })
    }
}

/// Reuses the client-allocated output `IMFSample` + `IMFMediaBuffer` across `ProcessOutput` calls
/// for MFTs that do not provide their own output samples (e.g. Windows' sync AAC encoder).
pub(crate) struct OutputSamplePool {
    provides_samples: Option<bool>,
    sample: Option<(IMFSample, IMFMediaBuffer)>,
}

impl OutputSamplePool {
    pub(crate) const fn new() -> Self {
        Self {
            provides_samples: None,
            sample: None,
        }
    }

    pub(crate) fn invalidate(&mut self) {
        self.provides_samples = None;
        self.sample = None;
    }

    pub(crate) fn pull(&mut self, transform: &IMFTransform) -> Result<Option<IMFSample>> {
        unsafe {
            let provides = match self.provides_samples {
                Some(provides) => provides,
                None => {
                    let info = transform.GetOutputStreamInfo(0)?;
                    let provided = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                        as u32;
                    let provides = info.dwFlags & provided != 0;
                    self.provides_samples = Some(provides);
                    if !provides {
                        let size = info.cbSize.max(1);
                        let buffer = MFCreateMemoryBuffer(size)?;
                        let sample = MFCreateSample()?;
                        sample.AddBuffer(&buffer)?;
                        self.sample = Some((sample, buffer));
                    }
                    provides
                }
            };
            let provided_sample = if provides {
                None
            } else {
                let (sample, buffer) = self.sample.as_ref().expect("output sample initialized");
                buffer.SetCurrentLength(0)?;
                Some(sample.clone())
            };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(provided_sample),
                ..Default::default()
            };
            let mut status = 0;
            let result = transform.ProcessOutput(0, std::slice::from_mut(&mut output), &mut status);
            let sample = ManuallyDrop::take(&mut output.pSample);
            ManuallyDrop::drop(&mut output.pEvents);
            match result {
                Ok(()) if output.dwStatus & 0x300 != 0 => Ok(None),
                Ok(()) => Ok(sample),
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.invalidate();
                    Err(error)
                }
                Err(error) => Err(error),
            }
        }
    }
}
