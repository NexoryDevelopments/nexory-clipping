use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;

use nexory_encode::TICKS;

use crate::Result;
use crate::wasapi::{
    self, CaptureSession, EventHandle, RingConsumer, SampleFormat, StreamSignals, WakeEvent,
};

pub const PCM_RATE: u32 = 48_000;
const GAP_THRESHOLD_TICKS: i64 = TICKS / 20;

pub struct Pcm {
    pub samples: Vec<i16>,
    pub qpc: i64,
    pub discontinuous: bool,
}

pub struct AudioInput {
    stop_event: Arc<EventHandle>,
    thread: Option<JoinHandle<()>>,
    consumer: RingConsumer,
    signals: Arc<StreamSignals>,
    stream_latency_ticks: i64,
}

impl AudioInput {
    pub fn default_device_id(loopback: bool) -> Result<String> {
        wasapi::default_device_id(loopback)
    }

    pub fn open(device_id: &str, loopback: bool) -> Result<Self> {
        Self::open_with_wake(device_id, loopback, None)
    }

    /// Like `open`, also signaling `wake` whenever captured audio or a disconnect is published.
    pub fn open_with_wake(
        device_id: &str,
        loopback: bool,
        wake: Option<Arc<WakeEvent>>,
    ) -> Result<Self> {
        let CaptureSession {
            stop_event,
            thread,
            consumer,
            signals,
            stream_latency_ticks,
        } = CaptureSession::open(device_id, loopback, wake)?;
        Ok(Self {
            stop_event,
            thread,
            consumer,
            signals,
            stream_latency_ticks,
        })
    }

    pub fn stream_latency_ticks(&self) -> i64 {
        self.stream_latency_ticks
    }

    pub fn needs_reopen(&self) -> bool {
        self.signals.invalidated.load(Ordering::Acquire)
    }

    pub fn take_dropped(&self) -> usize {
        self.signals.dropped.swap(0, Ordering::Relaxed)
    }

    pub fn take_timestamp_fallback(&self) -> bool {
        self.signals
            .timestamp_fallback
            .swap(false, Ordering::AcqRel)
    }

    pub fn peak_rms(&self) -> f32 {
        f32::from_bits(self.signals.peak_rms.load(Ordering::Relaxed))
    }

    /// Drains up to `max` buffered PCM packets without allocating.
    /// Returns `Ok(true)` while the capture stream is active or still has queued packets,
    /// and `Ok(false)` once the capture thread has exited and the ring buffer is empty.
    pub fn drain<E>(
        &mut self,
        max: usize,
        consume: impl FnMut(&Pcm) -> std::result::Result<(), E>,
    ) -> std::result::Result<bool, E> {
        let disconnected = self.signals.disconnected.load(Ordering::Acquire);
        let drained = self.consumer.drain(max, consume)?;
        if drained == 0 && disconnected && self.consumer.is_empty() {
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// Stops the capture thread and drains all remaining buffered PCM packets.
    pub fn stop(mut self, mut consume: impl FnMut(&Pcm)) {
        self.stop_event.signal();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = self
            .consumer
            .drain::<std::convert::Infallible>(usize::MAX, |pcm| {
                consume(pcm);
                Ok(())
            });
    }
}

impl Drop for AudioInput {
    fn drop(&mut self) {
        self.stop_event.signal();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn channel_weights(channels: u16, mask: u32) -> Vec<[f32; 2]> {
    let mask = if mask.count_ones() == u32::from(channels) {
        mask
    } else {
        match channels {
            4 => 0x33,
            5 => 0x37,
            6 => 0x3f,
            7 => 0x70f,
            8 => 0x63f,
            _ => (1u32 << channels.min(18)) - 1,
        }
    };
    let mut weights: Vec<_> = (0..32)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| match bit {
            0 => [1.0, 0.0],
            1 => [0.0, 1.0],
            3 => [0.25, 0.25],
            4 | 6 | 9 | 12 | 15 => [0.707, 0.0],
            5 | 7 | 10 | 14 | 17 => [0.0, 0.707],
            _ => [0.707, 0.707],
        })
        .collect();
    weights.resize(channels as usize, [0.5, 0.5]);
    let gain = weights
        .iter()
        .fold([0.0f32; 2], |sum, w| [sum[0] + w[0], sum[1] + w[1]]);
    let divisor = gain[0].max(gain[1]).max(1.0);
    for w in &mut weights {
        *w = [w[0] / divisor, w[1] / divisor];
    }
    weights
}

#[inline]
fn decode_sample_f32(bytes: &[u8], format: SampleFormat) -> f32 {
    let sample = match format {
        SampleFormat::F32 => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        SampleFormat::F64 => f64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]) as f32,
        SampleFormat::I16 => f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32768.0,
        SampleFormat::I24Packed => {
            // Sign-extend 24-bit little-endian signed integer into the top 24 bits of i32.
            let raw = (i32::from(bytes[0]) << 8)
                | (i32::from(bytes[1]) << 16)
                | (i32::from(bytes[2]) << 24);
            (raw as f32) / 2_147_483_648.0
        }
        SampleFormat::I24In32 => {
            // WASAPI 24-in-32 containers store the 24 valid bits MSB-aligned; mask low byte.
            let raw = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & !0xFF;
            (raw as f32) / 2_147_483_648.0
        }
        SampleFormat::I32 => {
            let raw = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            (raw as f32) / 2_147_483_648.0
        }
        SampleFormat::U8 => (f32::from(bytes[0]) - 128.0) / 128.0,
    };
    if sample.is_finite() { sample } else { 0.0 }
}

#[inline]
fn finalize_stereo(mut stereo: [f32; 2], microphone: bool) -> [f32; 2] {
    for sample in &mut stereo {
        if !sample.is_finite() {
            *sample = 0.0;
        }
    }
    if microphone {
        // Leave 6 dB of headroom before AAC and avoid clipping float input to i16.
        stereo[0] *= 0.5;
        stereo[1] *= 0.5;
    }
    stereo
}

#[inline]
fn extract_stereo_bytes(
    frame_bytes: &[u8],
    format: SampleFormat,
    channels: usize,
    weights: &[[f32; 2]],
    microphone: bool,
) -> [f32; 2] {
    let bps = format.bytes_per_sample();
    let stereo = if weights.is_empty() {
        let left = decode_sample_f32(&frame_bytes[..bps], format);
        let right = if channels <= 1 {
            left
        } else {
            let last = (channels - 1) * bps;
            decode_sample_f32(&frame_bytes[last..last + bps], format)
        };
        [left, right]
    } else {
        let mut levels = [0.0f32; 2];
        for (ch, weight) in weights.iter().take(channels).enumerate() {
            let offset = ch * bps;
            let sample = decode_sample_f32(&frame_bytes[offset..offset + bps], format);
            levels[0] += weight[0] * sample;
            levels[1] += weight[1] * sample;
        }
        levels
    };
    finalize_stereo(stereo, microphone)
}

#[inline]
fn quantize_i16(sample: f32) -> i16 {
    (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

fn adjust_qpc(qpc: i64, phase: u64, input_rate: u64, output_rate: u64) -> i64 {
    let numerator = (i128::from(phase) - i128::from(output_rate)) * i128::from(TICKS);
    let denominator = i128::from(input_rate) * i128::from(output_rate);
    let delta = if numerator >= 0 {
        (numerator + denominator / 2) / denominator
    } else {
        (numerator - denominator / 2) / denominator
    };
    qpc.saturating_add(delta as i64)
}

struct LowPassFilter([LowPassSection; 3]);

struct LowPassSection {
    gain: f64,
    feedback: [f64; 2],
    state: [[f64; 2]; 2],
}

impl LowPassFilter {
    fn new(input_rate: u32, cutoff: f64) -> Self {
        let (sin, cos) = (std::f64::consts::TAU * cutoff / f64::from(input_rate)).sin_cos();
        // Sixth-order Butterworth low-pass (3 cascaded biquads) for anti-aliasing before downsampling.
        Self(
            [
                0.517_638_090_205,
                std::f64::consts::FRAC_1_SQRT_2,
                1.931_851_652_578,
            ]
            .map(|q| {
                let alpha = sin / (2.0 * q);
                let scale = (1.0 + alpha).recip();
                LowPassSection {
                    gain: (1.0 - cos) * 0.5 * scale,
                    feedback: [-2.0 * cos * scale, (1.0 - alpha) * scale],
                    state: [[0.0; 2]; 2],
                }
            }),
        )
    }

    fn reset(&mut self) {
        for section in &mut self.0 {
            section.state = [[0.0; 2]; 2];
        }
    }

    fn apply(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let mut out = [0.0f32; 2];
        for channel in 0..2 {
            let mut level = f64::from(frame[channel]);
            for section in &mut self.0 {
                let state = &mut section.state[channel];
                let input = section.gain * level;
                level = input + state[0];
                state[0] = state[1] + 2.0 * input - section.feedback[0] * level;
                state[1] = input - section.feedback[1] * level;
            }
            out[channel] = level as f32;
        }
        out
    }
}

pub(crate) struct Resampler {
    input_rate: u64,
    output_rate: u64,
    input_channels: usize,
    weights: Vec<[f32; 2]>,
    microphone: bool,
    phase: u64,
    prev: Option<[f32; 2]>,
    expected_qpc: Option<i64>,
    pending_discontinuity: bool,
    anti_alias: Option<LowPassFilter>,
}

impl Resampler {
    pub(crate) fn new(
        input_rate: u32,
        input_channels: usize,
        weights: Vec<[f32; 2]>,
        microphone: bool,
    ) -> Self {
        let anti_alias = (input_rate > PCM_RATE).then(|| LowPassFilter::new(input_rate, 17_500.0));
        Self {
            input_rate: u64::from(input_rate),
            output_rate: u64::from(PCM_RATE),
            input_channels,
            weights,
            microphone,
            phase: 0,
            prev: None,
            expected_qpc: None,
            pending_discontinuity: false,
            anti_alias,
        }
    }

    fn reset(&mut self) {
        self.phase = 0;
        self.prev = None;
        if let Some(filter) = &mut self.anti_alias {
            filter.reset();
        }
    }

    fn update_expected_qpc(&mut self, raw_qpc: i64, input_frames: usize) {
        let packet_ticks = (i128::from(input_frames as u64) * i128::from(TICKS)
            + i128::from(self.input_rate) / 2)
            / i128::from(self.input_rate);
        self.expected_qpc = Some(raw_qpc.saturating_add(packet_ticks as i64));
    }

    fn check_gap_or_discontinuity(
        &mut self,
        input_frames: usize,
        raw_qpc: i64,
        had_discontinuity: bool,
    ) {
        if had_discontinuity
            || (input_frames != 0
                && self.expected_qpc.is_some_and(|expected| {
                    raw_qpc.abs_diff(expected) >= GAP_THRESHOLD_TICKS as u64
                }))
        {
            self.reset();
            self.expected_qpc = None;
            self.pending_discontinuity = true;
        }
    }

    pub(crate) fn process_bytes_into(
        &mut self,
        bytes: &[u8],
        format: SampleFormat,
        input_frames: usize,
        raw_qpc: i64,
        had_discontinuity: bool,
        out: &mut Pcm,
    ) {
        let frame_bytes = self.input_channels * format.bytes_per_sample();
        let frames = bytes
            .len()
            .checked_div(frame_bytes)
            .map_or(0, |frames| input_frames.min(frames));
        if self.input_rate == self.output_rate
            && format == SampleFormat::F32
            && self.input_channels == 2
            && self.weights.is_empty()
        {
            self.check_gap_or_discontinuity(frames, raw_qpc, had_discontinuity);
            out.samples.clear();
            if frames == 0 {
                out.qpc = raw_qpc;
                out.discontinuous = self.pending_discontinuity;
                return;
            }
            let scale = if self.microphone {
                16384.0f32
            } else {
                32768.0f32
            };
            out.samples.reserve(frames * 2);
            for chunk in bytes[..frames * 8].as_chunks::<4>().0 {
                let raw = f32::from_le_bytes(*chunk);
                let sample = if raw.is_finite() {
                    (raw * scale).round().clamp(-32768.0, 32767.0) as i16
                } else {
                    0
                };
                out.samples.push(sample);
            }
            self.update_expected_qpc(raw_qpc, frames);
            out.qpc = raw_qpc;
            out.discontinuous = std::mem::take(&mut self.pending_discontinuity);
            return;
        }
        let input_channels = self.input_channels;
        let microphone = self.microphone;
        self.process_frames_into(
            frames,
            raw_qpc,
            had_discontinuity,
            |weights, frame_idx| {
                let start = frame_idx * frame_bytes;
                extract_stereo_bytes(
                    &bytes[start..start + frame_bytes],
                    format,
                    input_channels,
                    weights,
                    microphone,
                )
            },
            out,
        );
    }

    pub(crate) fn process_silence_into(
        &mut self,
        input_frames: usize,
        raw_qpc: i64,
        had_discontinuity: bool,
        out: &mut Pcm,
    ) {
        self.check_gap_or_discontinuity(input_frames, raw_qpc, had_discontinuity);
        out.samples.clear();
        if input_frames == 0 {
            out.qpc = raw_qpc;
            out.discontinuous = self.pending_discontinuity;
            return;
        }
        if self.input_rate == self.output_rate {
            out.samples.resize(input_frames * 2, 0);
            self.update_expected_qpc(raw_qpc, input_frames);
            out.qpc = raw_qpc;
            out.discontinuous = std::mem::take(&mut self.pending_discontinuity);
            return;
        }
        // Resampled silence still steps through the filter/phase state without touching any raw pointer.
        self.process_resampled_frames_into(input_frames, raw_qpc, |_, _| [0.0, 0.0], out);
    }

    fn process_frames_into<F>(
        &mut self,
        input_frames: usize,
        raw_qpc: i64,
        had_discontinuity: bool,
        mut read_stereo: F,
        out: &mut Pcm,
    ) where
        F: FnMut(&[[f32; 2]], usize) -> [f32; 2],
    {
        self.check_gap_or_discontinuity(input_frames, raw_qpc, had_discontinuity);
        out.samples.clear();
        if input_frames == 0 {
            out.qpc = raw_qpc;
            out.discontinuous = self.pending_discontinuity;
            return;
        }

        if self.input_rate == self.output_rate {
            out.samples.reserve(input_frames * 2);
            for idx in 0..input_frames {
                let stereo = read_stereo(&self.weights, idx);
                out.samples.push(quantize_i16(stereo[0]));
                out.samples.push(quantize_i16(stereo[1]));
            }
            self.update_expected_qpc(raw_qpc, input_frames);
            out.qpc = raw_qpc;
            out.discontinuous = std::mem::take(&mut self.pending_discontinuity);
            return;
        }

        self.process_resampled_frames_into(input_frames, raw_qpc, read_stereo, out);
    }

    fn process_resampled_frames_into<F>(
        &mut self,
        input_frames: usize,
        raw_qpc: i64,
        mut read_stereo: F,
        out: &mut Pcm,
    ) where
        F: FnMut(&[[f32; 2]], usize) -> [f32; 2],
    {
        let adjusted_qpc = if self.prev.is_some() {
            adjust_qpc(raw_qpc, self.phase, self.input_rate, self.output_rate)
        } else {
            raw_qpc
        };

        for idx in 0..input_frames {
            let mut curr = read_stereo(&self.weights, idx);
            if let Some(filter) = &mut self.anti_alias {
                curr = filter.apply(curr);
            }
            if let Some(prev) = self.prev {
                while self.phase < self.output_rate {
                    let frac = self.phase as f32 / self.output_rate as f32;
                    let left = prev[0] + (curr[0] - prev[0]) * frac;
                    let right = prev[1] + (curr[1] - prev[1]) * frac;
                    out.samples.push(quantize_i16(left));
                    out.samples.push(quantize_i16(right));
                    self.phase += self.input_rate;
                }
                self.phase -= self.output_rate;
            }
            self.prev = Some(curr);
        }

        self.update_expected_qpc(raw_qpc, input_frames);

        let discontinuous = self.pending_discontinuity;
        if !out.samples.is_empty() {
            self.pending_discontinuity = false;
        }
        out.qpc = adjusted_qpc;
        out.discontinuous = discontinuous;
    }
}

pub(crate) struct MicrophoneLowCut([HighPassSection; 2]);

struct HighPassSection {
    gain: f64,
    feedback: [f64; 2],
    state: [[f64; 2]; 2],
}

impl MicrophoneLowCut {
    pub(crate) fn new() -> Self {
        let (sin, cos) = (std::f64::consts::TAU * 80.0 / f64::from(PCM_RATE)).sin_cos();
        // A fourth-order Butterworth low cut keeps the voice band flat above the measured rumble.
        Self([0.541_196_100_146, 1.306_562_964_876].map(|q| {
            let alpha = sin / (2.0 * q);
            let scale = (1.0 + alpha).recip();
            HighPassSection {
                gain: (1.0 + cos) * 0.5 * scale,
                feedback: [-2.0 * cos * scale, (1.0 - alpha) * scale],
                state: [[0.0; 2]; 2],
            }
        }))
    }

    fn reset(&mut self) {
        for section in &mut self.0 {
            section.state = [[0.0; 2]; 2];
        }
    }

    pub(crate) fn apply_pcm(&mut self, pcm: &mut Pcm) {
        if pcm.discontinuous {
            self.reset();
        }
        self.apply(&mut pcm.samples);
    }

    fn apply(&mut self, samples: &mut [i16]) {
        for frame in samples.as_chunks_mut::<2>().0 {
            for (channel, sample) in frame.iter_mut().enumerate() {
                let mut level = f64::from(*sample);
                for section in &mut self.0 {
                    let state = &mut section.state[channel];
                    let input = section.gain * level;
                    level = input + state[0];
                    state[0] = state[1] - 2.0 * input - section.feedback[0] * level;
                    state[1] = input - section.feedback[1] * level;
                }
                *sample = level.round() as i16;
            }
        }
    }
}

#[cfg(test)]
trait ToF32Sample: Copy {
    fn to_f32_sample(self) -> f32;
}

#[cfg(test)]
impl ToF32Sample for f32 {
    fn to_f32_sample(self) -> f32 {
        self
    }
}

#[cfg(test)]
impl ToF32Sample for i16 {
    fn to_f32_sample(self) -> f32 {
        f32::from(self) / 32768.0
    }
}

#[cfg(test)]
fn sanitize_f32<T: ToF32Sample>(sample: T) -> f32 {
    let sample = sample.to_f32_sample();
    if sample.is_finite() { sample } else { 0.0 }
}

#[cfg(test)]
fn stereo_frame<T: Copy, U>(samples: &[T], convert: impl Fn(T) -> U) -> [U; 2] {
    [convert(samples[0]), convert(samples[samples.len() - 1])]
}

#[cfg(test)]
fn downmix_f32<T: ToF32Sample>(frame: &[T], weights: &[[f32; 2]]) -> [f32; 2] {
    frame
        .iter()
        .zip(weights)
        .fold([0.0f32; 2], |levels, (&sample, weight)| {
            let sample = sanitize_f32(sample);
            [
                levels[0] + weight[0] * sample,
                levels[1] + weight[1] * sample,
            ]
        })
}

#[cfg(test)]
fn extract_stereo_f32<T: ToF32Sample>(
    frame: &[T],
    weights: &[[f32; 2]],
    microphone: bool,
) -> [f32; 2] {
    let stereo = if weights.is_empty() {
        stereo_frame(frame, sanitize_f32)
    } else {
        downmix_f32(frame, weights)
    };
    finalize_stereo(stereo, microphone)
}

#[cfg(test)]
impl Resampler {
    fn process<T: ToF32Sample>(
        &mut self,
        data: &[T],
        raw_qpc: i64,
        had_discontinuity: bool,
    ) -> Pcm {
        let input_frames = data.len() / self.input_channels;
        let capacity_frames = if self.input_rate == self.output_rate {
            input_frames
        } else {
            (input_frames as u64 * self.output_rate).div_ceil(self.input_rate) as usize + 2
        };
        let mut out = Pcm {
            samples: Vec::with_capacity(capacity_frames * 2),
            qpc: raw_qpc,
            discontinuous: false,
        };
        let input_channels = self.input_channels;
        let microphone = self.microphone;
        self.process_frames_into(
            input_frames,
            raw_qpc,
            had_discontinuity,
            |weights, idx| {
                let start = idx * input_channels;
                extract_stereo_f32(&data[start..start + input_channels], weights, microphone)
            },
            &mut out,
        );
        out
    }
}

#[cfg(test)]
fn downmix<T: ToF32Sample>(frame: &[T], weights: &[[f32; 2]], microphone: bool) -> [i16; 2] {
    let stereo = extract_stereo_f32(frame, weights, microphone);
    [quantize_i16(stereo[0]), quantize_i16(stereo[1])]
}

#[cfg(test)]
fn microphone_sample(sample: f32) -> i16 {
    quantize_i16(sample * 0.5)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasapi::MAX_SLOT_SAMPLES;

    #[test]
    fn default_endpoint_changes_keep_pcm_stereo() {
        assert_eq!(stereo_frame(&[12], |sample| sample), [12, 12]);
        assert_eq!(stereo_frame(&[12, -5], |sample| sample), [12, -5]);
    }

    #[test]
    fn xrun_and_timestamp_gap_reset_resampler_and_microphone_low_cut() {
        for (resume, xrun) in [(TICKS + TICKS / 100, true), (TICKS * 2, false)] {
            let mut resampler = Resampler::new(44_100, 2, Vec::new(), true);
            let mut low_cut = MicrophoneLowCut::new();
            let mut loud = resampler.process(&[0.5f32; 882], TICKS, false);
            low_cut.apply_pcm(&mut loud);
            let mut resumed = resampler.process(&[0.0f32; 882], resume, xrun);
            assert!(resumed.discontinuous);
            assert_eq!(resumed.qpc, resume);
            low_cut.apply_pcm(&mut resumed);
            assert!(!resumed.samples.is_empty());
            assert!(resumed.samples.iter().all(|&sample| sample == 0));
        }
    }

    #[test]
    fn microphone_keeps_headroom_before_quantization() {
        assert_eq!(microphone_sample(1.0), 16384);
        assert_eq!(microphone_sample(-1.25), -20480);
    }

    #[test]
    fn microphone_low_cut_reduces_rumble_and_preserves_voice() {
        let gain = |frequency: f64| {
            let mut pcm = (0..PCM_RATE)
                .flat_map(|frame| {
                    let phase =
                        std::f64::consts::TAU * frequency * f64::from(frame) / f64::from(PCM_RATE);
                    [(4000.0 * phase.sin()).round() as i16, 0]
                })
                .collect::<Vec<_>>();
            let tail = PCM_RATE as usize;
            let rms = |samples: &[i16]| {
                (samples
                    .iter()
                    .step_by(2)
                    .map(|&sample| f64::from(sample).powi(2))
                    .sum::<f64>()
                    / (samples.len() / 2) as f64)
                    .sqrt()
            };
            let before = rms(&pcm[tail..]);
            let mut filter = MicrophoneLowCut::new();
            for buffer in pcm.chunks_mut(960) {
                filter.apply(buffer);
            }
            assert!(pcm.iter().skip(1).step_by(2).all(|&sample| sample == 0));
            rms(&pcm[tail..]) / before
        };
        let rumble = gain(47.0);
        let voice = gain(125.0);
        println!(
            "47 Hz {:.1} dB, 125 Hz {:.2} dB",
            20.0 * rumble.log10(),
            20.0 * voice.log10()
        );
        assert!(rumble < 0.15);
        assert!((0.98..=1.02).contains(&voice));
    }

    #[test]
    fn surround_downmix_preserves_center_dialogue_and_channel_order() {
        let weights = channel_weights(6, 0x60f);
        let center = downmix(&[0i16, 0, 12000, 0, 0, 0], &weights, false);
        assert!(center[0] > 0 && center[0] == center[1]);
        let side = downmix(&[0i16, 0, 0, 0, 12000, 0], &weights, false);
        assert!(side[0] > 0 && side[1] == 0);
    }

    #[test]
    fn multichannel_float_microphone_preserves_headroom_without_pre_clipping() {
        let weights = channel_weights(4, 0x33);
        let downmixed = downmix(&[1.5f32, 1.5, 1.5, 1.5], &weights, true);
        // Normalized quad weights sum to 1.0 per channel; 1.5 * 0.5 headroom = 0.75 -> 24576.
        assert_eq!(downmixed, [24576, 24576]);
        let negative = downmix(&[-1.25f32, -1.25, -1.25, -1.25], &weights, true);
        assert_eq!(negative, [-20480, -20480]);

        let mut resampler = Resampler::new(PCM_RATE, 4, weights, true);
        let pcm = resampler.process(&[1.5f32, 1.5, 1.5, 1.5], TICKS, false);
        assert_eq!(pcm.samples, vec![24576, 24576]);
        assert_eq!(pcm.qpc, TICKS);
    }

    #[test]
    fn resampler_44100_to_48000_sine_is_continuous_across_packet_boundaries() {
        let input_rate = 44_100u32;
        let freq = 1000.0f64;
        let amplitude = 0.5f32;
        let packet_frames = 441usize;
        let packets = 10usize;
        let mut resampler = Resampler::new(input_rate, 2, Vec::new(), false);
        let mut output = Vec::new();
        let mut prev_end_qpc: Option<i64> = None;

        for p in 0..packets {
            let start_frame = p * packet_frames;
            let mut input = Vec::with_capacity(packet_frames * 2);
            for i in 0..packet_frames {
                let sample = amplitude
                    * (std::f64::consts::TAU * freq * (start_frame + i) as f64
                        / f64::from(input_rate))
                    .sin() as f32;
                input.push(sample);
                input.push(-sample);
            }
            let packet_qpc = TICKS + (start_frame as i64 * TICKS) / i64::from(input_rate);
            let pcm = resampler.process(&input, packet_qpc, false);
            let expected_cap = (packet_frames as u64 * u64::from(PCM_RATE))
                .div_ceil(u64::from(input_rate)) as usize
                + 2;
            assert!(pcm.samples.capacity() >= expected_cap * 2);
            assert!(pcm.samples.len() <= expected_cap * 2);

            if let Some(expected_qpc) = prev_end_qpc {
                assert!(
                    (pcm.qpc - expected_qpc).abs() <= 2,
                    "packet {p} QPC discontinuity: got {}, expected {}",
                    pcm.qpc,
                    expected_qpc
                );
            }
            let emitted_frames = (pcm.samples.len() / 2) as i64;
            prev_end_qpc = Some(
                pcm.qpc + (emitted_frames * TICKS + i64::from(PCM_RATE) / 2) / i64::from(PCM_RATE),
            );
            output.extend_from_slice(&pcm.samples);
        }

        let left: Vec<i16> = output.iter().step_by(2).copied().collect();
        let right: Vec<i16> = output.iter().skip(1).step_by(2).copied().collect();
        // Verify smooth sine wave and no step discontinuities anywhere, including packet seams.
        let max_step = left
            .windows(2)
            .map(|w| (i32::from(w[1]) - i32::from(w[0])).abs())
            .max()
            .unwrap();
        // Analytical max delta for 0.5-amplitude 1 kHz sine at 48 kHz is ~2145 i16 units.
        assert!(max_step < 2300, "unexpected step discontinuity: {max_step}");

        for (i, (&l, &r)) in left.iter().zip(&right).enumerate() {
            let expected = (amplitude as f64
                * 32768.0
                * (std::f64::consts::TAU * freq * i as f64 / f64::from(PCM_RATE)).sin())
            .round() as i32;
            assert!(
                (i32::from(l) - expected).abs() < 120,
                "sample {i} error too large: got {l}, expected {expected}"
            );
            assert!((i32::from(l) + i32::from(r)).abs() <= 1);
        }
    }

    #[test]
    fn resampler_96000_to_48000_sine_and_anti_aliasing_across_packets() {
        let input_rate = 96_000u32;
        let packet_frames = 960usize;
        let packets = 10usize;

        // 1) In-band 1 kHz sine wave: smooth across packet boundaries with accurate QPC.
        let mut resampler = Resampler::new(input_rate, 2, Vec::new(), false);
        let mut output = Vec::new();
        let mut prev_end_qpc: Option<i64> = None;
        for p in 0..packets {
            let start_frame = p * packet_frames;
            let mut input = Vec::with_capacity(packet_frames * 2);
            for i in 0..packet_frames {
                let s = 0.5f32
                    * (std::f64::consts::TAU * 1000.0 * (start_frame + i) as f64
                        / f64::from(input_rate))
                    .sin() as f32;
                input.push(s);
                input.push(s);
            }
            let packet_qpc = TICKS + (start_frame as i64 * TICKS) / i64::from(input_rate);
            let pcm = resampler.process(&input, packet_qpc, false);
            if let Some(expected_qpc) = prev_end_qpc {
                assert!(
                    (pcm.qpc - expected_qpc).abs() <= 2,
                    "packet {p} QPC discontinuity: got {}, expected {}",
                    pcm.qpc,
                    expected_qpc
                );
            }
            let emitted_frames = (pcm.samples.len() / 2) as i64;
            prev_end_qpc = Some(
                pcm.qpc + (emitted_frames * TICKS + i64::from(PCM_RATE) / 2) / i64::from(PCM_RATE),
            );
            output.extend_from_slice(&pcm.samples);
        }
        let left: Vec<i16> = output.iter().step_by(2).copied().collect();
        // Skip initial filter transient (first 32 frames) and verify smoothness and amplitude.
        let steady = &left[32..];
        let max_step = steady
            .windows(2)
            .map(|w| (i32::from(w[1]) - i32::from(w[0])).abs())
            .max()
            .unwrap();
        assert!(max_step < 2300, "unexpected step discontinuity: {max_step}");
        let peak = steady.iter().map(|&s| i32::from(s).abs()).max().unwrap();
        assert!(
            (15_800..=16_800).contains(&peak),
            "in-band 1 kHz peak out of range: {peak}"
        );

        // 2) Out-of-band 40 kHz tone (would alias to 8 kHz without anti-aliasing filter).
        let mut aa_resampler = Resampler::new(input_rate, 2, Vec::new(), false);
        let mut aliased = Vec::new();
        for p in 0..packets {
            let start_frame = p * packet_frames;
            let mut input = Vec::with_capacity(packet_frames * 2);
            for i in 0..packet_frames {
                let s = 0.5f32
                    * (std::f64::consts::TAU * 40_000.0 * (start_frame + i) as f64
                        / f64::from(input_rate))
                    .sin() as f32;
                input.push(s);
                input.push(s);
            }
            let packet_qpc = TICKS + (start_frame as i64 * TICKS) / i64::from(input_rate);
            aliased.extend_from_slice(&aa_resampler.process(&input, packet_qpc, false).samples);
        }
        let steady_aliased: Vec<i16> = aliased.iter().step_by(2).skip(64).copied().collect();
        let aliased_rms = (steady_aliased
            .iter()
            .map(|&s| f64::from(s).powi(2))
            .sum::<f64>()
            / steady_aliased.len() as f64)
            .sqrt();
        // Unfiltered 0.5-amplitude sine RMS is ~11585; anti-aliasing filter suppresses 40 kHz by >25 dB (<650).
        assert!(
            aliased_rms < 700.0,
            "40 kHz aliasing was not sufficiently attenuated: RMS = {aliased_rms:.1}"
        );
    }

    #[test]
    fn resampler_16000_to_48000_upsampling_capacity_fits_without_reallocation() {
        let mut resampler = Resampler::new(16_000, 1, Vec::new(), true);
        let input = vec![0.25f32; 160];
        let expected_cap = (160u64 * u64::from(PCM_RATE)).div_ceil(16_000) as usize + 2;
        for i in 0..4 {
            let pcm = resampler.process(&input, TICKS + i * (TICKS / 100), false);
            assert_eq!(pcm.samples.capacity(), expected_cap * 2);
            assert!(pcm.samples.len() <= expected_cap * 2);
        }
    }

    #[test]
    fn resampler_96000_non_finite_samples_do_not_silence_stream() {
        let input_rate = 96_000u32;
        let packet_frames = 960usize;

        // Stereo path (extract_stereo_f32 -> stereo_frame)
        let mut stereo_resampler = Resampler::new(input_rate, 2, Vec::new(), false);
        let mut poison = vec![0.0f32; packet_frames * 2];
        poison[0] = f32::NAN;
        poison[1] = f32::INFINITY;
        poison[2] = f32::NEG_INFINITY;
        poison[3] = f32::NAN;
        let _ = stereo_resampler.process(&poison, TICKS, false);

        let mut valid = Vec::with_capacity(packet_frames * 2);
        for i in 0..packet_frames {
            let s = 0.5f32
                * (std::f64::consts::TAU * 1000.0 * i as f64 / f64::from(input_rate)).sin() as f32;
            valid.push(s);
            valid.push(-s);
        }
        let pcm = stereo_resampler.process(&valid, TICKS + TICKS / 100, false);
        let left_peak = pcm
            .samples
            .iter()
            .step_by(2)
            .skip(32)
            .map(|&s| i32::from(s).abs())
            .max()
            .unwrap();
        let right_peak = pcm
            .samples
            .iter()
            .skip(1)
            .step_by(2)
            .skip(32)
            .map(|&s| i32::from(s).abs())
            .max()
            .unwrap();
        assert!(
            (15_800..=16_800).contains(&left_peak),
            "left channel was silenced or corrupted after NaN/Inf: peak = {left_peak}"
        );
        assert!(
            (15_800..=16_800).contains(&right_peak),
            "right channel was silenced or corrupted after NaN/Inf: peak = {right_peak}"
        );

        // Multichannel downmix path (downmix_f32)
        let weights = channel_weights(4, 0x33);
        assert_eq!(
            downmix_f32(&[f32::NAN, f32::INFINITY, 0.5, 0.5], &weights),
            downmix_f32(&[0.0, 0.0, 0.5, 0.5], &weights),
        );
        let mut multi_resampler = Resampler::new(input_rate, 4, weights, false);
        let mut multi_poison = vec![0.0f32; packet_frames * 4];
        multi_poison[0] = f32::NAN;
        multi_poison[1] = f32::INFINITY;
        multi_poison[2] = f32::NEG_INFINITY;
        multi_poison[3] = f32::NAN;
        let _ = multi_resampler.process(&multi_poison, TICKS, false);

        let mut multi_valid = Vec::with_capacity(packet_frames * 4);
        for i in 0..packet_frames {
            let s = 0.5f32
                * (std::f64::consts::TAU * 1000.0 * i as f64 / f64::from(input_rate)).sin() as f32;
            multi_valid.extend_from_slice(&[s, s, s, s]);
        }
        let multi_pcm = multi_resampler.process(&multi_valid, TICKS + TICKS / 100, false);
        let multi_peak = multi_pcm
            .samples
            .iter()
            .step_by(2)
            .skip(32)
            .map(|&s| i32::from(s).abs())
            .max()
            .unwrap();
        assert!(
            (15_800..=16_800).contains(&multi_peak),
            "multichannel stream was silenced or corrupted after NaN/Inf: peak = {multi_peak}"
        );
    }

    #[test]
    fn resampler_28khz_tone_attenuated_at_least_20db_across_high_sample_rates() {
        let reference_rms = 0.5 * 32768.0 / std::f64::consts::SQRT_2;
        for input_rate in [88_200u32, 96_000, 192_000, 384_000] {
            let packet_frames = (input_rate / 100) as usize;
            let packets = 10usize;
            let mut resampler = Resampler::new(input_rate, 2, Vec::new(), false);
            let mut output = Vec::new();
            for p in 0..packets {
                let start_frame = p * packet_frames;
                let mut input = Vec::with_capacity(packet_frames * 2);
                for i in 0..packet_frames {
                    let s = 0.5f32
                        * (std::f64::consts::TAU * 28_000.0 * (start_frame + i) as f64
                            / f64::from(input_rate))
                        .sin() as f32;
                    input.push(s);
                    input.push(s);
                }
                let packet_qpc = TICKS + (start_frame as i64 * TICKS) / i64::from(input_rate);
                output.extend_from_slice(&resampler.process(&input, packet_qpc, false).samples);
            }
            let steady: Vec<i16> = output.iter().step_by(2).skip(64).copied().collect();
            let rms = (steady.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>()
                / steady.len() as f64)
                .sqrt();
            let attenuation_db = -20.0 * (rms / reference_rms).log10();
            assert!(
                attenuation_db >= 20.0,
                "28 kHz tone at {input_rate} Hz only attenuated by {attenuation_db:.2} dB (RMS = {rms:.1})"
            );
        }
    }

    #[test]
    fn resampler_qpc_gap_resets_state_and_preserves_contiguous_timestamps() {
        // 1) >50 ms QPC gap at 8 kHz resets prev and starts cleanly at raw_qpc without bridging.
        let input_rate = 8_000u32;
        let packet_frames = 80usize; // 10 ms at 8 kHz
        let mut resampler = Resampler::new(input_rate, 2, Vec::new(), false);
        let loud = vec![0.8f32; packet_frames * 2];
        let first = resampler.process(&loud, TICKS, false);
        assert_eq!(first.qpc, TICKS);
        assert!(resampler.prev.is_some());

        // Simulate a 990 ms capture gap (packet arrives 1000 ms after the first packet).
        let gap_qpc = TICKS + TICKS;
        let silent = vec![0.0f32; packet_frames * 2];
        let resumed = resampler.process(&silent, gap_qpc, false);
        assert_eq!(
            resumed.qpc, gap_qpc,
            "resumed packet after gap should start at raw_qpc"
        );
        assert!(
            resumed.samples.iter().all(|&s| s == 0),
            "pre-gap sample amplitude leaked across capture gap"
        );

        // 2) >50 ms QPC gap at 96 kHz also resets LowPassFilter state, and at 44.1 kHz resets phase.
        let mut hf_resampler = Resampler::new(96_000, 2, Vec::new(), false);
        let _ = hf_resampler.process(&vec![0.8f32; 960 * 2], TICKS, false);
        let hf_resumed = hf_resampler.process(&vec![0.0f32; 960 * 2], TICKS + TICKS, false);
        assert_eq!(hf_resumed.qpc, TICKS + TICKS);
        assert!(
            hf_resumed.samples.iter().all(|&s| s == 0),
            "anti-alias filter state leaked across capture gap"
        );

        let mut phase_resampler = Resampler::new(44_100, 2, Vec::new(), false);
        let _ = phase_resampler.process(&vec![0.5f32; 100 * 2], TICKS, false);
        assert_ne!(phase_resampler.phase, 0);
        let resumed_input = [0.0f32, 0.0, 0.5, 0.5];
        let phase_resumed = phase_resampler.process(&resumed_input, gap_qpc, false);
        let fresh =
            Resampler::new(44_100, 2, Vec::new(), false).process(&resumed_input, gap_qpc, false);
        assert_eq!(phase_resumed.qpc, fresh.qpc);
        assert_eq!(phase_resumed.samples, fresh.samples);

        // 3) 1000 contiguous callbacks at 8 kHz maintain accurate timestamps without spurious resets.
        let mut contiguous = Resampler::new(input_rate, 2, Vec::new(), false);
        let mut prev_end_qpc: Option<i64> = None;
        let payload = vec![0.25f32; packet_frames * 2];
        for p in 0..1000usize {
            let start_frame = p * packet_frames;
            let packet_qpc = TICKS + (start_frame as i64 * TICKS) / i64::from(input_rate);
            let pcm = contiguous.process(&payload, packet_qpc, false);
            if let Some(expected_qpc) = prev_end_qpc {
                assert!(
                    (pcm.qpc - expected_qpc).abs() <= 2,
                    "callback {p} QPC discontinuity: got {}, expected {}",
                    pcm.qpc,
                    expected_qpc
                );
            } else {
                assert_eq!(pcm.qpc, packet_qpc);
            }
            let emitted_frames = (pcm.samples.len() / 2) as i64;
            prev_end_qpc = Some(
                pcm.qpc + (emitted_frames * TICKS + i64::from(PCM_RATE) / 2) / i64::from(PCM_RATE),
            );
        }
    }

    #[test]
    fn process_silence_into_emits_exact_zeros_without_reallocation() {
        let mut out = Pcm {
            samples: Vec::with_capacity(MAX_SLOT_SAMPLES),
            qpc: 0,
            discontinuous: false,
        };
        let ptr_before = out.samples.as_ptr();

        // 1) Native 48 kHz silent packet.
        let mut native = Resampler::new(PCM_RATE, 2, Vec::new(), false);
        native.process_silence_into(480, TICKS, true, &mut out);
        assert_eq!(out.samples.len(), 960);
        assert!(out.samples.iter().all(|&s| s == 0));
        assert_eq!(out.qpc, TICKS);
        assert!(out.discontinuous);
        assert_eq!(out.samples.as_ptr(), ptr_before);
        assert_eq!(out.samples.capacity(), MAX_SLOT_SAMPLES);

        // 2) Resampled 44.1 kHz silent packets emit exact stereo zeros and keep capacity.
        let mut resampled = Resampler::new(44_100, 2, Vec::new(), false);
        resampled.process_silence_into(441, TICKS, false, &mut out);
        assert!(!out.samples.is_empty());
        assert!(out.samples.iter().all(|&s| s == 0));
        assert_eq!(out.qpc, TICKS);
        assert_eq!(out.samples.as_ptr(), ptr_before);
        assert_eq!(out.samples.capacity(), MAX_SLOT_SAMPLES);
    }

    #[test]
    fn process_bytes_into_decodes_all_wasapi_sample_formats_without_reallocation() {
        let mut out = Pcm {
            samples: Vec::with_capacity(MAX_SLOT_SAMPLES),
            qpc: 0,
            discontinuous: false,
        };
        let ptr_before = out.samples.as_ptr();

        // F32 stereo: [0.5, -0.5] -> [16384, -16384]
        let mut f32_bytes = Vec::new();
        f32_bytes.extend_from_slice(&0.5f32.to_le_bytes());
        f32_bytes.extend_from_slice(&(-0.5f32).to_le_bytes());
        Resampler::new(PCM_RATE, 2, Vec::new(), false).process_bytes_into(
            &f32_bytes,
            SampleFormat::F32,
            1,
            TICKS,
            false,
            &mut out,
        );
        assert_eq!(out.samples, [16384, -16384]);

        // I16 stereo: [12000, -12000]
        let mut i16_bytes = Vec::new();
        i16_bytes.extend_from_slice(&12000i16.to_le_bytes());
        i16_bytes.extend_from_slice(&(-12000i16).to_le_bytes());
        Resampler::new(PCM_RATE, 2, Vec::new(), false).process_bytes_into(
            &i16_bytes,
            SampleFormat::I16,
            1,
            TICKS,
            false,
            &mut out,
        );
        assert_eq!(out.samples, [12000, -12000]);

        // I24Packed stereo: +0.5 (0x400000) and -0.5 (0xC00000)
        let i24_bytes = [0x00u8, 0x00, 0x40, 0x00, 0x00, 0xC0];
        Resampler::new(PCM_RATE, 2, Vec::new(), false).process_bytes_into(
            &i24_bytes,
            SampleFormat::I24Packed,
            1,
            TICKS,
            false,
            &mut out,
        );
        assert_eq!(out.samples, [16384, -16384]);

        // I24In32 stereo: MSB-aligned +0.5 with noisy low byte (masked off) and -0.5
        let mut i24_32_bytes = Vec::new();
        i24_32_bytes.extend_from_slice(&((0x4000_0000i32) | 0x7F).to_le_bytes());
        i24_32_bytes.extend_from_slice(&(-0x4000_0000i32).to_le_bytes());
        Resampler::new(PCM_RATE, 2, Vec::new(), false).process_bytes_into(
            &i24_32_bytes,
            SampleFormat::I24In32,
            1,
            TICKS,
            false,
            &mut out,
        );
        assert_eq!(out.samples, [16384, -16384]);

        // U8 stereo: 192 (+0.5) and 64 (-0.5)
        Resampler::new(PCM_RATE, 2, Vec::new(), false).process_bytes_into(
            &[192u8, 64u8],
            SampleFormat::U8,
            1,
            TICKS,
            false,
            &mut out,
        );
        assert_eq!(out.samples, [16384, -16384]);

        assert_eq!(out.samples.as_ptr(), ptr_before);
        assert_eq!(out.samples.capacity(), MAX_SLOT_SAMPLES);
    }
}
