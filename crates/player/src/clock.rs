use std::time::Instant;

/// Wall clock used when no audio device drives playback.
pub(crate) struct Clock {
    base: f64,
    since: Option<Instant>,
    speed: f64,
}

impl Clock {
    pub fn new() -> Self {
        Self {
            base: 0.0,
            since: None,
            speed: 1.0,
        }
    }

    pub fn now(&self) -> f64 {
        self.base
            + self
                .since
                .map_or(0.0, |since| since.elapsed().as_secs_f64() * self.speed)
    }

    pub fn start(&mut self, at: f64, speed: f32) {
        self.base = at;
        self.speed = f64::from(speed);
        self.since = Some(Instant::now());
    }

    pub fn stop(&mut self) {
        self.base = self.now();
        self.since = None;
    }
}

/// Media time being heard: what was written minus what is still queued in the device.
pub(crate) fn audio_position(
    written_end: f64,
    written_seconds: f64,
    played_seconds: f64,
    speed: f32,
) -> f64 {
    written_end - (written_seconds - played_seconds).max(0.0) * f64::from(speed)
}
