use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::Result;

use crate::audio::audio_type;
use crate::mp4::{ALL_STREAMS, FIRST_VIDEO, next_sample, ordered_audio_streams, reader};
use crate::{TICKS, sample_bytes};

const PEAK_COUNT: usize = 400;
const MIX_RATE: u32 = 48_000;
/// Five minutes of stereo i32 sums (~110 MiB) stay in RAM; longer exports spill to disk.
const IN_MEMORY_MAX_FRAMES: usize = 5 * 60 * MIX_RATE as usize;
const FILE_BLOCK_FRAMES: usize = 32_768;
const WRITE_FRAMES: usize = 1024;

enum MixStorage {
    /// Interleaved stereo sums, grown only to the furthest frame added.
    Memory(Vec<i32>),
    File {
        file: File,
        // Reused staging for one block of interleaved stereo i32 sums.
        scratch: Vec<u8>,
    },
}

impl MixStorage {
    /// Calls `each` with consecutive `WRITE_FRAMES` chunks of stereo sums covering `length` frames.
    fn read(&mut self, length: u64, mut each: impl FnMut(u64, &[i32]) -> Result<()>) -> Result<()> {
        let mut sums = [0i32; WRITE_FRAMES * 2];
        let (memory, mut file): (&[i32], _) = match self {
            Self::Memory(samples) => (samples, None),
            Self::File { file, .. } => {
                file.rewind().map_err(mix_io)?;
                let stored = file.metadata().map_err(mix_io)?.len() / 8;
                let reader = BufReader::with_capacity(FILE_BLOCK_FRAMES * 8, &*file);
                (&[], Some((reader, stored)))
            }
        };
        for frame in (0..length).step_by(WRITE_FRAMES) {
            let frames = (length - frame).min(WRITE_FRAMES as u64) as usize;
            let sums = &mut sums[..frames * 2];
            let stored = if let Some((reader, stored_frames)) = &mut file {
                let stored = stored_frames.saturating_sub(frame).min(frames as u64) as usize;
                let mut bytes = [0u8; WRITE_FRAMES * 8];
                reader
                    .read_exact(&mut bytes[..stored * 8])
                    .map_err(mix_io)?;
                for (sum, raw) in sums.iter_mut().zip(bytes[..stored * 8].as_chunks::<4>().0) {
                    *sum = i32::from_le_bytes(*raw);
                }
                stored * 2
            } else {
                let start = (frame as usize * 2).min(memory.len());
                let stored = (memory.len() - start).min(frames * 2);
                sums[..stored].copy_from_slice(&memory[start..start + stored]);
                stored
            };
            sums[stored..].fill(0);
            each(frame, sums)?;
        }
        Ok(())
    }
}

struct ExportMix {
    storage: MixStorage,
    spill: PathBuf,
    memory_limit: usize,
    length: u64,
    encoder: crate::AudioEncoder,
}

impl ExportMix {
    fn new(output: &Path, id: u8) -> Result<Self> {
        Self::with_memory_limit(output, id, IN_MEMORY_MAX_FRAMES)
    }

    fn with_memory_limit(output: &Path, id: u8, memory_limit: usize) -> Result<Self> {
        static ID: AtomicU64 = AtomicU64::new(0);
        Ok(Self {
            storage: MixStorage::Memory(Vec::new()),
            spill: output.with_file_name(format!(
                ".nexory-mix-{}-{}.tmp",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            )),
            memory_limit,
            length: 0,
            encoder: crate::AudioEncoder::new(id, MIX_RATE, 2)?,
        })
    }

    /// Moves the in-memory sums to a delete-on-close temp file in one sequential pass.
    fn spill(&mut self) -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;
        let MixStorage::Memory(samples) = &self.storage else {
            return Ok(());
        };
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .open(&self.spill)
            .map_err(mix_io)?;
        let mut scratch = Vec::with_capacity(FILE_BLOCK_FRAMES * 8);
        for block in samples.chunks(FILE_BLOCK_FRAMES * 2) {
            scratch.clear();
            scratch.extend(block.iter().flat_map(|sample| sample.to_le_bytes()));
            file.write_all(&scratch).map_err(mix_io)?;
        }
        self.storage = MixStorage::File { file, scratch };
        Ok(())
    }

    fn add(&mut self, at: i64, samples: &[i16], channels: u32) -> Result<()> {
        if channels == 0 {
            return Ok(());
        }
        let at = u64::try_from(at)
            .map_err(|_| crate::encoder_error("Edited audio mix position is negative"))?;
        let channels = channels as usize;
        let end = at + (samples.len() / channels) as u64;
        self.length = self.length.max(end);
        if samples.iter().all(|&sample| sample == 0) {
            return Ok(());
        }
        if end > self.memory_limit as u64 {
            self.spill()?;
        }
        let mut frames = samples
            .chunks_exact(channels)
            .map(|frame| [frame[0], frame[channels - 1]]);
        match &mut self.storage {
            MixStorage::Memory(sums) => {
                let (start, end) = (at as usize * 2, end as usize * 2);
                if sums.len() < end {
                    // Double like Vec, but never reserve past the in-memory cap.
                    let target =
                        end.max(sums.capacity().saturating_mul(2).min(self.memory_limit * 2));
                    sums.reserve_exact(target - sums.len());
                    sums.resize(end, 0);
                }
                for (frame, stereo) in frames.zip(sums[start..end].as_chunks_mut::<2>().0) {
                    stereo[0] += i32::from(frame[0]);
                    stereo[1] += i32::from(frame[1]);
                }
            }
            MixStorage::File { file, scratch } => {
                let mut position = at * 8;
                while position < end * 8 {
                    let count = ((end * 8 - position) / 8).min(FILE_BLOCK_FRAMES as u64) as usize;
                    scratch.resize(count * 8, 0);
                    file.seek(SeekFrom::Start(position)).map_err(mix_io)?;
                    let mut read = 0;
                    while read < scratch.len() {
                        let n = file.read(&mut scratch[read..]).map_err(mix_io)?;
                        if n == 0 {
                            break;
                        }
                        read += n;
                    }
                    // Frames past the stored end start silent; the scratch may hold an older block.
                    scratch[read..].fill(0);
                    // Scratch drives the zip so no frame is pulled past the block end.
                    for (stereo, frame) in scratch
                        .as_chunks_mut::<4>()
                        .0
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .zip(frames.by_ref())
                    {
                        for (sample, value) in frame.into_iter().zip(stereo) {
                            *value = (i32::from_le_bytes(*value) + i32::from(sample)).to_le_bytes();
                        }
                    }
                    file.seek(SeekFrom::Start(position)).map_err(mix_io)?;
                    file.write_all(scratch).map_err(mix_io)?;
                    position += (count * 8) as u64;
                }
            }
        }
        Ok(())
    }

    fn write(mut self, mux: &mut crate::Mp4, tracks: usize) -> Result<()> {
        let mut pcm = [0i16; WRITE_FRAMES * 2];
        let headroom = (tracks.max(1) as f64).sqrt();
        let encoder = &mut self.encoder;
        self.storage.read(self.length, |frame, sums| {
            for (sample, &sum) in pcm.iter_mut().zip(sums) {
                let value = f64::from(sum) / headroom;
                *sample = (32767.0 * (value / 32767.0).tanh()).round() as i16;
            }
            encoder.encode_pcm_with(
                &pcm[..sums.len()],
                frame as i64 * TICKS / i64::from(MIX_RATE),
                false,
                |packet| mux.write(&packet),
            )?;
            Ok(())
        })?;
        for packet in self.encoder.finish()? {
            mux.write(&packet)?;
        }
        Ok(())
    }
}

fn mix_io(error: std::io::Error) -> windows::core::Error {
    crate::encoder_error(format!("Could not write edited audio mix: {error}"))
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct TimelineEdit {
    pub video: Vec<[f64; 2]>,
    pub audio: Vec<AudioEdit>,
    pub speed: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct AudioEdit {
    pub ranges: Vec<[f64; 2]>,
    pub volume: f64,
    #[serde(default)]
    pub muted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub muted_ranges: Vec<[f64; 2]>,
    pub fade_in: bool,
    pub fade_out: bool,
}

struct AudioRanges {
    kept: Vec<[i64; 2]>,
    muted: Vec<[i64; 2]>,
}

impl TimelineEdit {
    pub fn validate(&self, duration: f64, track_count: usize) -> Result<()> {
        self.normalized(duration, track_count).map(|_| ())
    }

    fn normalized(
        &self,
        duration: f64,
        track_count: usize,
    ) -> Result<(Vec<[i64; 2]>, Vec<AudioRanges>)> {
        use crate::encoder_error;

        if !matches!(self.speed, 0.5 | 1.0 | 1.5 | 2.0) || self.audio.len() != track_count {
            return Err(encoder_error("Invalid timeline tracks or speed"));
        }
        let video = ranges(&self.video, duration)?;
        if video.is_empty() {
            return Err(encoder_error("Keep at least one video segment"));
        }
        let audio = self
            .audio
            .iter()
            .map(|track| {
                if !(0.0..=2.0).contains(&track.volume) {
                    return Err(encoder_error("Invalid audio volume"));
                }
                Ok(AudioRanges {
                    kept: ranges(&track.ranges, duration)?,
                    muted: ranges(&track.muted_ranges, duration)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok((video, audio))
    }
}

fn range_at(ranges: &[[i64; 2]], time: i64) -> Option<&[i64; 2]> {
    ranges
        .get(ranges.partition_point(|range| range[1] <= time))
        .filter(|range| range[0] <= time)
}

fn mix_to_omit(labels: Option<&[String]>, edited: &[bool]) -> Result<Option<usize>> {
    if edited.len() <= 1 || !edited.contains(&true) {
        return Ok(None);
    }
    let mix = labels
        .filter(|labels| labels.len() == edited.len())
        .and_then(|labels| labels.iter().position(|label| label == "Combined Mix"));
    if let Some(mix) = mix {
        if edited[mix] {
            return Err(crate::encoder_error(
                "Edit the individual audio tracks to remove sound from the export. Combined Mix also contains those tracks.",
            ));
        }
        return Ok(Some(mix));
    }
    // A clip recovered without its labels may contain a second copy of the edited audio.
    if labels.is_none_or(|labels| {
        labels.len() != edited.len()
            || labels.iter().any(|label| {
                label
                    .strip_prefix("Audio ")
                    .is_some_and(|number| number.parse::<usize>().is_ok())
            })
    }) {
        return Err(crate::encoder_error(
            "The audio tracks are unidentified. Nexory cannot safely export individual audio edits because another track may contain the same sound.",
        ));
    }
    Ok(None)
}

pub(crate) fn pcm_type(
    source: &IMFSourceReader,
    id: u32,
    native: &IMFMediaType,
) -> Result<(u32, u32)> {
    unsafe {
        let rate = native.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
        let channels = native.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?;
        source.SetCurrentMediaType(id, None, &audio_type(rate, channels, false)?)?;
        Ok((rate, channels))
    }
}

#[cfg(test)]
pub fn waveforms(path: &Path, cancelled: impl Fn() -> bool) -> Result<Vec<Vec<f32>>> {
    waveforms_ordered(path, false, cancelled)
}

pub fn waveforms_ordered(
    path: &Path,
    legacy_reversed: bool,
    cancelled: impl Fn() -> bool,
) -> Result<Vec<Vec<f32>>> {
    let source = reader(path, None)?;
    unsafe {
        let duration = source
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .and_then(|value| {
                windows::Win32::System::Com::StructuredStorage::PropVariantToInt64(&value)
            })
            .unwrap_or_else(|_| {
                crate::media_info(path)
                    .map(|info| (info.duration * TICKS as f64) as i64)
                    .unwrap_or(1)
            })
            .max(1);
        source.SetStreamSelection(ALL_STREAMS, false)?;
        let audio_streams = ordered_audio_streams(&source, legacy_reversed)?;
        if audio_streams.is_empty() {
            return Ok(Vec::new());
        }
        struct StreamState {
            rate: u32,
            channels: usize,
            peaks: Vec<u16>,
        }
        let mut states = Vec::with_capacity(audio_streams.len());
        let mut stream_to_track = [u8::MAX; 256];
        for (track_index, (id, native)) in audio_streams.into_iter().enumerate() {
            if cancelled() {
                return Err(crate::encoder_error("Waveform request cancelled"));
            }
            source.SetStreamSelection(id, true)?;
            let (rate, channels) = pcm_type(&source, id, &native)?;
            if let Some(slot) = stream_to_track.get_mut(id as usize) {
                *slot = track_index as u8;
            }
            states.push(StreamState {
                rate: rate.max(1),
                channels: channels.max(1) as usize,
                peaks: vec![0u16; PEAK_COUNT],
            });
        }
        let mut remaining = states.len();
        let peaks_i128 = PEAK_COUNT as i128;
        let duration_i128 = i128::from(duration);
        while remaining != 0 {
            if cancelled() {
                return Err(crate::encoder_error("Waveform request cancelled"));
            }
            let (stream_id, sample, eof) =
                crate::mp4::read_sample(&source, crate::mp4::ANY_STREAM)?;
            if eof {
                source.SetStreamSelection(stream_id, false)?;
                remaining -= 1;
            }
            let Some(sample) = sample else {
                continue;
            };
            let track_index = stream_to_track
                .get(stream_id as usize)
                .copied()
                .unwrap_or(u8::MAX) as usize;
            let Some(state) = states.get_mut(track_index) else {
                continue;
            };
            let pts = sample.GetSampleTime()?;
            let frame_bytes = state.channels * 2;
            let rate = i128::from(state.rate);
            crate::with_sample_bytes(&sample, |bytes| {
                let frame_count = bytes.len() / frame_bytes;
                if frame_count == 0 {
                    return;
                }
                let start_bucket = (i128::from(pts.max(0)) * peaks_i128 / duration_i128) as usize;
                let end_time = pts + ((frame_count - 1) as i64) * TICKS / i64::from(state.rate);
                let end_bucket =
                    (i128::from(end_time.max(0)) * peaks_i128 / duration_i128) as usize;
                if start_bucket >= PEAK_COUNT {
                    return;
                }
                if start_bucket == end_bucket {
                    let mut peak = state.peaks[start_bucket];
                    for pcm in bytes[..frame_count * frame_bytes].as_chunks::<2>().0 {
                        peak = peak.max(i16::from_le_bytes(*pcm).unsigned_abs());
                    }
                    state.peaks[start_bucket] = peak;
                } else {
                    // Span across buckets using incremental frame boundaries instead of per-sample divisions.
                    let mut frame_idx = 0usize;
                    let max_bucket = end_bucket.min(PEAK_COUNT - 1);
                    for (offset, peak_slot) in state.peaks[start_bucket..=max_bucket]
                        .iter_mut()
                        .enumerate()
                    {
                        let bucket = start_bucket + offset;
                        let next_bucket_time =
                            ((bucket as i128 + 1) * duration_i128 + peaks_i128 - 1) / peaks_i128;
                        let end_idx = if bucket == max_bucket {
                            frame_count
                        } else {
                            let rel_ticks = (next_bucket_time - i128::from(pts)).max(0);
                            let idx = ((rel_ticks * rate + i128::from(TICKS) - 1)
                                / i128::from(TICKS)) as usize;
                            idx.min(frame_count)
                        };
                        if end_idx > frame_idx {
                            let mut peak = *peak_slot;
                            let slice = &bytes[frame_idx * frame_bytes..end_idx * frame_bytes];
                            for pcm in slice.as_chunks::<2>().0 {
                                peak = peak.max(i16::from_le_bytes(*pcm).unsigned_abs());
                            }
                            *peak_slot = peak;
                            frame_idx = end_idx;
                        }
                    }
                }
            })?;
        }
        Ok(states
            .into_iter()
            .map(|state| {
                state
                    .peaks
                    .into_iter()
                    .map(|peak| f32::from(peak) / 32768.0)
                    .collect()
            })
            .collect())
    }
}

pub fn video_keyframes(path: &Path, cancelled: impl Fn() -> bool) -> Result<Vec<i64>> {
    let source = reader(path, None)?;
    unsafe {
        source.SetStreamSelection(ALL_STREAMS, false)?;
        source.SetStreamSelection(FIRST_VIDEO, true)?;
        read_keyframes(&source, cancelled)
    }
}

fn read_keyframes(source: &IMFSourceReader, cancelled: impl Fn() -> bool) -> Result<Vec<i64>> {
    let mut keys = Vec::new();
    while let Some((_, sample)) = next_sample(source, FIRST_VIDEO)? {
        if cancelled() {
            return Err(crate::encoder_error("Preview request cancelled"));
        }
        if unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0 {
            keys.push(unsafe { sample.GetSampleTime()? });
        }
    }
    keys.sort_unstable();
    Ok(keys)
}

fn snap_ranges(keys: &[i64], video: Vec<[i64; 2]>, end: i64) -> Result<Vec<[i64; 2]>> {
    let first = *keys
        .first()
        .ok_or_else(|| crate::encoder_error("No video keyframes"))?;
    let mut segments: Vec<[i64; 2]> = Vec::new();
    for [start, stop] in video {
        let start = keys
            .get(keys.partition_point(|key| *key <= start).saturating_sub(1))
            .copied()
            .unwrap_or(first);
        let stop = keys
            .get(keys.partition_point(|key| *key < stop))
            .copied()
            .unwrap_or(end);
        if stop <= start {
            continue;
        }
        if let Some(last) = segments.last_mut().filter(|last| last[1] >= start) {
            last[1] = last[1].max(stop);
        } else {
            segments.push([start, stop]);
        }
    }
    if segments.is_empty() {
        return Err(crate::encoder_error("No video samples in timeline"));
    }
    Ok(segments)
}

pub fn video_export_ranges(
    keys: &[i64],
    video: &[[f64; 2]],
    duration: f64,
) -> Result<Vec<[f64; 2]>> {
    Ok(snap_ranges(
        keys,
        ranges(video, duration)?,
        (duration * TICKS as f64) as i64,
    )?
    .into_iter()
    .map(|range| range.map(|ticks| ticks as f64 / TICKS as f64))
    .collect())
}

fn pcm_offset(ticks: i64, rate: u32) -> i64 {
    let scaled = i128::from(ticks) * i128::from(rate);
    let ticks = i128::from(TICKS);
    ((scaled + scaled.signum() * (ticks / 2)) / ticks) as i64
}

struct ExportLowPass {
    sections: [(f64, f64, f64); 3],
    channels: Vec<[[f64; 2]; 3]>,
}

impl ExportLowPass {
    fn new(source_rate: u32, rate: u32, speed: f64, channels: usize) -> Self {
        let (sin, cos) = (std::f64::consts::TAU
            * (0.42 * f64::from(rate.min(source_rate)) / speed)
            / f64::from(source_rate))
        .sin_cos();
        // Sixth-order Butterworth, implemented as three biquads.
        let sections = [
            0.517_638_090_205,
            std::f64::consts::FRAC_1_SQRT_2,
            1.931_851_652_578,
        ]
        .map(|q| {
            let alpha = sin / (2.0 * q);
            let scale = (1.0 + alpha).recip();
            (
                (1.0 - cos) * 0.5 * scale,
                -2.0 * cos * scale,
                (1.0 - alpha) * scale,
            )
        });
        Self {
            sections,
            channels: vec![[[0.0; 2]; 3]; channels],
        }
    }

    fn apply(&mut self, bytes: &mut [u8], contiguous: bool) {
        if !contiguous {
            self.channels.fill([[0.0; 2]; 3]);
        }
        for frame in bytes.chunks_exact_mut(self.channels.len() * 2) {
            for (sample, states) in frame
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(&mut self.channels)
            {
                let mut level = f64::from(i16::from_le_bytes(*sample));
                for (&(gain, a1, a2), state) in self.sections.iter().zip(states) {
                    let input = gain * level;
                    level = input + state[0];
                    state[0] = state[1] + 2.0 * input - a1 * level;
                    state[1] = input - a2 * level;
                }
                *sample = (level.round() as i16).to_le_bytes();
            }
        }
    }
}

fn interpolate_pcm_frame(
    bytes: &[u8],
    adjacent: Option<&[u8]>,
    frame: &mut [i16],
    index: usize,
    fraction: f64,
    level: f64,
) {
    let frame_bytes = frame.len() * 2;
    let left = index * frame_bytes;
    let a_frame = &bytes[left..left + frame_bytes];
    let b_frame = bytes
        .get(left + frame_bytes..left + 2 * frame_bytes)
        .or(adjacent)
        .unwrap_or(a_frame);
    for (channel, sample) in frame.iter_mut().enumerate() {
        let offset = channel * 2;
        let read = |frame: &[u8]| f64::from(i16::from_le_bytes([frame[offset], frame[offset + 1]]));
        let a = read(a_frame);
        let b = read(b_frame);
        *sample = ((a + fraction * (b - a)) * level)
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
    }
}

pub fn export_timeline(
    input: &Path,
    output: &Path,
    edit: &TimelineEdit,
    replace: bool,
    labels: Option<&[String]>,
    legacy_reversed: bool,
) -> Result<crate::VideoMetadata> {
    use crate::{AudioEncoder, Format, Mp4, encoder_error};
    use windows::core::GUID;

    let mut info = crate::media_info(input)?;
    let (video, audio_ranges) = edit.normalized(info.duration, info.audio_tracks.len())?;
    let full = |ranges: &[[i64; 2]]| ranges == [[0, (info.duration * TICKS as f64) as i64]];
    let edited: Vec<bool> = edit
        .audio
        .iter()
        .zip(&audio_ranges)
        .map(|(track, ranges)| {
            !full(&ranges.kept)
                || !ranges.muted.is_empty()
                || track.volume != 1.0
                || track.muted
                || track.fade_in
                || track.fade_out
        })
        .collect();
    let omit_mix = mix_to_omit(labels, &edited)?;
    let track_labels = labels
        .filter(|labels| labels.len() == info.audio_tracks.len())
        .unwrap_or(&info.audio_tracks);
    let changed: Vec<bool> = edited
        .iter()
        .map(|edited| *edited || edit.speed != 1.0)
        .collect();
    // Half-speed units keep timestamp scaling consistent across audio and video.
    let speed = (edit.speed * 2.0) as i64;
    let scaled = |time: i64| time.saturating_mul(2) / speed;
    let source = reader(input, None)?;
    unsafe {
        source.SetStreamSelection(ALL_STREAMS, false)?;
        source.SetStreamSelection(FIRST_VIDEO, true)?;
        let video_type = source.GetNativeMediaType(FIRST_VIDEO, 0)?;
        let subtype = video_type.GetGUID(&MF_MT_SUBTYPE)?;
        if ![MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_AV1].contains(&subtype) {
            return Err(encoder_error("Unsupported video codec for stream copy"));
        }

        let segments = snap_ranges(
            &read_keyframes(&source, || false)?,
            video,
            (info.duration * TICKS as f64) as i64,
        )?;

        let mut video_stream = None;
        for id in 0..=u8::MAX {
            let Ok(native) = source.GetNativeMediaType(u32::from(id), 0) else {
                break;
            };
            if native.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Video {
                video_stream = Some((id, native));
                break;
            }
        }
        let (video_id, video_native) =
            video_stream.ok_or_else(|| encoder_error("Video track is missing"))?;

        let mut ordered_audio: Vec<(usize, u8, IMFMediaType)> =
            ordered_audio_streams(&source, legacy_reversed)?
                .into_iter()
                .enumerate()
                .map(|(index, (id, native))| (index, id as u8, native))
                .collect();
        if ordered_audio.len() != info.audio_tracks.len() {
            return Err(encoder_error(
                "Audio stream count changed while reading clip",
            ));
        }
        // Place Combined Mix first among audio tracks so it always lands at trak[1].
        let mix_pos = omit_mix.or_else(|| {
            track_labels
                .iter()
                .position(|label| label == "Combined Mix")
        });
        if let Some(pos) = mix_pos
            && let Some(found) = ordered_audio.iter().position(|(index, ..)| *index == pos)
            && found > 0
        {
            let mix_entry = ordered_audio.remove(found);
            ordered_audio.insert(0, mix_entry);
        }

        let mut tracks = Vec::new();
        let mut types = Vec::with_capacity(1 + ordered_audio.len());
        types.push((video_id, video_native));
        let mut mix: Option<(u8, ExportMix)> = None;
        for (index, id, native) in ordered_audio {
            if omit_mix == Some(index) {
                let output_mix = ExportMix::new(output, id)?;
                let ty = audio_type(MIX_RATE, 2, true)?;
                if let Format::Audio(format) = &output_mix.encoder.format {
                    ty.SetBlob(&MF_MT_USER_DATA, &format.header)?;
                }
                types.push((id, ty));
                mix = Some((id, output_mix));
                continue;
            }
            let source_rate = native.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
            let rate = if omit_mix.is_some() {
                MIX_RATE
            } else {
                source_rate
            };
            let channels = native.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?;
            let encoder = (changed[index] || omit_mix.is_some())
                .then(|| AudioEncoder::new(id, rate, channels))
                .transpose()?;
            let output_type = if let Some(encoder) = &encoder {
                let ty = audio_type(rate, channels, true)?;
                if let Format::Audio(format) = &encoder.format {
                    ty.SetBlob(&MF_MT_USER_DATA, &format.header)?;
                }
                ty
            } else {
                native
            };
            types.push((id, output_type));
            tracks.push((index, id, source_rate, rate, channels, encoder));
        }
        let mut mux = Mp4::with_types(output, &types, 0, replace)?;

        let mut output_at = 0;
        for [start, stop] in &segments {
            source.SetCurrentPosition(&GUID::zeroed(), &(*start).into())?;
            let mut wrote = false;
            while let Some((_, sample)) = next_sample(&source, FIRST_VIDEO)? {
                let raw_pts = sample.GetSampleTime()?;
                let key = sample
                    .GetUINT32(&MFSampleExtension_CleanPoint)
                    .unwrap_or_default()
                    != 0;
                if raw_pts < *start || (!wrote && !key) {
                    continue;
                }
                if raw_pts >= *stop {
                    break;
                }
                let raw_dts = sample
                    .GetUINT64(&MFSampleExtension_DecodeTimestamp)
                    .ok()
                    .map(|time| time as i64);
                let raw_duration = sample.GetSampleDuration().unwrap_or_default();
                let pts = output_at + scaled(raw_pts - start);
                let dts = raw_dts.map(|dts| (output_at + scaled(dts - start)).max(0));
                let duration = scaled(raw_duration).min(output_at + scaled(stop - start) - pts);
                crate::with_sample_bytes(&sample, |data| {
                    mux.write_borrowed(video_id, pts, dts, duration, key, data)
                })??;
                wrote = true;
            }
            if !wrote {
                return Err(encoder_error("Could not read a video segment"));
            }
            output_at += scaled(stop - start);
        }
        drop(source);

        let mut output_labels = Vec::new();
        let mix_tracks = tracks
            .iter()
            .filter(|(index, ..)| !edit.audio[*index].muted && edit.audio[*index].volume > 0.0)
            .count();
        for (index, id, source_rate, rate, channels, mut encoder) in tracks {
            let source = reader(input, None)?;
            source.SetStreamSelection(ALL_STREAMS, false)?;
            source.SetStreamSelection(u32::from(id), true)?;
            let mut output_at = 0;
            if let Some(encoder) = &mut encoder {
                let native = source.GetNativeMediaType(u32::from(id), 0)?;
                pcm_type(&source, u32::from(id), &native)?;
                let track = &edit.audio[index];
                let gain = if track.muted { 0.0 } else { track.volume };
                let mut frames_written = 0;
                let mut pending = Vec::with_capacity(channels as usize * 1024);
                let mut emit = |frame: &[i16]| -> Result<()> {
                    pending.extend_from_slice(frame);
                    if pending.len() >= channels as usize * 1024 {
                        if let Some((_, mix)) = &mut mix {
                            mix.add(frames_written, &pending, channels)?;
                        }
                        let pts = frames_written * TICKS / i64::from(rate);
                        encoder
                            .encode_pcm_with(&pending, pts, false, |packet| mux.write(&packet))?;
                        frames_written += (pending.len() / channels as usize) as i64;
                        pending.clear();
                    }
                    Ok(())
                };
                let mut frame = vec![0; channels as usize];
                let mut low_pass = (edit.speed > 1.0)
                    .then(|| ExportLowPass::new(source_rate, rate, edit.speed, channels as usize));
                let source_step = i64::from(source_rate) * speed;
                let output_step = 2 * i64::from(rate);
                for [start, stop] in &segments {
                    source.SetCurrentPosition(&GUID::zeroed(), &(*start).into())?;
                    let mut next = 0;
                    let total = (output_at + scaled(stop - start)) * i64::from(rate) / TICKS
                        - output_at * i64::from(rate) / TICKS;
                    if gain != 0.0 && total > 0 {
                        let frame_bytes = channels as usize * 2;
                        let mut previous_end = None;
                        let mut read = || -> Result<Option<_>> {
                            while let Some((_, sample)) = next_sample(&source, u32::from(id))? {
                                let pts = sample.GetSampleTime()?;
                                if pts >= *stop {
                                    break;
                                }
                                let mut bytes = sample_bytes(&sample)?;
                                let input_frames = bytes.len() / frame_bytes;
                                if input_frames == 0 {
                                    continue;
                                }
                                let offset = pcm_offset(pts - start, source_rate);
                                if let Some(filter) = &mut low_pass {
                                    filter.apply(
                                        std::sync::Arc::make_mut(&mut bytes),
                                        previous_end == Some(offset),
                                    );
                                }
                                previous_end = Some(offset + input_frames as i64);
                                return Ok(Some((offset, input_frames, bytes)));
                            }
                            Ok(None)
                        };
                        let mut current = read()?;
                        while let Some((offset, input_frames, bytes)) = current {
                            let end = offset + input_frames as i64;
                            current = read()?;
                            let adjacent = current
                                .as_ref()
                                .filter(|(offset, _, _)| *offset == end)
                                .map(|(_, _, bytes)| &bytes[..frame_bytes]);
                            let end_frame = end.max(0);
                            let limit = ((end_frame * output_step + source_step - 1) / source_step)
                                .min(total);
                            while next < limit {
                                let source_position = next * source_step;
                                let source_frame = source_position / output_step - offset;
                                let time = start + next * speed * TICKS / output_step;
                                let ranges = &audio_ranges[index];
                                let range = range_at(&ranges.kept, time);
                                let level = match range {
                                    Some([lo, hi])
                                        if range_at(&ranges.muted, time).is_none()
                                            && source_frame >= 0
                                            && source_frame < input_frames as i64 =>
                                    {
                                        let fade = (TICKS / 2).min((hi - lo) / 2).max(1);
                                        let attack = if track.fade_in {
                                            ((time - lo) as f64 / fade as f64).min(1.0)
                                        } else {
                                            1.0
                                        };
                                        let release = if track.fade_out {
                                            ((hi - time) as f64 / fade as f64).min(1.0)
                                        } else {
                                            1.0
                                        };
                                        gain * attack * release
                                    }
                                    _ => 0.0,
                                };
                                frame.fill(0);
                                if level > 0.0 {
                                    let fraction =
                                        (source_position % output_step) as f64 / output_step as f64;
                                    interpolate_pcm_frame(
                                        &bytes,
                                        adjacent,
                                        &mut frame,
                                        source_frame as usize,
                                        fraction,
                                        level,
                                    );
                                }
                                emit(&frame)?;
                                next += 1;
                            }
                            if next >= total {
                                break;
                            }
                        }
                    }
                    frame.fill(0);
                    while next < total {
                        emit(&frame)?;
                        next += 1;
                    }
                    output_at += scaled(stop - start);
                }
                if !pending.is_empty() {
                    if let Some((_, mix)) = &mut mix {
                        mix.add(frames_written, &pending, channels)?;
                    }
                    encoder.encode_pcm_with(
                        &pending,
                        frames_written * TICKS / i64::from(rate),
                        false,
                        |packet| mux.write(&packet),
                    )?;
                }
                for packet in encoder.finish()? {
                    mux.write(&packet)?;
                }
            } else {
                for [start, stop] in &segments {
                    source.SetCurrentPosition(&GUID::zeroed(), &(*start).into())?;
                    while let Some((_, sample)) = next_sample(&source, u32::from(id))? {
                        let raw_pts = sample.GetSampleTime()?;
                        if raw_pts < *start {
                            continue;
                        }
                        if raw_pts >= *stop {
                            break;
                        }
                        let duration = sample.GetSampleDuration().unwrap_or_default();
                        let key = sample
                            .GetUINT32(&MFSampleExtension_CleanPoint)
                            .unwrap_or_default()
                            != 0;
                        let pts = raw_pts + output_at - start;
                        crate::with_sample_bytes(&sample, |data| {
                            mux.write_borrowed(id, pts, None, duration, key, data)
                        })??;
                    }
                    output_at += stop - start;
                }
            }
            if mux.has_samples(id) {
                output_labels.push(track_labels[index].clone());
            }
        }
        if let Some((mix_id, mix)) = mix {
            mix.write(&mut mux, mix_tracks)?;
            if mux.has_samples(mix_id) {
                output_labels.insert(0, "Combined Mix".into());
            }
        }
        info.audio_tracks = output_labels;
        info.duration = mux.finish()? as f64 / TICKS as f64;
        info.track_order_version = crate::CURRENT_TRACK_ORDER_VERSION;
    }
    Ok(info)
}

pub fn validate_video_ranges(input: &[[f64; 2]], duration: f64) -> Result<()> {
    ranges(input, duration).map(|_| ())
}

fn ranges(input: &[[f64; 2]], duration: f64) -> Result<Vec<[i64; 2]>> {
    use crate::encoder_error;
    if input.len() > 512 {
        return Err(encoder_error("Too many timeline segments"));
    }
    let mut result: Vec<[i64; 2]> = Vec::new();
    for &[start, end] in input {
        if !start.is_finite()
            || !end.is_finite()
            || start < 0.0
            || end <= start
            || end > duration + 0.05
        {
            return Err(encoder_error("Invalid timeline segment"));
        }
        let start = (start * TICKS as f64) as i64;
        let end = (end.min(duration) * TICKS as f64) as i64;
        if end <= start {
            return Err(encoder_error("Empty timeline segment"));
        }
        match result.last_mut() {
            Some(last) if last[1] > start => {
                return Err(encoder_error("Timeline segments overlap"));
            }
            Some(last) if last[1] == start => last[1] = end,
            _ => result.push([start, end]),
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_interpolates_across_contiguous_decoded_buffers() {
        let bytes = [0i16, 100, 400, -300]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>();
        let mut frame = [0, 0];
        interpolate_pcm_frame(&bytes, None, &mut frame, 0, 0.25, 0.5);
        assert_eq!(frame, [50, 0]);
        let adjacent = [800i16, 100]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>();
        interpolate_pcm_frame(&bytes, Some(&adjacent), &mut frame, 1, 0.75, 1.0);
        assert_eq!(frame, [700, 0]);
        interpolate_pcm_frame(&bytes, None, &mut frame, 1, 0.75, 1.0);
        assert_eq!(frame, [400, -300]);
    }

    #[test]
    fn decoded_audio_offsets_round_symmetrically() {
        assert_eq!(pcm_offset(213_333, 48_000), 1024);
        assert_eq!(pcm_offset(-213_333, 48_000), -1024);
    }

    #[test]
    fn double_speed_filter_suppresses_aliases_across_decoded_buffers() {
        let measure = |frequency: f64| {
            let mut filter = ExportLowPass::new(48_000, 48_000, 2.0, 1);
            let mut pcm: Vec<_> = (0..2048)
                .flat_map(|frame| {
                    let phase = std::f64::consts::TAU * frequency * f64::from(frame) / 48_000.0;
                    ((phase.sin() * 10_000.0) as i16).to_le_bytes()
                })
                .collect();
            let (head, tail) = pcm.split_at_mut(2048);
            filter.apply(head, false);
            filter.apply(tail, true);
            (tail
                .as_chunks::<2>()
                .0
                .iter()
                .step_by(2)
                .map(|bytes| f64::from(i16::from_le_bytes(*bytes)).powi(2))
                .sum::<f64>()
                / 512.0)
                .sqrt()
        };
        assert!(measure(1_000.0) > 6_500.0);
        assert!(measure(18_000.0) < 100.0);
    }

    #[test]
    fn silent_mix_skips_staging_io_and_writes_audio_for_the_full_length() {
        let _media = crate::MediaFoundation::start().unwrap();
        let path =
            std::env::temp_dir().join(format!("nexory-silent-mix-{}.mp4", std::process::id()));
        let mut mix = ExportMix::new(&path, 0).unwrap();
        mix.add(0, &[0; 2048], 2).unwrap();
        mix.add(47_000, &[0; 2000], 2).unwrap();
        assert_eq!(mix.length, 48_000);
        assert!(matches!(&mix.storage, MixStorage::Memory(sums) if sums.is_empty()));
        let mut mux = crate::Mp4::new(&path, &[(0, mix.encoder.format.clone())], 0).unwrap();
        mix.write(&mut mux, 0).unwrap();
        assert!(mux.has_samples(0));
        assert!((mux.finish().unwrap() - TICKS).abs() < TICKS / 20);
        std::fs::remove_file(path).unwrap();
    }

    fn mixed_sums(mix: &mut ExportMix) -> Vec<i32> {
        let mut all = Vec::new();
        mix.storage
            .read(mix.length, |frame, sums| {
                assert_eq!(frame as usize * 2, all.len());
                all.extend_from_slice(sums);
                Ok(())
            })
            .unwrap();
        all
    }

    /// Adds overlapping lanes, the last one crossing a file block boundary.
    fn accumulate(mix: &mut ExportMix) {
        let stereo = |frames: usize, value: i16| -> Vec<i16> {
            (0..frames)
                .flat_map(|frame| [value + (frame % 7) as i16, -value])
                .collect()
        };
        mix.add(0, &stereo(4096, 100), 2).unwrap();
        mix.add(0, &stereo(10_000, 7), 2).unwrap();
        mix.add(5, &vec![3; 20_000], 1).unwrap();
        mix.add(0, &[1; 3], 0).unwrap();
        assert!(mix.add(-1, &[1, 1], 2).is_err());
        mix.add(30_000, &stereo(FILE_BLOCK_FRAMES + 10, 2), 2)
            .unwrap();
    }

    fn expected(frame: usize) -> (i32, i32) {
        let lane = |start: usize, frames: usize, value: i32| {
            if (start..start + frames).contains(&frame) {
                (value + ((frame - start) % 7) as i32, -value)
            } else {
                (0, 0)
            }
        };
        let (a, b) = (lane(0, 4096, 100), lane(0, 10_000, 7));
        let c = lane(30_000, FILE_BLOCK_FRAMES + 10, 2);
        let mono = if (5..20_005).contains(&frame) { 3 } else { 0 };
        (a.0 + b.0 + c.0 + mono, a.1 + b.1 + c.1 + mono)
    }

    #[test]
    fn mix_accumulates_lanes_in_memory_and_after_spilling_to_disk() {
        let _media = crate::MediaFoundation::start().unwrap();
        let path = std::env::temp_dir().join(format!("nexory-mix-{}.mp4", std::process::id()));
        let mut memory = ExportMix::new(&path, 0).unwrap();
        accumulate(&mut memory);
        assert!(matches!(memory.storage, MixStorage::Memory(_)));
        assert!(!memory.spill.exists());
        // Spills on the second lane, then accumulates across 256 KiB file blocks.
        let mut spilled = ExportMix::with_memory_limit(&path, 0, 6_000).unwrap();
        accumulate(&mut spilled);
        assert!(matches!(spilled.storage, MixStorage::File { .. }));
        let length = 30_000 + FILE_BLOCK_FRAMES + 10;
        assert_eq!(
            (memory.length, spilled.length),
            (length as u64, length as u64)
        );

        let sums = mixed_sums(&mut memory);
        assert_eq!(sums, mixed_sums(&mut spilled));
        assert_eq!(sums.len(), length * 2);
        for (frame, pair) in sums.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!((pair[0], pair[1]), expected(frame), "{frame}");
        }
        let spill = spilled.spill.clone();
        drop(spilled);
        assert!(!spill.exists());
    }

    #[test]
    fn export_preview_reports_a_cut_lost_to_keyframe_snapping() {
        let keys = [0, 2 * TICKS, 4 * TICKS, 6 * TICKS];
        assert_eq!(
            video_export_ranges(&keys, &[[0.0, 3.0], [3.5, 8.0]], 8.0).unwrap(),
            [[0.0, 8.0]]
        );
        assert_eq!(
            video_export_ranges(&keys, &[[0.0, 2.0], [4.0, 8.0]], 8.0).unwrap(),
            [[0.0, 2.0], [4.0, 8.0]]
        );
    }

    #[test]
    fn edited_audio_never_keeps_a_stale_or_unidentified_mix() {
        let labels = [
            "Combined Mix".into(),
            "System Audio".into(),
            "Microphone".into(),
        ];
        assert_eq!(
            mix_to_omit(Some(&labels), &[false, false, true]).unwrap(),
            Some(0)
        );
        assert_eq!(
            mix_to_omit(Some(&labels), &[false, false, false]).unwrap(),
            None
        );
        assert!(mix_to_omit(Some(&labels), &[true, false, false]).is_err());
        assert!(mix_to_omit(None, &[false, true]).is_err());
        assert_eq!(mix_to_omit(None, &[true]).unwrap(), None);
    }

    #[test]
    fn muting_microphone_removes_it_from_every_exported_track() {
        use crate::mp4::{ordered_audio_streams, reader, test_helpers::*};
        let _media = crate::MediaFoundation::start().unwrap();
        let id = std::process::id();
        // NEXORY_MIX_FIXTURE overrides the synthetic 440/880/1320 Hz fixture with a real capture.
        let fixture = std::env::var_os("NEXORY_MIX_FIXTURE").map(std::path::PathBuf::from);
        let synthetic = std::env::temp_dir().join(format!("nexory-muted-in-{id}.mp4"));
        let input = fixture.clone().unwrap_or_else(|| {
            write_synthetic_multitrack_mp4(&synthetic, 1);
            synthetic.clone()
        });
        let target = std::env::temp_dir().join(format!("nexory-muted-{id}.mp4"));
        let duration = crate::media_info(&input).unwrap().duration;
        let labels = [
            "Combined Mix".into(),
            "System Audio".into(),
            "Microphone".into(),
        ];
        let source = waveforms(&input, || false).unwrap();
        assert_eq!(source.len(), 3);
        assert!(source[2].iter().any(|peak| *peak > 0.01));
        let lane = |muted| AudioEdit {
            ranges: vec![[0.0, duration]],
            volume: 1.0,
            muted: false,
            muted_ranges: if muted {
                vec![[0.0, duration]]
            } else {
                Vec::new()
            },
            fade_in: false,
            fade_out: false,
        };
        let edit = TimelineEdit {
            video: vec![[0.0, duration]],
            audio: vec![lane(false), lane(false), lane(true)],
            speed: 1.0,
        };
        let info = export_timeline(&input, &target, &edit, false, Some(&labels), false).unwrap();
        let output = waveforms(&target, || false).unwrap();
        let mix = (fixture.is_none()).then(|| {
            let streams = ordered_audio_streams(&reader(&target, None).unwrap(), false).unwrap();
            dominant_frequency_hz(&target, streams[0].0)
        });
        std::fs::remove_file(target).unwrap();
        if fixture.is_none() {
            std::fs::remove_file(synthetic).unwrap();
        }
        assert_eq!(
            info.audio_tracks,
            ["Combined Mix", "System Audio", "Microphone"]
        );
        assert_eq!(output.len(), 3);
        assert!(output[0].iter().any(|peak| *peak > 0.01));
        assert!(output[1].iter().any(|peak| *peak > 0.01));
        assert!(output[2].iter().all(|peak| *peak == 0.0));
        if let Some((mix_freq, mix_rms)) = mix {
            assert!(mix_rms > 1_000.0);
            assert_eq!(
                mix_freq, 880.0,
                "Combined Mix must be rebuilt from System Audio alone, without the 1320 Hz microphone"
            );
        }
    }

    #[test]
    fn synthetic_multitrack_waveforms_export_and_trim_preserve_order_and_strip_empty_traks() {
        use crate::mp4::{parse_mp4_tracks, test_helpers::*};
        let _media = crate::MediaFoundation::start().unwrap();
        let id = std::process::id();
        let input = std::env::temp_dir().join(format!("nexory-e2e-in-{id}.mp4"));
        let exported = std::env::temp_dir().join(format!("nexory-e2e-export-{id}.mp4"));
        let trimmed = std::env::temp_dir().join(format!("nexory-e2e-trim-{id}.mp4"));
        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&exported);
        let _ = std::fs::remove_file(&trimmed);

        write_synthetic_multitrack_mp4(&input, 1);

        let labels = [
            "Combined Mix".into(),
            "System Audio".into(),
            "Microphone".into(),
        ];

        // 1. Waveforms must return 3 non-empty tracks in forward order.
        let source_peaks = waveforms(&input, || false).unwrap();
        assert_eq!(source_peaks.len(), 3);
        for (i, peaks) in source_peaks.iter().enumerate() {
            assert!(
                peaks.iter().any(|p| *p > 0.1),
                "source waveform track {i} was silent"
            );
        }

        // 2. Export muting track 1 (System Audio = 880 Hz): Combined Mix is rebuilt from Microphone (1320 Hz) only.
        let info_in = crate::media_info(&input).unwrap();
        let lane = |muted| AudioEdit {
            ranges: vec![[0.0, info_in.duration]],
            volume: 1.0,
            muted,
            muted_ranges: Vec::new(),
            fade_in: false,
            fade_out: false,
        };
        let edit = TimelineEdit {
            video: vec![[0.0, info_in.duration]],
            audio: vec![lane(false), lane(true), lane(false)],
            speed: 1.0,
        };
        let export_info =
            export_timeline(&input, &exported, &edit, false, Some(&labels), false).unwrap();
        assert_eq!(
            export_info.track_order_version,
            crate::CURRENT_TRACK_ORDER_VERSION
        );
        assert_eq!(
            export_info.audio_tracks,
            ["Combined Mix", "System Audio", "Microphone"]
        );

        let export_tracks = parse_mp4_tracks(&exported).unwrap();
        assert_eq!(export_tracks.len(), 4);
        assert!(export_tracks.iter().all(|t| t.sample_count > 0));
        assert_eq!(export_tracks[0].handler, *b"vide");
        assert_eq!(export_tracks[1].handler, *b"soun");
        assert_eq!(export_tracks[1].alternate_group, 1);
        assert_eq!(export_tracks[1].flags & 1, 1);
        assert_eq!(export_tracks[2].alternate_group, 1);
        assert_eq!(export_tracks[2].flags & 1, 0);
        assert_eq!(export_tracks[3].alternate_group, 1);
        assert_eq!(export_tracks[3].flags & 1, 0);

        let export_peaks = waveforms(&exported, || false).unwrap();
        assert_eq!(export_peaks.len(), 3);
        assert!(export_peaks[0].iter().any(|p| *p > 0.1));
        assert!(export_peaks[1].iter().all(|p| *p == 0.0));
        assert!(export_peaks[2].iter().any(|p| *p > 0.1));

        let export_reader = reader(&exported, None).unwrap();
        let export_streams = ordered_audio_streams(&export_reader, false).unwrap();
        drop(export_reader);
        let (mix_freq, mix_rms) = dominant_frequency_hz(&exported, export_streams[0].0);
        assert!(mix_rms > 1_000.0);
        assert_eq!(
            mix_freq, 1320.0,
            "rebuilt Combined Mix should contain only 1320 Hz Microphone after muting 880 Hz System Audio"
        );

        // 3. Stream-copy trim preserves forward order, drops 0-sample tracks, and sets version 1.
        let trim_info = crate::trim(
            &input,
            &trimmed,
            0.0,
            info_in.duration,
            false,
            Some(&labels),
            false,
        )
        .unwrap();
        assert_eq!(
            trim_info.track_order_version,
            crate::CURRENT_TRACK_ORDER_VERSION
        );
        assert_eq!(
            trim_info.audio_tracks,
            ["Combined Mix", "System Audio", "Microphone"]
        );
        let trim_tracks = parse_mp4_tracks(&trimmed).unwrap();
        assert_eq!(trim_tracks.len(), 4);
        assert!(trim_tracks.iter().all(|t| t.sample_count > 0));
        assert_eq!(trim_tracks[1].alternate_group, 1);
        assert_eq!(trim_tracks[1].flags & 1, 1);

        let _ = std::fs::remove_file(&input);
        let _ = std::fs::remove_file(&exported);
        let _ = std::fs::remove_file(&trimmed);
    }
}
