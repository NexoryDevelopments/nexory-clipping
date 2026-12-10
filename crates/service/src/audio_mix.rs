use std::collections::BTreeMap;

use nexory_capture::{PCM_RATE, Pcm};
use nexory_encode::TICKS;

const FRAMES: usize = PCM_RATE as usize / 100;
const SAMPLES: usize = FRAMES * 2;
pub(crate) const SETTLE: i64 = TICKS / 10;
const BLOCK_WINDOW: i64 = 200;
const DRIFT_TOLERANCE: i64 = 24;

pub(crate) const MAX_ENDPOINT_FUTURE_TICKS: i64 = TICKS / 2;

pub(crate) fn endpoint_qpc_is_plausible(qpc: i64, now: i64) -> bool {
    qpc <= now.saturating_add(MAX_ENDPOINT_FUTURE_TICKS)
}

#[derive(Default)]
pub struct StreamCursor {
    next_frame: Option<i64>,
    clock_epoch: u64,
}

const BLOCK_POOL_LIMIT: usize = 16;

#[derive(Default)]
pub struct StereoMix {
    blocks: BTreeMap<i64, Box<[i32; SAMPLES]>>,
    #[allow(clippy::vec_box)] // Preserves the exact Box allocations moved into/out of `blocks`.
    block_pool: Vec<Box<[i32; SAMPLES]>>,
    slew_scratch: Vec<i16>,
    emitted_until: i64,
    continuous: bool,
    clock_block: Option<i64>,
    clock_epoch: u64,
}

impl StereoMix {
    #[cfg(test)]
    pub fn continuous(now: i64) -> Self {
        Self {
            emitted_until: frame_at(now) / FRAMES as i64 * FRAMES as i64,
            continuous: true,
            ..Self::default()
        }
    }

    pub fn restart(&mut self, now: i64) {
        let blocks = std::mem::take(&mut self.blocks);
        for (_, block) in blocks {
            self.recycle_block(block);
        }
        self.slew_scratch.clear();
        self.emitted_until = if self.continuous {
            frame_at(now) / FRAMES as i64 * FRAMES as i64
        } else {
            0
        };
        self.clock_block = None;
        self.clock_epoch = self.clock_epoch.wrapping_add(1);
    }

    fn recycle_block(&mut self, block: Box<[i32; SAMPLES]>) {
        if self.block_pool.len() < BLOCK_POOL_LIMIT {
            self.block_pool.push(block);
        }
    }

    fn sync_clock(&mut self, now: i64) -> i64 {
        let clock = frame_at(now).max(0) / FRAMES as i64;
        let oldest = (clock - BLOCK_WINDOW).max(0);
        let newest = clock + BLOCK_WINDOW;
        if self
            .clock_block
            .is_some_and(|last| clock < last - BLOCK_WINDOW)
        {
            while let Some((_, block)) = self.blocks.pop_first() {
                self.recycle_block(block);
            }
            self.clock_epoch = self.clock_epoch.wrapping_add(1);
            self.emitted_until = clock * FRAMES as i64;
        }
        self.clock_block = Some(clock);
        while self
            .blocks
            .first_key_value()
            .is_some_and(|(&block, _)| block < oldest)
        {
            if let Some((_, block)) = self.blocks.pop_first() {
                self.recycle_block(block);
            }
        }
        while self
            .blocks
            .last_key_value()
            .is_some_and(|(&block, _)| block >= newest)
        {
            if let Some((_, block)) = self.blocks.pop_last() {
                self.recycle_block(block);
            }
        }
        self.emitted_until = self.emitted_until.max(oldest * FRAMES as i64);
        newest * FRAMES as i64
    }

    #[cfg(test)]
    pub fn push(&mut self, pcm: &Pcm, channels: u32, now: i64) {
        if channels == 0 {
            return;
        }
        let newest = self.sync_clock(now);
        self.push_at(
            &pcm.samples,
            channels as usize,
            newest,
            frame_at(pcm.qpc).max(0),
            self.emitted_until,
        );
    }

    #[cfg(test)]
    pub fn push_stream(&mut self, pcm: &Pcm, channels: u32, now: i64, cursor: &mut StreamCursor) {
        self.push_timed(
            TimedInput {
                samples: &pcm.samples,
                qpc: pcm.qpc,
                discontinuous: pcm.discontinuous,
                channels,
                slew: true,
            },
            now,
            cursor,
        );
    }

    pub fn push_stream_samples(
        &mut self,
        samples: &[i16],
        qpc: i64,
        discontinuous: bool,
        channels: u32,
        now: i64,
        cursor: &mut StreamCursor,
    ) {
        self.push_timed(
            TimedInput {
                samples,
                qpc,
                discontinuous,
                channels,
                slew: true,
            },
            now,
            cursor,
        );
    }

    pub fn push_process(&mut self, pcm: &Pcm, now: i64, cursor: &mut StreamCursor) {
        self.push_timed(
            TimedInput {
                samples: &pcm.samples,
                qpc: pcm.qpc,
                discontinuous: pcm.discontinuous,
                channels: 2,
                slew: false,
            },
            now,
            cursor,
        );
    }

    pub fn keep_timeline(&mut self) {
        self.continuous = true;
    }

    /// True while blocks wait to settle or the timeline must keep emitting, so the owner should poll soon.
    pub fn pending(&self) -> bool {
        self.continuous || !self.blocks.is_empty()
    }
}

struct TimedInput<'a> {
    samples: &'a [i16],
    qpc: i64,
    discontinuous: bool,
    channels: u32,
    slew: bool,
}

impl StereoMix {
    fn push_timed(&mut self, input: TimedInput<'_>, now: i64, cursor: &mut StreamCursor) {
        let TimedInput {
            samples,
            qpc,
            discontinuous,
            channels,
            slew,
        } = input;
        let channels = channels as usize;
        let frames = samples.len().checked_div(channels).unwrap_or(0);
        if frames == 0 || !endpoint_qpc_is_plausible(qpc, now) {
            return;
        }
        let qpc_frame = frame_at(qpc).max(0);
        let newest = self.sync_clock(now);
        if cursor.clock_epoch != self.clock_epoch {
            *cursor = StreamCursor {
                clock_epoch: self.clock_epoch,
                ..StreamCursor::default()
            };
        }
        let expected = cursor.next_frame.unwrap_or(qpc_frame);
        let drift = qpc_frame - expected;
        let (start, correction) = if !slew
            || discontinuous
            || drift.abs() >= i64::from(PCM_RATE) / 20
            || expected < self.emitted_until
        {
            (qpc_frame, 0)
        } else if drift.abs() > DRIFT_TOLERANCE && frames > 1 {
            (expected, drift.signum())
        } else {
            (expected, 0)
        };
        let end = if correction == 0 {
            self.push_at(samples, channels, newest, start, expected)
        } else {
            let output_frames = (frames as i64 + correction) as usize;
            let mut resampled = std::mem::take(&mut self.slew_scratch);
            resampled.clear();
            resampled.reserve(output_frames * channels);
            let steps = (output_frames - 1).max(1);
            for frame in 0..output_frames {
                let position = frame * (frames - 1);
                let left = position / steps;
                let right = (left + 1).min(frames - 1);
                let fraction = (position % steps) as f64 / steps as f64;
                for channel in 0..channels {
                    let first = f64::from(samples[left * channels + channel]);
                    let second = f64::from(samples[right * channels + channel]);
                    resampled.push((first + (second - first) * fraction).round() as i16);
                }
            }
            let end = self.push_at(&resampled, channels, newest, start, expected);
            self.slew_scratch = resampled;
            end
        };
        // Frames already queued by this endpoint must only be counted once.
        if let Some(end) = end {
            cursor.next_frame = Some(end);
        }
    }

    fn push_at(
        &mut self,
        samples: &[i16],
        channels: usize,
        newest: i64,
        start: i64,
        minimum: i64,
    ) -> Option<i64> {
        let mut frame = start.max(self.emitted_until).max(minimum);
        let frames = samples.len() / channels;
        let skip = ((frame - start) as usize).min(frames);
        let count = ((newest - frame).max(0) as usize).min(frames - skip);
        if count == 0 {
            return None;
        }
        let mut input = &samples[skip * channels..(skip + count) * channels];
        while input.len() >= channels {
            let block = frame / FRAMES as i64;
            let offset = (frame % FRAMES as i64) as usize;
            let count = (FRAMES - offset).min(input.len() / channels);
            let output = match self.blocks.entry(block) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let fresh = if let Some(mut recycled) = self.block_pool.pop() {
                        recycled.fill(0);
                        recycled
                    } else {
                        Box::new([0; SAMPLES])
                    };
                    entry.insert(fresh)
                }
            };
            let (head, rest) = input.split_at(count * channels);
            let dst = output[offset * 2..].as_chunks_mut::<2>().0;
            match channels {
                2 => {
                    for (src, stereo) in head.as_chunks::<2>().0.iter().zip(dst) {
                        stereo[0] += i32::from(src[0]);
                        stereo[1] += i32::from(src[1]);
                    }
                }
                1 => {
                    for (&sample, stereo) in head.iter().zip(dst) {
                        let s = i32::from(sample);
                        stereo[0] += s;
                        stereo[1] += s;
                    }
                }
                _ => {
                    for (samples, stereo) in head.chunks_exact(channels).zip(dst) {
                        stereo[0] += i32::from(samples[0]);
                        stereo[1] += i32::from(samples[channels - 1]);
                    }
                }
            }
            frame += count as i64;
            input = rest;
        }
        Some(frame)
    }

    #[cfg(test)]
    pub fn take_ready(&mut self, now: i64) -> Option<Pcm> {
        self.take_until(now, now.saturating_sub(SETTLE))
    }

    #[cfg(test)]
    pub fn take_until(&mut self, now: i64, cutoff: i64) -> Option<Pcm> {
        let mut samples = Vec::new();
        let qpc = self.take_until_into(now, cutoff, &mut samples)?;
        Some(Pcm {
            discontinuous: false,
            qpc,
            samples,
        })
    }

    pub fn take_ready_into(&mut self, now: i64, out: &mut Vec<i16>) -> Option<i64> {
        self.take_until_into(now, now.saturating_sub(SETTLE), out)
    }

    pub fn take_until_into(&mut self, now: i64, cutoff: i64, out: &mut Vec<i16>) -> Option<i64> {
        self.sync_clock(now);
        let block = if self.continuous {
            self.emitted_until / FRAMES as i64
        } else {
            *self.blocks.first_key_value()?.0
        };
        let end = (block + 1) * FRAMES as i64;
        if end > frame_at(cutoff) {
            return None;
        }
        self.emitted_until = end;
        out.clear();
        if let Some(samples) = self.blocks.remove(&block) {
            out.reserve(SAMPLES);
            for &sample in samples.as_slice() {
                let abs = sample.abs();
                if abs <= 24_000 {
                    out.push(sample as i16);
                } else {
                    let loud = abs - 24_000;
                    let level = 24_000 + (8_767 * i64::from(loud) / i64::from(8_767 + loud)) as i32;
                    out.push((level * sample.signum()) as i16);
                }
            }
            self.recycle_block(samples);
        } else {
            out.resize(SAMPLES, 0);
        }
        Some(block * (TICKS / 100))
    }
}

fn frame_at(qpc: i64) -> i64 {
    ((i128::from(qpc) * i128::from(PCM_RATE) + i128::from(TICKS / 2)) / i128::from(TICKS)) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qpc_after(frames: i64) -> i64 {
        TICKS + frames * TICKS / i64::from(PCM_RATE)
    }

    #[test]
    fn stream_anchors_jittery_packets_without_gaps_or_spikes() {
        let mut mix = StereoMix::continuous(TICKS);
        let mut next = StreamCursor::default();
        let mut pcm = Pcm {
            discontinuous: false,
            samples: [700, -900].repeat(FRAMES),
            qpc: TICKS,
        };
        let jitter = [0, 1, -1, 10, -10, 3, -7, 0];
        for (packet, offset) in jitter.into_iter().enumerate() {
            let start = (packet * FRAMES) as i64;
            pcm.qpc = qpc_after(start + offset);
            mix.push_stream(&pcm, 2, qpc_after(start), &mut next);
            assert_eq!(
                next.next_frame,
                Some(i64::from(PCM_RATE) + start + FRAMES as i64)
            );
        }
        let end = qpc_after((jitter.len() * FRAMES) as i64);
        for _ in jitter {
            assert_eq!(mix.take_until(end, end).unwrap().samples, pcm.samples);
        }
    }

    #[test]
    fn stream_slews_clock_drift_in_both_directions() {
        let packets = 64;
        for drift in [-1, 1] {
            let mut mix = StereoMix::continuous(TICKS);
            let mut next = StreamCursor::default();
            let mut pcm = Pcm {
                discontinuous: false,
                samples: (0..FRAMES as i16)
                    .flat_map(|frame| [1000 + 10 * frame, -2000 - 10 * frame])
                    .collect(),
                qpc: TICKS,
            };
            for packet in 0..packets {
                let start = packet * FRAMES as i64;
                pcm.qpc = qpc_after(start + packet * drift);
                mix.push_stream(&pcm, 2, qpc_after(start), &mut next);
            }

            let output_frames = packets * FRAMES as i64 + (packets - 25) * drift;
            assert_eq!(next.next_frame, Some(i64::from(PCM_RATE) + output_frames));
            let end = qpc_after(output_frames + FRAMES as i64);
            let samples: Vec<_> = std::iter::from_fn(|| mix.take_until(end, end))
                .flat_map(|pcm| pcm.samples)
                .collect();
            for frame in samples[..output_frames as usize * 2].as_chunks::<2>().0 {
                assert!((1000..=5790).contains(&frame[0]));
                assert_eq!(frame[1], -1000 - frame[0]);
            }
            let first_slew_midpoint = (25 * FRAMES + (FRAMES as i64 + drift) as usize / 2) * 2;
            assert_eq!(samples[first_slew_midpoint..][..2], [3395, -4395]);
        }
    }

    #[test]
    fn stream_reanchors_when_output_overtakes_the_next_frame() {
        let resume = qpc_after(FRAMES as i64);
        let resume_frame = frame_at(resume);
        for drift in [DRIFT_TOLERANCE, DRIFT_TOLERANCE + 1] {
            let mut mix = StereoMix::continuous(TICKS);
            let mut next = StreamCursor::default();
            let mut pcm = Pcm {
                discontinuous: false,
                samples: [700, -900].repeat(FRAMES - drift as usize),
                qpc: TICKS,
            };
            mix.push_stream(&pcm, 2, TICKS, &mut next);
            assert_eq!(next.next_frame, Some(resume_frame - drift));
            mix.take_until(resume, resume).unwrap();
            assert_eq!(mix.emitted_until, resume_frame);

            pcm.qpc = resume;
            pcm.samples = (0..FRAMES as i16)
                .flat_map(|frame| [700 + frame, -900 - frame])
                .collect();
            mix.push_stream(&pcm, 2, resume, &mut next);

            assert_eq!(next.next_frame, Some(resume_frame + FRAMES as i64));
            let end = qpc_after(2 * FRAMES as i64);
            assert_eq!(mix.take_until(end, end).unwrap().samples, pcm.samples);
        }
    }

    #[test]
    fn stream_slews_two_frame_packets_and_preserves_single_frames() {
        let start = FRAMES as i64;
        let start_frame = frame_at(qpc_after(start));
        for drift in [-(DRIFT_TOLERANCE + 1), DRIFT_TOLERANCE + 1] {
            for (input, output) in [
                (vec![100, -200], vec![100, -200]),
                (
                    vec![100, -200, 300, -600],
                    if drift > 0 {
                        vec![100, -200, 200, -400, 300, -600]
                    } else {
                        vec![100, -200]
                    },
                ),
            ] {
                let mut mix = StereoMix::continuous(qpc_after(start));
                let mut next = StreamCursor {
                    next_frame: Some(start_frame),
                    ..StreamCursor::default()
                };
                let pcm = Pcm {
                    discontinuous: false,
                    samples: input,
                    qpc: qpc_after(start + drift),
                };
                mix.push_stream(&pcm, 2, qpc_after(start), &mut next);

                assert_eq!(
                    next.next_frame,
                    Some(start_frame + (output.len() / 2) as i64)
                );
                let end = qpc_after(start + FRAMES as i64);
                let block = mix.take_until(end, end).unwrap();
                assert_eq!(block.samples[..output.len()], output);
                assert!(
                    block.samples[output.len()..]
                        .iter()
                        .all(|&sample| sample == 0)
                );
            }
        }
    }

    #[test]
    fn process_overlap_trims_three_frames_and_still_sums_distinct_pids() {
        let mut mix = StereoMix::default();
        let mut pid = StreamCursor::default();
        let mut other_pid = StreamCursor::default();
        let mut pcm = Pcm {
            samples: vec![100; 960],
            qpc: qpc_after(0),
            discontinuous: false,
        };
        let now = qpc_after(1440);
        mix.push_process(&pcm, now, &mut pid);
        pcm.qpc = qpc_after(477);
        mix.push_process(&pcm, now, &mut pid);
        let block = mix.take_until(now, now).unwrap();
        assert_eq!(block.samples, vec![100; 960]);
        pcm.qpc = qpc_after(480);
        mix.push_process(&pcm, now, &mut other_pid);
        let block = mix.take_until(now, now).unwrap();
        assert_eq!(&block.samples[..954], &[200; 954]);
        assert_eq!(&block.samples[954..], &[100; 6]);

        pcm.qpc = qpc_after(972);
        pcm.discontinuous = true;
        mix.push_process(&pcm, now, &mut pid);
        let gap = mix.take_until(now, now).unwrap();
        assert_eq!(&gap.samples[..24], &[0; 24]);
        assert_eq!(&gap.samples[24..], &[100; 936]);
    }

    #[test]
    fn process_route_starts_on_first_pcm_then_emits_silence() {
        let mut mix = StereoMix::default();
        let now = qpc_after(4800);
        assert!(mix.take_until(now, now).is_none());
        let mut cursor = StreamCursor::default();
        let pcm = Pcm {
            samples: vec![100; 960],
            qpc: qpc_after(1440),
            discontinuous: false,
        };
        mix.push_process(&pcm, now, &mut cursor);
        let first = mix.take_until(now, now).unwrap();
        assert_eq!(first.qpc, pcm.qpc);
        mix.keep_timeline();
        assert_eq!(mix.take_until(now, now).unwrap().samples, vec![0; 960]);
    }

    #[test]
    fn endpoint_discontinuity_preserves_a_short_gap() {
        let mut mix = StereoMix::default();
        let mut cursor = StreamCursor::default();
        let mut pcm = Pcm {
            samples: vec![100; 960],
            qpc: qpc_after(0),
            discontinuous: false,
        };
        let now = qpc_after(1440);
        mix.push_stream(&pcm, 2, now, &mut cursor);
        pcm.qpc = qpc_after(480 + 12);
        pcm.discontinuous = true;
        mix.push_stream(&pcm, 2, now, &mut cursor);
        mix.take_until(now, now).unwrap();
        let resumed = mix.take_until(now, now).unwrap();
        assert_eq!(&resumed.samples[..24], &[0; 24]);
        assert_eq!(&resumed.samples[24..], &[100; 936]);
    }

    #[test]
    fn backward_packet_trims_same_endpoint_overlap_only() {
        let mut mix = StereoMix::continuous(TICKS);
        let mut endpoint = StreamCursor::default();
        let mut other = StreamCursor::default();
        let original = Pcm {
            discontinuous: false,
            samples: vec![1000; 6 * SAMPLES],
            qpc: TICKS,
        };
        mix.push_stream(&original, 2, TICKS, &mut endpoint);
        let overlap = Pcm {
            discontinuous: false,
            samples: vec![200; 6 * SAMPLES],
            qpc: qpc_after(FRAMES as i64),
        };
        mix.push_stream(&overlap, 2, overlap.qpc, &mut endpoint);
        let other_pcm = Pcm {
            discontinuous: false,
            samples: vec![300; SAMPLES],
            qpc: overlap.qpc,
        };
        mix.push_stream(&other_pcm, 2, overlap.qpc, &mut other);
        assert_eq!(
            endpoint.next_frame,
            Some(i64::from(PCM_RATE) + 7 * FRAMES as i64)
        );
        let end = qpc_after(7 * FRAMES as i64);
        for expected in [1000, 1300, 1000, 1000, 1000, 1000, 200] {
            assert_eq!(
                mix.take_until(end, end).unwrap().samples,
                vec![expected; SAMPLES]
            );
        }
    }

    #[test]
    fn endpoint_qpc_plausibility_accepts_high_latency_endpoints_and_rejects_outliers() {
        let now = 10 * TICKS;
        // Normal past packets and low-latency onboard loopback (+10 ms).
        assert!(endpoint_qpc_is_plausible(now - TICKS / 10, now));
        assert!(endpoint_qpc_is_plausible(now + TICKS / 100, now));
        // Bluetooth / HDMI / spatial audio loopback leads (+120 ms, +250 ms, +500 ms).
        assert!(endpoint_qpc_is_plausible(now + 12 * TICKS / 100, now));
        assert!(endpoint_qpc_is_plausible(now + TICKS / 4, now));
        assert!(endpoint_qpc_is_plausible(now + TICKS / 2, now));
        // Out-of-range future timestamps (+501 ms, +2.5 s, +60 s).
        assert!(!endpoint_qpc_is_plausible(
            now + TICKS / 2 + TICKS / 1000,
            now
        ));
        assert!(!endpoint_qpc_is_plausible(now + 5 * TICKS / 2, now));
        assert!(!endpoint_qpc_is_plausible(now + 60 * TICKS, now));
    }

    #[test]
    fn rejected_future_packet_does_not_advance_endpoint_cursor() {
        let mut mix = StereoMix::continuous(TICKS);
        let mut endpoint = StreamCursor::default();
        let mut pcm = Pcm {
            discontinuous: false,
            samples: vec![500; SAMPLES],
            qpc: TICKS,
        };
        mix.push_stream(&pcm, 2, TICKS, &mut endpoint);
        for future in [60 * TICKS, 5 * TICKS / 2] {
            pcm.qpc = future;
            mix.push_stream(&pcm, 2, TICKS, &mut endpoint);
        }
        pcm.qpc = qpc_after(FRAMES as i64);
        mix.push_stream(&pcm, 2, pcm.qpc, &mut endpoint);
        let end = qpc_after(2 * FRAMES as i64);
        assert_eq!(mix.take_until(end, end).unwrap().samples, pcm.samples);
        assert_eq!(mix.take_until(end, end).unwrap().samples, pcm.samples);
    }

    #[test]
    fn clock_reset_invalidates_endpoint_cursors() {
        let later = 10 * TICKS;
        let mut mix = StereoMix::continuous(later);
        let mut endpoint = StreamCursor::default();
        let before = Pcm {
            discontinuous: false,
            samples: vec![1000; SAMPLES],
            qpc: later,
        };
        mix.push_stream(&before, 2, later, &mut endpoint);
        let early = Pcm {
            discontinuous: false,
            samples: vec![500; SAMPLES],
            qpc: TICKS,
        };
        assert!(mix.take_until(TICKS, TICKS).is_none());
        mix.push_stream(&early, 2, TICKS, &mut endpoint);
        let end = qpc_after(FRAMES as i64);
        assert_eq!(mix.take_until(end, end).unwrap().samples, early.samples);
    }

    #[test]
    fn stream_preserves_silence_and_reanchors_after_a_gap() {
        let mut mix = StereoMix::continuous(TICKS);
        let mut next = StreamCursor::default();
        let mut pcm = Pcm {
            discontinuous: false,
            samples: [700, -900].repeat(FRAMES),
            qpc: TICKS,
        };
        mix.push_stream(&pcm, 2, TICKS, &mut next);
        let restart = (8 * FRAMES) as i64;
        pcm.qpc = qpc_after(restart);
        mix.push_stream(&pcm, 2, pcm.qpc, &mut next);
        assert_eq!(
            next.next_frame,
            Some(i64::from(PCM_RATE) + restart + FRAMES as i64)
        );
        pcm.qpc = qpc_after(restart + FRAMES as i64 - 1);
        mix.push_stream(&pcm, 2, pcm.qpc, &mut next);

        let end = qpc_after(restart + (2 * FRAMES) as i64);
        assert_eq!(mix.take_until(end, end).unwrap().samples, pcm.samples);
        for _ in 0..7 {
            assert_eq!(mix.take_until(end, end).unwrap().samples, vec![0; SAMPLES]);
        }
        for _ in 0..2 {
            assert_eq!(mix.take_until(end, end).unwrap().samples, pcm.samples);
        }
    }

    #[test]
    fn continuous_track_keeps_its_timeline_when_an_app_starts_late() {
        let mut mix = StereoMix::continuous(TICKS);
        let later = TICKS + TICKS / 100;
        mix.push(
            &Pcm {
                discontinuous: false,
                samples: vec![700, 800],
                qpc: later,
            },
            2,
            later,
        );
        let now = later + SETTLE + TICKS / 100;
        let silence = mix.take_ready(now).unwrap();
        assert_eq!(silence.qpc, TICKS);
        assert!(silence.samples.iter().all(|&sample| sample == 0));
        let audio = mix.take_ready(now).unwrap();
        assert_eq!(audio.qpc, later);
        assert_eq!(audio.samples[..2], [700, 800]);
    }

    #[test]
    fn aligns_offsets_duplicates_mono_and_ignores_already_emitted_frames() {
        let start = TICKS;
        let stereo = Pcm {
            discontinuous: false,
            samples: vec![100, 200, 32_000, -100, 100, 200],
            qpc: start,
        };
        let mic = Pcm {
            discontinuous: false,
            samples: vec![1000],
            qpc: start + TICKS / i64::from(PCM_RATE),
        };
        let mut mix = StereoMix::default();
        mix.push(&mic, 1, start);
        mix.push(&stereo, 2, start);
        assert!(mix.take_ready(start + SETTLE).is_none());
        let output = mix.take_ready(start + SETTLE + TICKS / 100).unwrap();
        assert_eq!(output.qpc, start);
        assert_eq!(output.samples[..6], [100, 200, 28_440, 900, 100, 200]);
        mix.push(&mic, 1, start);
        assert!(mix.take_ready(start + TICKS).is_none());
    }

    #[test]
    fn caps_audio_window_and_skips_old_silence_after_a_clock_jump() {
        let mut mix = StereoMix::continuous(TICKS);
        let pcm = Pcm {
            discontinuous: false,
            samples: vec![400; PCM_RATE as usize * 8],
            qpc: TICKS,
        };
        mix.push(&pcm, 1, TICKS);
        assert_eq!(mix.blocks.len(), BLOCK_WINDOW as usize);
        mix.push(
            &Pcm {
                discontinuous: false,
                qpc: 20 * TICKS,
                ..pcm
            },
            1,
            TICKS,
        );
        assert_eq!(mix.blocks.len(), BLOCK_WINDOW as usize);
        let output = mix.take_ready(20 * TICKS).unwrap();
        assert_eq!(output.qpc, 18 * TICKS);
        assert!(output.samples.iter().all(|&sample| sample == 0));
        assert!(mix.blocks.is_empty());
    }
}
