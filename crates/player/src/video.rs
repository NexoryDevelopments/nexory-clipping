use std::path::Path;

use nexory_encode::{TICKS, source_reader, with_sample_bytes};
use windows::Win32::Foundation::{E_FAIL, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{Error, GUID, Interface, Result};

use crate::VideoFrame;

const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;

pub(crate) fn error(message: &str) -> Error {
    Error::new(E_FAIL, message)
}

/// A decoded but not yet converted frame. Conversion is deferred so late frames are skipped cheaply.
pub(crate) struct Decoded {
    sample: IMFSample,
    pub pts: f64,
    pub duration: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PixelFormat {
    #[default]
    Rgb32,
    Nv12,
    P010,
    I420,
    Yuy2,
}

#[derive(Clone, Copy, Default)]
struct Layout {
    width: u32,
    height: u32,
    /// `MF_MT_DEFAULT_STRIDE`; negative means a bottom-up DIB.
    stride: i32,
    /// Display aperture inside the coded frame: x, y, width, height.
    crop: [u32; 4],
    format: PixelFormat,
    bt709: bool,
    full_range: bool,
}

pub(crate) struct VideoDecoder {
    reader: IMFSourceReader,
    /// The DXGI manager must outlive the reader that decodes into its device.
    _manager: Option<(ID3D11Device, IMFDXGIDeviceManager)>,
    layout: Layout,
    native: (u32, u32),
    /// Whether MF video processing is enabled on this reader (so RGB32 negotiation is preferred).
    video_processing: bool,
    /// Cached horizontal resample table keyed by `(cx, cw, out_w, byte_stride_4)`.
    x_map_key: (u32, u32, u32, bool),
    x_map: Vec<usize>,
    pub frame_duration: f64,
}

impl VideoDecoder {
    /// Opens the video stream and decodes its first frame, preferring hardware decode and falling
    /// back through software processing and direct YUV decode (NV12, 10-bit P010, I420, YUY2).
    pub fn open(path: &Path, native: (u32, u32), max: (u32, u32)) -> Result<(Self, Decoded)> {
        let first = |mut decoder: Self| -> Result<(Self, Decoded)> {
            decoder.configure(max)?;
            let frame = decoder
                .read()?
                .ok_or_else(|| error("Video has no decodable frame"))?;
            Ok((decoder, frame))
        };
        let opened = hardware_reader(path)
            .and_then(|(reader, manager)| first(Self::new(reader, Some(manager), native, true)?))
            .or_else(|hw_err| {
                eprintln!("Hardware video decode unavailable, trying fallback: {hw_err}");
                let attrs = attributes(&[
                    (&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1),
                    (&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1),
                ])?;
                first(Self::new(
                    source_reader(path, Some(&attrs))?,
                    None,
                    native,
                    true,
                )?)
            })
            .or_else(|_| {
                let attrs = attributes(&[(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)])?;
                first(Self::new(
                    source_reader(path, Some(&attrs))?,
                    None,
                    native,
                    true,
                )?)
            })
            .or_else(|_| {
                let attrs = attributes(&[(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)])?;
                first(Self::new(
                    source_reader(path, Some(&attrs))?,
                    None,
                    native,
                    false,
                )?)
            })
            .or_else(|_| first(Self::new(source_reader(path, None)?, None, native, false)?));
        let (mut decoder, frame) = match opened {
            Ok(opened) => opened,
            Err(err) if err.code() == MF_E_TOPO_CODEC_NOT_FOUND => {
                return Err(codec_not_found_error(path, err));
            }
            Err(err) => return Err(err),
        };
        unsafe {
            let native = decoder.reader.GetNativeMediaType(FIRST_VIDEO, 0)?;
            if let Ok(rate) = native.GetUINT64(&MF_MT_FRAME_RATE) {
                let (numerator, denominator) = ((rate >> 32) as f64, (rate as u32) as f64);
                if numerator > 0.0 && denominator > 0.0 {
                    decoder.frame_duration = denominator / numerator;
                }
            }
        }
        Ok((decoder, frame))
    }

    fn new(
        reader: IMFSourceReader,
        manager: Option<(ID3D11Device, IMFDXGIDeviceManager)>,
        native: (u32, u32),
        video_processing: bool,
    ) -> Result<Self> {
        unsafe {
            reader.SetStreamSelection(ALL_STREAMS, false)?;
            reader.SetStreamSelection(FIRST_VIDEO, true)?;
        }
        Ok(Self {
            reader,
            _manager: manager,
            layout: Layout::default(),
            native,
            video_processing,
            x_map_key: (0, 0, 0, false),
            x_map: Vec::new(),
            frame_duration: 1.0 / 30.0,
        })
    }

    /// Requests BGRA32 output when video processing is enabled (scaled on the GPU video processor
    /// when hardware decoding), or falls back to direct YUV decoder output (`NV12`, `P010`,
    /// `I420`/`IYUV`, `YUY2`) converted to BGRA on the CPU. Callers must seek afterwards so no
    /// sample in the old format is pending.
    pub fn configure(&mut self, max: (u32, u32)) -> Result<()> {
        unsafe {
            if self.video_processing {
                let request = MFCreateMediaType()?;
                request.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                request.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
                let fitted = fit(self.native, max);
                if self._manager.is_some() && fitted != self.native {
                    request.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        (u64::from(fitted.0) << 32) | u64::from(fitted.1),
                    )?;
                    if self
                        .reader
                        .SetCurrentMediaType(FIRST_VIDEO, None, &request)
                        .is_ok()
                    {
                        return self.refresh();
                    }
                    // The CPU scaler in `convert` covers processors that cannot resize.
                    request.DeleteItem(&MF_MT_FRAME_SIZE)?;
                }
                if self
                    .reader
                    .SetCurrentMediaType(FIRST_VIDEO, None, &request)
                    .is_ok()
                {
                    return self.refresh();
                }
            }
            let candidates = [
                MFVideoFormat_RGB32,
                MFVideoFormat_ARGB32,
                MFVideoFormat_NV12,
                MFVideoFormat_P010,
                MFVideoFormat_I420,
                MFVideoFormat_IYUV,
                MFVideoFormat_YUY2,
            ];
            let mut last_error = None;
            for subtype in candidates {
                let request = MFCreateMediaType()?;
                request.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                request.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                match self.reader.SetCurrentMediaType(FIRST_VIDEO, None, &request) {
                    Ok(()) => return self.refresh(),
                    Err(err) => last_error = Some(err),
                }
            }
            Err(last_error.unwrap_or_else(|| error("No supported video output format")))
        }
    }

    fn refresh(&mut self) -> Result<()> {
        unsafe {
            let media = self.reader.GetCurrentMediaType(FIRST_VIDEO)?;
            let size = media.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            if width == 0 || height == 0 {
                return Err(error("Invalid video frame size"));
            }
            let subtype = media.GetGUID(&MF_MT_SUBTYPE)?;
            let format = pixel_format_from_subtype(subtype)
                .ok_or_else(|| error("Unsupported decoded pixel format"))?;
            let default_stride = match format {
                PixelFormat::Rgb32 => width as i32 * 4,
                PixelFormat::Nv12 | PixelFormat::I420 => width as i32,
                PixelFormat::P010 | PixelFormat::Yuy2 => width as i32 * 2,
            };
            let stride = media
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map_or(default_stride, |stride| stride as i32);
            let matrix = media.GetUINT32(&MF_MT_YUV_MATRIX).ok();
            let bt709 = match matrix {
                Some(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => false,
                Some(m) if m == MFVideoTransferMatrix_BT709.0 as u32 => true,
                _ => height >= 720,
            };
            let full_range = media
                .GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
                .is_ok_and(|r| r == MFNominalRange_0_255.0 as u32);
            let mut area = MFVideoArea::default();
            // SAFETY: MFVideoArea is plain old data and the slice covers exactly its bytes.
            let bytes = std::slice::from_raw_parts_mut(
                (&raw mut area).cast::<u8>(),
                size_of::<MFVideoArea>(),
            );
            let crop = media
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None)
                .ok()
                .and_then(|()| {
                    let x = u32::try_from(area.OffsetX.value).ok()?;
                    let y = u32::try_from(area.OffsetY.value).ok()?;
                    let w = u32::try_from(area.Area.cx).ok()?;
                    let h = u32::try_from(area.Area.cy).ok()?;
                    (w > 0 && h > 0 && x + w <= width && y + h <= height).then_some([x, y, w, h])
                })
                .unwrap_or([0, 0, width, height]);
            self.layout = Layout {
                width,
                height,
                stride,
                crop,
                format,
                bt709,
                full_range,
            };
        }
        Ok(())
    }

    /// Next decoded frame, or `None` at the end of the stream.
    pub fn read(&mut self) -> Result<Option<Decoded>> {
        loop {
            let (mut flags, mut sample) = (0, None);
            unsafe {
                self.reader.ReadSample(
                    FIRST_VIDEO,
                    0,
                    None,
                    Some(&mut flags),
                    None,
                    Some(&mut sample),
                )?;
            }
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return Err(error("Video decoder failed"));
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.refresh()?;
            }
            if let Some(sample) = sample {
                let (pts, duration) = unsafe {
                    (
                        sample.GetSampleTime()? as f64 / TICKS as f64,
                        sample.GetSampleDuration().unwrap_or_default() as f64 / TICKS as f64,
                    )
                };
                let duration = if duration > 0.0 {
                    duration
                } else {
                    self.frame_duration
                };
                return Ok(Some(Decoded {
                    sample,
                    pts,
                    duration,
                }));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
        }
    }

    /// Decodes the frame showing at `t`. Returns early with the latest decoded frame when
    /// `cancelled` reports a newer seek, so scrubbing never waits on stale targets.
    pub fn seek(&mut self, t: f64, cancelled: impl Fn() -> bool) -> Result<Option<Decoded>> {
        unsafe {
            self.reader
                .SetCurrentPosition(&GUID::zeroed(), &((t * TICKS as f64) as i64).into())?;
        }
        let mut last = None;
        while let Some(frame) = self.read()? {
            if frame.pts + frame.duration > t + 1e-6 {
                return Ok(Some(frame));
            }
            last = Some(frame);
            if cancelled() {
                break;
            }
        }
        Ok(last)
    }

    /// Converts to top-down BGRA, cropped to the display aperture and scaled to fit `max`.
    /// Reuses `bgra` capacity when its backing buffer matches the target size.
    pub fn convert_with_buf(
        &mut self,
        frame: &Decoded,
        max: (u32, u32),
        mut bgra: Vec<u8>,
    ) -> Result<VideoFrame> {
        let layout = self.layout;
        let Layout {
            width,
            height,
            stride,
            crop: [cx, cy, cw, ch],
            format,
            ..
        } = layout;
        let (out_w, out_h) = fit((cw, ch), max);
        let needed = out_w as usize * out_h as usize * 4;
        bgra.clear();
        if bgra.capacity() < needed {
            bgra.try_reserve_exact(needed)
                .map_err(|_| error("Cannot allocate video frame"))?;
        } else if bgra.capacity() > needed.saturating_mul(2) {
            bgra.shrink_to(needed);
        }
        if format != PixelFormat::Rgb32 {
            let key = (cx, cw, out_w, false);
            if self.x_map_key != key {
                self.x_map.clear();
                self.x_map.extend((0..out_w).map(|x| {
                    (cx as u64 + u64::from(x) * u64::from(cw) / u64::from(out_w)) as usize
                }));
                self.x_map_key = key;
            }
            let x_src = &self.x_map;
            let mut layout_err = false;
            with_sample_bytes(&frame.sample, |bytes| {
                if !convert_yuv_to_bgra(bytes, layout, (out_w, out_h), x_src, &mut bgra) {
                    layout_err = true;
                }
            })?;
            if layout_err {
                return Err(error("Unexpected YUV frame layout"));
            }
            return Ok(VideoFrame {
                width: out_w,
                height: out_h,
                bgra,
                pts: frame.pts,
            });
        }
        let row_bytes = width as usize * 4;
        if out_w != cw {
            let key = (cx, cw, out_w, true);
            if self.x_map_key != key {
                self.x_map.clear();
                self.x_map.extend((0..out_w).map(|x| {
                    (cx as u64 + u64::from(x) * u64::from(cw) / u64::from(out_w)) as usize * 4
                }));
                self.x_map_key = key;
            }
        }
        let x_offsets = &self.x_map;
        let mut copy = |row: &[u8]| {
            if out_w == cw {
                let start = cx as usize * 4;
                copy_row_opaque(&row[start..start + cw as usize * 4], &mut bgra);
            } else {
                copy_row_scaled_opaque(row, x_offsets, &mut bgra);
            }
        };
        let source_row =
            |y: u32| (cy as u64 + u64::from(y) * u64::from(ch) / u64::from(out_h)) as usize;
        unsafe {
            let buffer = frame.sample.GetBufferByIndex(0)?;
            if let Ok(surface) = buffer.cast::<IMF2DBuffer>() {
                let (mut first, mut pitch) = (std::ptr::null_mut(), 0);
                surface.Lock2D(&mut first, &mut pitch)?;
                let lock = Unlock2D(&surface);
                if first.is_null() || (pitch.unsigned_abs() as usize) < row_bytes {
                    return Err(error("Unexpected RGB32 frame layout"));
                }
                for y in 0..out_h {
                    // SAFETY: Lock2D returns the top display row even for a negative pitch, and
                    // each of the `height` rows holds at least `row_bytes`.
                    let row = first.offset(source_row(y) as isize * pitch as isize);
                    copy(std::slice::from_raw_parts(row, row_bytes));
                }
                drop(lock);
            } else {
                let pitch = stride.unsigned_abs() as usize;
                let mut layout_err = false;
                with_sample_bytes(&frame.sample, |bytes| {
                    if pitch < row_bytes || pitch * (height as usize - 1) + row_bytes > bytes.len()
                    {
                        layout_err = true;
                        return;
                    }
                    for y in 0..out_h {
                        let y = source_row(y);
                        let y = if stride < 0 {
                            height as usize - 1 - y
                        } else {
                            y
                        };
                        copy(&bytes[y * pitch..y * pitch + row_bytes]);
                    }
                })?;
                if layout_err {
                    return Err(error("Unexpected RGB32 frame layout"));
                }
            }
        }
        Ok(VideoFrame {
            width: out_w,
            height: out_h,
            bgra,
            pts: frame.pts,
        })
    }
}

fn pixel_format_from_subtype(subtype: GUID) -> Option<PixelFormat> {
    if subtype == MFVideoFormat_RGB32 || subtype == MFVideoFormat_ARGB32 {
        Some(PixelFormat::Rgb32)
    } else if subtype == MFVideoFormat_NV12 {
        Some(PixelFormat::Nv12)
    } else if subtype == MFVideoFormat_P010 {
        Some(PixelFormat::P010)
    } else if subtype == MFVideoFormat_I420 || subtype == MFVideoFormat_IYUV {
        Some(PixelFormat::I420)
    } else if subtype == MFVideoFormat_YUY2 {
        Some(PixelFormat::Yuy2)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
struct YuvCoeffs {
    y_offset: i32,
    y_mul: i32,
    cr_r: i32,
    cb_g: i32,
    cr_g: i32,
    cb_b: i32,
}

impl YuvCoeffs {
    const fn new(bt709: bool, full_range: bool) -> Self {
        match (bt709, full_range) {
            (true, true) => Self {
                y_offset: 0,
                y_mul: 256,
                cr_r: 403,
                cb_g: 48,
                cr_g: 120,
                cb_b: 475,
            },
            (false, true) => Self {
                y_offset: 0,
                y_mul: 256,
                cr_r: 359,
                cb_g: 88,
                cr_g: 183,
                cb_b: 454,
            },
            (true, false) => Self {
                y_offset: 16,
                y_mul: 298,
                cr_r: 459,
                cb_g: 55,
                cr_g: 136,
                cb_b: 541,
            },
            (false, false) => Self {
                y_offset: 16,
                y_mul: 298,
                cr_r: 409,
                cb_g: 100,
                cr_g: 208,
                cb_b: 516,
            },
        }
    }

    #[inline(always)]
    fn to_bgra(self, y: u8, u: u8, v: u8) -> [u8; 4] {
        let c = (i32::from(y) - self.y_offset).max(0) * self.y_mul;
        let cb = i32::from(u) - 128;
        let cr = i32::from(v) - 128;
        let r = (c + self.cr_r * cr + 128) >> 8;
        let g = (c - self.cb_g * cb - self.cr_g * cr + 128) >> 8;
        let b = (c + self.cb_b * cb + 128) >> 8;
        [
            b.clamp(0, 255) as u8,
            g.clamp(0, 255) as u8,
            r.clamp(0, 255) as u8,
            255,
        ]
    }
}

fn convert_yuv_to_bgra(
    bytes: &[u8],
    layout: Layout,
    (out_w, out_h): (u32, u32),
    x_src: &[usize],
    dst: &mut Vec<u8>,
) -> bool {
    let Layout {
        width,
        height,
        stride,
        crop: [_, cy, _, ch],
        format,
        bt709,
        full_range,
    } = layout;
    let w = width as usize;
    let h = height as usize;
    let pitch = stride.unsigned_abs() as usize;
    let coeffs = YuvCoeffs::new(bt709, full_range);
    let total_pixels = out_w as usize * out_h as usize;
    dst.resize(total_pixels * 4, 0);
    let out_pixels = dst.as_chunks_mut::<4>().0;
    match format {
        PixelFormat::Nv12 => {
            if pitch < w || h == 0 {
                return false;
            }
            let Some(uv_offset) = pitch.checked_mul(h) else {
                return false;
            };
            if uv_offset.saturating_add(pitch.saturating_mul(h.div_ceil(2))) > bytes.len() {
                return false;
            }
            for (oy, out_row) in out_pixels.chunks_exact_mut(out_w as usize).enumerate() {
                let sy = (cy as u64 + oy as u64 * u64::from(ch) / u64::from(out_h)) as usize;
                let y_row = sy * pitch;
                let uv_row = uv_offset + (sy / 2) * pitch;
                for (px, &sx) in out_row.iter_mut().zip(x_src) {
                    let uv_i = uv_row + (sx & !1);
                    *px = coeffs.to_bgra(bytes[y_row + sx], bytes[uv_i], bytes[uv_i + 1]);
                }
            }
            true
        }
        PixelFormat::P010 => {
            if pitch < w * 2 || h == 0 {
                return false;
            }
            let Some(uv_offset) = pitch.checked_mul(h) else {
                return false;
            };
            if uv_offset.saturating_add(pitch.saturating_mul(h.div_ceil(2))) > bytes.len() {
                return false;
            }
            for (oy, out_row) in out_pixels.chunks_exact_mut(out_w as usize).enumerate() {
                let sy = (cy as u64 + oy as u64 * u64::from(ch) / u64::from(out_h)) as usize;
                let y_row = sy * pitch;
                let uv_row = uv_offset + (sy / 2) * pitch;
                for (px, &sx) in out_row.iter_mut().zip(x_src) {
                    // P010 stores 10-bit samples in the high bits of each little-endian u16; the high byte is the top 8 bits.
                    let y = bytes[y_row + sx * 2 + 1];
                    let uv_i = uv_row + (sx & !1) * 2;
                    *px = coeffs.to_bgra(y, bytes[uv_i + 1], bytes[uv_i + 3]);
                }
            }
            true
        }
        PixelFormat::I420 => {
            if pitch < w || h == 0 {
                return false;
            }
            let uv_pitch = pitch.div_ceil(2);
            let uv_rows = h.div_ceil(2);
            let u_offset = pitch.saturating_mul(h);
            let v_offset = u_offset.saturating_add(uv_pitch.saturating_mul(uv_rows));
            if v_offset.saturating_add(uv_pitch.saturating_mul(uv_rows)) > bytes.len() {
                return false;
            }
            for (oy, out_row) in out_pixels.chunks_exact_mut(out_w as usize).enumerate() {
                let sy = (cy as u64 + oy as u64 * u64::from(ch) / u64::from(out_h)) as usize;
                let y_row = sy * pitch;
                let uv_row = (sy / 2) * uv_pitch;
                for (px, &sx) in out_row.iter_mut().zip(x_src) {
                    *px = coeffs.to_bgra(
                        bytes[y_row + sx],
                        bytes[u_offset + uv_row + sx / 2],
                        bytes[v_offset + uv_row + sx / 2],
                    );
                }
            }
            true
        }
        PixelFormat::Yuy2 => {
            if pitch < w * 2 || h == 0 || pitch.saturating_mul(h) > bytes.len() {
                return false;
            }
            for (oy, out_row) in out_pixels.chunks_exact_mut(out_w as usize).enumerate() {
                let sy = (cy as u64 + oy as u64 * u64::from(ch) / u64::from(out_h)) as usize;
                let row = sy * pitch;
                for (px, &sx) in out_row.iter_mut().zip(x_src) {
                    let pair = row + (sx & !1) * 2;
                    *px = coeffs.to_bgra(
                        bytes[pair + (sx & 1) * 2],
                        bytes[pair + 1],
                        bytes[pair + 3],
                    );
                }
            }
            true
        }
        PixelFormat::Rgb32 => false,
    }
}

fn codec_not_found_error(path: &Path, original: Error) -> Error {
    let subtype = source_reader(path, None)
        .ok()
        .and_then(|reader| unsafe { reader.GetNativeMediaType(FIRST_VIDEO, 0).ok() })
        .and_then(|media| unsafe { media.GetGUID(&MF_MT_SUBTYPE).ok() });
    let hint = match subtype {
        Some(sub) if sub == MFVideoFormat_HEVC || sub == MFVideoFormat_HEVC_ES => Some(
            "This clip uses HEVC (H.265) video, and Windows has no HEVC decoder installed. Install Microsoft's HEVC Video Extensions from the Microsoft Store.",
        ),
        Some(sub) if sub == MFVideoFormat_AV1 => Some(
            "This clip uses AV1 video, and Windows has no AV1 decoder installed. Install Microsoft's AV1 Video Extension from the Microsoft Store.",
        ),
        Some(sub) if sub == MFVideoFormat_VP90 || sub == MFVideoFormat_VP80 => Some(
            "This clip uses VP9/VP8 video, and Windows has no VP9 decoder installed. Install Microsoft's VP9 Video Extensions from the Microsoft Store.",
        ),
        _ => None,
    };
    match hint {
        Some(message) => Error::new(MF_E_TOPO_CODEC_NOT_FOUND, message),
        None => original,
    }
}

/// Copies `src` BGRA32 pixels into `dst`, setting opaque alpha (`0xFF`) in the same pass without
/// zero-filling `dst` first.
fn copy_row_opaque(src: &[u8], dst: &mut Vec<u8>) {
    const ALPHA32: u32 = u32::from_le_bytes([0, 0, 0, 255]);
    const ALPHA64: u64 = u64::from_le_bytes([0, 0, 0, 255, 0, 0, 0, 255]);
    let byte_len = (src.len() / 4) * 4;
    dst.reserve(byte_len);
    let start = dst.len();
    // SAFETY: `reserve(byte_len)` ensures capacity; every byte in `start..start + byte_len` is
    // written before updating the length.
    unsafe {
        let src_ptr = src.as_ptr();
        let out_ptr = dst.as_mut_ptr().add(start);
        let mut i = 0usize;
        while i + 8 <= byte_len {
            let v = u64::from_ne_bytes(std::ptr::read_unaligned(src_ptr.add(i).cast::<[u8; 8]>()));
            std::ptr::write_unaligned(
                out_ptr.add(i).cast::<[u8; 8]>(),
                (v | ALPHA64).to_ne_bytes(),
            );
            i += 8;
        }
        while i + 4 <= byte_len {
            let v = u32::from_ne_bytes(std::ptr::read_unaligned(src_ptr.add(i).cast::<[u8; 4]>()));
            std::ptr::write_unaligned(
                out_ptr.add(i).cast::<[u8; 4]>(),
                (v | ALPHA32).to_ne_bytes(),
            );
            i += 4;
        }
        dst.set_len(start + byte_len);
    }
}

fn copy_row_scaled_opaque(src: &[u8], x_offsets: &[usize], dst: &mut Vec<u8>) {
    const ALPHA32: u32 = u32::from_le_bytes([0, 0, 0, 255]);
    let byte_len = x_offsets.len() * 4;
    dst.reserve(byte_len);
    let start = dst.len();
    // SAFETY: `reserve(byte_len)` ensures capacity; every `x` offset was computed in bounds for
    // `src` (`x_offset + 4 <= src.len()`), and every output pixel is initialized before `set_len`.
    unsafe {
        let src_ptr = src.as_ptr();
        let mut out_ptr = dst.as_mut_ptr().add(start);
        for &offset in x_offsets {
            debug_assert!(offset + 4 <= src.len());
            let v = u32::from_ne_bytes(std::ptr::read_unaligned(
                src_ptr.add(offset).cast::<[u8; 4]>(),
            ));
            std::ptr::write_unaligned(out_ptr.cast::<[u8; 4]>(), (v | ALPHA32).to_ne_bytes());
            out_ptr = out_ptr.add(4);
        }
        dst.set_len(start + byte_len);
    }
}

struct Unlock2D<'a>(&'a IMF2DBuffer);

impl Drop for Unlock2D<'_> {
    fn drop(&mut self) {
        // SAFETY: Created only after a successful Lock2D on this buffer.
        let _ = unsafe { self.0.Unlock2D() };
    }
}

/// Largest size with the same aspect ratio that fits in `max`; never upscales.
fn fit((width, height): (u32, u32), (max_w, max_h): (u32, u32)) -> (u32, u32) {
    let (max_w, max_h) = (max_w.max(1), max_h.max(1));
    if width <= max_w && height <= max_h {
        return (width, height);
    }
    let scale = (f64::from(max_w) / f64::from(width)).min(f64::from(max_h) / f64::from(height));
    (
        ((f64::from(width) * scale).round() as u32).clamp(1, max_w),
        ((f64::from(height) * scale).round() as u32).clamp(1, max_h),
    )
}

fn attributes(values: &[(&GUID, u32)]) -> Result<IMFAttributes> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, values.len() as u32 + 1)?;
        let attributes = attributes.ok_or_else(|| error("No source reader attributes"))?;
        for (key, value) in values {
            attributes.SetUINT32(*key, *value)?;
        }
        Ok(attributes)
    }
}

fn hardware_reader(path: &Path) -> Result<(IMFSourceReader, (ID3D11Device, IMFDXGIDeviceManager))> {
    unsafe {
        let mut device = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        let device = device.ok_or_else(|| error("No D3D11 device"))?;
        // Media Foundation calls into the device from its own worker threads.
        let _previous = device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true);
        let (mut token, mut manager) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or_else(|| error("No DXGI device manager"))?;
        manager.ResetDevice(&device, token)?;
        let attributes = attributes(&[
            (&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1),
            (&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1),
        ])?;
        attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)?;
        let reader = source_reader(path, Some(&attributes))?;
        Ok((reader, (device, manager)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yuv_layout(format: PixelFormat, width: u32, height: u32, stride: i32) -> Layout {
        Layout {
            width,
            height,
            stride,
            crop: [0, 0, width, height],
            format,
            bt709: true,
            full_range: false,
        }
    }

    #[test]
    fn yuv_converters_decode_nv12_p010_i420_and_yuy2_to_opaque_bgra() {
        // 2x2 bright neutral white: Y=235, U=128, V=128 -> BGRA ~(255, 255, 255, 255).
        let mut out = Vec::new();

        // NV12
        let nv12 = [235u8, 235, 235, 235, 128, 128];
        assert!(convert_yuv_to_bgra(
            &nv12,
            yuv_layout(PixelFormat::Nv12, 2, 2, 2),
            (2, 2),
            &[0, 1],
            &mut out
        ));
        assert_eq!(out.len(), 16);
        assert!(
            out.as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] >= 250 && px[1] >= 250 && px[2] >= 250 && px[3] == 255)
        );

        // P010 (10-bit in high bits of u16 LE -> high byte carries top 8 bits)
        out.clear();
        let p010 = [
            0u8, 235, 0, 235, 0, 235, 0, 235, // Y plane (2x2 u16)
            0, 128, 0, 128, // UV plane (1x1 pair of u16)
        ];
        assert!(convert_yuv_to_bgra(
            &p010,
            yuv_layout(PixelFormat::P010, 2, 2, 4),
            (2, 2),
            &[0, 1],
            &mut out
        ));
        assert_eq!(out.len(), 16);
        assert!(
            out.as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] >= 250 && px[1] >= 250 && px[2] >= 250 && px[3] == 255)
        );

        // I420
        out.clear();
        let i420 = [235u8, 235, 235, 235, 128, 128];
        assert!(convert_yuv_to_bgra(
            &i420,
            yuv_layout(PixelFormat::I420, 2, 2, 2),
            (2, 2),
            &[0, 1],
            &mut out
        ));
        assert_eq!(out.len(), 16);
        assert!(
            out.as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] >= 250 && px[1] >= 250 && px[2] >= 250 && px[3] == 255)
        );

        // YUY2
        out.clear();
        let yuy2 = [235u8, 128, 235, 128, 235, 128, 235, 128];
        assert!(convert_yuv_to_bgra(
            &yuy2,
            yuv_layout(PixelFormat::Yuy2, 2, 2, 4),
            (2, 2),
            &[0, 1],
            &mut out
        ));
        assert_eq!(out.len(), 16);
        assert!(
            out.as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] >= 250 && px[1] >= 250 && px[2] >= 250 && px[3] == 255)
        );
    }
}
