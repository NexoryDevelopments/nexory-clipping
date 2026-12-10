use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nexory_encode::test_support::process_handle_count;

use crate::mix::{RATE, Source, track_active, track_gain};
use crate::{MixConfig, Player, TrackMix, mix_audio_block};

const LEVELS: [f32; 3] = [0.5, 0.25, 0.125];

/// Mixes one frame at `t` from constant tracks at [`LEVELS`] and returns the left sample.
fn mixed(mix: &MixConfig, t: f64) -> f32 {
    let samples: Vec<Vec<f32>> = LEVELS.iter().map(|level| vec![*level; 2 * 48]).collect();
    let sources: Vec<Source<'_>> = samples
        .iter()
        .map(|samples| Source {
            start: t - 0.0005,
            rate: RATE,
            samples,
        })
        .collect();
    let mut out = [0.0; 2];
    mix_audio_block(&sources, mix, t, 1.0, &mut out);
    assert_eq!(out[0], out[1]);
    out[0]
}

fn close(actual: f32, expected: f32) {
    assert!((actual - expected).abs() < 1e-5, "{actual} != {expected}");
}

#[test]
fn mix_omits_combined_mix_when_individual_track_is_edited() {
    let base = MixConfig {
        trim_start: 0.0,
        trim_end: 5.0,
        tracks: vec![TrackMix::default(); 3],
        has_combined_mix: true,
        ..MixConfig::default()
    };
    // Unedited: Combined Mix alone, never double loudness.
    close(mixed(&base, 2.0), 0.5);
    assert_eq!(
        (0..3)
            .map(|i| track_active(&base, i, 3))
            .collect::<Vec<_>>(),
        [true, false, false]
    );

    // Muting Microphone rebuilds the mix from System Audio only.
    let mut muted_mic = base.clone();
    muted_mic.tracks[2].muted = true;
    close(mixed(&muted_mic, 2.0), 0.25);

    // Volume on System Audio omits Combined Mix and scales the individual track.
    let mut loud = base.clone();
    loud.tracks[1].volume = 2.0;
    close(mixed(&loud, 2.0), 0.25 * 2.0 + 0.125);

    // Editing only Combined Mix keeps playing it, with its gain.
    let mut quiet_mix = base.clone();
    quiet_mix.tracks[0].volume = 0.5;
    close(mixed(&quiet_mix, 2.0), 0.25);

    // Without a Combined Mix every track sums.
    let plain = MixConfig {
        has_combined_mix: false,
        ..base.clone()
    };
    close(mixed(&plain, 2.0), 0.875);

    // Fades: min(0.5 s, segment / 2) linear ramps at the trim edges.
    let mut fades = base.clone();
    fades.tracks[1].fade_in = true;
    fades.tracks[2].fade_out = true;
    close(track_gain(&fades, 1, 0.25), 0.5);
    close(track_gain(&fades, 1, 1.0), 1.0);
    close(track_gain(&fades, 2, 4.75), 0.5);
    close(track_gain(&fades, 2, 5.0), 0.0);
    close(mixed(&fades, 0.1), 0.25 * 0.2 + 0.125);
    let short = MixConfig {
        trim_start: 1.0,
        trim_end: 1.4,
        ..fades.clone()
    };
    close(track_gain(&short, 1, 1.1), 0.5);

    // Muted ranges are half-open.
    let mut ranges = base.clone();
    ranges.tracks[1].muted_ranges = vec![[1.0, 2.0]];
    close(mixed(&ranges, 1.5), 0.125);
    close(mixed(&ranges, 2.0), 0.375);
    close(mixed(&ranges, 0.5), 0.375);

    // Master volume and mute.
    let master = MixConfig {
        master_volume: 0.5,
        ..muted_mic.clone()
    };
    close(mixed(&master, 2.0), 0.125);
    let silent = MixConfig {
        master_muted: true,
        ..base.clone()
    };
    close(mixed(&silent, 2.0), 0.0);

    // Solo plays exactly one track, even an unedited individual one.
    let solo = MixConfig {
        solo_track: Some(2),
        ..base
    };
    close(mixed(&solo, 2.0), 0.125);

    // Output clamps to [-1, 1].
    let mut hot = plain;
    hot.tracks = vec![
        TrackMix {
            volume: 2.0,
            ..TrackMix::default()
        };
        3
    ];
    close(mixed(&hot, 2.0), 1.0);
}

#[test]
fn mix_resamples_for_speed() {
    let ramp: Vec<f32> = (0..200).flat_map(|i| [i as f32 / 1000.0; 2]).collect();
    let sources = [Source {
        start: 0.0,
        rate: RATE,
        samples: &ramp,
    }];
    let mut out = [0.0; 8];
    mix_audio_block(&sources, &MixConfig::default(), 0.0, 0.5, &mut out);
    for (k, frame) in out.as_chunks::<2>().0.iter().enumerate() {
        close(frame[0], k as f32 * 0.5 / 1000.0);
    }
    mix_audio_block(&sources, &MixConfig::default(), 0.0, 2.0, &mut out);
    close(out[6], 0.006);
}

fn temp_path(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos());
    std::env::temp_dir().join(format!(
        "nexory-player-{name}-{}-{nanos}.mp4",
        std::process::id()
    ))
}

fn labels() -> Vec<String> {
    ["Combined Mix", "System Audio", "Microphone"]
        .map(String::from)
        .to_vec()
}

fn wait_until(player: &Player, what: &str, done: impl Fn(&crate::PlaybackSnapshot) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(&player.snapshot()) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {:?}",
            player.snapshot()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn opens_synthetic_multitrack_mp4_decodes_first_frame_and_seeks() {
    let path = temp_path("multitrack");
    write_decodable_mp4(&path, 64, 48, 5);
    let frames = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&frames);
    let player = Player::open(&path, &labels(), 1, move || {
        counter.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    // Still drives WASAPI and its clock, but writes silence instead of test tones.
    let silent = MixConfig {
        master_muted: true,
        tracks: vec![TrackMix::default(); 3],
        has_combined_mix: true,
        ..MixConfig::default()
    };
    player.set_mix(silent.clone());

    let first = player.latest_frame().expect("first frame decoded on open");
    assert_eq!((first.width, first.height), (64, 48));
    assert_eq!(first.bgra.len(), 64 * 48 * 4);
    assert_eq!(first.rgba().len(), first.bgra.len());
    assert!(
        first
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == 255)
    );
    // The fixture's luma ramps up left to right.
    assert!(
        first.bgra[63 * 4] > first.bgra[0] + 30,
        "{:?}",
        &first.bgra[..8]
    );
    let snapshot = player.snapshot();
    assert_eq!(snapshot.audio_track_count, 3);
    assert!((snapshot.duration - 5.0).abs() < 0.1, "{snapshot:?}");
    assert!(
        !snapshot.playing && snapshot.error.is_none(),
        "{snapshot:?}"
    );
    assert!(frames.load(Ordering::Relaxed) > 0);

    // Rapid scrubbing coalesces to the last target.
    for step in 0..50 {
        player.seek(f64::from(step) * 0.04);
    }
    player.seek(2.5);
    wait_until(&player, "seek", |s| (s.position - 2.5).abs() < 0.05);
    let seeked = player.latest_frame().unwrap();
    assert!((seeked.pts - 2.5).abs() < 0.05, "{}", seeked.pts);

    player.step_frame(1);
    wait_until(&player, "step", |s| s.position > 2.51);
    let stepped = player.latest_frame().unwrap();
    assert!(
        (stepped.pts - seeked.pts - 1.0 / 30.0).abs() < 0.01,
        "{}",
        stepped.pts
    );
    player.step_frame(-1);
    wait_until(&player, "step back", |s| s.position < 2.51);
    assert!((player.latest_frame().unwrap().pts - seeked.pts).abs() < 0.01);

    // Downscaling keeps the 4:3 aspect ratio.
    player.set_max_preview_size(32, 32);
    wait_until(&player, "resize", |_| {
        player.latest_frame().is_some_and(|frame| frame.width == 32)
    });
    let small = player.latest_frame().unwrap();
    assert_eq!((small.height, small.bgra.len()), (24, 32 * 24 * 4));
    assert!((small.pts - seeked.pts).abs() < 0.01, "{}", small.pts);

    let before = player.snapshot().position;
    player.play();
    wait_until(&player, "play", |s| s.playing);
    std::thread::sleep(Duration::from_millis(300));
    player.pause();
    wait_until(&player, "pause", |s| !s.playing);
    let paused = player.snapshot();
    assert!(paused.error.is_none(), "{paused:?}");
    assert!(
        paused.position > before + 0.1 && paused.position < before + 1.0,
        "{before} -> {paused:?}"
    );
    assert!(player.latest_frame().unwrap().pts > before);

    // Playing to the trim end stops there; Play then restarts from the trim start.
    player.set_mix(MixConfig {
        trim_start: 1.0,
        trim_end: 4.7,
        ..silent.clone()
    });
    player.set_speed(2.0);
    player.play();
    wait_until(&player, "end", |s| s.ended);
    let ended = player.snapshot();
    assert!(
        !ended.playing && (ended.position - 4.7).abs() < 1e-9,
        "{ended:?}"
    );
    player.play();
    wait_until(&player, "restart", |s| s.playing);
    assert!(player.snapshot().position < 1.5);
    drop(player);

    // Handles must return to a steady state across repeated open/close.
    let handles = process_handle_count();
    for _ in 0..3 {
        let player = Player::open(&path, &labels(), 1, || {}).unwrap();
        player.set_mix(silent.clone());
        player.play();
        std::thread::sleep(Duration::from_millis(50));
        drop(player);
    }
    let after = process_handle_count();
    assert!(after <= handles + 16, "handles grew {handles} -> {after}");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn opening_corrupt_mp4_returns_error_cleanly() {
    let path = temp_path("corrupt");
    std::fs::write(&path, b"definitely not an mp4 file").unwrap();
    assert!(Player::open(&path, &[], 1, || {}).is_err());
    let _ = std::fs::remove_file(&path);
    assert!(Player::open(&temp_path("missing"), &[], 1, || {}).is_err());
}

/// Real H.264 video (a moving gradient) plus three AAC tones, written by the Media Foundation
/// sink writer. `write_synthetic_multitrack_mp4`'s minimal slices mux fine but MF cannot decode them.
fn write_decodable_mp4(path: &std::path::Path, width: u32, height: u32, seconds: u32) {
    use nexory_encode::TICKS;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::core::HSTRING;

    let _media = nexory_encode::MediaFoundation::start().unwrap();
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1).unwrap();
        let attributes = attributes.unwrap();
        attributes
            .SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)
            .unwrap();
        let writer =
            MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attributes).unwrap();
        let size = (u64::from(width) << 32) | u64::from(height);
        let video = |subtype: &windows::core::GUID| {
            let media = MFCreateMediaType().unwrap();
            media
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .unwrap();
            media.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
            media.SetUINT64(&MF_MT_FRAME_SIZE, size).unwrap();
            media.SetUINT64(&MF_MT_FRAME_RATE, (30 << 32) | 1).unwrap();
            media
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)
                .unwrap();
            media
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .unwrap();
            media
        };
        let output = video(&MFVideoFormat_H264);
        output.SetUINT32(&MF_MT_AVG_BITRATE, 500_000).unwrap();
        let video_stream = writer.AddStream(&output).unwrap();
        writer
            .SetInputMediaType(video_stream, &video(&MFVideoFormat_NV12), None)
            .unwrap();
        let audio = |subtype: &windows::core::GUID, bytes_per_second: u32| {
            let media = MFCreateMediaType().unwrap();
            media
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .unwrap();
            media.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
            media
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)
                .unwrap();
            media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2).unwrap();
            media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
            media
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_second)
                .unwrap();
            media.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4).unwrap();
            media
        };
        let audio_streams: Vec<u32> = (0..3)
            .map(|_| {
                let stream = writer
                    .AddStream(&audio(&MFAudioFormat_AAC, 16_000))
                    .unwrap();
                writer
                    .SetInputMediaType(stream, &audio(&MFAudioFormat_PCM, 192_000), None)
                    .unwrap();
                stream
            })
            .collect();
        writer.BeginWriting().unwrap();
        let write = |stream: u32, bytes: &[u8], time: i64, duration: i64| {
            let buffer = MFCreateMemoryBuffer(bytes.len() as u32).unwrap();
            let mut pointer = std::ptr::null_mut();
            buffer.Lock(&mut pointer, None, None).unwrap();
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer, bytes.len());
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(bytes.len() as u32).unwrap();
            let sample = MFCreateSample().unwrap();
            sample.AddBuffer(&buffer).unwrap();
            sample.SetSampleTime(time).unwrap();
            sample.SetSampleDuration(duration).unwrap();
            writer.WriteSample(stream, &sample).unwrap();
        };
        let (w, h) = (width as usize, height as usize);
        let frame_ticks = TICKS / 30;
        let chunk = 1600; // 1/30 s of audio per video frame keeps the streams interleaved.
        for frame in 0..30 * seconds as usize {
            let mut nv12 = vec![128u8; w * h * 3 / 2];
            for (i, luma) in nv12[..w * h].iter_mut().enumerate() {
                *luma = ((i % w + frame) * 255 / (w + 30 * seconds as usize)) as u8;
            }
            let time = frame as i64 * frame_ticks;
            write(video_stream, &nv12, time, frame_ticks);
            for (track, stream) in audio_streams.iter().enumerate() {
                let hz = 440.0 * (track + 1) as f64;
                let pcm: Vec<u8> = (0..chunk)
                    .flat_map(|k| {
                        let n = (frame * chunk + k) as f64;
                        let value =
                            ((std::f64::consts::TAU * hz * n / 48_000.0).sin() * 8_000.0) as i16;
                        [value.to_le_bytes(), value.to_le_bytes()].concat()
                    })
                    .collect();
                write(*stream, &pcm, time, frame_ticks);
            }
        }
        writer.Finalize().unwrap();
    }
}
