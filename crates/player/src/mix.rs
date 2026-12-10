//! Pure live audio mixer. Gains follow `editor.rs` export rules so preview matches export.

/// Output sample rate of the mixer and the WASAPI stream (stereo, `f32`).
pub const RATE: u32 = 48_000;

#[derive(Clone, Debug, PartialEq)]
pub struct TrackMix {
    pub muted: bool,
    /// `0.0..=2.0`.
    pub volume: f32,
    pub fade_in: bool,
    pub fade_out: bool,
    /// Half-open `[start, end)` ranges in seconds that are silenced.
    pub muted_ranges: Vec<[f64; 2]>,
}

impl Default for TrackMix {
    fn default() -> Self {
        Self {
            muted: false,
            volume: 1.0,
            fade_in: false,
            fade_out: false,
            muted_ranges: Vec::new(),
        }
    }
}

impl TrackMix {
    /// Same "edited" test `editor.rs` uses to decide whether Combined Mix must be rebuilt.
    pub fn is_edited(&self) -> bool {
        self.muted
            || self.volume != 1.0
            || self.fade_in
            || self.fade_out
            || !self.muted_ranges.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MixConfig {
    /// `0.0..=1.0`.
    pub master_volume: f32,
    pub master_muted: bool,
    pub trim_start: f64,
    /// Clamped to the clip duration by the player; `f64::INFINITY` means "to the end".
    pub trim_end: f64,
    pub solo_track: Option<usize>,
    pub tracks: Vec<TrackMix>,
    /// Track 0 is "Combined Mix" (a premix of tracks `1..`).
    pub has_combined_mix: bool,
}

impl Default for MixConfig {
    fn default() -> Self {
        Self {
            master_volume: 1.0,
            master_muted: false,
            trim_start: 0.0,
            trim_end: f64::INFINITY,
            solo_track: None,
            tracks: Vec::new(),
            has_combined_mix: false,
        }
    }
}

/// Whether source track `index` of `count` is audible under the timeline mix rules.
pub fn track_active(mix: &MixConfig, index: usize, count: usize) -> bool {
    if index >= count {
        return false;
    }
    if let Some(solo) = mix.solo_track {
        return index == solo;
    }
    if !mix.has_combined_mix || count < 2 {
        return true;
    }
    let individual_edited = mix.tracks.iter().skip(1).any(TrackMix::is_edited);
    // Combined Mix already contains tracks 1.., so play exactly one of the two to avoid double loudness.
    (index == 0) != individual_edited
}

/// Gain of track `index` at media time `t`, before master volume.
pub fn track_gain(mix: &MixConfig, index: usize, t: f64) -> f32 {
    let default = TrackMix::default();
    let track = mix.tracks.get(index).unwrap_or(&default);
    if track.muted
        || track
            .muted_ranges
            .iter()
            .any(|range| range[0] <= t && t < range[1])
    {
        return 0.0;
    }
    let (lo, hi) = (mix.trim_start, mix.trim_end);
    // Matches the timeline export envelope.
    let fade = (0.5f64).min((hi - lo) / 2.0).max(1e-9);
    let attack = if track.fade_in {
        ((t - lo) / fade).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let release = if track.fade_out {
        ((hi - t) / fade).clamp(0.0, 1.0)
    } else {
        1.0
    };
    track.volume.clamp(0.0, 2.0) * (attack * release) as f32
}

/// Decoded stereo interleaved `f32` audio of one track; `samples[0]` plays at `start` seconds.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub start: f64,
    pub rate: u32,
    pub samples: &'a [f32],
}

impl Source<'_> {
    /// Linearly interpolated stereo frame at media time `t`; silence outside the decoded data.
    fn frame_at(&self, t: f64) -> [f32; 2] {
        let frames = self.samples.len() / 2;
        let position = (t - self.start) * f64::from(self.rate);
        if position < 0.0 || frames == 0 {
            return [0.0; 2];
        }
        let index = position as usize;
        if index >= frames {
            return [0.0; 2];
        }
        let next = (index + 1).min(frames - 1);
        let fraction = (position - index as f64) as f32;
        let read = |frame: usize, channel: usize| self.samples[frame * 2 + channel];
        [0, 1].map(|channel| {
            let a = read(index, channel);
            a + fraction * (read(next, channel) - a)
        })
    }
}

/// Mixes `out.len() / 2` stereo frames at [`RATE`]. Output frame `k` plays media time
/// `start + k * speed / RATE`, so `speed != 1.0` linearly resamples every source.
pub fn mix_audio_block(
    sources: &[Source<'_>],
    mix: &MixConfig,
    start: f64,
    speed: f32,
    out: &mut [f32],
) {
    out.fill(0.0);
    let master = if mix.master_muted {
        0.0
    } else {
        mix.master_volume.clamp(0.0, 1.0)
    };
    if master == 0.0 {
        return;
    }
    let step = f64::from(speed) / f64::from(RATE);
    let default_track = TrackMix::default();
    let (lo, hi) = (mix.trim_start, mix.trim_end);
    let fade = (0.5f64).min((hi - lo) / 2.0).max(1e-9);
    for (index, source) in sources.iter().enumerate() {
        if !track_active(mix, index, sources.len()) || source.samples.is_empty() {
            continue;
        }
        let track = mix.tracks.get(index).unwrap_or(&default_track);
        let volume = track.volume.clamp(0.0, 2.0);
        if track.muted || volume == 0.0 {
            continue;
        }
        let constant_gain = !track.fade_in && !track.fade_out && track.muted_ranges.is_empty();
        let frames_in = source.samples.len() / 2;
        if constant_gain && speed == 1.0 && source.rate == RATE {
            let pos0 = (start - source.start) * f64::from(RATE);
            let frac = (pos0 - pos0.floor()) as f32;
            let base = pos0.floor() as isize;
            if frac.abs() < 1e-4 {
                for (k, frame) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let i = base + k as isize;
                    if i >= 0 && (i as usize) < frames_in {
                        let s = i as usize * 2;
                        frame[0] += source.samples[s] * volume;
                        frame[1] += source.samples[s + 1] * volume;
                    }
                }
            } else {
                for (k, frame) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let i = base + k as isize;
                    if i >= 0 && (i as usize) < frames_in {
                        let idx = i as usize;
                        let next = (idx + 1).min(frames_in - 1);
                        let a0 = source.samples[idx * 2];
                        let a1 = source.samples[idx * 2 + 1];
                        let b0 = source.samples[next * 2];
                        let b1 = source.samples[next * 2 + 1];
                        frame[0] += (a0 + frac * (b0 - a0)) * volume;
                        frame[1] += (a1 + frac * (b1 - a1)) * volume;
                    }
                }
            }
            continue;
        }
        for (k, frame) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let t = start + k as f64 * step;
            let gain = if constant_gain {
                volume
            } else {
                if track
                    .muted_ranges
                    .iter()
                    .any(|range| range[0] <= t && t < range[1])
                {
                    continue;
                }
                let attack = if track.fade_in {
                    ((t - lo) / fade).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let release = if track.fade_out {
                    ((hi - t) / fade).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                volume * (attack * release) as f32
            };
            if gain == 0.0 {
                continue;
            }
            let [left, right] = source.frame_at(t);
            frame[0] += left * gain;
            frame[1] += right * gain;
        }
    }
    for sample in out.iter_mut() {
        *sample = (*sample * master).clamp(-1.0, 1.0);
    }
}
