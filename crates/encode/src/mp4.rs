use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW, MoveFileW};
use windows::Win32::System::Com::StructuredStorage::PropVariantToInt64;
use windows::core::{HSTRING, Interface, Result};

use crate::audio::audio_type;
use crate::video::video_type;
use crate::{Format, Packet, TICKS, bytes_sample, encoder_error, with_sample_bytes};

pub const CURRENT_TRACK_ORDER_VERSION: u8 = 1;

static TEMP_ID: AtomicU64 = AtomicU64::new(0);
pub(crate) const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
pub(crate) const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;
pub(crate) const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

struct Temporary {
    path: PathBuf,
    preserve: bool,
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.preserve {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub struct Mp4 {
    writer: IMFSinkWriter,
    temporary: Temporary,
    output: PathBuf,
    streams: Vec<(u8, u32)>,
    written: [bool; 256],
    start: i64,
    end: i64,
    replace: bool,
}

impl Mp4 {
    pub fn new(path: &Path, formats: &[(u8, Format)], start: i64) -> Result<Self> {
        let mut types = Vec::new();
        for (id, format) in formats {
            let media = match format {
                Format::Video(info) => {
                    let media =
                        video_type(&info.codec.subtype(), info.width, info.height, info.fps)?;
                    unsafe {
                        media.SetUINT32(&MF_MT_AVG_BITRATE, info.bitrate)?;
                        if !info.header.is_empty() {
                            media.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &info.header)?;
                        }
                    }
                    media
                }
                Format::Audio(info) => {
                    let media = audio_type(info.rate, info.channels, true)?;
                    unsafe {
                        media.SetBlob(&MF_MT_USER_DATA, &info.header)?;
                    }
                    media
                }
            };
            types.push((*id, media));
        }
        Self::with_types(path, &types, start, false)
    }

    pub(crate) fn with_types(
        path: &Path,
        types: &[(u8, IMFMediaType)],
        start: i64,
        replace: bool,
    ) -> Result<Self> {
        if !replace
            && path
                .try_exists()
                .map_err(|error| encoder_error(error.to_string()))?
        {
            return Err(encoder_error("Output MP4 already exists"));
        }
        let temp = path.with_file_name(format!(
            ".nexory-{}-{}.partial.mp4",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .map_err(|error| encoder_error(error.to_string()))?;
        let temporary = Temporary {
            path: temp,
            preserve: false,
        };
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.ok_or_else(|| encoder_error("No sink attributes"))?;
            attrs.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1)?;
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            let writer = MFCreateSinkWriterFromURL(
                &HSTRING::from(temporary.path.as_os_str()),
                None,
                &attrs,
            )?;
            let mut streams = Vec::new();
            for (track, ty) in types {
                let stream = writer.AddStream(ty)?;
                writer.SetInputMediaType(stream, ty, None)?;
                streams.push((*track, stream));
            }
            writer.BeginWriting()?;
            Ok(Self {
                writer,
                temporary,
                output: path.to_owned(),
                streams,
                written: [false; 256],
                start,
                end: start,
                replace,
            })
        }
    }

    pub fn write(&mut self, packet: &Packet) -> Result<()> {
        self.write_borrowed(
            packet.track,
            packet.pts,
            packet.dts,
            packet.duration,
            packet.key,
            &packet.data,
        )
    }

    pub fn write_borrowed(
        &mut self,
        track: u8,
        pts: i64,
        dts: Option<i64>,
        duration: i64,
        key: bool,
        data: &[u8],
    ) -> Result<()> {
        let Some((_, stream)) = self.streams.iter().find(|(id, _)| *id == track) else {
            return Ok(());
        };
        if pts < self.start || data.is_empty() {
            return Ok(());
        }
        let sample = bytes_sample(data, pts - self.start, duration)?;
        unsafe {
            if key {
                sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            }
            if let Some(dts) = dts {
                sample.SetUINT64(
                    &MFSampleExtension_DecodeTimestamp,
                    relative_dts(dts, self.start),
                )?;
            }
            self.writer.WriteSample(*stream, &sample)?;
        }
        self.end = self.end.max(pts + duration);
        self.written[usize::from(track)] = true;
        Ok(())
    }

    pub fn has_samples(&self, track: u8) -> bool {
        self.written[usize::from(track)]
    }

    pub fn preserve_partial(&mut self) -> &Path {
        self.temporary.preserve = true;
        &self.temporary.path
    }

    pub fn finish(self) -> Result<i64> {
        self.finalize(false)
    }

    pub fn finish_replay(self) -> std::io::Result<i64> {
        let temporary = self.temporary.path.clone();
        self.finalize(true).map_err(|error| {
            if temporary.is_file() {
                std::io::Error::other(format!(
                    "{error}. Replay file kept at {}.",
                    temporary.display()
                ))
            } else {
                std::io::Error::other(error)
            }
        })
    }

    fn finalize(self, preserve_finalized: bool) -> Result<i64> {
        let Self {
            writer,
            mut temporary,
            output,
            start,
            end,
            replace,
            ..
        } = self;
        let finalize = unsafe { writer.Finalize() };
        drop(writer);
        finalize?;
        rewrite_mp4_moov(&temporary.path)?;
        temporary.preserve |= preserve_finalized;
        let from = HSTRING::from(temporary.path.as_os_str());
        let to = HSTRING::from(output.as_os_str());
        unsafe {
            if replace {
                // The player or waveform reader can briefly retain the old file after export starts.
                let mut attempts = 0;
                loop {
                    match MoveFileExW(&from, &to, MOVEFILE_REPLACE_EXISTING) {
                        Err(error)
                            if attempts < 10
                                && matches!(error.code().0 as u32, 0x80070005 | 0x80070020) =>
                        {
                            attempts += 1;
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        result => break result?,
                    }
                }
            } else {
                MoveFileW(&from, &to)?;
            }
        }
        Ok(end - start)
    }
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct VideoMetadata {
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    #[serde(default)]
    pub audio_tracks: Vec<String>,
    #[serde(default)]
    pub track_order_version: u8,
}

pub fn reader(path: &Path, attributes: Option<&IMFAttributes>) -> Result<IMFSourceReader> {
    unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), attributes) }
}

pub fn ordered_audio_streams(
    reader: &IMFSourceReader,
    legacy_reversed: bool,
) -> Result<Vec<(u32, IMFMediaType)>> {
    unsafe {
        // Windows MF's MP4 source (mfmp4srcsnk.dll) enumerates moov trak boxes in reverse
        // (LIFO) order and assigns synthetic 1..=N stream IDs rather than ISO BMFF tkhd.track_id.
        // Reversing the enumerated audio streams restores exact forward moov trak[1..] order.
        // Pre-fix v0 clips had their moov tracks written in reverse (.rev()), so for legacy_reversed
        // we preserve raw MF order (double reverse = original forward label order).
        let mut audio = Vec::new();
        for id in 0..=u8::MAX as u32 {
            let Ok(native) = reader.GetNativeMediaType(id, 0) else {
                break;
            };
            if native.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Audio {
                audio.push((id, native));
            }
        }
        if !legacy_reversed {
            audio.reverse();
        }
        Ok(audio)
    }
}

pub fn media_info(path: &Path) -> Result<VideoMetadata> {
    unsafe {
        let reader = reader(path, None)?;
        let media = reader.GetNativeMediaType(FIRST_VIDEO, 0)?;
        let size = media.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let duration = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)?;
        let audio_tracks = (0..ordered_audio_streams(&reader, false)?.len())
            .map(|index| format!("Audio {}", index + 1))
            .collect();
        Ok(VideoMetadata {
            width: (size >> 32) as u32,
            height: size as u32,
            duration: PropVariantToInt64(&duration)? as f64 / TICKS as f64,
            audio_tracks,
            track_order_version: CURRENT_TRACK_ORDER_VERSION,
        })
    }
}

struct Unlock2D<'a>(Option<&'a IMF2DBuffer>);

impl Unlock2D<'_> {
    fn unlock(mut self) -> Result<()> {
        // SAFETY: The guard is created after a successful lock on this buffer.
        match self.0.take() {
            Some(buffer) => unsafe { buffer.Unlock2D() },
            None => Ok(()),
        }
    }
}

impl Drop for Unlock2D<'_> {
    fn drop(&mut self) {
        if let Some(buffer) = self.0.take() {
            // SAFETY: A remaining buffer is still locked by this guard.
            let _ = unsafe { buffer.Unlock2D() };
        }
    }
}

type ThumbnailAttempt<'a> = (
    &'a [(&'a windows::core::GUID, u32)],
    &'a [windows::core::GUID],
);

fn open_thumbnail_reader(path: &Path) -> Result<(IMFSourceReader, windows::core::GUID)> {
    unsafe {
        let attempts: &[ThumbnailAttempt<'_>] = &[
            (
                &[
                    (&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1),
                    (&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1),
                ],
                &[MFVideoFormat_RGB32],
            ),
            (
                &[(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)],
                &[MFVideoFormat_RGB32],
            ),
            (
                &[(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)],
                &[
                    MFVideoFormat_RGB32,
                    MFVideoFormat_NV12,
                    MFVideoFormat_P010,
                    MFVideoFormat_I420,
                    MFVideoFormat_IYUV,
                    MFVideoFormat_YUY2,
                ],
            ),
            (
                &[],
                &[
                    MFVideoFormat_NV12,
                    MFVideoFormat_P010,
                    MFVideoFormat_I420,
                    MFVideoFormat_IYUV,
                    MFVideoFormat_YUY2,
                ],
            ),
        ];
        let mut last_error = None;
        for (flags, subtypes) in attempts {
            let attrs = if flags.is_empty() {
                None
            } else {
                let mut attrs = None;
                MFCreateAttributes(&mut attrs, flags.len() as u32)?;
                let attrs = attrs.ok_or_else(|| encoder_error("No video reader attributes"))?;
                for (key, value) in *flags {
                    attrs.SetUINT32(*key, *value)?;
                }
                Some(attrs)
            };
            let source = match reader(path, attrs.as_ref()) {
                Ok(source) => source,
                Err(err) => {
                    last_error = Some(err);
                    continue;
                }
            };
            source.SetStreamSelection(ALL_STREAMS, false)?;
            source.SetStreamSelection(FIRST_VIDEO, true)?;
            for subtype in *subtypes {
                let request = MFCreateMediaType()?;
                request.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                request.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                match source.SetCurrentMediaType(FIRST_VIDEO, None, &request) {
                    Ok(()) => return Ok((source, *subtype)),
                    Err(err) => last_error = Some(err),
                }
            }
        }
        Err(last_error.unwrap_or_else(|| encoder_error("No supported thumbnail decoder")))
    }
}

pub fn thumbnail_rgba(path: &Path, max_width: u32) -> Result<(u32, u32, Vec<u8>)> {
    unsafe {
        let (reader, _) = open_thumbnail_reader(path)?;
        let (_, sample) = next_sample(&reader, FIRST_VIDEO)?
            .ok_or_else(|| encoder_error("Video has no decodable frame"))?;
        let media = reader.GetCurrentMediaType(FIRST_VIDEO)?;
        let subtype = media.GetGUID(&MF_MT_SUBTYPE)?;
        let size = media.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (width, height) = ((size >> 32) as u32, size as u32);
        if width == 0 || height == 0 || max_width == 0 {
            return Err(encoder_error("Invalid thumbnail size"));
        }
        let out_w = width.min(max_width);
        let out_h = (u64::from(height) * u64::from(out_w) / u64::from(width)).clamp(1, 1080) as u32;
        let capacity = usize::try_from(u64::from(out_w) * u64::from(out_h) * 4)
            .map_err(|_| encoder_error("Invalid thumbnail size"))?;
        let mut out = Vec::new();
        out.try_reserve_exact(capacity)
            .map_err(|_| encoder_error("Cannot allocate thumbnail"))?;
        let source_row = |y| (u64::from(y) * u64::from(height) / u64::from(out_h)) as usize;
        let source_col = |x| (u64::from(x) * u64::from(width) / u64::from(out_w)) as usize;
        if subtype != MFVideoFormat_RGB32 && subtype != MFVideoFormat_ARGB32 {
            let w = width as usize;
            let h = height as usize;
            let default_stride = if subtype == MFVideoFormat_P010 || subtype == MFVideoFormat_YUY2 {
                w * 2
            } else {
                w
            };
            let pitch = media
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|s| (s as i32).unsigned_abs() as usize)
                .unwrap_or(default_stride);
            let bt709 = height >= 720;
            let yuv_rgba = |y: u8, u: u8, v: u8| -> [u8; 4] {
                let c = (i32::from(y) - 16).max(0) * 298;
                let cb = i32::from(u) - 128;
                let cr = i32::from(v) - 128;
                let (r, g, b) = if bt709 {
                    (
                        (c + 459 * cr + 128) >> 8,
                        (c - 55 * cb - 136 * cr + 128) >> 8,
                        (c + 541 * cb + 128) >> 8,
                    )
                } else {
                    (
                        (c + 409 * cr + 128) >> 8,
                        (c - 100 * cb - 208 * cr + 128) >> 8,
                        (c + 516 * cb + 128) >> 8,
                    )
                };
                [
                    r.clamp(0, 255) as u8,
                    g.clamp(0, 255) as u8,
                    b.clamp(0, 255) as u8,
                    255,
                ]
            };
            with_sample_bytes(&sample, |bytes| -> Result<()> {
                if subtype == MFVideoFormat_NV12 {
                    let uv_offset = pitch.saturating_mul(h);
                    if pitch < w
                        || uv_offset.saturating_add(pitch.saturating_mul(h.div_ceil(2)))
                            > bytes.len()
                    {
                        return Err(encoder_error("Unexpected NV12 frame layout"));
                    }
                    for y in 0..out_h {
                        let sy = source_row(y);
                        for x in 0..out_w {
                            let sx = source_col(x);
                            let uv = uv_offset + (sy / 2) * pitch + (sx & !1);
                            out.extend_from_slice(&yuv_rgba(
                                bytes[sy * pitch + sx],
                                bytes[uv],
                                bytes[uv + 1],
                            ));
                        }
                    }
                } else if subtype == MFVideoFormat_P010 {
                    let uv_offset = pitch.saturating_mul(h);
                    if pitch < w * 2
                        || uv_offset.saturating_add(pitch.saturating_mul(h.div_ceil(2)))
                            > bytes.len()
                    {
                        return Err(encoder_error("Unexpected P010 frame layout"));
                    }
                    for y in 0..out_h {
                        let sy = source_row(y);
                        for x in 0..out_w {
                            let sx = source_col(x);
                            let uv = uv_offset + (sy / 2) * pitch + (sx & !1) * 2;
                            out.extend_from_slice(&yuv_rgba(
                                bytes[sy * pitch + sx * 2 + 1],
                                bytes[uv + 1],
                                bytes[uv + 3],
                            ));
                        }
                    }
                } else if subtype == MFVideoFormat_I420 || subtype == MFVideoFormat_IYUV {
                    let uv_pitch = pitch.div_ceil(2);
                    let uv_rows = h.div_ceil(2);
                    let u_off = pitch.saturating_mul(h);
                    let v_off = u_off.saturating_add(uv_pitch.saturating_mul(uv_rows));
                    if pitch < w
                        || v_off.saturating_add(uv_pitch.saturating_mul(uv_rows)) > bytes.len()
                    {
                        return Err(encoder_error("Unexpected I420 frame layout"));
                    }
                    for y in 0..out_h {
                        let sy = source_row(y);
                        let uvr = (sy / 2) * uv_pitch;
                        for x in 0..out_w {
                            let sx = source_col(x);
                            out.extend_from_slice(&yuv_rgba(
                                bytes[sy * pitch + sx],
                                bytes[u_off + uvr + sx / 2],
                                bytes[v_off + uvr + sx / 2],
                            ));
                        }
                    }
                } else if subtype == MFVideoFormat_YUY2 {
                    if pitch < w * 2 || pitch.saturating_mul(h) > bytes.len() {
                        return Err(encoder_error("Unexpected YUY2 frame layout"));
                    }
                    for y in 0..out_h {
                        let sy = source_row(y);
                        for x in 0..out_w {
                            let sx = source_col(x);
                            let pair = sy * pitch + (sx & !1) * 2;
                            out.extend_from_slice(&yuv_rgba(
                                bytes[pair + (sx & 1) * 2],
                                bytes[pair + 1],
                                bytes[pair + 3],
                            ));
                        }
                    }
                } else {
                    return Err(encoder_error("Unsupported thumbnail pixel format"));
                }
                Ok(())
            })??;
            return Ok((out_w, out_h, out));
        }
        let row_bytes = usize::try_from(u64::from(width) * 4)
            .map_err(|_| encoder_error("Unexpected RGB32 frame layout"))?;
        let frame_span = |stride: usize| {
            stride
                .checked_mul((height - 1) as usize)
                .and_then(|offset| offset.checked_add(row_bytes))
        };
        let pixel_offset = |x| source_col(x) * 4;
        let buffer = sample.GetBufferByIndex(0)?;
        if let Ok(surface) = buffer.cast::<IMF2DBuffer>() {
            let mut first = std::ptr::null_mut();
            let mut pitch = 0;
            surface.Lock2D(&mut first, &mut pitch)?;
            let lock = Unlock2D(Some(&surface));
            let stride = pitch.unsigned_abs() as usize;
            if first.is_null()
                || stride < row_bytes
                || frame_span(stride).is_none_or(|span| span > isize::MAX as usize)
            {
                return Err(encoder_error("Unexpected RGB32 frame layout"));
            }
            for y in 0..out_h {
                // SAFETY: Lock2D returns the top display row even for a negative pitch.
                // Scaling stays within the reported dimensions, and we checked the byte span.
                let row = first.offset(source_row(y) as isize * pitch as isize);
                for x in 0..out_w {
                    let pixel = row.add(pixel_offset(x));
                    out.extend([*pixel.add(2), *pixel.add(1), *pixel, 255]);
                }
            }
            lock.unlock()?;
        } else {
            let (stride, bottom_up) = media
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|stride| {
                    let pitch = stride as i32;
                    (pitch.unsigned_abs() as usize, pitch < 0)
                })
                .unwrap_or((row_bytes, false));
            with_sample_bytes(&sample, |bytes| -> Result<()> {
                if stride < row_bytes || frame_span(stride).is_none_or(|span| span > bytes.len()) {
                    return Err(encoder_error("Unexpected RGB32 frame layout"));
                }
                for y in 0..out_h {
                    let y = source_row(y);
                    let row = if bottom_up {
                        height as usize - 1 - y
                    } else {
                        y
                    } * stride;
                    for x in 0..out_w {
                        let i = row + pixel_offset(x);
                        out.extend([bytes[i + 2], bytes[i + 1], bytes[i], 255]);
                    }
                }
                Ok(())
            })??;
        }
        Ok((out_w, out_h, out))
    }
}

pub fn trim(
    input: &Path,
    output: &Path,
    from: f64,
    to: f64,
    replace: bool,
    audio_labels: Option<&[String]>,
    legacy_reversed: bool,
) -> Result<VideoMetadata> {
    let metadata = media_info(input)?;
    if !from.is_finite()
        || !to.is_finite()
        || from < 0.0
        || to <= from
        || to > metadata.duration + 0.05
    {
        return Err(encoder_error("Invalid trim range"));
    }
    let from = (from * TICKS as f64) as i64;
    let to = (to * TICKS as f64) as i64;
    unsafe {
        let scan = reader(input, None)?;
        scan.SetStreamSelection(ALL_STREAMS, false)?;
        scan.SetStreamSelection(FIRST_VIDEO, true)?;
        let mut first_key = None;
        let mut end = to;
        while let Some((_, sample)) = next_sample(&scan, FIRST_VIDEO)? {
            if sample
                .GetUINT32(&MFSampleExtension_CleanPoint)
                .unwrap_or_default()
                == 0
            {
                continue;
            }
            let time = sample.GetSampleTime()?;
            if time <= from || first_key.is_none() {
                first_key = Some(time);
            } else if time >= to {
                end = time;
                break;
            }
        }
        drop(scan);
        let first_key = first_key.ok_or_else(|| encoder_error("No video keyframes"))?;
        if end <= first_key {
            return Err(encoder_error(
                "Trim range contains no complete video samples",
            ));
        }

        let source = reader(input, None)?;
        source.SetStreamSelection(ALL_STREAMS, false)?;
        let mut video = None;
        for id in 0..=u8::MAX {
            let Ok(ty) = source.GetNativeMediaType(u32::from(id), 0) else {
                break;
            };
            let subtype = ty.GetGUID(&MF_MT_SUBTYPE)?;
            if [MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_AV1].contains(&subtype)
                && video.is_none()
            {
                video = Some((id, ty));
            } else if subtype != MFAudioFormat_AAC {
                return Err(encoder_error(
                    "Stream-copy trim requires one H.264, H.265, or AV1 video track and AAC audio tracks",
                ));
            }
        }
        let (video_track, video_ty) =
            video.ok_or_else(|| encoder_error("Trim requires H.264, H.265, or AV1"))?;
        let audio_streams = ordered_audio_streams(&source, legacy_reversed)?;
        let labels = audio_labels
            .filter(|labels| labels.len() == audio_streams.len())
            .unwrap_or(&metadata.audio_tracks);
        let mut ordered_audio: Vec<(u8, IMFMediaType, String)> = audio_streams
            .into_iter()
            .zip(labels)
            .map(|((id, ty), label)| (id as u8, ty, label.clone()))
            .collect();
        if let Some(mix_pos) = ordered_audio
            .iter()
            .position(|(_, _, label)| label == "Combined Mix")
            && mix_pos > 0
        {
            let mix = ordered_audio.remove(mix_pos);
            ordered_audio.insert(0, mix);
        }

        let mut types = Vec::with_capacity(1 + ordered_audio.len());
        source.SetStreamSelection(u32::from(video_track), true)?;
        types.push((video_track, video_ty));
        let mut audio_entries = Vec::with_capacity(ordered_audio.len());
        for (id, ty, label) in ordered_audio {
            source.SetStreamSelection(u32::from(id), true)?;
            types.push((id, ty));
            audio_entries.push((id, label));
        }

        let mut mux = Mp4::with_types(output, &types, first_key, replace)?;
        let mut video_written = false;
        let mut remaining = types.len();
        while remaining != 0 {
            let (track, sample, eof) = read_sample(&source, ANY_STREAM)?;
            if eof {
                source.SetStreamSelection(track, false)?;
                remaining -= 1;
            }
            let Some(sample) = sample else {
                continue;
            };
            let pts = sample.GetSampleTime()?;
            if pts < first_key || pts >= end {
                continue;
            }
            let dts = sample
                .GetUINT64(&MFSampleExtension_DecodeTimestamp)
                .ok()
                .map(|time| time as i64);
            let duration = sample.GetSampleDuration().unwrap_or_default();
            let key = sample
                .GetUINT32(&MFSampleExtension_CleanPoint)
                .unwrap_or_default()
                != 0;
            let track_id = track as u8;
            video_written |= track_id == video_track;
            with_sample_bytes(&sample, |data| {
                mux.write_borrowed(track_id, pts, dts, duration, key, data)
            })??;
        }
        drop(source);
        if !video_written {
            return Err(encoder_error("No video samples in trim range"));
        }
        let audio_tracks = audio_entries
            .into_iter()
            .filter(|(id, _)| mux.has_samples(*id))
            .map(|(_, label)| label)
            .collect();
        let duration = mux.finish()? as f64 / TICKS as f64;
        Ok(VideoMetadata {
            duration,
            audio_tracks,
            track_order_version: CURRENT_TRACK_ORDER_VERSION,
            ..metadata
        })
    }
}

pub(crate) fn next_sample(
    reader: &IMFSourceReader,
    stream: u32,
) -> Result<Option<(u32, IMFSample)>> {
    loop {
        let (index, sample, eof) = read_sample(reader, stream)?;
        if let Some(sample) = sample {
            return Ok(Some((index, sample)));
        }
        if eof {
            return Ok(None);
        }
    }
}

pub(crate) fn read_sample(
    reader: &IMFSourceReader,
    stream: u32,
) -> Result<(u32, Option<IMFSample>, bool)> {
    unsafe {
        let mut flags = 0;
        let mut index = 0;
        let mut sample = None;
        reader.ReadSample(
            stream,
            0,
            Some(&mut index),
            Some(&mut flags),
            None,
            Some(&mut sample),
        )?;
        Ok((
            index,
            sample,
            flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0,
        ))
    }
}

#[derive(Clone, Copy, Debug)]
struct BoxSlice {
    start: usize,
    header_len: usize,
    end: usize,
    kind: [u8; 4],
}

impl BoxSlice {
    fn payload<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.start + self.header_len..self.end]
    }
}

fn next_box(data: &[u8], offset: usize) -> Option<BoxSlice> {
    if offset.checked_add(8)? > data.len() {
        return None;
    }
    let size32 = u32::from_be_bytes(data[offset..offset + 4].try_into().ok()?);
    let kind: [u8; 4] = data[offset + 4..offset + 8].try_into().ok()?;
    let (header_len, end) = match size32 {
        0 => (8, data.len()),
        1 => {
            if offset.checked_add(16)? > data.len() {
                return None;
            }
            let size64 = u64::from_be_bytes(data[offset + 8..offset + 16].try_into().ok()?);
            if size64 < 16 {
                return None;
            }
            let size = usize::try_from(size64).ok()?;
            let end = offset.checked_add(size)?;
            if end > data.len() {
                return None;
            }
            (16, end)
        }
        size if size >= 8 => {
            let end = offset.checked_add(size as usize)?;
            if end > data.len() {
                return None;
            }
            (8, end)
        }
        _ => return None,
    };
    Some(BoxSlice {
        start: offset,
        header_len,
        end,
        kind,
    })
}

fn find_child_box(data: &[u8], kind: [u8; 4]) -> Option<BoxSlice> {
    let mut offset = 0;
    while let Some(bx) = next_box(data, offset) {
        if bx.kind == kind {
            return Some(bx);
        }
        offset = bx.end;
    }
    None
}

fn trak_handler(trak_payload: &[u8]) -> Option<[u8; 4]> {
    let mdia = find_child_box(trak_payload, *b"mdia")?;
    let hdlr = find_child_box(mdia.payload(trak_payload), *b"hdlr")?;
    let payload = hdlr.payload(mdia.payload(trak_payload));
    payload.get(8..12)?.try_into().ok()
}

fn trak_sample_count(trak_payload: &[u8]) -> Option<u32> {
    let mdia = find_child_box(trak_payload, *b"mdia")?;
    let mdia_payload = mdia.payload(trak_payload);
    let minf = find_child_box(mdia_payload, *b"minf")?;
    let minf_payload = minf.payload(mdia_payload);
    let stbl = find_child_box(minf_payload, *b"stbl")?;
    let stbl_payload = stbl.payload(minf_payload);
    let stsz = find_child_box(stbl_payload, *b"stsz")
        .or_else(|| find_child_box(stbl_payload, *b"stz2"))?;
    let payload = stsz.payload(stbl_payload);
    Some(u32::from_be_bytes(payload.get(8..12)?.try_into().ok()?))
}

fn tkhd_offsets(version: u8) -> Option<(usize, usize)> {
    // ISO/IEC 14496-12 Section 8.3.2 TrackHeaderBox offsets relative to box payload:
    // FullBox header inside payload: version (1) + flags (3) = 4 bytes.
    // v0: creation(4) + mod(4) -> track_id at 12..16; res(4) + dur(4) + res(8) + layer(2) -> alternate_group at 34..36.
    // v1: creation(8) + mod(8) -> track_id at 20..24; res(4) + dur(8) + res(8) + layer(2) -> alternate_group at 46..48.
    match version {
        0 => Some((12, 34)),
        1 => Some((20, 46)),
        _ => None,
    }
}

#[cfg(test)]
fn trak_tkhd_info(trak_payload: &[u8]) -> Option<(u32, u32, u16)> {
    let tkhd = find_child_box(trak_payload, *b"tkhd")?;
    let payload = tkhd.payload(trak_payload);
    let version = *payload.first()?;
    let (track_id_off, alt_group_off) = tkhd_offsets(version)?;
    let flags = u32::from_be_bytes([0, *payload.get(1)?, *payload.get(2)?, *payload.get(3)?]);
    let track_id = u32::from_be_bytes(
        payload
            .get(track_id_off..track_id_off + 4)?
            .try_into()
            .ok()?,
    );
    let alternate_group = u16::from_be_bytes(
        payload
            .get(alt_group_off..alt_group_off + 2)?
            .try_into()
            .ok()?,
    );
    Some((track_id, flags, alternate_group))
}

fn patch_trak_tkhd(trak_bytes: &mut [u8], alternate_group: u16, set_enabled: bool) {
    let Some(trak) = next_box(trak_bytes, 0) else {
        return;
    };
    let payload_start = trak.start + trak.header_len;
    let Some(tkhd) = find_child_box(&trak_bytes[payload_start..trak.end], *b"tkhd") else {
        return;
    };
    let tkhd_payload_start = payload_start + tkhd.start + tkhd.header_len;
    let tkhd_payload_end = payload_start + tkhd.end;
    let payload = &mut trak_bytes[tkhd_payload_start..tkhd_payload_end];
    let Some(&version) = payload.first() else {
        return;
    };
    let Some((_, alt_group_off)) = tkhd_offsets(version) else {
        return;
    };
    if payload.len() < alt_group_off + 2 {
        return;
    }
    // Keep Track_in_movie (0x02) set so external players expose every audio track in track pickers,
    // while setting Track_enabled (0x01) exclusively on the first audio track (Combined Mix).
    payload[3] |= 0x02;
    if set_enabled {
        payload[3] |= 0x01;
    } else {
        payload[3] &= !0x01;
    }
    payload[alt_group_off..alt_group_off + 2].copy_from_slice(&alternate_group.to_be_bytes());
}

struct TopLevelBox {
    start: u64,
    header_len: usize,
    size: u64,
}

fn find_top_level_moov(file: &mut File) -> std::io::Result<Option<(TopLevelBox, u64)>> {
    let file_len = file.metadata()?.len();
    let mut pos = 0u64;
    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        let mut header = [0u8; 8];
        file.read_exact(&mut header)?;
        let [s0, s1, s2, s3, k0, k1, k2, k3] = header;
        let size32 = u32::from_be_bytes([s0, s1, s2, s3]);
        let kind = [k0, k1, k2, k3];
        let (header_len, box_size) = match size32 {
            0 => (8usize, file_len - pos),
            1 => {
                if pos + 16 > file_len {
                    break;
                }
                let mut large = [0u8; 8];
                file.read_exact(&mut large)?;
                let size64 = u64::from_be_bytes(large);
                if size64 < 16 || pos.checked_add(size64).is_none_or(|end| end > file_len) {
                    break;
                }
                (16usize, size64)
            }
            size if size >= 8 => {
                let size64 = u64::from(size);
                if pos.checked_add(size64).is_none_or(|end| end > file_len) {
                    break;
                }
                (8usize, size64)
            }
            _ => break,
        };
        if kind == *b"moov" {
            return Ok(Some((
                TopLevelBox {
                    start: pos,
                    header_len,
                    size: box_size,
                },
                file_len,
            )));
        }
        pos += box_size;
    }
    Ok(None)
}

fn rewrite_moov_payload(moov_payload: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(moov_payload.len());
    let mut kept_audio = 0usize;
    let mut offset = 0;
    while let Some(child) = next_box(moov_payload, offset) {
        let raw = &moov_payload[child.start..child.end];
        if child.kind == *b"trak" {
            let payload = child.payload(moov_payload);
            let handler = trak_handler(payload);
            let sample_count = trak_sample_count(payload);
            if handler == Some(*b"soun") {
                if sample_count == Some(0) {
                    offset = child.end;
                    continue;
                }
                let mut patched = raw.to_vec();
                patch_trak_tkhd(&mut patched, 1, kept_audio == 0);
                kept_audio += 1;
                out.extend_from_slice(&patched);
            } else {
                out.extend_from_slice(raw);
            }
        } else {
            out.extend_from_slice(raw);
        }
        offset = child.end;
    }
    if offset != moov_payload.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Truncated or unparsed trailing bytes in MP4 moov box",
        ));
    }
    Ok(out)
}

fn write_free_box(file: &mut File, size: u64) -> std::io::Result<()> {
    let payload_len = if size <= u64::from(u32::MAX) {
        let mut header = [0u8; 8];
        header[0..4].copy_from_slice(&(size as u32).to_be_bytes());
        header[4..8].copy_from_slice(b"free");
        file.write_all(&header)?;
        size - 8
    } else {
        let mut header = [0u8; 16];
        header[0..4].copy_from_slice(&1u32.to_be_bytes());
        header[4..8].copy_from_slice(b"free");
        header[8..16].copy_from_slice(&size.to_be_bytes());
        file.write_all(&header)?;
        size - 16
    };
    let zeros = [0u8; 4096];
    let mut remaining = payload_len;
    while remaining > 0 {
        let chunk = (remaining as usize).min(zeros.len());
        file.write_all(&zeros[..chunk])?;
        remaining -= chunk as u64;
    }
    Ok(())
}

fn rewrite_mp4_moov(path: &Path) -> Result<()> {
    rewrite_mp4_moov_io(path).map_err(|error| encoder_error(format!("MP4 post-process: {error}")))
}

fn rewrite_mp4_moov_io(path: &Path) -> std::io::Result<()> {
    write_rewritten_moov_io(path, rewrite_moov_payload)
}

fn write_rewritten_moov_io(
    path: &Path,
    rewrite: impl FnOnce(&[u8]) -> std::io::Result<Vec<u8>>,
) -> std::io::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let Some((moov, file_len)) = find_top_level_moov(&mut file)? else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "MP4 missing moov box",
        ));
    };
    let payload_len = usize::try_from(moov.size - moov.header_len as u64).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "MP4 moov box too large")
    })?;
    let mut old_payload = vec![0u8; payload_len];
    file.seek(SeekFrom::Start(moov.start + moov.header_len as u64))?;
    file.read_exact(&mut old_payload)?;

    let new_payload = rewrite(&old_payload)?;
    let moov_is_last = moov.start + moov.size == file_len;
    let fits_u32 = new_payload.len() as u64 + 8 <= u64::from(u32::MAX);
    let use_large_header = !fits_u32;
    let new_header_len = if use_large_header { 16u64 } else { 8u64 };
    let new_box_size = new_header_len + new_payload.len() as u64;

    if !moov_is_last {
        if new_box_size > moov.size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Rewritten moov box grew before mdat",
            ));
        }
        let delta = moov.size - new_box_size;
        if delta > 0 && delta < 8 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Cannot pad moov box before mdat with fewer than 8 bytes",
            ));
        }
    }

    file.seek(SeekFrom::Start(moov.start))?;
    if use_large_header {
        let mut header = [0u8; 16];
        header[0..4].copy_from_slice(&1u32.to_be_bytes());
        header[4..8].copy_from_slice(b"moov");
        header[8..16].copy_from_slice(&new_box_size.to_be_bytes());
        file.write_all(&header)?;
    } else {
        let mut header = [0u8; 8];
        header[0..4].copy_from_slice(&(new_box_size as u32).to_be_bytes());
        header[4..8].copy_from_slice(b"moov");
        file.write_all(&header)?;
    }
    file.write_all(&new_payload)?;

    if moov_is_last {
        file.set_len(moov.start + new_box_size)?;
    } else {
        let delta = moov.size - new_box_size;
        if delta >= 8 {
            write_free_box(&mut file, delta)?;
        }
    }
    file.flush()?;
    Ok(())
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mp4TrackInfo {
    pub track_id: u32,
    pub handler: [u8; 4],
    pub flags: u32,
    pub alternate_group: u16,
    pub sample_count: u32,
}

#[cfg(test)]
pub(crate) fn parse_mp4_tracks(path: &Path) -> std::io::Result<Vec<Mp4TrackInfo>> {
    let mut file = File::open(path)?;
    let Some((moov, _)) = find_top_level_moov(&mut file)? else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "MP4 missing moov box",
        ));
    };
    let payload_len = usize::try_from(moov.size - moov.header_len as u64).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "MP4 moov box too large")
    })?;
    let mut moov_payload = vec![0u8; payload_len];
    file.seek(SeekFrom::Start(moov.start + moov.header_len as u64))?;
    file.read_exact(&mut moov_payload)?;

    let mut tracks = Vec::new();
    let mut offset = 0;
    while let Some(child) = next_box(&moov_payload, offset) {
        if child.kind == *b"trak" {
            let payload = child.payload(&moov_payload);
            let (track_id, flags, alternate_group) = trak_tkhd_info(payload).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "trak missing tkhd")
            })?;
            let handler = trak_handler(payload).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "trak missing hdlr")
            })?;
            let sample_count = trak_sample_count(payload).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "trak missing stsz")
            })?;
            tracks.push(Mp4TrackInfo {
                track_id,
                handler,
                flags,
                alternate_group,
                sample_count,
            });
        }
        offset = child.end;
    }
    Ok(tracks)
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_helpers {
    use super::*;
    use crate::{AudioEncoder, Format, Packet, TICKS, VideoCodec, VideoInfo};
    use std::sync::Arc;

    // Minimal spec-compliant 16x16 H.264 Baseline SPS + PPS + I_16x16 DC IDR slice.
    const H264_SPS_PPS: &[u8] = &[
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xC0, 0x0A, 0xF4, 0xE2, 0x00, 0x00, 0x00, 0x01, 0x68,
        0xCE, 0x38, 0x80,
    ];
    const H264_IDR: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x65, 0xB8, 0x40, 0x93, 0xC0];

    pub fn sine_pcm(freq_hz: f64, frames: usize) -> Vec<i16> {
        let mut pcm = Vec::with_capacity(frames * 2);
        for frame in 0..frames {
            let phase = std::f64::consts::TAU * freq_hz * (frame as f64) / 48_000.0;
            let sample = (phase.sin() * 14_000.0).round() as i16;
            pcm.push(sample);
            pcm.push(sample);
        }
        pcm
    }

    /// 16x16 H.264 at 30 fps plus three AAC tones: Combined Mix (440 Hz), System Audio (880 Hz),
    /// Microphone (1320 Hz) and one empty audio track. Keyframes fall on every second.
    pub fn write_synthetic_multitrack_mp4(path: &Path, seconds: u32) {
        let video = VideoInfo {
            codec: VideoCodec::H264,
            width: 16,
            height: 16,
            fps: 30,
            bitrate: 100_000,
            header: H264_SPS_PPS.to_vec(),
            adapter: String::new(),
            software: false,
        };
        let mut enc_mix = AudioEncoder::new(3, 48_000, 2).unwrap();
        let mut enc_sys = AudioEncoder::new(1, 48_000, 2).unwrap();
        let mut enc_mic = AudioEncoder::new(2, 48_000, 2).unwrap();
        let enc_empty = AudioEncoder::new(4, 48_000, 2).unwrap();

        let formats = [
            (0, Format::Video(video)),
            (3, enc_mix.format.clone()),
            (1, enc_sys.format.clone()),
            (2, enc_mic.format.clone()),
            (4, enc_empty.format),
        ];
        let mut mux = Mp4::new(path, &formats, 0).unwrap();

        // Every frame is an IDR slice; only one per second is flagged as a sync sample.
        let frame_dur = TICKS / 30;
        let idr: Arc<[u8]> = Arc::from(H264_IDR);
        for i in 0..30 * i64::from(seconds) {
            mux.write(&Packet {
                track: 0,
                pts: i * frame_dur,
                dts: None,
                duration: frame_dur,
                key: i % 30 == 0,
                data: Arc::clone(&idr),
            })
            .unwrap();
        }

        // Distinct sine tones to tracks 3 (440 Hz), 1 (880 Hz), 2 (1320 Hz).
        // Track 4 intentionally receives ZERO samples.
        let total_frames = 48_000 * seconds as usize;
        let tones = [
            (&mut enc_mix, sine_pcm(440.0, total_frames)),
            (&mut enc_sys, sine_pcm(880.0, total_frames)),
            (&mut enc_mic, sine_pcm(1320.0, total_frames)),
        ];
        for (encoder, pcm) in tones {
            let mut offset = 0usize;
            for chunk in pcm.chunks(1024 * 2) {
                let pts = offset as i64 * TICKS / 48_000;
                for packet in encoder.encode(chunk, pts).unwrap() {
                    mux.write(&packet).unwrap();
                }
                offset += chunk.len() / 2;
            }
            for packet in encoder.finish().unwrap() {
                mux.write(&packet).unwrap();
            }
        }
        mux.finish().unwrap();
    }

    /// Open handles in this process, for leak checks in soak tests.
    #[cfg(feature = "test-support")]
    pub fn process_handle_count() -> u32 {
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let mut count = 0;
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.unwrap();
        count
    }

    pub fn dominant_frequency_hz(path: &Path, stream_id: u32) -> (f64, f64) {
        let source = reader(path, None).unwrap();
        let mut mono = Vec::new();
        let rate;
        unsafe {
            source.SetStreamSelection(ALL_STREAMS, false).unwrap();
            source.SetStreamSelection(stream_id, true).unwrap();
            let native = source.GetNativeMediaType(stream_id, 0).unwrap();
            let (r, channels) = crate::editor::pcm_type(&source, stream_id, &native).unwrap();
            rate = r;
            while let Some((_, sample)) = next_sample(&source, stream_id).unwrap() {
                let bytes = crate::sample_bytes(&sample).unwrap();
                for frame in bytes.chunks_exact(channels as usize * 2) {
                    mono.push(f64::from(i16::from_le_bytes([frame[0], frame[1]])));
                }
            }
        }
        // Skip encoder priming frames at start/end and evaluate middle window via DFT at candidate freqs.
        let start = (mono.len() / 4).min(mono.len());
        let end = (mono.len() * 3 / 4).min(mono.len());
        let window = &mono[start..end];
        let rms = if window.is_empty() {
            0.0
        } else {
            (window.iter().map(|s| s * s).sum::<f64>() / window.len() as f64).sqrt()
        };
        let dft_mag = |freq: f64| -> f64 {
            let (mut re, mut im) = (0.0, 0.0);
            for (i, &x) in window.iter().enumerate() {
                let angle = std::f64::consts::TAU * freq * (i as f64) / f64::from(rate);
                re += x * angle.cos();
                im -= x * angle.sin();
            }
            (re * re + im * im).sqrt() / window.len().max(1) as f64
        };
        let best = [440.0, 880.0, 1320.0]
            .into_iter()
            .max_by(|a, b| dft_mag(*a).total_cmp(&dft_mag(*b)))
            .unwrap();
        (best, rms)
    }
}

/// Decode time relative to the mux start. Reordered frames may decode before it.
fn relative_dts(dts: i64, start: i64) -> u64 {
    dts.saturating_sub(start).max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::test_helpers::*;
    use super::*;

    fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn make_tkhd(version: u8, flags: u32, track_id: u32, alternate_group: u16) -> Vec<u8> {
        let mut payload = if version == 0 {
            vec![0u8; 84]
        } else {
            vec![0u8; 96]
        };
        payload[0] = version;
        let f = flags.to_be_bytes();
        payload[1..4].copy_from_slice(&f[1..4]);
        let (tid_off, alt_off) = tkhd_offsets(version).unwrap();
        payload[tid_off..tid_off + 4].copy_from_slice(&track_id.to_be_bytes());
        payload[alt_off..alt_off + 2].copy_from_slice(&alternate_group.to_be_bytes());
        make_box(b"tkhd", &payload)
    }

    fn make_trak(
        version: u8,
        flags: u32,
        track_id: u32,
        handler: &[u8; 4],
        samples: u32,
    ) -> Vec<u8> {
        let tkhd = make_tkhd(version, flags, track_id, 0);
        let mut hdlr_payload = vec![0u8; 24];
        hdlr_payload[8..12].copy_from_slice(handler);
        let hdlr = make_box(b"hdlr", &hdlr_payload);
        let mut stsz_payload = vec![0u8; 12];
        stsz_payload[8..12].copy_from_slice(&samples.to_be_bytes());
        let stsz = make_box(b"stsz", &stsz_payload);
        let stbl = make_box(b"stbl", &stsz);
        let minf = make_box(b"minf", &stbl);
        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&hdlr);
        mdia_payload.extend_from_slice(&minf);
        let mdia = make_box(b"mdia", &mdia_payload);
        let mut trak_payload = Vec::new();
        trak_payload.extend_from_slice(&tkhd);
        trak_payload.extend_from_slice(&mdia);
        make_box(b"trak", &trak_payload)
    }

    #[test]
    fn decode_time_before_the_mux_start_clamps_to_zero() {
        let start = 5 * crate::TICKS;
        assert_eq!(relative_dts(start - 333_333, start), 0);
        assert_eq!(relative_dts(i64::MIN, start), 0);
        assert_eq!(relative_dts(i64::MIN, i64::MAX), 0);
        assert_eq!(relative_dts(start, start), 0);
        assert_eq!(relative_dts(start + 333_333, start), 333_333);
        assert_eq!(relative_dts(i64::MAX, i64::MIN), i64::MAX as u64);

        let _media = crate::MediaFoundation::start().unwrap();
        let mut encoder = crate::AudioEncoder::new(1, 48_000, 2).unwrap();
        let mut packets = encoder.encode(&[1000; 4096 * 2], start).unwrap();
        packets.extend(encoder.finish().unwrap());
        let path = std::env::temp_dir().join(format!(
            "nexory-early-dts-{}-{}.mp4",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let mut mux = Mp4::new(&path, &[(1, encoder.format.clone())], start).unwrap();
        for (index, mut packet) in packets.into_iter().enumerate() {
            packet.dts = Some(if index == 0 {
                start - 333_333
            } else {
                packet.pts
            });
            mux.write(&packet).unwrap();
        }
        assert!(mux.has_samples(1));
        assert!(mux.finish().unwrap() > 0);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn tkhd_v0_and_v1_byte_offsets_match_iso_14496_12() {
        // With standard 8-byte box header:
        // v0 alternate_group is at box bytes 42..44 (payload 34..36), track_id at 20..24 (payload 12..16).
        // v1 alternate_group is at box bytes 54..56 (payload 46..48), track_id at 28..32 (payload 20..24).
        let mut trak_v0 = make_trak(0, 0x03, 2, b"soun", 10);
        patch_trak_tkhd(&mut trak_v0, 1, false);
        // trak header is 8 bytes, tkhd starts at offset 8 inside trak_v0
        let tkhd_v0 = &trak_v0[8..8 + 92];
        assert_eq!(&tkhd_v0[4..8], b"tkhd");
        assert_eq!(tkhd_v0[8], 0);
        assert_eq!(&tkhd_v0[9..12], &[0x00, 0x00, 0x02]);
        assert_eq!(u32::from_be_bytes(tkhd_v0[20..24].try_into().unwrap()), 2);
        assert_eq!(u16::from_be_bytes(tkhd_v0[42..44].try_into().unwrap()), 1);

        let mut trak_v1 = make_trak(1, 0x02, 3, b"soun", 10);
        patch_trak_tkhd(&mut trak_v1, 1, true);
        let tkhd_v1 = &trak_v1[8..8 + 104];
        assert_eq!(&tkhd_v1[4..8], b"tkhd");
        assert_eq!(tkhd_v1[8], 1);
        assert_eq!(&tkhd_v1[9..12], &[0x00, 0x00, 0x03]);
        assert_eq!(u32::from_be_bytes(tkhd_v1[28..32].try_into().unwrap()), 3);
        assert_eq!(u16::from_be_bytes(tkhd_v1[54..56].try_into().unwrap()), 1);
    }

    #[test]
    fn moov_before_mdat_pads_with_free_box_preserving_mdat_offset() {
        let path = std::env::temp_dir().join(format!(
            "nexory-moov-free-{}-{}.mp4",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let ftyp = make_box(b"ftyp", b"isom\0\0\0\0");
        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&make_trak(0, 0x03, 1, b"vide", 30));
        moov_payload.extend_from_slice(&make_trak(0, 0x03, 2, b"soun", 0));
        moov_payload.extend_from_slice(&make_trak(0, 0x03, 3, b"soun", 45));
        moov_payload.extend_from_slice(&make_trak(1, 0x03, 4, b"soun", 45));
        let moov = make_box(b"moov", &moov_payload);
        let mdat = make_box(b"mdat", b"hello-mdat-payload");
        let mdat_offset = ftyp.len() + moov.len();

        let mut raw = Vec::new();
        raw.extend_from_slice(&ftyp);
        raw.extend_from_slice(&moov);
        raw.extend_from_slice(&mdat);
        fs::write(&path, &raw).unwrap();

        rewrite_mp4_moov_io(&path).unwrap();
        let after = fs::read(&path).unwrap();
        assert_eq!(after.len(), raw.len());
        assert_eq!(&after[mdat_offset..], &mdat[..]);

        let tracks = parse_mp4_tracks(&path).unwrap();
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].handler, *b"vide");
        assert_eq!(tracks[1].track_id, 3);
        assert_eq!(tracks[1].alternate_group, 1);
        assert_eq!(tracks[1].flags & 1, 1);
        assert_eq!(tracks[2].track_id, 4);
        assert_eq!(tracks[2].alternate_group, 1);
        assert_eq!(tracks[2].flags & 1, 0);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn multitrack_mp4_has_forward_order_no_empty_traks_and_decodes_all_audio_streams() {
        let _media = crate::MediaFoundation::start().unwrap();
        let path = std::env::temp_dir().join(format!(
            "nexory-multitrack-{}-{}.mp4",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        write_synthetic_multitrack_mp4(&path, 1);

        // 1. Verify raw ISO BMFF moov boxes.
        let tracks = parse_mp4_tracks(&path).unwrap();
        assert_eq!(
            tracks.len(),
            4,
            "expected 1 video + 3 non-empty audio tracks, got {tracks:?}"
        );
        assert!(tracks.iter().all(|t| t.sample_count > 0));
        assert_eq!(tracks[0].handler, *b"vide");
        assert_eq!(tracks[0].track_id, 1);
        for (i, audio) in tracks[1..].iter().enumerate() {
            assert_eq!(audio.handler, *b"soun");
            assert_eq!(audio.alternate_group, 1);
            assert_eq!(audio.flags & 1, if i == 0 { 1 } else { 0 });
        }

        // 2. Verify IMFSourceReader exposes and decodes ALL 3 audio streams in exact forward moov order
        // (and legacy_reversed = true returns the exact reverse order for pre-fix v0 clips).
        let source = reader(&path, None).unwrap();
        let streams = ordered_audio_streams(&source, false).unwrap();
        let legacy_streams = ordered_audio_streams(&source, true).unwrap();
        drop(source);
        assert_eq!(
            streams.len(),
            3,
            "IMFSourceReader must expose all 3 audio tracks"
        );
        assert_eq!(
            legacy_streams.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            streams.iter().rev().map(|(id, _)| *id).collect::<Vec<_>>()
        );

        let freqs: Vec<(f64, f64)> = streams
            .iter()
            .map(|(stream_id, _)| dominant_frequency_hz(&path, *stream_id))
            .collect();
        assert!(
            freqs.iter().all(|(_, rms)| *rms > 1_000.0),
            "all tracks must have non-zero PCM: {freqs:?}"
        );
        assert_eq!(
            freqs[0].0, 440.0,
            "trak[1] (Combined Mix) must be 440 Hz, got {freqs:?}"
        );
        assert_eq!(
            freqs[1].0, 880.0,
            "trak[2] (System Audio) must be 880 Hz, got {freqs:?}"
        );
        assert_eq!(
            freqs[2].0, 1320.0,
            "trak[3] (Microphone) must be 1320 Hz, got {freqs:?}"
        );

        // 3. Verify media_info reports version 1 and 3 audio tracks.
        let info = media_info(&path).unwrap();
        assert_eq!(info.track_order_version, CURRENT_TRACK_ORDER_VERSION);
        assert_eq!(info.audio_tracks.len(), 3);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn rewrite_moov_payload_rejects_trailing_unparsed_bytes() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&make_trak(0, 0x03, 1, b"vide", 30));
        payload.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

        let err = rewrite_moov_payload(&payload).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn rewrite_mp4_moov_rejects_unpaddable_delta_and_trailing_bytes_before_mdat_without_modifying_file()
     {
        // Case 1: trailing garbage bytes inside moov before mdat rejected by rewrite_mp4_moov_io, file untouched.
        let path_trailing = std::env::temp_dir().join(format!(
            "nexory-moov-trailing-{}-{}.mp4",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let ftyp = make_box(b"ftyp", b"isom\0\0\0\0");
        let mut bad_moov_payload = Vec::new();
        bad_moov_payload.extend_from_slice(&make_trak(0, 0x03, 1, b"vide", 30));
        bad_moov_payload.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);
        let bad_moov = make_box(b"moov", &bad_moov_payload);
        let mdat = make_box(b"mdat", b"untouched-mdat-payload");

        let mut raw_trailing = Vec::new();
        raw_trailing.extend_from_slice(&ftyp);
        raw_trailing.extend_from_slice(&bad_moov);
        raw_trailing.extend_from_slice(&mdat);
        fs::write(&path_trailing, &raw_trailing).unwrap();

        let err = rewrite_mp4_moov_io(&path_trailing).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path_trailing).unwrap(), raw_trailing);
        let _ = fs::remove_file(&path_trailing);

        // Case 2: !moov_is_last with 0 < delta < 8 rejected before any write, file untouched.
        let path_delta = std::env::temp_dir().join(format!(
            "nexory-moov-delta-{}-{}.mp4",
            std::process::id(),
            TEMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let mut valid_moov_payload = Vec::new();
        valid_moov_payload.extend_from_slice(&make_trak(0, 0x03, 1, b"vide", 30));
        let valid_moov = make_box(b"moov", &valid_moov_payload);

        let mut raw_delta = Vec::new();
        raw_delta.extend_from_slice(&ftyp);
        raw_delta.extend_from_slice(&valid_moov);
        raw_delta.extend_from_slice(&mdat);
        fs::write(&path_delta, &raw_delta).unwrap();

        let err = write_rewritten_moov_io(&path_delta, |old| Ok(old[..old.len() - 4].to_vec()))
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path_delta).unwrap(), raw_delta);

        // Case 3: !moov_is_last with rewritten payload growing rejected before any write, file untouched.
        let err = write_rewritten_moov_io(&path_delta, |old| {
            let mut grown = old.to_vec();
            grown.extend_from_slice(&[0u8; 8]);
            Ok(grown)
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path_delta).unwrap(), raw_delta);
        let _ = fs::remove_file(&path_delta);
    }
}
