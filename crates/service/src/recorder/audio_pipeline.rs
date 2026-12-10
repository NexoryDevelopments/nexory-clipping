use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nexory_capture::{AudioInput, Pcm, ProcessAudio, WakeEvent, running_audio_apps};
use nexory_core::{AudioMode, Result};
use nexory_encode::{AudioEncoder, Format, Packet, TICKS, qpc_now};

use crate::audio_mix::{StereoMix, StreamCursor, endpoint_qpc_is_plausible};

use super::*;

pub(super) struct Audio {
    pub(super) input: Option<AudioInput>,
    pub(super) mix_cursor: StreamCursor,
    pub(super) device_id: Option<String>,
    pub(super) problem: Option<String>,
    pub(super) encoder: AudioEncoder,
    pub(super) loopback: bool,
    pub(super) retry_at: Instant,
    pub(super) rejected_qpc_packets: u64,
    pub(super) last_qpc_warn: Option<Instant>,
    pub(super) silent_since: Option<Instant>,
    pub(super) silence_hint_sent: bool,
}

pub(super) fn update_mic_silence(
    silent_since: &mut Option<Instant>,
    silence_hint_sent: &mut bool,
    peak_rms: f32,
    now: Instant,
) -> bool {
    if peak_rms > 0.0 {
        *silent_since = None;
        *silence_hint_sent = false;
        return false;
    }
    let since = *silent_since.get_or_insert(now);
    if !*silence_hint_sent && now.saturating_duration_since(since) >= Duration::from_secs(10) {
        *silence_hint_sent = true;
        return true;
    }
    false
}

pub(super) fn report_audio_open_error(
    current_problem: &mut Option<String>,
    events: &Events,
    source: &str,
    error: &dyn std::fmt::Display,
    access_denied: bool,
) {
    let problem = if access_denied {
        "Microphone access is blocked in Windows privacy settings (ms-settings:privacy-microphone)"
            .to_owned()
    } else {
        format!("{source} unavailable · retrying: {error}")
    };
    if current_problem.as_ref() != Some(&problem) {
        if access_denied {
            let _ = events.send(Event::Issue(crate::diagnostics::Issue::Audio));
        }
        capture_problem(events, problem.clone());
        *current_problem = Some(problem);
    }
}

impl Audio {
    pub(super) fn name(loopback: bool) -> &'static str {
        if loopback {
            "Playback audio"
        } else {
            "Microphone"
        }
    }

    pub(super) fn poll_device(&mut self, events: &Events, wake: &Arc<WakeEvent>) {
        let source = Self::name(self.loopback);
        if let Some(input) = &self.input
            && input.take_timestamp_fallback()
        {
            let _ = events.send(Event::Issue(crate::diagnostics::Issue::Audio));
            capture_problem(
                events,
                format!("{source} hardware timestamps failed; using QPC fallback clock"),
            );
        }
        if self.input.as_ref().is_some_and(AudioInput::needs_reopen) {
            self.input = None;
            self.mix_cursor = StreamCursor::default();
            self.retry_at = Instant::now();
            self.silent_since = None;
            self.silence_hint_sent = false;
        }
        if Instant::now() < self.retry_at {
            return;
        }
        self.retry_at = Instant::now() + RECONNECT_DELAY;
        let next = AudioInput::default_device_id(self.loopback).and_then(|id| {
            if self.input.is_some() && self.device_id.as_ref() == Some(&id) {
                return Ok(None);
            }
            self.input = None;
            self.mix_cursor = StreamCursor::default();
            let input = AudioInput::open_with_wake(&id, self.loopback, Some(wake.clone()))?;
            Ok(Some((input, id)))
        });
        match next {
            Ok(Some((input, id))) => {
                if self.problem.take().is_some() || self.device_id.is_some() {
                    status(events, format!("{source} connected"));
                }
                self.input = Some(input);
                self.device_id = Some(id);
                self.rejected_qpc_packets = 0;
                self.last_qpc_warn = None;
                self.silent_since = None;
                self.silence_hint_sent = false;
                if !self.loopback {
                    let health = nexory_capture::check_microphone_health();
                    if health.access_denied {
                        let _ = events.send(Event::Issue(crate::diagnostics::Issue::Audio));
                        capture_problem(
                            events,
                            "Microphone access is blocked in Windows privacy settings (ms-settings:privacy-microphone)".into(),
                        );
                    } else if health.muted {
                        status(events, "Microphone is muted in Windows audio settings");
                    } else if health.available && health.volume <= 0.001 {
                        status(
                            events,
                            "Microphone volume is set to 0% in Windows audio settings",
                        );
                    }
                }
            }
            Ok(None) => {
                if let Some(input) = &self.input {
                    let dropped = input.take_dropped();
                    if dropped != 0 {
                        capture_problem(events, format!("{source} dropped {dropped} audio frames"));
                    }
                }
            }
            Err(error) => {
                self.input = None;
                self.mix_cursor = StreamCursor::default();
                self.silent_since = None;
                self.silence_hint_sent = false;
                let access_denied =
                    !self.loopback && nexory_capture::check_microphone_health().access_denied;
                report_audio_open_error(&mut self.problem, events, source, &error, access_denied);
            }
        }
    }
}

pub(super) struct AppAudio {
    pub(super) name: String,
    pub(super) inputs: BTreeMap<u32, AppInput>,
    pub(super) mix: StereoMix,
    pub(super) encoder: AudioEncoder,
    pub(super) problems: BTreeSet<String>,
    pub(super) suppressed: bool,
    pub(super) scan_failed: bool,
}

impl AppAudio {
    pub(super) fn record_poll_outcome(
        &mut self,
        events: &Events,
        problems: Vec<String>,
        had_ready_success: bool,
    ) {
        if problems.is_empty() && !self.suppressed && !self.scan_failed && had_ready_success {
            self.problems.clear();
        }
        for problem in problems {
            app_audio_problem(events, self, problem);
        }
    }
}

pub(super) struct AppInput {
    pub(super) capture: ProcessAudio,
    pub(super) route_cursor: StreamCursor,
    pub(super) mix_cursor: StreamCursor,
}

impl AppInput {
    pub(super) fn feed(
        &mut self,
        route: &mut StereoMix,
        combined: &mut Option<(StereoMix, AudioEncoder)>,
        now: i64,
    ) -> Result<()> {
        self.capture.drain(|pcm: &Pcm| {
            route.push_process(pcm, now, &mut self.route_cursor);
            if let Some((mix, _)) = combined {
                mix.push_process(pcm, now, &mut self.mix_cursor);
            }
        })
    }

    pub(super) fn stop(
        self,
        route: &mut StereoMix,
        combined: &mut Option<(StereoMix, AudioEncoder)>,
        now: Option<i64>,
    ) -> Result<()> {
        let Self {
            capture,
            mut route_cursor,
            mut mix_cursor,
        } = self;
        capture.stop(|pcm| {
            if let Some(now) = now {
                route.push_process(pcm, now, &mut route_cursor);
                if let Some((mix, _)) = combined {
                    mix.push_process(pcm, now, &mut mix_cursor);
                }
            }
        })
    }
}

pub(super) fn app_audio_problem(events: &Events, route: &mut AppAudio, message: String) {
    if route.problems.insert(message.clone()) {
        capture_problem(events, format!("Audio from {}: {message}", route.name));
    }
}

pub(super) fn selected_audio_tracks<'a>(
    apps: &'a [String],
    game_exe: Option<&'a str>,
) -> impl Iterator<Item = (u8, &'a str)> {
    game_exe
        .map(|_| (PLAYBACK_TRACK, "auto-game"))
        .into_iter()
        .chain(
            apps.iter()
                .enumerate()
                .filter(move |(_, name)| {
                    name.as_str() != "auto-game"
                        && !game_exe.is_some_and(|exe| name.eq_ignore_ascii_case(exe))
                })
                .map(|(index, name)| (4 + index as u8, name.as_str())),
        )
}

impl<'a> Active<'a> {
    pub(super) fn poll_audio(&mut self) -> Result<()> {
        let now = (!self.audio.is_empty()).then(qpc_now).transpose()?;
        for index in 0..self.audio.len() {
            self.audio[index].poll_device(self.events, &self.wake);
            let Some(mut input) = self.audio[index].input.take() else {
                continue;
            };
            let latency = input.stream_latency_ticks();
            let mut count = 0usize;
            let drained = input.drain(32, |pcm| {
                count += 1;
                self.encode_endpoint(index, pcm, latency, now)
            });
            if count == 32 {
                self.wake.signal();
            }
            match drained {
                Ok(true) => {
                    if !self.awaiting_video && !self.audio[index].loopback {
                        let peak_rms = input.peak_rms();
                        let track = &mut self.audio[index];
                        if update_mic_silence(
                            &mut track.silent_since,
                            &mut track.silence_hint_sent,
                            peak_rms,
                            Instant::now(),
                        ) {
                            status(
                                self.events,
                                "Microphone is receiving silence — check hardware mute switch",
                            );
                        }
                    }
                    self.audio[index].input = Some(input);
                }
                Ok(false) => {
                    self.audio[index].mix_cursor = StreamCursor::default();
                    self.audio[index].retry_at = Instant::now();
                    self.audio[index].silent_since = None;
                    self.audio[index].silence_hint_sent = false;
                }
                Err(error) => {
                    self.audio[index].input = Some(input);
                    return Err(error);
                }
            }
        }
        if !self.app_audio.is_empty() {
            self.poll_app_audio()?;
        }
        if self.mix.is_some() {
            self.encode_mix(qpc_now()?, false)?;
        }
        Ok(())
    }

    pub(super) fn encode_endpoint(
        &mut self,
        index: usize,
        pcm: &Pcm,
        stream_latency_ticks: i64,
        observed_now: Option<i64>,
    ) -> Result<()> {
        let latency_offset = if self.audio[index].loopback {
            stream_latency_ticks.clamp(0, TICKS / 2)
        } else {
            0
        };
        let adjusted_qpc = pcm.qpc.saturating_sub(latency_offset);
        let now = match observed_now {
            Some(now) if endpoint_qpc_is_plausible(adjusted_qpc, now) => now,
            _ => qpc_now()?,
        };
        if !endpoint_qpc_is_plausible(adjusted_qpc, now) {
            let track = &mut self.audio[index];
            track.rejected_qpc_packets += 1;
            let should_warn = track
                .last_qpc_warn
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(10));
            if should_warn {
                let offset_ms = adjusted_qpc.saturating_sub(now) / 10_000;
                let count = track.rejected_qpc_packets;
                track.last_qpc_warn = Some(Instant::now());
                let _ = self
                    .events
                    .send(Event::Issue(crate::diagnostics::Issue::Audio));
                capture_problem(
                    self.events,
                    format!(
                        "{} rejected {count} audio packet(s) with implausible timestamp (+{offset_ms} ms)",
                        Audio::name(track.loopback),
                    ),
                );
            }
            return Ok(());
        }
        let mut packets = std::mem::take(&mut self.packet_scratch);
        packets.clear();
        let encoded = {
            let track = &mut self.audio[index];
            if let Some((mix, _)) = &mut self.mix {
                mix.push_stream_samples(
                    &pcm.samples,
                    adjusted_qpc,
                    pcm.discontinuous,
                    2,
                    now,
                    &mut track.mix_cursor,
                );
            }
            track
                .encoder
                .encode_pcm_with(&pcm.samples, adjusted_qpc, pcm.discontinuous, |packet| {
                    packets.push(packet);
                    Ok::<(), windows::core::Error>(())
                })
        };
        let mut emit_result: Result<()> = encoded.map_err(Into::into);
        if emit_result.is_ok() {
            for packet in packets.drain(..) {
                if let Err(error) = self.packet(packet) {
                    emit_result = Err(error);
                    break;
                }
            }
        }
        packets.clear();
        self.packet_scratch = packets;
        emit_result
    }

    pub(super) fn poll_app_audio(&mut self) -> Result<()> {
        let mut now = qpc_now()?;
        if Instant::now() >= self.app_scan {
            self.app_scan = Instant::now() + Duration::from_secs(1);
            let names = self
                .app_audio
                .iter()
                .map(|route| route.name.as_str())
                .collect::<Vec<_>>();
            let active = running_audio_apps(&names, self.game.map(|game| game.pid));
            now = qpc_now()?;
            match active {
                Ok(active) => {
                    for (route, (selected, suppressed)) in self.app_audio.iter_mut().zip(active) {
                        route.suppressed = suppressed;
                        route.scan_failed = false;
                        if suppressed {
                            app_audio_problem(
                                self.events,
                                route,
                                "Skipped because its processes are ancestors of the captured game"
                                    .into(),
                            );
                        }
                        let removed: Vec<_> = route
                            .inputs
                            .keys()
                            .copied()
                            .filter(|pid| !selected.contains(pid))
                            .collect();
                        for pid in removed {
                            let Some(input) = route.inputs.remove(&pid) else {
                                continue;
                            };
                            if let Err(error) = input.stop(&mut route.mix, &mut self.mix, Some(now))
                            {
                                route.scan_failed = true;
                                app_audio_problem(self.events, route, error.to_string());
                            }
                        }
                        for pid in selected {
                            if let std::collections::btree_map::Entry::Vacant(entry) =
                                route.inputs.entry(pid)
                            {
                                match ProcessAudio::open_with_wake(pid, Some(self.wake.clone())) {
                                    Ok(capture) => {
                                        entry.insert(AppInput {
                                            capture,
                                            route_cursor: StreamCursor::default(),
                                            mix_cursor: StreamCursor::default(),
                                        });
                                    }
                                    Err(error) => {
                                        route.scan_failed = true;
                                        app_audio_problem(self.events, route, error.to_string())
                                    }
                                }
                            }
                        }
                    }
                }
                Err(error) => eprintln!("Selected audio apps: {error}"),
            }
            now = qpc_now()?;
        }
        for index in 0..self.app_audio.len() {
            let route = &mut self.app_audio[index];
            let mut problems = Vec::new();
            let mut had_ready_success = false;
            route.inputs.retain(
                |_, input| match input.feed(&mut route.mix, &mut self.mix, now) {
                    Ok(()) => {
                        if input.capture.is_ready() {
                            had_ready_success = true;
                        }
                        true
                    }
                    Err(error) => {
                        problems.push(error.to_string());
                        false
                    }
                },
            );
            route.record_poll_outcome(self.events, problems, had_ready_success);
            self.encode_app_mix(index, now, false)?;
        }
        Ok(())
    }

    pub(super) fn encode_app_mix(&mut self, index: usize, now: i64, stopping: bool) -> Result<()> {
        let keep = !self.awaiting_video;
        self.encode_mix_loop(now, stopping, |active, samples, packets| {
            let route = &mut active.app_audio[index];
            encode_one_mix_block(
                &mut route.mix,
                &mut route.encoder,
                now,
                stopping,
                keep,
                samples,
                packets,
            )
        })
    }

    pub(super) fn encode_mix(&mut self, now: i64, stopping: bool) -> Result<()> {
        let keep = !self.awaiting_video && !self.app_audio.is_empty();
        self.encode_mix_loop(now, stopping, |active, samples, packets| {
            let Some((mix, encoder)) = &mut active.mix else {
                return Ok(false);
            };
            encode_one_mix_block(mix, encoder, now, stopping, keep, samples, packets)
        })
    }

    fn encode_mix_loop(
        &mut self,
        _now: i64,
        stopping: bool,
        mut step: impl FnMut(&mut Self, &mut Vec<i16>, &mut Vec<Packet>) -> Result<bool>,
    ) -> Result<()> {
        let mut samples = std::mem::take(&mut self.mix_scratch);
        let mut packets = std::mem::take(&mut self.packet_scratch);
        let mut result = Ok(());
        for _ in 0..if stopping { usize::MAX } else { 32 } {
            match step(self, &mut samples, &mut packets) {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
            for packet in packets.drain(..) {
                if let Err(error) = self.packet(packet) {
                    result = Err(error);
                    break;
                }
            }
            if result.is_err() {
                break;
            }
        }
        packets.clear();
        self.mix_scratch = samples;
        self.packet_scratch = packets;
        result
    }

    pub(super) fn stop_audio(&mut self, restart: bool) -> Result<()> {
        let clock = qpc_now();
        let now = clock.as_ref().ok().copied();
        let mut result: Result<()> = clock.map(|_| ()).map_err(Into::into);
        if self.awaiting_video {
            for track in &mut self.audio {
                if let Some(input) = track.input.take() {
                    input.stop(|_| {});
                }
                track.mix_cursor = StreamCursor::default();
                track.retry_at = Instant::now();
                track.silent_since = None;
                track.silence_hint_sent = false;
                if restart {
                    result = result.and(track.encoder.restart().map_err(Into::into));
                }
            }
            for route in &mut self.app_audio {
                for (_, input) in std::mem::take(&mut route.inputs) {
                    result = result.and(input.stop(&mut route.mix, &mut self.mix, None));
                }
                match now {
                    Some(now) => route.mix.restart(now),
                    None => route.mix = StereoMix::default(),
                }
                if restart {
                    result = result.and(route.encoder.restart().map_err(Into::into));
                }
            }
            self.app_scan = Instant::now();
            if let Some((mix, encoder)) = &mut self.mix {
                match now {
                    Some(now) => mix.restart(now),
                    None => *mix = StereoMix::default(),
                }
                if restart {
                    result = result.and(encoder.restart().map_err(Into::into));
                }
            }
            return result;
        }
        for index in 0..self.audio.len() {
            if let Some(input) = self.audio[index].input.take() {
                let latency = input.stream_latency_ticks();
                input.stop(|pcm| {
                    let encoded = self.encode_endpoint(index, pcm, latency, now);
                    if result.is_ok() {
                        result = encoded;
                    }
                });
            }
            self.audio[index].mix_cursor = StreamCursor::default();
            self.audio[index].retry_at = Instant::now();
            self.audio[index].silent_since = None;
            self.audio[index].silence_hint_sent = false;
        }
        for index in 0..self.app_audio.len() {
            let route = &mut self.app_audio[index];
            for (_, input) in std::mem::take(&mut route.inputs) {
                result = result.and(input.stop(&mut route.mix, &mut self.mix, now));
            }
            if let Some(now) = now {
                result = result.and(self.encode_app_mix(index, now, true));
                self.app_audio[index].mix.restart(now);
            }
        }
        self.app_scan = Instant::now();
        if let Some(now) = now {
            result = result.and(self.encode_mix(now, true));
            if let Some((mix, _)) = &mut self.mix {
                mix.restart(now);
            }
        }
        result.and(self.flush_audio_encoders(restart))
    }

    pub(super) fn flush_audio_encoders(&mut self, restart: bool) -> Result<()> {
        let mut result = Ok(());
        for index in 0..self.audio.len() {
            let packets = finish_audio(&mut self.audio[index].encoder, restart);
            result = result.and(self.write_audio_tail(packets));
        }
        for index in 0..self.app_audio.len() {
            let packets = finish_audio(&mut self.app_audio[index].encoder, restart);
            result = result.and(self.write_audio_tail(packets));
        }
        if let Some((_, encoder)) = &mut self.mix {
            let packets = finish_audio(encoder, restart);
            result = result.and(self.write_audio_tail(packets));
        }
        result
    }

    pub(super) fn write_audio_tail(
        &mut self,
        (packets, restarted): (
            windows::core::Result<Vec<Packet>>,
            windows::core::Result<()>,
        ),
    ) -> Result<()> {
        let mut result = Ok(());
        for packet in packets? {
            result = result.and(self.packet(packet));
        }
        result.and(restarted.map_err(Into::into))
    }

    pub(super) fn audio_names(&self) -> Vec<(u8, String)> {
        self.formats
            .iter()
            .filter_map(|(id, format)| {
                let Format::Audio(_) = format else {
                    return None;
                };
                let name = match *id {
                    PLAYBACK_TRACK
                        if self.game.is_some()
                            && self.config.audio_mode == AudioMode::SelectedApps =>
                    {
                        "Game Audio"
                    }
                    PLAYBACK_TRACK => "System Audio",
                    2 => "Microphone",
                    MIX_TRACK => "Combined Mix",
                    _ => self
                        .config
                        .audio_apps
                        .get(usize::from(*id - 4))
                        .map(String::as_str)?,
                };
                Some((*id, name.into()))
            })
            .collect()
    }
}

fn encode_one_mix_block(
    mix: &mut StereoMix,
    encoder: &mut AudioEncoder,
    now: i64,
    stopping: bool,
    keep_timeline: bool,
    samples: &mut Vec<i16>,
    packets: &mut Vec<Packet>,
) -> Result<bool> {
    let qpc = if stopping {
        mix.take_until_into(now, now, samples)
    } else {
        mix.take_ready_into(now, samples)
    };
    let Some(qpc) = qpc else {
        return Ok(false);
    };
    if keep_timeline {
        mix.keep_timeline();
    }
    packets.clear();
    encoder.encode_pcm_with(samples, qpc, false, |packet| {
        packets.push(packet);
        Ok::<(), windows::core::Error>(())
    })?;
    Ok(true)
}

pub(super) fn finish_audio(
    encoder: &mut AudioEncoder,
    restart: bool,
) -> (
    windows::core::Result<Vec<Packet>>,
    windows::core::Result<()>,
) {
    let packets = encoder.finish();
    let restarted = if restart { encoder.restart() } else { Ok(()) };
    (packets, restarted)
}
