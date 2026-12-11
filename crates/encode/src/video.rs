use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL, E_POINTER, RECT, S_OK};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::{Common::*, IDXGIDevice};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoTaskMemFree, IAgileObject};
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, Result};

use crate::{
    EncoderActivation, Format, OutputSamplePool, Packet, TICKS, VideoInfo, blob, encoded_packet,
    encoder_error,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub(crate) fn subtype(self) -> GUID {
        match self {
            Self::H264 => MFVideoFormat_H264,
            Self::Hevc => MFVideoFormat_HEVC,
            Self::Av1 => MFVideoFormat_AV1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "H.265 (HEVC)",
            Self::Av1 => "AV1",
        }
    }
}

#[derive(Clone, Copy)]
pub struct VideoSettings {
    pub codec: VideoCodec,
    pub fps: u32,
    pub bitrate: u32,
    pub width: u32,
    pub height: u32,
    pub vendor: u32,
}

struct Processor {
    enumerator: ID3D11VideoProcessorEnumerator,
    inner: ID3D11VideoProcessor,
    source_size: (u32, u32),
    /// Private copy of each capture frame, so the view is created once and WGC textures are never pinned.
    input_texture: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    input_format: DXGI_FORMAT,
    outputs: Vec<ProcessorOutput>,
}

const MAX_POOLED_OUTPUTS: usize = 8;

struct ProcessorOutput {
    texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    /// Signals when the conversion into this texture finished on the GPU.
    converted: ID3D11Query,
    /// Set while a Media Foundation sample may still read the texture.
    in_use: Arc<AtomicBool>,
    /// Reused across frames submitted from this slot to avoid per-frame COM callback allocations.
    release_callback: IMFAsyncCallback,
    /// Cached contiguous byte length for this fixed-size NV12 surface.
    contiguous_length: u32,
}

/// Agile `IMFAsyncCallback` backed by a generic state payload `T`.
#[repr(C)]
struct AsyncCallback<T> {
    vtable: *const IMFAsyncCallback_Vtbl,
    refs: AtomicU32,
    state: T,
}

impl<T> AsyncCallback<T> {
    const fn vtable(
        invoke: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    ) -> IMFAsyncCallback_Vtbl {
        IMFAsyncCallback_Vtbl {
            base__: IUnknown_Vtbl {
                QueryInterface: Self::query_interface,
                AddRef: Self::add_ref,
                Release: Self::release,
            },
            GetParameters: Self::get_parameters,
            Invoke: invoke,
        }
    }

    fn into_interface(vtable: &'static IMFAsyncCallback_Vtbl, state: T) -> IMFAsyncCallback {
        let callback = Box::new(Self {
            vtable,
            refs: AtomicU32::new(1),
            state,
        });
        // SAFETY: `AsyncCallback<T>` is `#[repr(C)]` starting with a valid `IMFAsyncCallback_Vtbl`
        // pointer and owns the initial COM reference count of 1.
        unsafe { IMFAsyncCallback::from_raw(Box::into_raw(callback).cast()) }
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() || iid.is_null() {
            return E_POINTER;
        }
        unsafe {
            *out = std::ptr::null_mut();
            if [IUnknown::IID, IAgileObject::IID, IMFAsyncCallback::IID].contains(&*iid) {
                *out = this;
                Self::add_ref(this);
                S_OK
            } else {
                E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: COM guarantees `this` points to a live `AsyncCallback<T>`.
        unsafe { (*this.cast::<Self>()).refs.fetch_add(1, Ordering::Relaxed) + 1 }
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let this = this.cast::<Self>();
        // SAFETY: `this` was created via `Box::into_raw`; AcqRel synchronizes prior accesses before drop.
        let remaining = unsafe { (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1 };
        if remaining == 0 {
            unsafe { drop(Box::from_raw(this)) };
        }
        remaining
    }

    unsafe extern "system" fn get_parameters(_: *mut c_void, _: *mut u32, _: *mut u32) -> HRESULT {
        // Use the default work queue.
        E_NOTIMPL
    }
}

static SAMPLE_RELEASE_VTABLE: IMFAsyncCallback_Vtbl =
    AsyncCallback::<Arc<AtomicBool>>::vtable(release_invoke);

fn sample_release(in_use: Arc<AtomicBool>) -> IMFAsyncCallback {
    AsyncCallback::into_interface(&SAMPLE_RELEASE_VTABLE, in_use)
}

unsafe extern "system" fn release_invoke(this: *mut c_void, _: *mut c_void) -> HRESULT {
    // SAFETY: `this` is a live `AsyncCallback<Arc<AtomicBool>>` registered with MF.
    unsafe {
        (*this.cast::<AsyncCallback<Arc<AtomicBool>>>())
            .state
            .store(false, Ordering::Release);
    }
    S_OK
}

// SAFETY: Media Foundation async MFT callbacks and results run in the process COM MTA.
struct SendAsyncResult(IMFAsyncResult);
unsafe impl Send for SendAsyncResult {}

struct EventSlotState {
    pending: Option<SendAsyncResult>,
    closed: bool,
}

struct EventSlot {
    state: Mutex<EventSlotState>,
    ready: Condvar,
}

static EVENT_CALLBACK_VTABLE: IMFAsyncCallback_Vtbl =
    AsyncCallback::<Arc<EventSlot>>::vtable(event_invoke);

fn event_callback(slot: Arc<EventSlot>) -> IMFAsyncCallback {
    AsyncCallback::into_interface(&EVENT_CALLBACK_VTABLE, slot)
}

unsafe extern "system" fn event_invoke(this: *mut c_void, result: *mut c_void) -> HRESULT {
    // SAFETY: `this` is a live `AsyncCallback<Arc<EventSlot>>` and `result` is an optional borrowed `IMFAsyncResult`.
    let slot = unsafe { &(*this.cast::<AsyncCallback<Arc<EventSlot>>>()).state };
    let async_result = unsafe { IMFAsyncResult::from_raw_borrowed(&result) }
        .cloned()
        .map(SendAsyncResult);
    let mut state = slot.state.lock().unwrap_or_else(PoisonError::into_inner);
    if !state.closed {
        state.pending = async_result;
        slot.ready.notify_one();
    }
    S_OK
}

struct AsyncEventQueue {
    generator: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    slot: Arc<EventSlot>,
    armed: bool,
}

impl AsyncEventQueue {
    fn new(generator: IMFMediaEventGenerator) -> Result<Self> {
        let slot = Arc::new(EventSlot {
            state: Mutex::new(EventSlotState {
                pending: None,
                closed: false,
            }),
            ready: Condvar::new(),
        });
        let callback = event_callback(slot.clone());
        let mut queue = Self {
            generator,
            callback,
            slot,
            armed: false,
        };
        queue.arm()?;
        Ok(queue)
    }

    fn arm(&mut self) -> Result<()> {
        if !self.armed {
            self.armed = true;
            if let Err(error) = unsafe { self.generator.BeginGetEvent(&self.callback, None) } {
                self.armed = false;
                return Err(error);
            }
        }
        Ok(())
    }

    fn try_next(&mut self) -> Result<Option<IMFMediaEvent>> {
        let pending = {
            let mut state = self
                .slot
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.pending.take()
        };
        let Some(SendAsyncResult(result)) = pending else {
            return Ok(None);
        };
        self.armed = false;
        let event = unsafe { self.generator.EndGetEvent(&result) }?;
        self.arm()?;
        Ok(Some(event))
    }

    fn wait_until(&mut self, limit: Instant) -> Result<bool> {
        self.arm()?;
        let mut state = self
            .slot
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if state.pending.is_some() {
                return Ok(true);
            }
            let remaining = limit.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let (next, _) = self
                .slot
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }
}

impl Drop for AsyncEventQueue {
    fn drop(&mut self) {
        let mut state = self
            .slot
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        state.pending = None;
    }
}

fn output_idle(context: &ID3D11DeviceContext, output: &ProcessorOutput) -> bool {
    if output.in_use.load(Ordering::Acquire) {
        return false;
    }
    let mut done = 0i32;
    // SAFETY: an event query writes one BOOL; it was issued after the slot's last conversion.
    let polled = unsafe {
        context.GetData(
            &output.converted,
            Some((&raw mut done).cast()),
            size_of::<i32>() as u32,
            D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
        )
    };
    // S_FALSE (still pending) is a success code that leaves `done` unset.
    polled.is_ok() && done != 0
}

pub struct VideoEncoder {
    transform: IMFTransform,
    /// None for synchronous software MFTs, which are pulled directly.
    events: Option<AsyncEventQueue>,
    output_pool: OutputSamplePool,
    codec: ICodecAPI,
    device: ID3D11Device,
    immediate: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    processor: Option<Processor>,
    output: D3D11_TEXTURE2D_DESC,
    /// CPU-readable NV12 copy fed to a software encoder.
    staging: Option<ID3D11Texture2D>,
    settings: VideoSettings,
    info: VideoInfo,
    next_frame: i64,
    force_at: i64,
    ready: u32,
    published: bool,
    _activation: EncoderActivation,
}

// SAFETY: construction, use and destruction stay within one COM MTA.
unsafe impl Send for VideoEncoder {}

impl VideoEncoder {
    /// # Safety
    /// Keep the encoder in the current COM MTA through destruction.
    pub unsafe fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        size: (u32, u32),
        settings: VideoSettings,
    ) -> Result<Self> {
        let h264 = VideoSettings {
            codec: VideoCodec::H264,
            ..settings
        };
        // Keep capture available when the selected GPU or driver cannot initialize the codec.
        let mut result = unsafe { Self::open(device, context, size, settings, false) };
        if let Err(error) = &result
            && settings.codec != VideoCodec::H264
        {
            eprintln!("Hardware {} unavailable: {error}", settings.codec.name());
            result = unsafe { Self::open(device, context, size, h264, false) };
        }
        // VMs, remote sessions and broken drivers still record through the CPU encoder.
        if let Err(error) = &result {
            eprintln!("Hardware H.264 unavailable: {error}");
            match unsafe { Self::open(device, context, size, h264, true) } {
                Ok(encoder) => return Ok(encoder),
                Err(software) => eprintln!("Software H.264 unavailable: {software}"),
            }
        }
        result
    }

    unsafe fn open(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        size: (u32, u32),
        settings: VideoSettings,
        software: bool,
    ) -> Result<Self> {
        let (width, height) = if settings.width == 0 {
            (size.0 & !1, size.1 & !1)
        } else {
            (settings.width, settings.height)
        };
        let video_device = device.cast()?;
        let video_context = context.cast()?;
        unsafe {
            let _ = context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?;
            let adapter_name = String::from_utf16_lossy(
                adapter
                    .Description
                    .split(|unit| *unit == 0)
                    .next()
                    .unwrap_or_default(),
            );
            if settings.vendor != 0 && settings.vendor != adapter.VendorId {
                return Err(encoder_error(format!(
                    "Capture is on {adapter_name}. Select its encoder or use Windows Graphics settings to change the app GPU."
                )));
            }
            let activations = if software {
                software_encoders()?
            } else {
                hardware_encoders(adapter.AdapterLuid, settings.codec)?
            };
            let activation =
                EncoderActivation(activations.into_iter().next().ok_or_else(|| {
                    encoder_error(if software {
                        "No software H.264 MFT".to_owned()
                    } else {
                        format!(
                            "No hardware {} MFT on {adapter_name}",
                            settings.codec.name()
                        )
                    })
                })?);
            let transform: IMFTransform = activation.0.ActivateObject()?;
            // Synchronous MFTs may not expose an attribute store.
            let transform_attrs = transform.GetAttributes().ok();
            let flag = |key: &GUID| {
                transform_attrs
                    .as_ref()
                    .and_then(|attrs| attrs.GetUINT32(key).ok())
                    .is_some_and(|value| value != 0)
            };
            if !software && !flag(&MF_SA_D3D11_AWARE) {
                return Err(encoder_error(format!(
                    "The hardware {} encoder cannot consume D3D11 textures",
                    settings.codec.name()
                )));
            }
            let asynchronous = !software || flag(&MF_TRANSFORM_ASYNC);
            if let Some(attrs) = &transform_attrs {
                if asynchronous {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            if !software {
                let mut token = 0;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.ok_or_else(|| encoder_error("No DXGI device manager"))?;
                manager.ResetDevice(device, token)?;
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            }

            let codec: ICodecAPI = transform.cast()?;
            let _ = codec.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &0u32.into());
            let _ = codec.SetValue(&CODECAPI_AVEncMPVGOPSize, &(settings.fps * 3 / 2).into());
            let output_media = video_type(&settings.codec.subtype(), width, height, settings.fps)?;
            output_media.SetUINT32(&MF_MT_AVG_BITRATE, settings.bitrate)?;
            let profile = match settings.codec {
                VideoCodec::H264 => eAVEncH264VProfile_Base.0,
                VideoCodec::Hevc => eAVEncH265VProfile_Main_420_8.0,
                VideoCodec::Av1 => eAVEncAV1VProfile_Main_420_8.0,
            };
            output_media.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)?;
            transform.SetOutputType(0, &output_media, 0)?;
            transform.SetInputType(
                0,
                &video_type(&MFVideoFormat_NV12, width, height, settings.fps)?,
                0,
            )?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let events = if asynchronous {
                Some(AsyncEventQueue::new(transform.cast()?)?)
            } else {
                None
            };
            let output = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let staging = if software {
                let mut staging = None;
                device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        ..output
                    },
                    None,
                    Some(&mut staging),
                )?;
                Some(staging.ok_or_else(|| encoder_error("D3D11 returned no staging texture"))?)
            } else {
                None
            };
            Ok(Self {
                transform,
                events,
                output_pool: OutputSamplePool::new(),
                codec,
                device: device.clone(),
                immediate: context.clone(),
                video_device,
                context: video_context,
                processor: None,
                output,
                staging,
                settings,
                info: VideoInfo {
                    codec: settings.codec,
                    width,
                    height,
                    fps: settings.fps,
                    bitrate: settings.bitrate,
                    header: Vec::new(),
                    adapter: if software {
                        "Software (CPU)".into()
                    } else {
                        adapter_name
                    },
                    software,
                },
                next_frame: 0,
                force_at: 0,
                ready: 0,
                published: false,
                _activation: activation,
            })
        }
    }

    pub fn frame(
        &mut self,
        texture: &ID3D11Texture2D,
        pts: i64,
        size: (u32, u32),
        emit: &mut impl FnMut(Encoded),
    ) -> Result<()> {
        self.pump(emit)?;
        if pts < self.next_frame {
            return Ok(());
        }
        let interval = TICKS / i64::from(self.settings.fps);
        let limit = Instant::now() + Duration::from_millis(30);
        while self.events.is_some() && self.ready == 0 {
            self.pump(emit)?;
            if self.ready != 0 {
                break;
            }
            let Some(events) = self.events.as_mut() else {
                break;
            };
            if !events.wait_until(limit)? {
                return Ok(());
            }
        }
        let (surface, in_use, release_callback, contiguous_length) = self.convert(texture, size)?;
        unsafe {
            if pts >= self.force_at {
                let _ = self
                    .codec
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into());
                self.force_at = pts + TICKS * 3 / 2;
            }
            let sample = match &self.staging {
                Some(staging) => {
                    let sample = self.cpu_sample(&surface, staging);
                    // Map waited for the copy, so the converted texture is free again.
                    in_use.store(false, Ordering::Release);
                    sample?
                }
                None => gpu_sample(&surface, &release_callback, contiguous_length)?,
            };
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(interval)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        if self.events.is_some() {
            self.ready -= 1;
        }
        self.next_frame = (pts / interval + 1) * interval;
        self.pump(emit)?;
        Ok(())
    }

    /// Copy the NV12 planes into system memory for a software encoder.
    unsafe fn cpu_sample(
        &self,
        surface: &ID3D11Texture2D,
        staging: &ID3D11Texture2D,
    ) -> Result<IMFSample> {
        struct UnmapGuard<'a> {
            context: &'a ID3D11DeviceContext,
            texture: &'a ID3D11Texture2D,
        }
        impl Drop for UnmapGuard<'_> {
            fn drop(&mut self) {
                unsafe { self.context.Unmap(self.texture, 0) };
            }
        }
        unsafe {
            self.immediate.CopyResource(staging, surface);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.immediate
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let _unmap = UnmapGuard {
                context: &self.immediate,
                texture: staging,
            };
            let width = self.output.Width as usize;
            // The UV plane follows the Y plane at the same pitch.
            let rows = self.output.Height as usize * 3 / 2;
            let pitch = mapped.RowPitch as usize;
            if mapped.pData.is_null() || pitch < width {
                return Err(encoder_error("Invalid D3D11 staging map"));
            }
            let total_bytes = width.saturating_mul(rows);
            let buffer = MFCreateMemoryBuffer(total_bytes as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            let _unlock = crate::BufferUnlock(&buffer);
            if target.is_null() {
                return Err(encoder_error("Media buffer lock returned null"));
            }
            let src = mapped.pData.cast::<u8>();
            if pitch == width {
                // SAFETY: `pitch == width` means all `rows` of NV12 planes are tightly packed.
                std::ptr::copy_nonoverlapping(src, target, total_bytes);
            } else {
                for row in 0..rows {
                    // SAFETY: `pitch >= width`, `src` and `target` are non-null and disjoint.
                    std::ptr::copy_nonoverlapping(
                        src.add(row * pitch),
                        target.add(row * width),
                        width,
                    );
                }
            }
            drop(_unlock);
            buffer.SetCurrentLength(total_bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            Ok(sample)
        }
    }

    /// Emit currently available output without interrupting the stream.
    pub fn poll_output(&mut self, emit: &mut impl FnMut(Encoded)) -> Result<()> {
        self.pump(emit).map(|_| ())
    }

    pub fn drain(&mut self, emit: &mut impl FnMut(Encoded)) -> Result<()> {
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        let limit = Instant::now() + Duration::from_secs(2);
        loop {
            if self.pump(emit)? {
                return Ok(());
            }
            if let Some(events) = self.events.as_mut() {
                if !events.wait_until(limit)? {
                    return Err(encoder_error("Hardware encoder drain timed out"));
                }
            } else if Instant::now() >= limit {
                return Err(encoder_error("Hardware encoder drain timed out"));
            }
        }
    }

    fn pump(&mut self, emit: &mut impl FnMut(Encoded)) -> Result<bool> {
        if self.events.is_none() {
            // A synchronous MFT has no more output once it asks for input.
            loop {
                match self.output_pool.pull(&self.transform) {
                    Ok(Some(sample)) => self.publish(&sample, emit)?,
                    Ok(None) => return Ok(true),
                    Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.renegotiate()?
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        unsafe {
            loop {
                let event = match self
                    .events
                    .as_mut()
                    .expect("async events present")
                    .try_next()?
                {
                    Some(event) => event,
                    None => return Ok(false),
                };
                event.GetStatus()?.ok()?;
                match MF_EVENT_TYPE(event.GetType()? as i32) {
                    kind if kind == METransformNeedInput => self.ready += 1,
                    kind if kind == METransformDrainComplete => return Ok(true),
                    kind if kind == METransformHaveOutput => {
                        match self.output_pool.pull(&self.transform) {
                            Ok(Some(sample)) => self.publish(&sample, emit)?,
                            Ok(None) => {}
                            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                                self.renegotiate()?
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn renegotiate(&mut self) -> Result<()> {
        self.output_pool.invalidate();
        unsafe {
            self.transform
                .SetOutputType(0, &self.transform.GetOutputAvailableType(0, 0)?, 0)
        }
    }

    fn publish(&mut self, sample: &IMFSample, emit: &mut impl FnMut(Encoded)) -> Result<()> {
        let mut packet = encoded_packet(sample, 0)?;
        let (key, header) = match self.info.codec {
            // Media Foundation flags AV1 clean points; skip redundant Annex-B scan once published and flagged.
            VideoCodec::Av1 => (false, Vec::new()),
            VideoCodec::Hevc | VideoCodec::H264 if self.published && packet.key => {
                (true, Vec::new())
            }
            VideoCodec::Hevc => hevc_annex_b(&packet.data, !self.published),
            VideoCodec::H264 => h264_annex_b(&packet.data, !self.published),
        };
        packet.key |= key;
        if !self.published {
            let media = unsafe { self.transform.GetOutputCurrentType(0)? };
            self.info.header = blob(&media, &MF_MT_MPEG_SEQUENCE_HEADER).unwrap_or(header);
            emit(Encoded::Video(Format::Video(self.info.clone())));
            self.published = true;
        }
        emit(Encoded::Packet(packet));
        Ok(())
    }

    fn convert(
        &mut self,
        texture: &ID3D11Texture2D,
        size: (u32, u32),
    ) -> Result<(ID3D11Texture2D, Arc<AtomicBool>, IMFAsyncCallback, u32)> {
        unsafe {
            let mut incoming = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut incoming);
            if self.processor.as_ref().is_none_or(|processor| {
                processor.source_size != size || processor.input_format != incoming.Format
            }) {
                let rate = DXGI_RATIONAL {
                    Numerator: self.settings.fps,
                    Denominator: 1,
                };
                let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: size.0,
                    InputHeight: size.1,
                    OutputFrameRate: rate,
                    OutputWidth: self.output.Width,
                    OutputHeight: self.output.Height,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let enumerator = self.video_device.CreateVideoProcessorEnumerator(&desc)?;
                let inner = self.video_device.CreateVideoProcessor(&enumerator, 0)?;
                self.context
                    .VideoProcessorSetStreamAutoProcessingMode(&inner, 0, false);
                self.context.VideoProcessorSetStreamColorSpace1(
                    &inner,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                self.context.VideoProcessorSetOutputColorSpace1(
                    &inner,
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                );
                let source = RECT {
                    left: 0,
                    top: 0,
                    right: size.0 as i32,
                    bottom: size.1 as i32,
                };
                self.context
                    .VideoProcessorSetStreamSourceRect(&inner, 0, true, Some(&source));
                // shortcut: resizing stretches to the initial dimensions, letterbox if resize matters in games.
                let destination = RECT {
                    left: 0,
                    top: 0,
                    right: self.output.Width as i32,
                    bottom: self.output.Height as i32,
                };
                self.context
                    .VideoProcessorSetStreamDestRect(&inner, 0, true, Some(&destination));
                let mut input_texture = None;
                self.device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: size.0,
                        Height: size.1,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: incoming.Format,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        ..Default::default()
                    },
                    None,
                    Some(&mut input_texture),
                )?;
                let input_texture =
                    input_texture.ok_or_else(|| encoder_error("D3D11 returned an empty input"))?;
                let mut input_view = None;
                self.video_device.CreateVideoProcessorInputView(
                    &input_texture,
                    &enumerator,
                    &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        ..Default::default()
                    },
                    Some(&mut input_view),
                )?;
                self.processor = Some(Processor {
                    enumerator,
                    inner,
                    source_size: size,
                    input_view: input_view
                        .ok_or_else(|| encoder_error("D3D11 returned an empty input view"))?,
                    input_texture,
                    input_format: incoming.Format,
                    outputs: Vec::new(),
                });
            }
            let Some(processor) = self.processor.as_mut() else {
                return Err(E_POINTER.into());
            };
            // WGC textures can exceed the content size; copy only the visible region.
            let region = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: size.0.min(incoming.Width),
                bottom: size.1.min(incoming.Height),
                back: 1,
            };
            self.immediate.CopySubresourceRegion(
                &processor.input_texture,
                0,
                0,
                0,
                0,
                texture,
                0,
                Some(&region),
            );

            let mut fresh = None;
            let output = if let Some(idle) = processor
                .outputs
                .iter()
                .find(|output| output_idle(&self.immediate, output))
            {
                idle
            } else {
                let mut converted = None;
                self.device
                    .CreateTexture2D(&self.output, None, Some(&mut converted))?;
                let texture =
                    converted.ok_or_else(|| encoder_error("D3D11 returned an empty output"))?;
                let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                let mut view = None;
                self.video_device.CreateVideoProcessorOutputView(
                    &texture,
                    &processor.enumerator,
                    &output_desc,
                    Some(&mut view),
                )?;
                let view = view.ok_or_else(|| encoder_error("D3D11 returned an empty output"))?;
                let mut query = None;
                self.device.CreateQuery(
                    &D3D11_QUERY_DESC {
                        Query: D3D11_QUERY_EVENT,
                        MiscFlags: 0,
                    },
                    Some(&mut query),
                )?;
                let in_use = Arc::new(AtomicBool::new(false));
                let release_callback = sample_release(in_use.clone());
                let contiguous_length =
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)?
                        .cast::<IMF2DBuffer>()?
                        .GetContiguousLength()?;
                fresh.insert(ProcessorOutput {
                    texture,
                    view,
                    converted: query.ok_or_else(|| encoder_error("D3D11 returned no query"))?,
                    in_use,
                    release_callback,
                    contiguous_length,
                })
            };
            output.in_use.store(true, Ordering::Release);
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                ..Default::default()
            };
            stream.pInputSurface = std::mem::ManuallyDrop::new(Some(processor.input_view.clone()));
            let result = self.context.VideoProcessorBlt(
                &processor.inner,
                &output.view,
                0,
                std::slice::from_ref(&stream),
            );
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            self.immediate.End(&output.converted);
            if result.is_err() {
                output.in_use.store(false, Ordering::Release);
            }
            result?;
            let converted = (
                output.texture.clone(),
                output.in_use.clone(),
                output.release_callback.clone(),
                output.contiguous_length,
            );
            // A saturated pool uses an uncached output so the MFT can keep accepting input.
            if let Some(output) = fresh
                && processor.outputs.len() < MAX_POOLED_OUTPUTS
            {
                processor.outputs.push(output);
            }
            Ok(converted)
        }
    }
}

/// Wrap a converted texture for a D3D11-aware encoder, freeing its slot once Media Foundation releases it.
unsafe fn gpu_sample(
    surface: &ID3D11Texture2D,
    release_callback: &IMFAsyncCallback,
    contiguous_length: u32,
) -> Result<IMFSample> {
    unsafe {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, surface, 0, false)?;
        buffer.SetCurrentLength(contiguous_length)?;
        // Without a tracked sample the slot stays marked in use, so it is never overwritten.
        let sample = match MFCreateTrackedSample() {
            Ok(tracked)
                if tracked
                    .SetAllocator(release_callback, None::<&IUnknown>)
                    .is_ok() =>
            {
                tracked.cast()?
            }
            _ => MFCreateSample()?,
        };
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

pub enum Encoded {
    Video(Format),
    Packet(Packet),
}

pub(crate) unsafe fn take_activations(
    list: *mut Option<IMFActivate>,
    count: u32,
) -> Vec<IMFActivate> {
    let mut result = Vec::new();
    if !list.is_null() {
        unsafe {
            for entry in std::slice::from_raw_parts_mut(list, count as usize) {
                if let Some(entry) = entry.take() {
                    result.push(entry);
                }
            }
            CoTaskMemFree(Some(list.cast()));
        }
    }
    result
}

fn h264_annex_b(data: &[u8], collect_header: bool) -> (bool, Vec<u8>) {
    let mut key = false;
    let mut header = Vec::new();
    for nal in annex_b_units(data) {
        let kind = nal[0] & 31;
        key |= kind == 5;
        if collect_header && matches!(kind, 7 | 8) {
            header.extend([0, 0, 0, 1]);
            header.extend_from_slice(nal);
        }
        // Per H.264, an access unit does not mix IDR (5) and non-IDR (1..=4) slices, so
        // once any VCL slice is seen (when not collecting SPS/PPS) no further scan is needed.
        if !collect_header && matches!(kind, 1..=5) {
            break;
        }
    }
    (key, header)
}

/// NAL unit payloads between 3- or 4-byte start codes, excluding the prefix bytes.
fn annex_b_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let boundaries = data
        .windows(3)
        .enumerate()
        .filter(|(_, bytes)| *bytes == [0, 0, 1])
        .map(|(index, _)| {
            let four_byte_prefix = index > 0 && data[index - 1] == 0;
            (index - usize::from(four_byte_prefix), index + 3)
        });
    let mut start = None;
    boundaries
        .chain(std::iter::once((data.len(), data.len())))
        .filter_map(move |(end, next)| {
            let unit = start
                .filter(|&start| end > start)
                .map(|start| &data[start..end]);
            start = Some(next);
            unit
        })
}

fn hevc_annex_b(data: &[u8], collect_header: bool) -> (bool, Vec<u8>) {
    let mut key = false;
    let mut header = Vec::new();
    for nal in annex_b_units(data).filter(|nal| nal.len() >= 2) {
        let kind = (nal[0] >> 1) & 0x3f;
        key |= matches!(kind, 19..=21);
        if collect_header && matches!(kind, 32..=34) {
            header.extend([0, 0, 0, 1]);
            header.extend_from_slice(nal);
        }
        // Per HEVC, VCL NAL units are types 0..=31 and an access unit cannot mix IRAP and non-IRAP slices.
        if !collect_header && kind <= 31 {
            break;
        }
    }
    (key, header)
}

pub(crate) fn video_type(
    subtype: &GUID,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        media.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(media)
    }
}

pub fn supported_video_codecs(device: &ID3D11Device) -> Result<Vec<VideoCodec>> {
    let adapter = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
    let mut supported = Vec::new();
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        if hardware_encoders(adapter.AdapterLuid, codec)?
            .first()
            .is_some_and(|activation| {
                let aware = unsafe {
                    activation
                        .ActivateObject::<IMFTransform>()
                        .and_then(|transform| transform.GetAttributes())
                        .and_then(|attrs| attrs.GetUINT32(&MF_SA_D3D11_AWARE))
                        .is_ok_and(|value| value != 0)
                };
                let _ = unsafe { activation.ShutdownObject() };
                aware
            })
        {
            supported.push(codec);
        }
    }
    Ok(supported)
}

fn software_encoders() -> Result<Vec<IMFActivate>> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut list = std::ptr::null_mut();
        let mut count = 0;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )?;
        Ok(take_activations(list, count))
    }
}

fn hardware_encoders(
    adapter: windows::Win32::Foundation::LUID,
    codec: VideoCodec,
) -> Result<Vec<IMFActivate>> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes =
            attributes.ok_or_else(|| encoder_error("MFCreateAttributes returned no store"))?;
        let luid =
            std::slice::from_raw_parts((&raw const adapter).cast::<u8>(), size_of_val(&adapter));
        attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, luid)?;
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: codec.subtype(),
        };
        let mut activations = std::ptr::null_mut();
        let mut count = 0;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output_type),
            &attributes,
            &mut activations,
            &mut count,
        )?;
        Ok(take_activations(activations, count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;

    fn device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let (mut device, mut context) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None::<&windows::Win32::Graphics::Dxgi::IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ok()?;
        }
        let (device, context) = (device?, context?);
        // Basic/headless display drivers can create a D3D11 device without D3D11 video interfaces.
        device.cast::<ID3D11VideoDevice>().ok()?;
        context.cast::<ID3D11VideoContext>().ok()?;
        Some((device, context))
    }

    /// Encode two seconds of 320x240 frames and drain, returning the published format and packets.
    fn encode(
        encoder: &mut VideoEncoder,
        device: &ID3D11Device,
    ) -> (Option<VideoInfo>, Vec<Packet>) {
        let mut source = None;
        unsafe {
            device
                .CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: 320,
                        Height: 240,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
                            as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut source),
                )
                .unwrap();
        }
        let source = source.unwrap();
        let (mut info, mut packets) = (None, Vec::new());
        let mut emit = |encoded| match encoded {
            Encoded::Video(Format::Video(video)) => info = Some(video),
            Encoded::Packet(packet) => packets.push(packet),
            Encoded::Video(_) => {}
        };
        let mut first_view = None;
        for frame in 0..60 {
            encoder
                .frame(&source, frame * TICKS / 30, (320, 240), &mut emit)
                .unwrap();
            // The input view is created once per resolution, not per frame.
            if let Some(processor) = &encoder.processor {
                let view = processor.input_view.as_raw();
                assert_eq!(*first_view.get_or_insert(view), view);
            }
        }
        encoder.drain(&mut emit).unwrap();
        (info, packets)
    }

    fn settings() -> VideoSettings {
        VideoSettings {
            codec: VideoCodec::H264,
            fps: 30,
            bitrate: 1_000_000,
            width: 0,
            height: 0,
            vendor: 0,
        }
    }

    #[test]
    fn software_h264_encodes_through_a_cpu_staging_copy() {
        let _media = crate::MediaFoundation::start().unwrap();
        let Some((device, context)) = device() else {
            eprintln!("No D3D11 video device; skipping software encoder test");
            return;
        };
        let mut encoder =
            unsafe { VideoEncoder::open(&device, &context, (320, 240), settings(), true) }.unwrap();
        let (info, packets) = encode(&mut encoder, &device);
        let info = info.expect("software encoder published no format");
        assert!(info.software);
        assert_eq!(info.adapter, "Software (CPU)");
        assert!(!info.header.is_empty());
        assert!(packets.len() >= 30, "{} packets", packets.len());
        assert!(packets[0].key);
        let outputs = &encoder.processor.as_ref().unwrap().outputs;
        assert!(outputs.len() <= MAX_POOLED_OUTPUTS);
        assert!(
            outputs
                .iter()
                .all(|output| !output.in_use.load(Ordering::Acquire))
        );
    }

    #[test]
    fn hardware_encoder_releases_tracked_samples_for_reuse() {
        let _media = crate::MediaFoundation::start().unwrap();
        let Some((device, context)) = device() else {
            eprintln!("No D3D11 video device; skipping hardware encoder test");
            return;
        };
        let mut encoder =
            match unsafe { VideoEncoder::open(&device, &context, (320, 240), settings(), false) } {
                Ok(encoder) => encoder,
                Err(error) => {
                    eprintln!("No hardware H.264 encoder ({error}); skipping");
                    return;
                }
            };
        let (info, packets) = encode(&mut encoder, &device);
        assert!(!info.expect("hardware encoder published no format").software);
        assert!(!packets.is_empty());
        let outputs = &encoder.processor.as_ref().unwrap().outputs;
        assert!(!outputs.is_empty() && outputs.len() <= MAX_POOLED_OUTPUTS);
        let outputs: Vec<_> = outputs.iter().map(|output| output.in_use.clone()).collect();
        // NVENC keeps its last input sample until the MFT is released.
        drop(encoder);
        // Media Foundation invokes the release callback on its work queue once the MFT lets go.
        let deadline = Instant::now() + Duration::from_secs(2);
        while outputs.iter().any(|in_use| in_use.load(Ordering::Acquire)) {
            assert!(
                Instant::now() < deadline,
                "tracked samples were never released"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    const SPS: [u8; 4] = [0x67, 0x42, 0xc0, 0x1f];
    const PPS: [u8; 3] = [0x68, 0xce, 0x3c];

    #[test]
    fn h264_annex_b_strips_four_byte_start_codes_from_parameter_sets() {
        let data = [
            &[0, 0, 0, 1][..],
            &SPS,
            &[0, 0, 0, 1],
            &PPS,
            &[0, 0, 0, 1, 0x65, 0x88, 0x84],
        ]
        .concat();
        let header = [&[0, 0, 0, 1][..], &SPS, &[0, 0, 0, 1], &PPS].concat();
        assert_eq!(h264_annex_b(&data, true), (true, header));
        assert_eq!(h264_annex_b(&data, false), (true, vec![]));
    }

    #[test]
    fn h264_annex_b_reads_three_byte_and_mixed_start_codes() {
        let header = [&[0, 0, 0, 1][..], &SPS, &[0, 0, 0, 1], &PPS].concat();
        let three = [
            &[0, 0, 1][..],
            &SPS,
            &[0, 0, 1],
            &PPS,
            &[0, 0, 1, 0x41, 0x9a],
        ]
        .concat();
        assert_eq!(h264_annex_b(&three, true), (false, header.clone()));
        let mixed = [
            &[0, 0, 0, 1][..],
            &SPS,
            &[0, 0, 1],
            &PPS,
            &[0, 0, 0, 1, 0x65, 0x88],
        ]
        .concat();
        assert_eq!(h264_annex_b(&mixed, true), (true, header.clone()));
        // Parameter sets in the final unit run to the end of the packet.
        let trailing = [
            &[0, 0, 1, 0x65, 0x88][..],
            &[0, 0, 0, 1],
            &SPS,
            &[0, 0, 1],
            &PPS,
        ]
        .concat();
        assert_eq!(h264_annex_b(&trailing, true), (true, header));
        assert_eq!(h264_annex_b(&[0, 0, 1], true), (false, vec![]));
        assert_eq!(h264_annex_b(&[], true), (false, vec![]));
    }

    #[test]
    fn hevc_annex_b_extracts_parameter_sets_with_mixed_prefixes() {
        let data = [
            0, 0, 1, 64, 1, 0xaa, // VPS
            0, 0, 0, 1, 66, 1, 0xbb, // SPS
            0, 0, 1, 38, 1, 0xcc, // IDR
            0, 0, 0, 1, 68, 1, 0xdd, // PPS
        ];
        assert_eq!(
            hevc_annex_b(&data, true),
            (
                true,
                vec![
                    0, 0, 0, 1, 64, 1, 0xaa, 0, 0, 0, 1, 66, 1, 0xbb, 0, 0, 0, 1, 68, 1, 0xdd
                ]
            )
        );
        assert_eq!(hevc_annex_b(&data, false), (true, vec![]));
    }

    #[test]
    fn hevc_annex_b_recognizes_complete_idr_and_cra_headers_only() {
        for kind in [1, 18, 19, 20, 21, 22, 35] {
            assert_eq!(
                hevc_annex_b(&[0, 0, 1, kind << 1, 1], false).0,
                matches!(kind, 19..=21)
            );
        }
        assert_eq!(
            hevc_annex_b(&[0, 0, 1, 38, 0, 0, 0, 1], true),
            (false, vec![])
        );
    }
}
