//! Nexory's application service: capture, library, upload, diagnostics and updates, with no UI
//! toolkit dependency. A frontend owns an [`AppService`] and renders [`AppEvent`]s.

mod audio_mix;
pub mod catalog;
pub mod catalog_query;
pub mod crash;
mod detection;
pub mod diagnostics;
pub mod elevated_hotkeys;
pub mod events;
mod lock;
pub mod native;
pub mod recorder;
mod service;
pub mod updates;
pub mod upload;
mod upload_template;
mod worker_process;

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use nexory_core::Result;
use nexory_encode::{MediaFoundation, VideoMetadata};
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

pub use events::{AppEvent, ChannelEventSink, EventSink};
pub use service::*;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROBE_OUTPUT: u64 = 64 * 1024;

/// `--probe-media <path>`: prints the file's metadata as JSON on stdout.
pub fn probe_media_cli(path: &Path) -> Result<()> {
    let _media = MediaFoundation::start()?;
    println!(
        "{}",
        serde_json::to_string(&nexory_encode::media_info(path)?)?
    );
    Ok(())
}

/// Reads media metadata in a child process, so a malformed file cannot crash or hang the app.
pub fn probe_media_isolated(path: &Path) -> Result<VideoMetadata> {
    probe_media_with(&std::env::current_exe()?, path)
}

fn probe_media_with(exe: &Path, path: &Path) -> Result<VideoMetadata> {
    let mut child = Command::new(exe)
        .arg("--probe-media")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()?;
    let stdout = child.stdout.take().ok_or("Media probe has no output")?;
    // Read on a thread so a probe that floods stdout still hits the timeout below.
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        stdout
            .take(MAX_PROBE_OUTPUT + 1)
            .read_to_end(&mut output)
            .map(|_| output)
    });
    let killed = worker_process::stop(&mut child, PROBE_TIMEOUT)?;
    let output = reader.join().map_err(|_| "Media probe reader failed")??;
    if killed {
        return Err("Media probe timed out".into());
    }
    if !child.wait()?.success() {
        return Err("Media probe failed".into());
    }
    parse_probe_output(&output)
}

fn parse_probe_output(output: &[u8]) -> Result<VideoMetadata> {
    if output.len() as u64 > MAX_PROBE_OUTPUT {
        return Err("Media probe output is too large".into());
    }
    Ok(serde_json::from_slice(output)?)
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn probe_output_round_trips_metadata() {
        let info = VideoMetadata {
            width: 1920,
            height: 1080,
            duration: 12.5,
            audio_tracks: vec!["Game".into(), "Microphone".into()],
            track_order_version: 1,
        };
        let mut output = serde_json::to_vec(&info).unwrap();
        output.extend_from_slice(b"\r\n");
        let parsed = parse_probe_output(&output).unwrap();
        assert_eq!((parsed.width, parsed.height), (1920, 1080));
        assert_eq!(parsed.duration, 12.5);
        assert_eq!(parsed.audio_tracks, info.audio_tracks);
        assert_eq!(parsed.track_order_version, 1);
        assert!(parse_probe_output(b"not json").is_err());
        assert!(parse_probe_output(&vec![b' '; MAX_PROBE_OUTPUT as usize + 1]).is_err());
    }

    #[test]
    fn probing_an_invalid_path_fails() {
        let missing = std::env::temp_dir().join("nexory-missing-probe.mp4");
        assert!(probe_media_cli(&missing).is_err());
        // The test runner rejects `--probe-media`, which exercises the child failure path.
        assert!(probe_media_isolated(&missing).is_err());
    }

    #[test]
    fn malformed_mp4s_fail_probes_cleanly_and_never_abort_a_library_scan() {
        use nexory_core::{Library, unique_path};
        let _media = MediaFoundation::start().unwrap();
        let root = unique_path(&std::env::temp_dir(), "nexory-probe-scan-test", "dir");
        let game = root.join("clips/Game");
        std::fs::create_dir_all(&game).unwrap();
        let valid = game.join("Valid.mp4");
        nexory_encode::test_support::write_synthetic_multitrack_mp4(&valid, 5);
        let bytes = std::fs::read(&valid).unwrap();
        let corrupt = [
            ("Empty.mp4", Vec::new()),
            ("Truncated.mp4", bytes[..bytes.len() / 3].to_vec()),
            (
                "Garbage.mp4",
                (0..64 * 1024u32)
                    .map(|n| (n.wrapping_mul(2_654_435_761) >> 24) as u8)
                    .collect(),
            ),
        ];
        for (name, contents) in &corrupt {
            let path = game.join(name);
            std::fs::write(&path, contents).unwrap();
            // The `--probe-media` child entrypoint reports corrupt media as an error.
            assert!(probe_media_cli(&path).is_err(), "{name} probed as valid");
        }

        // The child prints this JSON; the parent must read it back exactly.
        probe_media_cli(&valid).unwrap();
        let output = serde_json::to_vec(&nexory_encode::media_info(&valid).unwrap()).unwrap();
        let info = parse_probe_output(&output).unwrap();
        assert_eq!((info.width, info.height), (16, 16));
        assert!(
            (info.duration - 5.0).abs() < 0.1,
            "duration {}",
            info.duration
        );
        assert_eq!(info.audio_tracks.len(), 3);
        assert!(parse_probe_output(&output[..output.len() / 2]).is_err());

        let probes = std::cell::Cell::new(0);
        let (entries, skipped) = Library::open(root.clone())
            .scan_with_prober(|path| {
                probes.set(probes.get() + 1);
                nexory_encode::media_info(path)
            })
            .unwrap();
        assert_eq!(probes.get(), 4);
        assert_eq!((entries.len(), skipped), (4, 3));
        let scanned: Vec<_> = entries.iter().filter(|entry| entry.width > 0).collect();
        assert_eq!(scanned.len(), 1);
        assert_eq!((scanned[0].width, scanned[0].height), (16, 16));
        assert_eq!(scanned[0].audio_tracks.as_ref().map(Vec::len), Some(3));
        std::fs::remove_dir_all(root).unwrap();
    }
}
