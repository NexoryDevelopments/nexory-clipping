use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self};
use std::time::{Duration, Instant};

use nexory_capture::{PCM_RATE, Pcm, ProcessAudio, WakeEvent};
use nexory_core::{Action, AudioMode, BufferMode, Config, unique_path};
use nexory_encode::{AudioEncoder, Format, MediaFoundation, Packet, TICKS, qpc_now};

use crate::audio_mix::{StereoMix, StreamCursor};

use super::*;

#[test]
fn recording_overlap_keeps_late_audio_until_audio_or_video_advances() {
    let start = 60 * TICKS;
    let mut packet = Packet {
        track: 1,
        pts: start - 1,
        duration: TICKS / 50,
        key: false,
        dts: None,
        data: Arc::default(),
    };
    assert_eq!(
        recording_overlap(&packet, start),
        RecordingOverlap::Outgoing
    );
    packet.pts = start;
    assert_eq!(recording_overlap(&packet, start), RecordingOverlap::Current);
    packet.pts = start + crate::audio_mix::SETTLE + 1;
    assert_eq!(recording_overlap(&packet, start), RecordingOverlap::Current);
    packet.track = MIX_TRACK;
    packet.pts = start - TICKS / 50;
    assert_eq!(
        recording_overlap(&packet, start),
        RecordingOverlap::Outgoing
    );
    packet.pts = start + TICKS / 2 + 1;
    assert_eq!(recording_overlap(&packet, start), RecordingOverlap::Settled);
    packet.track = 0;
    packet.pts -= 1;
    assert_eq!(recording_overlap(&packet, start), RecordingOverlap::Current);
    packet.pts += 1;
    assert_eq!(recording_overlap(&packet, start), RecordingOverlap::Settled);
}

#[test]
fn replay_warmup_and_busy_saves_are_statuses() {
    let (events, receiver) = Events::channel();
    for expected in [
        "No game is being captured",
        "Replay is still warming up",
        "Wait for a clip to finish saving",
    ] {
        let error: Box<dyn std::error::Error + Send + Sync> = expected.into();
        report_action_failure(&events, &*error, Path::new("."));
        assert!(
            matches!(receiver.try_recv().unwrap(), Event::Status(message) if message == expected)
        );
    }
    report_action_failure(
        &events,
        &std::io::Error::from_raw_os_error(5),
        Path::new("."),
    );
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Event::ActionFailed(_)
    ));
}

#[test]
fn worker_waits_long_when_idle_and_briefly_for_polled_audio_or_retries() {
    let now = Instant::now();
    let past = now - Duration::from_secs(1);
    // Connected quiet scene: ~2 wakeups per second instead of 125.
    assert_eq!(
        worker_wait_timeout(now, true, false, past, None),
        WORKER_IDLE_WAIT
    );
    // Process loopback or a settling mix needs polling.
    assert!(worker_wait_timeout(now, true, true, past, None) <= Duration::from_millis(20));
    // Pending app scan or stall-probe retry shortens the idle wait.
    let soon = now + Duration::from_millis(120);
    assert_eq!(
        worker_wait_timeout(now, true, false, past, Some(soon)),
        Duration::from_millis(120)
    );
    assert_eq!(
        worker_wait_timeout(now, true, false, soon, None),
        Duration::from_millis(120)
    );
    // Disconnected: wake for the reconnect, never sleeping past the idle cap.
    assert_eq!(
        worker_wait_timeout(now, false, false, soon, None),
        Duration::from_millis(120)
    );
    assert_eq!(
        worker_wait_timeout(now, false, true, now + RECONNECT_DELAY, None),
        WORKER_IDLE_WAIT
    );
    assert_eq!(
        worker_wait_timeout(now, false, false, past, None),
        Duration::ZERO
    );
}

#[test]
fn idle_wake_loop_stays_under_ten_wakeups_per_second() {
    let wake = Arc::new(WakeEvent::new().unwrap());
    // Connected, no process loopback or settling mix, no retry or app scan due.
    let started = Instant::now();
    let mut wakeups = 0;
    while started.elapsed() < Duration::from_millis(600) {
        let now = Instant::now();
        wake.wait(worker_wait_timeout(
            now,
            true,
            false,
            now - Duration::from_secs(1),
            None,
        ));
        wakeups += 1;
    }
    assert!(wakeups <= 2, "{wakeups} idle wakeups in 600 ms");

    // A signal still ends an idle wait promptly.
    let signaler = wake.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        signaler.signal();
    });
    let started = Instant::now();
    wake.wait(Duration::from_millis(500));
    let woke = started.elapsed();
    thread.join().unwrap();
    assert!(woke < Duration::from_millis(100), "signal took {woke:?}");
}

#[test]
fn selected_audio_keeps_game_automatic_without_a_duplicate_executable() {
    let extra = [
        "discord.exe".into(),
        "cyberpunk2077.exe".into(),
        "spotify.exe".into(),
    ];
    let routes = selected_audio_tracks(&extra, Some("Cyberpunk2077.exe")).collect::<Vec<_>>();
    assert_eq!(
        routes,
        [
            (PLAYBACK_TRACK, "auto-game"),
            (4, "discord.exe"),
            (6, "spotify.exe")
        ]
    );
    assert_eq!(
        selected_audio_tracks(&[], Some("game.exe")).collect::<Vec<_>>(),
        [(PLAYBACK_TRACK, "auto-game")]
    );
}

#[test]
fn desktop_recording_does_not_allocate_replay_or_require_a_game_audio_route() {
    let _media = MediaFoundation::start().unwrap();
    let config = Config {
        audio_mode: AudioMode::SelectedApps,
        microphone: false,
        ..Config::default()
    };
    let (events, _) = Events::channel();
    let mut desktop = Active::start(
        config,
        Path::new("unused"),
        &events,
        None,
        Arc::new(WakeEvent::new().unwrap()),
    )
    .unwrap();
    assert!(desktop.replay.is_none());
    assert!(desktop.app_audio.is_empty());
    assert_eq!(desktop.audio.len(), 1);
    assert!(desktop.audio[0].loopback);
    assert!(desktop.mix.is_none());
    assert_eq!(
        desktop.audio_names(),
        [(PLAYBACK_TRACK, "System Audio".into())]
    );
    assert_eq!(
        desktop.action(Action::Clip).unwrap_err().to_string(),
        "No game is being captured"
    );
    let sources = ["discord.exe".into()];
    assert_eq!(
        selected_audio_tracks(&sources, None).collect::<Vec<_>>(),
        [(4, "discord.exe")]
    );
}

#[test]
fn desktop_recording_in_selected_apps_captures_system_audio_and_mic_without_overlapping_apps() {
    let _media = MediaFoundation::start().unwrap();
    let config = Config {
        audio_mode: AudioMode::SelectedApps,
        game_audio: false,
        microphone: true,
        audio_apps: vec!["discord.exe".into(), "spotify.exe".into()],
        ..Config::default()
    };
    let (events, _) = Events::channel();
    let desktop = Active::start(
        config,
        Path::new("unused"),
        &events,
        None,
        Arc::new(WakeEvent::new().unwrap()),
    )
    .unwrap();
    assert!(desktop.replay.is_none());
    assert!(desktop.app_audio.is_empty());
    assert_eq!(desktop.audio.len(), 2);
    assert!(desktop.audio[0].loopback);
    assert!(!desktop.audio[1].loopback);
    assert!(desktop.mix.is_some());
    assert_eq!(
        desktop.audio_names(),
        [
            (MIX_TRACK, "Combined Mix".into()),
            (PLAYBACK_TRACK, "System Audio".into()),
            (2, "Microphone".into()),
        ]
    );
}

#[test]
fn game_recording_in_selected_apps_uses_per_app_routes_without_system_loopback() {
    let _media = MediaFoundation::start().unwrap();
    let config = Config {
        audio_mode: AudioMode::SelectedApps,
        game_audio: true,
        microphone: true,
        audio_apps: vec!["discord.exe".into()],
        ..Config::default()
    };
    let game = GameTarget {
        hwnd: 1,
        pid: 42,
        created: 1,
        name: "Cyberpunk 2077".into(),
        exe: "Cyberpunk2077.exe".into(),
    };
    let (events, _) = Events::channel();
    let capture = Active::start(
        config,
        Path::new("unused"),
        &events,
        Some(&game),
        Arc::new(WakeEvent::new().unwrap()),
    )
    .unwrap();
    assert!(capture.replay.is_some());
    assert_eq!(capture.audio.len(), 1);
    assert!(!capture.audio[0].loopback);
    assert_eq!(capture.app_audio.len(), 2);
    assert_eq!(capture.app_audio[0].name, "auto-game");
    assert_eq!(capture.app_audio[1].name, "discord.exe");
    assert!(capture.mix.is_some());
    assert_eq!(
        capture.audio_names(),
        [
            (MIX_TRACK, "Combined Mix".into()),
            (2, "Microphone".into()),
            (PLAYBACK_TRACK, "Game Audio".into()),
            (4, "discord.exe".into()),
        ]
    );
}

#[test]
fn audit_worker_input_hands_off_queued_saves_after_sender_closes() {
    let (sender, commands) = mpsc::sync_channel(2);
    sender.send(CaptureCommand::Action(Action::Clip)).unwrap();
    sender
        .send(CaptureCommand::Action(Action::Replay(15)))
        .unwrap();
    drop(sender);
    let mut pipe = Vec::new();
    write_commands(&mut pipe, commands).unwrap();
    let mut received = Vec::new();
    read_json(pipe.as_slice(), |command: CaptureCommand| {
        received.push(command);
        true
    })
    .unwrap();
    assert!(matches!(
        received.as_slice(),
        [
            CaptureCommand::Action(Action::Clip),
            CaptureCommand::Action(Action::Replay(15))
        ]
    ));
}

#[test]
fn audit_manual_tail_keeps_pre_stop_packets_and_leaves_replay_untouched() {
    let stop = ManualStop { cutoff: 100 };
    let mut packet = Packet {
        track: 1,
        pts: 91,
        dts: None,
        duration: 20,
        key: true,
        data: Arc::default(),
    };
    let tail = stop.packet(&packet).unwrap();
    assert_eq!(tail.pts + tail.duration, 100);
    assert_eq!(packet.duration, 20);
    assert!(Arc::ptr_eq(&packet.data, &tail.data));
    packet.pts = 100;
    assert!(stop.packet(&packet).is_none());
}

#[test]
fn malformed_worker_frame_stops_the_protocol_with_an_error() {
    let mut received = Vec::new();
    let result = read_json(&b"1\ninvalid\n2\n"[..], |value: u32| {
        received.push(value);
        true
    });
    assert!(result.is_err());
    assert_eq!(received, [1]);
}

#[test]
fn stop_audio_cleans_up_prewarmed_audio_while_awaiting_video() {
    let _media = MediaFoundation::start().unwrap();
    let config = Config {
        audio_mode: AudioMode::SelectedApps,
        buffer_mode: BufferMode::Ram,
        game_audio: true,
        microphone: true,
        audio_apps: vec!["discord.exe".into()],
        ..Config::default()
    };
    let game = GameTarget {
        hwnd: 1,
        pid: 42,
        created: 1,
        name: "Test Game".into(),
        exe: "game.exe".into(),
    };
    let (events, _) = Events::channel();
    let mut capture = Active::start(
        config,
        Path::new("unused"),
        &events,
        Some(&game),
        Arc::new(WakeEvent::new().unwrap()),
    )
    .unwrap();
    assert!(capture.awaiting_video);

    let now = qpc_now().unwrap();
    let pcm = Pcm {
        samples: vec![250; 960],
        qpc: now - TICKS / 20,
        discontinuous: false,
    };
    let mut route_cursor = StreamCursor::default();
    let mut mix_cursor = StreamCursor::default();
    capture.app_audio[0]
        .mix
        .push_process(&pcm, now, &mut route_cursor);
    capture
        .mix
        .as_mut()
        .unwrap()
        .0
        .push_process(&pcm, now, &mut mix_cursor);
    // Feed encoders while awaiting_video to verify restart clears MFT state without emitting.
    let _ = capture.audio[0]
        .encoder
        .encode_pcm(&pcm.samples, pcm.qpc, false)
        .unwrap();
    let _ = capture.app_audio[0]
        .encoder
        .encode_pcm(&pcm.samples, pcm.qpc, false)
        .unwrap();
    if let Ok(process_audio) = ProcessAudio::open(std::process::id()) {
        capture.app_audio[0].inputs.insert(
            std::process::id(),
            AppInput {
                capture: process_audio,
                route_cursor: StreamCursor::default(),
                mix_cursor: StreamCursor::default(),
            },
        );
    }
    capture.audio[0].retry_at = Instant::now() + Duration::from_secs(60);
    capture.app_scan = Instant::now() + Duration::from_secs(60);

    capture.stop_audio(true).unwrap();

    let after = Instant::now();
    assert!(capture.awaiting_video);
    assert!(capture.audio[0].input.is_none());
    assert!(capture.audio[0].retry_at <= after);
    assert!(capture.app_audio[0].inputs.is_empty());
    assert!(capture.app_scan <= after);
    assert!(capture.app_audio[0].mix.take_until(now, now).is_none());
    assert!(
        capture
            .mix
            .as_mut()
            .unwrap()
            .0
            .take_until(now, now)
            .is_none()
    );
    assert!(capture.replay.as_ref().unwrap().snapshot(10).is_none());
    // Restarted encoders remain usable for subsequent sessions.
    let fresh_qpc = now + TICKS;
    capture.audio[0]
        .encoder
        .encode_pcm(&pcm.samples, fresh_qpc, false)
        .unwrap();
    capture.app_audio[0]
        .encoder
        .encode_pcm(&pcm.samples, fresh_qpc, false)
        .unwrap();
}

#[test]
fn app_audio_problems_clear_after_ready_recovery_and_report_new_failures() {
    let _media = MediaFoundation::start().unwrap();
    let (events, receiver) = Events::channel();
    let mut route = AppAudio {
        name: "discord.exe".into(),
        inputs: BTreeMap::new(),
        mix: StereoMix::default(),
        encoder: AudioEncoder::new(4, PCM_RATE, 2).unwrap(),
        problems: BTreeSet::new(),
        suppressed: false,
        scan_failed: false,
    };

    // First failure is reported.
    route.record_poll_outcome(&events, vec!["stream disconnected".into()], false);
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Event::CaptureProblem(message) if message.contains("stream disconnected")
    ));

    // Duplicate failure before recovery is deduplicated.
    route.record_poll_outcome(&events, vec!["stream disconnected".into()], false);
    assert!(receiver.try_recv().is_err());

    // Pending (not-yet-ready) poll does NOT clear problems.
    route.record_poll_outcome(&events, Vec::new(), false);
    assert!(!route.problems.is_empty());

    // Suppressed or scan-failed routes do NOT clear problems.
    route.suppressed = true;
    route.record_poll_outcome(&events, Vec::new(), true);
    assert!(!route.problems.is_empty());
    route.suppressed = false;
    route.scan_failed = true;
    route.record_poll_outcome(&events, Vec::new(), true);
    assert!(!route.problems.is_empty());

    // Ready recovery with no errors clears problems.
    route.scan_failed = false;
    route.record_poll_outcome(&events, Vec::new(), true);
    assert!(route.problems.is_empty());

    // A subsequent failure with the same message is reported again instead of suppressed.
    route.record_poll_outcome(&events, vec!["stream disconnected".into()], false);
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Event::CaptureProblem(message) if message.contains("stream disconnected")
    ));
}

#[test]
fn recording_checkpoints_at_keyframes() {
    let _media = MediaFoundation::start().unwrap();
    let root = unique_path(&std::env::temp_dir(), "nexory-checkpoint-test", "dir");
    std::fs::create_dir(&root).unwrap();
    // NEXORY_MIX_FIXTURE overrides the synthetic 5 s clip with one keyframe per second.
    let input = std::env::var_os("NEXORY_MIX_FIXTURE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let synthetic = root.join("fixture.mp4");
            nexory_encode::test_support::write_synthetic_multitrack_mp4(&synthetic, 5);
            synthetic
        });
    let (sender, packets) = mpsc::channel();
    let (events, events_rx) = Events::channel();
    let video = unsafe {
        use windows::Win32::Media::MediaFoundation::*;
        let reader =
            MFCreateSourceReaderFromURL(&windows::core::HSTRING::from(input.as_os_str()), None)
                .unwrap();
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let ty = reader.GetNativeMediaType(stream, 0).unwrap();
        let subtype = ty.GetGUID(&MF_MT_SUBTYPE).unwrap();
        let codec = [
            (MFVideoFormat_H264, nexory_encode::VideoCodec::H264),
            (MFVideoFormat_HEVC, nexory_encode::VideoCodec::Hevc),
            (MFVideoFormat_AV1, nexory_encode::VideoCodec::Av1),
        ]
        .into_iter()
        .find_map(|(format, codec)| (format == subtype).then_some(codec))
        .expect("Supported test fixture codec");
        let size = ty.GetUINT64(&MF_MT_FRAME_SIZE).unwrap();
        let mut header = vec![0; ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).unwrap() as usize];
        ty.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)
            .unwrap();
        let mut frames = 0;
        let mut prior_pts = 0;
        loop {
            let (mut flags, mut sample) = (0, None);
            reader
                .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                .unwrap();
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            let Some(sample) = sample else { continue };
            let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            if frames == 0 && !key {
                continue;
            }
            let buffer = sample.ConvertToContiguousBuffer().unwrap();
            let (mut ptr, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut ptr, None, Some(&mut len)).unwrap();
            let data = std::sync::Arc::from(std::slice::from_raw_parts(ptr, len as usize));
            buffer.Unlock().unwrap();
            let pts = sample.GetSampleTime().unwrap();
            if frames == 0 {
                prior_pts = pts;
            }
            sender
                .send(Packet {
                    track: 0,
                    pts,
                    dts: None,
                    duration: sample.GetSampleDuration().unwrap(),
                    key,
                    data,
                })
                .unwrap();
            frames += 1;
            if pts - prior_pts >= 4 * TICKS {
                break;
            }
        }
        assert!(frames > 2);
        nexory_encode::VideoInfo {
            codec,
            width: (size >> 32) as u32,
            height: size as u32,
            fps: 60,
            bitrate: 12_000_000,
            header,
            adapter: String::new(),
            software: false,
        }
    };
    drop(sender);
    let formats = [(0, Format::Video(video))];
    let config = Config {
        output: root.clone(),
        ..Config::default()
    };
    write_recording(&config, &formats, &[], &events, packets, TICKS).unwrap();
    let parts: Vec<_> = events_rx
        .try_iter()
        .filter_map(|event| match event {
            Event::Saved(saved, _, notice) => {
                assert!(saved.game.is_none());
                Some((saved.path, notice))
            }
            _ => None,
        })
        .collect();
    assert!(parts.len() >= 2);
    assert!(matches!(parts.first().unwrap().1, SavedAs::RecordingPart));
    assert!(matches!(parts.last().unwrap().1, SavedAs::Recording));
    assert!(
        parts
            .iter()
            .all(|(path, _)| nexory_encode::media_info(path).unwrap().duration > 0.0)
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn update_mic_silence_triggers_once_after_ten_seconds_and_resets_on_audio() {
    let mut silent_since = None;
    let mut hint_sent = false;
    let start = Instant::now();

    assert!(!update_mic_silence(
        &mut silent_since,
        &mut hint_sent,
        0.0,
        start
    ));
    assert!(!update_mic_silence(
        &mut silent_since,
        &mut hint_sent,
        0.0,
        start + Duration::from_millis(9_900),
    ));
    assert!(update_mic_silence(
        &mut silent_since,
        &mut hint_sent,
        0.0,
        start + Duration::from_secs(10),
    ));
    assert!(!update_mic_silence(
        &mut silent_since,
        &mut hint_sent,
        0.0,
        start + Duration::from_secs(15),
    ));

    // Non-zero audio resets the silence tracker.
    assert!(!update_mic_silence(
        &mut silent_since,
        &mut hint_sent,
        0.05,
        start + Duration::from_secs(16),
    ));
    assert_eq!(silent_since, None);
    assert!(!hint_sent);

    // Next 10s of silence triggers again.
    let second = start + Duration::from_secs(20);
    assert!(!update_mic_silence(
        &mut silent_since,
        &mut hint_sent,
        0.0,
        second
    ));
    assert!(update_mic_silence(
        &mut silent_since,
        &mut hint_sent,
        0.0,
        second + Duration::from_secs(10),
    ));
}

#[test]
fn audio_open_error_reports_privacy_block_and_deduplicates() {
    let (events, rx) = Events::channel();
    let mut problem = None;

    report_audio_open_error(&mut problem, &events, "Microphone", &"E_ACCESSDENIED", true);
    report_audio_open_error(&mut problem, &events, "Microphone", &"E_ACCESSDENIED", true);

    let emitted: Vec<Event> = rx.try_iter().collect();
    assert_eq!(emitted.len(), 2);
    assert!(matches!(
        emitted[0],
        Event::Issue(crate::diagnostics::Issue::Audio)
    ));
    assert!(matches!(
        &emitted[1],
        Event::CaptureProblem(msg)
            if msg.contains("Microphone access is blocked in Windows privacy settings (ms-settings:privacy-microphone)")
    ));

    // Non-privacy failure reports standard unavailable message without Issue::Audio and deduplicates.
    report_audio_open_error(
        &mut problem,
        &events,
        "Microphone",
        &"device disconnected",
        false,
    );
    report_audio_open_error(
        &mut problem,
        &events,
        "Microphone",
        &"device disconnected",
        false,
    );

    let emitted: Vec<Event> = rx.try_iter().collect();
    assert_eq!(emitted.len(), 1);
    assert!(matches!(
        &emitted[0],
        Event::CaptureProblem(msg)
            if msg.contains("Microphone unavailable · retrying: device disconnected")
    ));
}
