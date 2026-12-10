//! Shared microphone level-meter timing, curve, and start/stop serialization.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nexory_service::MicMeterSample;

/// Refresh cadence for live microphone level meters (~15 Hz).
pub const METER_INTERVAL: Duration = Duration::from_millis(66);
/// Continuous silence duration before showing the "no mic signal" hint.
pub const SILENCE_HINT_SECONDS: u64 = 10;

/// Serializes `mic_meter_start` / `mic_meter_stop` across background threads so an earlier start
/// never completes after a later stop and leaks an open WASAPI microphone stream.
pub static METER_GATE: Mutex<()> = Mutex::new(());

/// Perceptual square-root level curve clamped to `[0, 1]`.
pub fn meter_fill(level: f32) -> f32 {
    level.max(0.0).sqrt().min(1.0)
}

/// Quantized visual state used to skip redundant UI repaints when the meter bar hasn't moved.
pub fn mic_visual_key(sample: Option<MicMeterSample>) -> Option<(u16, bool)> {
    sample.map(|s| {
        (
            (meter_fill(s.level) * 200.0).round() as u16,
            s.active && s.silent_seconds >= SILENCE_HINT_SECONDS,
        )
    })
}

/// Advances `generation` and returns the new token.
pub fn next_generation(generation: &AtomicU64) -> u64 {
    generation.fetch_add(1, Ordering::AcqRel) + 1
}
