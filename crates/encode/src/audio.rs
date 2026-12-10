use windows::Win32::Media::MediaFoundation::*;
use windows::core::Result;

use crate::video::take_activations;
use crate::{
    AudioInfo, EncoderActivation, Format, InputSamplePool, OutputSamplePool, Packet, TICKS, blob,
    encoded_packet, encoder_error,
};

pub struct AudioEncoder {
    transform: IMFTransform,
    track: u8,
    rate: u32,
    channels: u32,
    pub format: Format,
    clock: AudioClock,
    input_pool: InputSamplePool,
    output_pool: OutputSamplePool,
    _activation: EncoderActivation,
}

/// Sustained QPC offset beyond which the sample clock starts slewing (10 ms).
const DRIFT_SLEW_THRESHOLD: i64 = TICKS / 100;

#[derive(Clone, Copy, Default)]
struct AudioClock {
    anchor_pts: Option<i64>,
    total_frames: i128,
}

impl AudioClock {
    fn advance(
        &mut self,
        frames: usize,
        qpc: i64,
        rate: u32,
        discontinuous: bool,
    ) -> Result<(i64, i64)> {
        let ticks = |frames: i128| frames * i128::from(TICKS) / i128::from(rate);
        let elapsed = ticks(self.total_frames);
        let expected = self.anchor_pts.map(|anchor| i128::from(anchor) + elapsed);
        let qpc = i128::from(qpc);
        let out_of_range = |_| encoder_error("Audio timestamp exceeds Media Foundation range");
        // Endpoint timestamps share QPC with WGC. Ignore sub-buffer jitter.
        let pts = if let Some(expected) =
            expected.filter(|pts| !discontinuous && (qpc - pts).abs() < i128::from(TICKS / 20))
        {
            // Slew one sample per buffer toward QPC so crystal skew never builds to a re-anchor jump.
            let error = qpc - expected;
            if error.abs() > i128::from(DRIFT_SLEW_THRESHOLD) {
                let step = error.signum() * ticks(1).max(1);
                self.anchor_pts = self.anchor_pts.map(|anchor| anchor + step as i64);
                expected + step
            } else {
                expected
            }
        } else {
            let pts = if discontinuous {
                qpc.max(expected.unwrap_or(qpc))
            } else {
                qpc
            };
            self.anchor_pts = Some(i64::try_from(pts).map_err(out_of_range)?);
            self.total_frames = 0;
            pts
        };
        let end_frames = self.total_frames + frames as i128;
        let duration = ticks(end_frames) - ticks(self.total_frames);
        let pts = i64::try_from(pts).map_err(out_of_range)?;
        let duration = i64::try_from(duration).map_err(out_of_range)?;
        self.total_frames = end_frames;
        Ok((pts, duration))
    }
}

impl AudioEncoder {
    pub fn new(track: u8, rate: u32, channels: u32) -> Result<Self> {
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_PCM,
            };
            let output = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_AAC,
            };
            let mut list = std::ptr::null_mut();
            let mut count = 0;
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut list,
                &mut count,
            )?;
            let activation = EncoderActivation(
                take_activations(list, count)
                    .into_iter()
                    .next()
                    .ok_or_else(|| encoder_error("Windows AAC encoder unavailable"))?,
            );
            let transform: IMFTransform = activation.0.ActivateObject()?;
            let input = audio_type(rate, channels, false)?;
            transform.SetInputType(0, &input, 0)?;
            let output = audio_type(rate, channels, true)?;
            transform.SetOutputType(0, &output, 0)?;
            let output = transform.GetOutputCurrentType(0)?;
            let header = blob(&output, &MF_MT_USER_DATA)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self {
                transform,
                track,
                rate,
                channels,
                format: Format::Audio(AudioInfo {
                    rate,
                    channels,
                    header,
                }),
                clock: AudioClock::default(),
                input_pool: InputSamplePool::new(),
                output_pool: OutputSamplePool::new(),
                _activation: activation,
            })
        }
    }

    pub fn encode(&mut self, samples: &[i16], qpc: i64) -> Result<Vec<Packet>> {
        self.encode_pcm(samples, qpc, false)
    }

    pub fn encode_pcm(
        &mut self,
        samples: &[i16],
        qpc: i64,
        discontinuous: bool,
    ) -> Result<Vec<Packet>> {
        let mut packets = Vec::new();
        self.encode_pcm_with(samples, qpc, discontinuous, |packet| {
            packets.push(packet);
            Ok::<(), windows::core::Error>(())
        })?;
        Ok(packets)
    }

    pub fn encode_pcm_with<E: From<windows::core::Error>>(
        &mut self,
        samples: &[i16],
        qpc: i64,
        discontinuous: bool,
        emit: impl FnMut(Packet) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        if samples.is_empty() {
            return Ok(());
        }
        let mut clock = self.clock;
        let (pts, duration) = clock.advance(
            samples.len() / self.channels as usize,
            qpc,
            self.rate,
            discontinuous,
        )?;
        // SAFETY: `&[i16]` is contiguous initialized POD memory valid for `size_of_val(samples)` bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(samples.as_ptr().cast(), std::mem::size_of_val(samples))
        };
        let sample = self
            .input_pool
            .prepare(bytes, pts, duration, discontinuous)?;
        unsafe {
            self.transform.ProcessInput(0, sample, 0)?;
        }
        self.clock = clock;
        self.pull_with(emit)
    }

    pub fn finish(&mut self) -> Result<Vec<Packet>> {
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        let mut packets = Vec::new();
        self.pull_with::<windows::core::Error>(|packet| {
            packets.push(packet);
            Ok(())
        })?;
        Ok(packets)
    }

    pub fn restart(&mut self) -> Result<()> {
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            self.clock = AudioClock::default();
            self.output_pool.invalidate();
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
        }
    }

    fn pull_with<E: From<windows::core::Error>>(
        &mut self,
        mut emit: impl FnMut(Packet) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        while let Some(sample) = self.output_pool.pull(&self.transform)? {
            let mut packet = encoded_packet(&sample, self.track)?;
            packet.key = true;
            emit(packet)?;
        }
        Ok(())
    }
}

pub(crate) fn audio_type(rate: u32, channels: u32, aac: bool) -> Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media.SetGUID(
            &MF_MT_SUBTYPE,
            if aac {
                &MFAudioFormat_AAC
            } else {
                &MFAudioFormat_PCM
            },
        )?;
        media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
        media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
        media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        if aac {
            media.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 12_000)?;
            media.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        } else {
            media.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)?;
            media.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * channels * 2)?;
        }
        Ok(media)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_clock_has_no_cumulative_tick_drift() {
        let anchor = 17 * TICKS;
        for rate in [44_100, 48_000] {
            let mut clock = AudioClock::default();
            let mut total_frames = 0;
            let mut end = anchor;
            for frames in [1024, 488].into_iter().cycle().take(20_000) {
                let jitter = if total_frames == 0 { 0 } else { 17 };
                let (pts, duration) = clock.advance(frames, end + jitter, rate, false).unwrap();
                assert_eq!(pts, end);
                end = pts + duration;
                total_frames += frames as i64;
                assert_eq!(end, anchor + total_frames * TICKS / i64::from(rate));
            }
        }
    }

    #[test]
    fn sample_clock_clamps_overlapping_discontinuities() {
        let mut clock = AudioClock::default();
        let (pts, duration) = clock.advance(480, TICKS, 48_000, false).unwrap();
        let end = pts + duration;
        assert_eq!(
            clock.advance(480, end - 1, 48_000, true).unwrap(),
            (end, duration)
        );
    }

    #[test]
    fn sample_clock_preserves_explicit_sub_threshold_gaps() {
        let mut clock = AudioClock::default();
        let (pts, duration) = clock.advance(480, TICKS, 48_000, false).unwrap();
        let resume = pts + duration + TICKS / 50;
        assert_eq!(
            clock.advance(480, resume, 48_000, true).unwrap(),
            (resume, duration)
        );
        assert_eq!(
            clock
                .advance(480, resume + duration + 17, 48_000, false)
                .unwrap(),
            (resume + duration, duration)
        );
    }

    #[test]
    fn aac_encoder_accepts_a_twenty_millisecond_discontinuity() {
        let _media = crate::MediaFoundation::start().unwrap();
        let mut encoder = AudioEncoder::new(1, 48_000, 2).unwrap();
        let samples = [0; 4096 * 2];
        let start = TICKS;
        let resume = start + 4096 * TICKS / 48_000 + TICKS / 50;
        let mut packets = encoder.encode_pcm(&samples, start, false).unwrap();
        packets.extend(encoder.encode_pcm(&samples, resume, true).unwrap());
        packets.extend(encoder.finish().unwrap());

        let pts: Vec<_> = packets.iter().map(|packet| packet.pts).collect();
        println!("AAC PTS (100 ns ticks), resumed at {resume}: {pts:?}");
        assert_eq!(pts.first(), Some(&start));
        assert!(pts.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(pts.contains(&resume));
    }

    #[test]
    fn sample_clock_tracks_hour_long_crystal_skew_without_reanchoring() {
        for ppm in [100.0, -100.0] {
            let rate = 48_000;
            let device_rate = f64::from(rate) * (1.0 + ppm / 1e6);
            let mut clock = AudioClock::default();
            let mut frames = 0u64;
            let mut previous_end: Option<i64> = None;
            let mut worst = 0;
            while frames < u64::from(rate) * 3600 {
                let truth = TICKS + (frames as f64 * TICKS as f64 / device_rate) as i64;
                // Deterministic +-2 ms timestamp jitter.
                let jitter = ((frames / 480 * 7919) % 41) as i64 * TICKS / 10_000 - TICKS / 500;
                let (pts, duration) = clock.advance(480, truth + jitter, rate, false).unwrap();
                if let Some(end) = previous_end {
                    let step = TICKS / i64::from(rate);
                    assert!((pts - end).abs() <= step, "re-anchored at frame {frames}");
                }
                worst = worst.max((pts - truth).abs());
                previous_end = Some(pts + duration);
                frames += 480;
            }
            assert!(worst < TICKS / 50, "{ppm} ppm drifted {worst} ticks");
        }
    }

    #[test]
    fn sample_clock_reanchors_at_fifty_milliseconds() {
        let mut clock = AudioClock::default();
        let (_, duration) = clock.advance(1024, 0, 48_000, false).unwrap();
        let qpc = duration + TICKS / 20;
        let (pts, duration) = clock.advance(488, qpc, 48_000, false).unwrap();
        assert_eq!(pts, qpc);
        assert_eq!(duration, 488 * TICKS / 48_000);
    }
}
