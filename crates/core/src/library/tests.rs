use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
use std::path::Path;
use std::sync::Mutex;

use image::DynamicImage;
use nexory_encode::{TimelineEdit, VideoMetadata};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_SHARE_READ};

use crate::{Result, unique_path};

use super::*;

use std::os::windows::fs::OpenOptionsExt;

#[test]
fn storage_commit_counts_saved_media_and_excludes_staging_files() {
    let root = unique_path(&std::env::temp_dir(), "nexory-quota", "dir");
    fs::create_dir_all(root.join("screenshot")).unwrap();
    fs::write(root.join("screenshot/example.png"), [0; 12]).unwrap();
    fs::write(root.join("screenshot/.staged.png"), [0; 20]).unwrap();
    let library = Library::open(root.clone());
    assert_eq!(library.storage_used().unwrap(), 12);
    assert!(
        library
            .storage_commit(Some(1), 999_999_988, || Ok(()))
            .is_ok()
    );
    assert!(
        library
            .storage_commit::<()>(Some(1), 999_999_989, || panic!("over-limit write"))
            .is_err()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn uploaded_local_copy_removal_preserves_cloud_entry_after_rescan() {
    let root = unique_path(&std::env::temp_dir(), "nexory-cloud-test", "dir");
    fs::create_dir_all(root.join("clips/Game")).unwrap();
    let path = root.join("clips/Game/Recording-example.mp4");
    fs::write(&path, [1, 2, 3]).unwrap();
    let mut library = Library::open(root.clone());
    let directory = ensure_folder(&root, Path::new(".nexory-cache/thumbnails")).unwrap();
    fs::write(directory.join("preview.webp"), b"thumbnail").unwrap();
    library
        .add(
            Saved {
                root: root.clone(),
                path: path.clone(),
                kind: Kind::Clip,
                game: Some("Game".into()),
                info: VideoMetadata {
                    duration: 2.0,
                    width: 40,
                    height: 30,
                    ..Default::default()
                },
            },
            Some("preview.webp".into()),
        )
        .unwrap();
    let file = relative_name(&root, &path).unwrap();
    library
        .edit(&file, "Cloud recording".into(), "Game".into())
        .unwrap();
    let entry = library.indexed_entry(&file).unwrap().clone();
    library
        .set_favorite(&file, &entry.revision(), true)
        .unwrap();
    library
        .set_upload_url(&file, &entry, "https://example.test/recording".into())
        .unwrap();
    assert_eq!(library.storage_used().unwrap(), 3);
    let revision = FileRevision {
        file,
        size: 3,
        revision: entry.revision(),
    };
    assert!(library.delete_files(&[revision]).unwrap().is_empty());
    assert!(!path.exists());
    let mut reopened = Library::open(root.clone());
    let (entries, _) = reopened.scan().unwrap();
    assert_eq!(entries.len(), 1);
    let cloud = &entries[0];
    assert!(cloud.cloud_only && cloud.favorite);
    assert_eq!(cloud.title.as_deref(), Some("Cloud recording"));
    assert_eq!(
        cloud.upload_url.as_deref(),
        Some("https://example.test/recording")
    );
    assert_eq!(reopened.storage_used().unwrap(), 0);
    assert_eq!(
        fs::read(reopened.preview_path(&cloud.file, true).unwrap()).unwrap(),
        b"thumbnail"
    );
    assert!(reopened.preview_path(&cloud.file, false).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn uninstall_removes_saved_media_and_preserves_untracked_files() {
    let root = unique_path(&std::env::temp_dir(), "nexory-uninstall-test", "dir");
    fs::create_dir_all(root.join("clips/Game")).unwrap();
    fs::create_dir_all(root.join("trim/Game")).unwrap();
    fs::create_dir_all(root.join("screenshot")).unwrap();
    let saved = [
        "clips/Game/Clip-2026-11-18-1425.mp4",
        "trim/Game/Original-2026-11-18-1425.mp4",
        "screenshot/Screenshot-2026-11-18-1425.webp",
    ];
    let unrelated = [
        "holiday.mp4",
        "clips/Game/reference.mp4",
        "screenshot/reference.webp",
    ];
    for name in saved.into_iter().chain(unrelated) {
        fs::write(root.join(name), b"test file").unwrap();
    }
    let mut library = Library::open(root.clone());
    library.remove_saved_media().unwrap();
    assert!(saved.iter().all(|name| !root.join(name).exists()));
    assert!(unrelated.iter().all(|name| root.join(name).is_file()));
    library.remove_saved_media().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn audit_timeline_mute_survives_reopen_without_changing_the_source() {
    let root = unique_path(&std::env::temp_dir(), "nexory-timeline-test", "dir");
    fs::create_dir(&root).unwrap();
    let path = root.join("Clip.mp4");
    fs::write(&path, b"test source").unwrap();
    let mut library = Library::open(root.clone());
    library
        .add(
            Saved {
                root: root.clone(),
                path: path.clone(),
                info: VideoMetadata {
                    duration: 3.0,
                    audio_tracks: vec!["Microphone".into()],
                    ..Default::default()
                },
                kind: Kind::Clip,
                game: None,
            },
            None,
        )
        .unwrap();
    let revision = library.indexed_entry("Clip.mp4").unwrap().revision();
    let timeline: TimelineEdit = serde_json::from_value(serde_json::json!({
        "video": [[0.0, 3.0]],
        "audio": [{"ranges": [[0.0, 3.0]], "muted_ranges": [[1.0, 2.0]],
                   "volume": 1.0, "fade_in": false, "fade_out": false}],
        "speed": 1.0
    }))
    .unwrap();
    library
        .save_timeline("Clip.mp4", &revision, timeline.clone())
        .unwrap();
    let reopened = Library::open(root.clone());
    assert_eq!(
        reopened.indexed_entry("Clip.mp4").unwrap().timeline,
        Some(timeline)
    );
    assert_eq!(fs::read(path).unwrap(), b"test source");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn audit_library_batches_saves_and_recovers_latest_index() {
    let root = unique_path(&std::env::temp_dir(), "nexory-batch-test", "dir");
    fs::create_dir(&root).unwrap();
    let saved = |name: &str| Saved {
        root: root.clone(),
        path: root.join(name),
        info: VideoMetadata::default(),
        kind: Kind::Clip,
        game: Some("Game".into()),
    };
    fs::write(root.join("First.mp4"), b"first").unwrap();
    fs::write(root.join("Second.mp4"), b"second").unwrap();
    let mut library = Library::open(root.clone());
    let results = library
        .add_batch([
            (saved("First.mp4"), None),
            (saved("Missing.mp4"), None),
            (saved("Second.mp4"), None),
        ])
        .unwrap();
    assert_eq!(
        results.iter().map(Result::is_ok).collect::<Vec<_>>(),
        [true, false, true]
    );
    let primary = root.join(".nexory-cache/library.json");
    let backup = root.join(".nexory-cache/library.backup.json");
    let committed = fs::read(&primary).unwrap();
    assert_eq!(fs::read(&backup).unwrap(), committed);

    fs::write(root.join("Blocked.mp4"), b"blocked").unwrap();
    let lease = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&primary)
        .unwrap();
    assert!(library.add_batch([(saved("Blocked.mp4"), None)]).is_err());
    assert!(library.indexed_entry("Blocked.mp4").is_none());
    drop(lease);
    assert_eq!(fs::read(&primary).unwrap(), committed);
    assert_eq!(fs::read(&backup).unwrap(), committed);

    fs::write(&primary, b"{broken").unwrap();
    let recovered = Library::open(root.clone());
    assert!(recovered.indexed_entry("First.mp4").is_some());
    assert!(recovered.indexed_entry("Second.mp4").is_some());
    assert!(recovered.indexed_entry("Blocked.mp4").is_none());
    assert_eq!(fs::read(&primary).unwrap(), committed);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn audit_library_batches_large_indexes() {
    for count in [1_000, 10_000] {
        let root = unique_path(&std::env::temp_dir(), "nexory-library-scale-test", "dir");
        fs::create_dir(&root).unwrap();
        let mut library = Library::open(root.clone());
        let template: Entry = serde_json::from_value(serde_json::json!({
            "file": "Test.mp4", "size": 48612455, "mtime": 1850000000, "duration": 20.3,
            "width": 1920, "height": 1080, "game": "Example game", "title": "Example clip",
            "kind": "clip", "audio_tracks": ["Game", "Microphone"]
        }))
        .unwrap();
        for index in 0..count {
            let mut entry = template.clone();
            entry.file = format!("clips/Example game/Clip-{index}.mp4");
            library
                .loaded_mut()
                .entries
                .insert(entry.file.clone(), entry);
        }
        library.write().unwrap();
        let saves = (0..8)
            .map(|index| {
                let path = root.join(format!("New-{index}.mp4"));
                fs::write(&path, b"test clip").unwrap();
                (
                    Saved {
                        root: root.clone(),
                        path,
                        info: VideoMetadata::default(),
                        kind: Kind::Clip,
                        game: None,
                    },
                    None,
                )
            })
            .collect::<Vec<_>>();
        let started = std::time::Instant::now();
        let updates = library.add_batch(saves).unwrap();
        let elapsed = started.elapsed();
        assert!(updates.iter().all(Result::is_ok));
        let size = fs::metadata(root.join(".nexory-cache/library.json"))
            .unwrap()
            .len();
        let pretty_size = serde_json::to_vec_pretty(library.loaded()).unwrap().len();
        println!(
            "{count} entries, 8 saves: {elapsed:?} for both snapshot writes, {size} compact bytes vs {pretty_size} pretty bytes per snapshot"
        );
        let reloaded = Library::open(root.clone());
        assert_eq!(reloaded.loaded().entries.len(), count + 8);
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn audit_index_recovers_cached_metadata_and_blocks_future_versions() {
    let root = unique_path(&std::env::temp_dir(), "nexory-index-test", "dir");
    let folder = root.join(".nexory-cache");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("library.json");
    let backup = folder.join("library.backup.json");
    let mut known = serde_json::json!({"version": VERSION, "entries": {}});
    known["entries"]["Clip.mp4"] = serde_json::json!({
        "file": "Clip.mp4", "size": 1, "mtime": 1, "duration": 1.0,
        "width": 1920, "height": 1080, "title": "My clip", "game": "My game",
        "kind": "clip", "upload_url": "https://example.com/my-clip"
    });
    let good = serde_json::to_vec(&known).unwrap();
    let damaged = b"{broken";
    fs::write(&path, damaged).unwrap();
    assert!(Library::open(root.clone()).scan().is_err());
    assert_eq!(fs::read(&path).unwrap(), damaged);
    fs::write(&backup, &good).unwrap();
    let mut loaded = Library::open(root.clone());
    let recovered = loaded.indexed_entries();
    assert_eq!(recovered[0].title.as_deref(), Some("My clip"));
    assert_eq!(recovered[0].game.as_deref(), Some("My game"));
    assert_eq!(
        recovered[0].upload_url.as_deref(),
        Some("https://example.com/my-clip")
    );
    assert_eq!(fs::read(&path).unwrap(), good);
    assert!(
        fs::read_dir(&folder)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("library-damaged-")
                    && fs::read(entry.path()).unwrap() == damaged
            })
    );
    let future = serde_json::to_vec(
        &serde_json::json!({"version": VERSION + 1, "entries": "changed schema"}),
    )
    .unwrap();
    fs::write(&path, &future).unwrap();
    assert!(
        loaded
            .edit("Clip.mp4", "Changed".into(), String::new())
            .is_err()
    );
    assert!(
        Library::open(root.clone())
            .scan()
            .unwrap_err()
            .to_string()
            .contains("Unsupported library index version")
    );
    assert_eq!(fs::read(&path).unwrap(), future);
    assert_eq!(fs::read(&backup).unwrap(), good);
    fs::remove_file(&path).unwrap();
    assert_eq!(
        Library::open(root.clone()).indexed_entries()[0]
            .title
            .as_deref(),
        Some("My clip")
    );
    fs::create_dir(&path).unwrap();
    assert!(Library::open(root.clone()).scan().is_err());
    assert!(path.is_dir());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn medal_import_keeps_originals_and_skips_reimports() {
    let root = unique_path(&std::env::temp_dir(), "nexory-medal-test", "dir");
    let source = root.join("Medal");
    let target = root.join("Library");
    fs::create_dir_all(source.join("Clips/Test")).unwrap();
    fs::create_dir_all(source.join("Edits")).unwrap();
    fs::create_dir_all(&target).unwrap();
    let original = source.join("Clips/Test/example.mp4");
    fs::write(&original, b"test clip").unwrap();
    fs::write(source.join("Edits/edit.MP4"), b"test edit").unwrap();
    fs::write(source.join("Edits/ignore.txt"), b"ignore").unwrap();
    let library = Library::open(target.clone());
    assert!(library.import_medal(&target, None, |_, _| {}).is_err());
    let mut progress = Vec::new();
    assert_eq!(
        library
            .import_medal(&source, None, |done, total| progress.push((done, total)))
            .unwrap(),
        (2, 0, vec![])
    );
    assert_eq!(progress, [(0, 2), (1, 2), (2, 2)]);
    assert_eq!(
        fs::read(target.join("clips/Test/Medal-example.mp4")).unwrap(),
        b"test clip"
    );
    assert_eq!(
        fs::read(target.join("clips/Unknown/Medal-edit.mp4")).unwrap(),
        b"test edit"
    );
    assert_eq!(
        library.import_medal(&source, None, |_, _| {}).unwrap(),
        (0, 2, vec![])
    );
    assert_eq!(fs::read(&original).unwrap(), b"test clip");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explorer_rename_keeps_cached_details_and_deletion_drops_entry() {
    let root = unique_path(&std::env::temp_dir(), "nexory-reconcile-test", "dir");
    let folder = root.join("clips/Test");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("Original.mp4");
    fs::write(&path, b"test MP4").unwrap();
    let mut library = Library::open(root.clone());
    library
        .add(
            Saved {
                root: root.clone(),
                path: path.clone(),
                info: VideoMetadata {
                    audio_tracks: vec![
                        "Combined Mix".into(),
                        "System Audio".into(),
                        "Microphone".into(),
                    ],
                    ..Default::default()
                },
                kind: Kind::Clip,
                game: Some("Test".into()),
            },
            None,
        )
        .unwrap();
    library
        .edit(
            "clips/Test/Original.mp4",
            "My title".into(),
            "Custom tag".into(),
        )
        .unwrap();
    assert_ne!(
        fs::metadata(root.join(".nexory-cache"))
            .unwrap()
            .file_attributes()
            & FILE_ATTRIBUTE_HIDDEN.0,
        0
    );
    let renamed = folder.join("Renamed.mp4");
    fs::rename(path, &renamed).unwrap();
    library.release();
    let (entries, _) = library.scan().unwrap();
    assert_eq!(entries[0].file, "clips/Test/Renamed.mp4");
    assert_eq!(entries[0].title.as_deref(), Some("My title"));
    assert_eq!(entries[0].game.as_deref(), Some("Custom tag"));
    assert_eq!(
        entries[0].audio_tracks.as_deref().unwrap(),
        ["Combined Mix", "System Audio", "Microphone"]
    );
    fs::remove_file(renamed).unwrap();
    assert!(library.scan().unwrap().0.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn dates_new_media_and_migrates_generated_names_without_overwriting() {
    let root = unique_path(&std::env::temp_dir(), "nexory-name-test", "dir");
    fs::create_dir_all(&root).unwrap();
    let mut library = Library::open(root.clone());
    let legacy = "Recording-1794496912066-15.mp4";
    let expected = legacy_media_name(legacy).unwrap();
    assert_eq!(
        media_timestamp(SYSTEMTIME {
            wYear: 2026,
            wMonth: 11,
            wDay: 13,
            wHour: 13,
            wMinute: 28,
            ..Default::default()
        }),
        "2026-11-13-1328"
    );
    assert!(legacy_media_name("My-recording.mp4").is_none());
    fs::write(root.join(legacy), b"legacy recording").unwrap();
    let folder = ensure_folder(&root, Path::new("clips/Unknown")).unwrap();
    fs::write(folder.join(&expected), b"existing recording").unwrap();
    library.organize().unwrap();
    assert!(!root.join(legacy).exists());
    assert_eq!(
        fs::read(folder.join(&expected)).unwrap(),
        b"existing recording"
    );
    let (stem, _) = expected.rsplit_once('.').unwrap();
    assert_eq!(
        fs::read(folder.join(format!("{stem}-2.mp4"))).unwrap(),
        b"legacy recording"
    );
    library.organize().unwrap();
    assert_eq!(fs::read_dir(folder).unwrap().count(), 2);
    let first = media_path(&root, "Screenshot", "webp", None).unwrap();
    let second = media_path(&root, "Screenshot", "webp", None).unwrap();
    assert_ne!(first, second);
    assert_eq!(
        first.file_stem().unwrap().len(),
        "Screenshot-2026-11-13-1328".len()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn moving_media_preserves_metadata_and_does_not_overwrite() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-test", "dir");
    let mut old = Library::open(root.join("old"));
    let mut new = Library::open(root.join("new"));
    fs::create_dir_all(&old.root).unwrap();
    fs::create_dir_all(&new.root).unwrap();
    let source = media_path(&old.root, "Clip", "mp4", Some("Test game")).unwrap();
    let file = relative_name(&old.root, &source).unwrap();
    assert!(file.starts_with("clips/Test game/Clip-"));
    ensure_folder(&new.root, Path::new("clips/Test game")).unwrap();
    fs::write(&source, b"source clip").unwrap();
    fs::write(new.root.join(&file), b"existing clip").unwrap();
    let still = media_path(&old.root, "Screenshot", "webp", None).unwrap();
    fs::write(&still, b"still").unwrap();
    fs::write(old.root.join("Snip-2026-11-13-1328.png"), b"snip").unwrap();
    fs::write(old.root.join("Recording-2026-11-13-1328.mp4"), b"recording").unwrap();
    fs::write(old.root.join("Trim-2026-11-13-1328.mp4"), b"trim").unwrap();
    fs::write(old.root.join("holiday.mp4"), b"personal video").unwrap();
    fs::write(old.root.join("keep.txt"), b"other").unwrap();
    old.add(
        Saved {
            root: old.root.clone(),
            path: source.clone(),
            info: VideoMetadata {
                width: 1920,
                height: 1080,
                duration: 4.0,
                audio_tracks: vec!["System Audio".into()],
                ..Default::default()
            },
            kind: Kind::Clip,
            game: Some("Test game".into()),
        },
        None,
    )
    .unwrap();
    old.edit(&file, "My replay".into(), "Test game".into())
        .unwrap();

    let entry = old.indexed_entry(&file).unwrap();
    assert!(!entry.favorite);
    let revision = entry.revision();
    assert!(old.set_favorite(&file, "stale", true).is_err());
    old.set_favorite(&file, &revision, true).unwrap();
    old = Library::open(old.root.clone());
    assert!(old.indexed_entry(&file).unwrap().favorite);

    assert_eq!(
        old.move_media_to(&mut new, None, &Mutex::new(()), || {})
            .unwrap(),
        (5, Vec::new())
    );
    assert!(!source.exists());
    assert!(!still.exists());
    assert!(old.root.join("keep.txt").exists());
    assert_eq!(
        fs::read(new.root.join(relative_name(&old.root, &still).unwrap())).unwrap(),
        b"still"
    );
    assert_eq!(
        fs::read(new.root.join("snip/Snip-2026-11-13-1328.png")).unwrap(),
        b"snip"
    );
    assert_eq!(
        fs::read(new.root.join("clips/Unknown/Recording-2026-11-13-1328.mp4")).unwrap(),
        b"recording"
    );
    assert_eq!(
        fs::read(new.root.join("trim/Unknown/Trim-2026-11-13-1328.mp4")).unwrap(),
        b"trim"
    );
    assert_eq!(fs::read(new.root.join(&file)).unwrap(), b"existing clip");
    assert_eq!(
        fs::read(old.root.join("holiday.mp4")).unwrap(),
        b"personal video"
    );
    let moved = new.loaded().entries.values().next().unwrap();
    assert!(moved.favorite);
    assert_eq!(moved.title.as_deref(), Some("My replay"));
    assert_eq!(moved.game.as_deref(), Some("Test game"));
    assert!(moved.file.starts_with("clips/Test game/Clip-"));
    assert_eq!(
        fs::read(new.root.join(&moved.file)).unwrap(),
        b"source clip"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn scans_legacy_and_organized_media_and_migrates_cache() {
    let root = unique_path(&std::env::temp_dir(), "nexory-layout-test", "dir");
    fs::create_dir_all(&root).unwrap();
    let mut library = Library::open(root.clone());
    let image = DynamicImage::new_rgb8(10, 10);
    let legacy = root.join("Screenshot.webp");
    image.save(&legacy).unwrap();
    let unrelated = root.join("family.png");
    image.save(&unrelated).unwrap();
    let still = media_path(&root, "Screenshot", "webp", None).unwrap();
    let snip = media_path(&root, "Snip", "webp", None).unwrap();
    image.save(&still).unwrap();
    image.save(&snip).unwrap();
    library
        .add(
            Saved {
                root: root.clone(),
                path: legacy.clone(),
                info: VideoMetadata {
                    width: 10,
                    height: 10,
                    duration: 0.0,
                    ..Default::default()
                },
                kind: Kind::Screenshot,
                game: None,
            },
            None,
        )
        .unwrap();
    library
        .edit("Screenshot.webp", "My screenshot".into(), String::new())
        .unwrap();
    fs::rename(
        root.join(".nexory-cache/library.json"),
        root.join("library.json"),
    )
    .unwrap();
    library.release();
    let (entries, _) = library.scan().unwrap();
    assert_eq!(entries.len(), 3);
    assert!(!legacy.exists());
    assert!(unrelated.exists());
    assert!(library.path("family.png").is_err());
    assert!(
        entries
            .iter()
            .any(|e| e.file == "screenshot/Screenshot.webp"
                && e.title.as_deref() == Some("My screenshot")
                && e.thumbnail.is_some())
    );
    assert_eq!(library.scan().unwrap().0.len(), 3);
    assert!(entries.iter().any(|e| e.file.starts_with("snip/Snip-")));
    assert!(
        entries
            .iter()
            .any(|e| e.file.starts_with("screenshot/Screenshot-"))
    );
    assert!(root.join(".nexory-cache/library.json").is_file());
    assert!(library.path("clips/../Screenshot.webp").is_err());
    let trim = media_path(&root, "Trim", "mp4", Some("Game: Test")).unwrap();
    assert!(trim.starts_with(root.join("trim/Game_ Test")));
    assert!(
        media_path(&root, "Clip", "mp4", Some("CON"))
            .unwrap()
            .starts_with(root.join("clips/_CON"))
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bulk_delete_imported_clips_keeps_a_changed_file() {
    let root = unique_path(&std::env::temp_dir(), "nexory-bulk-delete", "dir");
    let source = root.join("Medal/Clips/Test");
    let output = root.join("library");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir(&output).unwrap();
    for name in ["first.mp4", "second.mp4", "changed.mp4"] {
        fs::write(source.join(name), b"clip").unwrap();
    }
    let mut library = Library::open(output.clone());
    let (imported, _, failures) = library
        .import_medal(&root.join("Medal"), None, |_, _| {})
        .unwrap();
    assert_eq!(imported, 3, "{failures:?}");
    fs::rename(output.join("clips"), output.join("rename-temp")).unwrap();
    fs::rename(output.join("rename-temp"), output.join("Clips")).unwrap();
    let (entries, _) = library.scan().unwrap();
    let requests: Vec<_> = entries
        .iter()
        .map(|entry| FileRevision {
            file: entry.file.clone(),
            size: entry.size,
            revision: entry.revision(),
        })
        .collect();
    let changed = requests
        .iter()
        .find(|request| request.file.ends_with("changed.mp4"))
        .unwrap();
    fs::write(output.join(&changed.file), b"edited clip").unwrap();
    assert_eq!(
        library.delete_files(&requests).unwrap(),
        std::slice::from_ref(&changed.file)
    );
    assert_eq!(
        fs::read(output.join(&changed.file)).unwrap(),
        b"edited clip"
    );
    assert_eq!(library.indexed_entries().len(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_changed_file_cannot_be_deleted_with_an_old_selection() {
    let root = unique_path(&std::env::temp_dir(), "nexory-delete-test", "dir");
    fs::create_dir(&root).unwrap();
    let path = media_path(&root, "Screenshot", "png", None).unwrap();
    DynamicImage::new_rgba8(8, 8).save(&path).unwrap();
    let mut library = Library::open(root.clone());
    let (entries, skipped) = library.scan().unwrap();
    assert_eq!(skipped, 0);
    let entry = &entries[0];
    let (_, opened, lease) = library.open_indexed(&entry.file).unwrap();
    assert_eq!(opened.revision(), entry.revision());
    assert!(fs::write(&path, b"attempt while leased").is_err());
    drop(lease);
    let request = FileRevision {
        file: entry.file.clone(),
        size: entry.size,
        revision: entry.revision(),
    };
    fs::write(&path, b"replacement").unwrap();
    assert!(library.open_indexed(&entry.file).is_err());
    assert_eq!(
        library.delete_files(&[request]).unwrap(),
        std::slice::from_ref(&entry.file)
    );
    assert_eq!(fs::read(&path).unwrap(), b"replacement");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_blocked_move_preserves_the_source_and_succeeds_after_unlocking() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = unique_path(&std::env::temp_dir(), "nexory-move-retry-test", "dir");
    let mut from = Library::open(root.join("from"));
    let mut to = Library::open(root.join("to"));
    fs::create_dir_all(&from.root).unwrap();
    fs::create_dir_all(&to.root).unwrap();
    let path = media_path(&from.root, "Screenshot", "png", None).unwrap();
    fs::write(&path, b"file").unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let gate = Mutex::new(());
    let (moved, failed) = from.move_media_to(&mut to, None, &gate, || {}).unwrap();
    assert_eq!(moved, 0);
    assert_eq!(failed.len(), 1);
    assert!(path.exists());
    drop(lock);
    assert_eq!(
        from.move_media_to(&mut to, None, &gate, || {}).unwrap(),
        (1, Vec::new())
    );
    assert!(!path.exists());
    assert_eq!(
        fs::read(to.root.join(path.strip_prefix(&from.root).unwrap())).unwrap(),
        b"file"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_media_to_preserves_cloud_only_entries_and_thumbnails() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-cloud-test", "dir");
    let mut from = Library::open(root.join("from"));
    let mut to = Library::open(root.join("to"));
    fs::create_dir_all(&from.root).unwrap();
    fs::create_dir_all(&to.root).unwrap();

    let clip = media_path(&from.root, "Clip", "mp4", Some("Test game")).unwrap();
    let file = relative_name(&from.root, &clip).unwrap();
    fs::write(&clip, b"clip bytes").unwrap();
    let thumb_dir = ensure_folder(&from.root, Path::new(".nexory-cache/thumbnails")).unwrap();
    let thumb_name = thumbnail_name(&file);
    fs::write(thumb_dir.join(&thumb_name), b"thumb bytes").unwrap();

    from.add(
        Saved {
            root: from.root.clone(),
            path: clip.clone(),
            info: VideoMetadata {
                width: 1920,
                height: 1080,
                duration: 5.0,
                audio_tracks: vec!["Combined Mix".into()],
                ..Default::default()
            },
            kind: Kind::Clip,
            game: Some("Test game".into()),
        },
        Some(thumb_name),
    )
    .unwrap();
    let indexed = from.indexed_entry(&file).unwrap().clone();
    from.set_upload_url(&file, &indexed, "https://example.invalid/clip/1".into())
        .unwrap();
    let indexed = from.indexed_entry(&file).unwrap().clone();
    assert!(
        from.delete_files(&[FileRevision {
            file: indexed.file.clone(),
            size: indexed.size,
            revision: indexed.revision(),
        }])
        .unwrap()
        .is_empty()
    );
    assert!(!clip.exists());

    let cloud_entry = from
        .indexed_entries()
        .into_iter()
        .find(|entry| entry.cloud_only)
        .expect("cloud_only entry should exist in source");
    let cloud_thumb = cloud_entry
        .thumbnail
        .clone()
        .expect("cloud_only entry should have thumbnail");
    assert!(from.thumbnails().join(&cloud_thumb).is_file());

    let gate = Mutex::new(());
    let (moved, failed) = from.move_media_to(&mut to, None, &gate, || {}).unwrap();
    assert_eq!(moved, 1);
    assert!(failed.is_empty());

    let reopened_from = Library::open(from.root.clone());
    assert!(reopened_from.indexed_entries().is_empty());
    assert!(!from.thumbnails().join(&cloud_thumb).exists());

    let reopened_to = Library::open(to.root.clone());
    let moved_cloud = reopened_to
        .indexed_entry(&cloud_entry.file)
        .expect("cloud_only entry should exist in destination");
    assert!(moved_cloud.cloud_only);
    assert_eq!(
        moved_cloud.upload_url.as_deref(),
        Some("https://example.invalid/clip/1")
    );
    assert_eq!(moved_cloud.thumbnail.as_deref(), Some(cloud_thumb.as_str()));
    assert_eq!(
        fs::read(to.thumbnails().join(&cloud_thumb)).unwrap(),
        b"thumb bytes"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn storage_used_skips_parsing_index_for_generated_flat_files() {
    let root = unique_path(&std::env::temp_dir(), "nexory-storage-fast-test", "dir");
    fs::create_dir_all(&root).unwrap();
    let clip = media_path(&root, "Clip", "mp4", Some("Test game")).unwrap();
    fs::write(&clip, b"123456").unwrap();
    fs::write(root.join("Screenshot-2026-11-13-1328.png"), b"1234").unwrap();
    ensure_folder(&root, Path::new(".nexory-cache")).unwrap();
    fs::write(root.join(".nexory-cache/library.json"), b"{invalid json").unwrap();

    let library = Library::open(root.clone());
    assert_eq!(library.storage_used().unwrap(), 10);
    assert!(library.cache.get().is_none());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_media_to_cloud_only_collision_preserves_existing_entry_and_rollback_safety() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-cloud-collide", "dir");
    let mut from = Library::open(root.join("from"));
    let mut to = Library::open(root.join("to"));
    fs::create_dir_all(&from.root).unwrap();
    fs::create_dir_all(&to.root).unwrap();

    let key = "cloud/upload-shared/Clip.mp4";
    let shared_thumb = thumbnail_name(key);
    let make_cloud_entry = |url: &str, title: &str| Entry {
        file: key.into(),
        size: 0,
        mtime: 100,
        duration: 5.0,
        width: 1920,
        height: 1080,
        thumbnail: Some(shared_thumb.clone()),
        title: Some(title.into()),
        game: Some("Test game".into()),
        kind: Kind::Clip,
        favorite: false,
        audio_tracks: Some(vec!["Combined Mix".into()]),
        track_order_version: 0,
        upload_url: Some(url.into()),
        cloud_only: true,
        timeline: None,
        file_id: None,
    };

    let to_thumbs = ensure_folder(&to.root, Path::new(".nexory-cache/thumbnails")).unwrap();
    fs::write(to_thumbs.join(&shared_thumb), b"dest thumb").unwrap();
    to.loaded_mut().entries.insert(
        key.into(),
        make_cloud_entry("https://example.invalid/dest", "Dest clip"),
    );
    to.write().unwrap();

    let from_thumbs = ensure_folder(&from.root, Path::new(".nexory-cache/thumbnails")).unwrap();
    fs::write(from_thumbs.join(&shared_thumb), b"source thumb").unwrap();
    from.loaded_mut().entries.insert(
        key.into(),
        make_cloud_entry("https://example.invalid/source", "Source clip"),
    );
    from.write().unwrap();

    let gate = Mutex::new(());
    let dest_index = to.root.join(".nexory-cache/library.json");
    let lease = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&dest_index)
        .unwrap();
    let (moved, failed) = from.move_media_to(&mut to, None, &gate, || {}).unwrap();
    assert_eq!(moved, 0);
    assert_eq!(failed.len(), 1);
    drop(lease);

    let reopened_to = Library::open(to.root.clone());
    assert_eq!(reopened_to.indexed_entries().len(), 1);
    let existing = reopened_to.indexed_entry(key).unwrap();
    assert_eq!(
        existing.upload_url.as_deref(),
        Some("https://example.invalid/dest")
    );
    assert_eq!(existing.thumbnail.as_deref(), Some(shared_thumb.as_str()));
    assert_eq!(
        fs::read(to_thumbs.join(&shared_thumb)).unwrap(),
        b"dest thumb"
    );
    assert_eq!(fs::read_dir(&to_thumbs).unwrap().count(), 1);
    assert_eq!(
        fs::read(from_thumbs.join(&shared_thumb)).unwrap(),
        b"source thumb"
    );

    let (moved, failed) = from.move_media_to(&mut to, None, &gate, || {}).unwrap();
    assert_eq!(moved, 1);
    assert!(failed.is_empty());

    let reopened_from = Library::open(from.root.clone());
    assert!(reopened_from.indexed_entries().is_empty());
    assert!(!from_thumbs.join(&shared_thumb).exists());

    let reopened_to = Library::open(to.root.clone());
    let entries = reopened_to.indexed_entries();
    assert_eq!(entries.len(), 2);
    let dest_entry = reopened_to.indexed_entry(key).unwrap();
    assert_eq!(
        dest_entry.upload_url.as_deref(),
        Some("https://example.invalid/dest")
    );
    assert_eq!(dest_entry.thumbnail.as_deref(), Some(shared_thumb.as_str()));
    assert_eq!(
        fs::read(to_thumbs.join(&shared_thumb)).unwrap(),
        b"dest thumb"
    );

    let moved_entry = entries
        .iter()
        .find(|entry| entry.file != key)
        .expect("colliding source entry should receive a fresh cloud key");
    assert!(moved_entry.file.starts_with("cloud/"));
    assert!(moved_entry.file.ends_with("/Clip.mp4"));
    assert_eq!(
        moved_entry.upload_url.as_deref(),
        Some("https://example.invalid/source")
    );
    let expected_moved_thumb = thumbnail_name(&moved_entry.file);
    assert_eq!(
        moved_entry.thumbnail.as_deref(),
        Some(expected_moved_thumb.as_str())
    );
    assert_ne!(expected_moved_thumb, shared_thumb);
    assert_eq!(
        fs::read(to_thumbs.join(&expected_moved_thumb)).unwrap(),
        b"source thumb"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_media_to_cloud_only_retry_preserves_destination_thumbnail_and_cleans_source() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-cloud-retry", "dir");
    let mut from = Library::open(root.join("from"));
    let mut to = Library::open(root.join("to"));
    fs::create_dir_all(&from.root).unwrap();
    fs::create_dir_all(&to.root).unwrap();

    let key = "cloud/upload-retry/Clip.mp4";
    let thumb_name = thumbnail_name(key);
    let from_thumbs = ensure_folder(&from.root, Path::new(".nexory-cache/thumbnails")).unwrap();
    fs::write(from_thumbs.join(&thumb_name), b"retry thumb").unwrap();
    from.loaded_mut().entries.insert(
        key.into(),
        Entry {
            file: key.into(),
            size: 0,
            mtime: 200,
            duration: 4.0,
            width: 1920,
            height: 1080,
            thumbnail: Some(thumb_name.clone()),
            title: Some("Retry clip".into()),
            game: Some("Test game".into()),
            kind: Kind::Clip,
            favorite: true,
            audio_tracks: Some(vec!["Combined Mix".into()]),
            track_order_version: 0,
            upload_url: Some("https://example.invalid/retry".into()),
            cloud_only: true,
            timeline: None,
            file_id: None,
        },
    );
    from.write().unwrap();

    let gate = Mutex::new(());
    let source_index = from.root.join(".nexory-cache/library.json");
    let lease = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(&source_index)
        .unwrap();
    assert!(from.move_media_to(&mut to, None, &gate, || {}).is_err());
    drop(lease);

    // Source index write failed, so source thumbnail must still exist on disk.
    assert!(from_thumbs.join(&thumb_name).is_file());
    assert_eq!(
        fs::read(to.thumbnails().join(&thumb_name)).unwrap(),
        b"retry thumb"
    );

    // Even if the source thumbnail is already gone before retrying, destination's
    // working thumbnail reference must be preserved and source must be cleaned up.
    fs::remove_file(from_thumbs.join(&thumb_name)).unwrap();
    let mut retry_from = Library::open(from.root.clone());
    let mut retry_to = Library::open(to.root.clone());
    let (moved, failed) = retry_from
        .move_media_to(&mut retry_to, None, &gate, || {})
        .unwrap();
    assert_eq!(moved, 1);
    assert!(failed.is_empty());

    let reopened_from = Library::open(from.root.clone());
    assert!(reopened_from.indexed_entries().is_empty());

    let reopened_to = Library::open(to.root.clone());
    let entry = reopened_to
        .indexed_entry(key)
        .expect("destination cloud_only entry should remain");
    assert!(entry.cloud_only);
    assert_eq!(
        entry.upload_url.as_deref(),
        Some("https://example.invalid/retry")
    );
    assert_eq!(entry.thumbnail.as_deref(), Some(thumb_name.as_str()));
    assert_eq!(
        fs::read(to.thumbnails().join(&thumb_name)).unwrap(),
        b"retry thumb"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_media_to_rejects_overlapping_parent_and_child_folders() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-overlap", "dir");
    let child = root.join("nested");
    fs::create_dir_all(&child).unwrap();
    let gate = Mutex::new(());

    let mut parent_lib = Library::open(root.clone());
    let mut child_lib = Library::open(child);
    assert!(
        parent_lib
            .move_media_to(&mut child_lib, None, &gate, || {})
            .is_err()
    );
    assert!(
        child_lib
            .move_media_to(&mut parent_lib, None, &gate, || {})
            .is_err()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn path_within_root_rejects_case_mismatched_directory_paths() {
    let root = Path::new(r"\\?\C:\Library\Root");
    assert!(path_within_root(
        std::ffi::OsStr::new(r"\\?\C:\Library\Root\clips\Clip.mp4"),
        root
    ));
    assert!(!path_within_root(
        std::ffi::OsStr::new(r"\\?\C:\Library\root\clips\Clip.mp4"),
        root
    ));
    assert!(!path_within_root(
        std::ffi::OsStr::new(r"\\?\C:\library\Root\clips\Clip.mp4"),
        root
    ));
}

#[test]
fn handle_relative_organize_move_and_medal_import_publish_cleanly() {
    let root = unique_path(&std::env::temp_dir(), "nexory-handle-rename", "dir");
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    let medal_dir = root.join("medal");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();
    fs::create_dir_all(medal_dir.join("Clips/Valorant")).unwrap();

    // 1. Same-folder organize via handle-relative rename.
    let flat_clip = src_dir.join("Clip-2026-11-13-1328.mp4");
    fs::write(&flat_clip, b"clip payload").unwrap();
    let (size, mtime) = stat(&flat_clip).unwrap();
    let mut src_lib = Library::open(src_dir.clone());
    let src_thumbs = ensure_folder(&src_dir, Path::new(".nexory-cache/thumbnails")).unwrap();
    let old_thumb = "Clip-2026-11-13-1328.mp4.webp";
    fs::write(src_thumbs.join(old_thumb), b"thumb payload").unwrap();
    src_lib.loaded_mut().entries.insert(
        "Clip-2026-11-13-1328.mp4".into(),
        Entry {
            file: "Clip-2026-11-13-1328.mp4".into(),
            size,
            mtime,
            duration: 3.0,
            width: 1920,
            height: 1080,
            thumbnail: Some(old_thumb.into()),
            title: Some("Flat clip".into()),
            game: Some("Valorant".into()),
            kind: Kind::Clip,
            favorite: false,
            audio_tracks: None,
            track_order_version: 0,
            upload_url: None,
            cloud_only: false,
            timeline: None,
            file_id: file_identity(&flat_clip),
        },
    );
    src_lib.write().unwrap();
    src_lib.organize().unwrap();
    src_lib.write().unwrap();

    let organized_rel = "clips/Valorant/Clip-2026-11-13-1328.mp4";
    assert!(!flat_clip.exists());
    assert_eq!(
        fs::read(src_dir.join(organized_rel)).unwrap(),
        b"clip payload"
    );
    let organized_entry = src_lib.indexed_entry(organized_rel).unwrap().clone();
    let organized_thumb = organized_entry.thumbnail.unwrap();
    assert_eq!(
        fs::read(src_thumbs.join(&organized_thumb)).unwrap(),
        b"thumb payload"
    );

    // 2. Cross-folder move_media_to (with thumbnail) via handle-relative rename.
    let mut dst_lib = Library::open(dst_dir.clone());
    let gate = Mutex::new(());
    let (moved, failed) = src_lib
        .move_media_to(&mut dst_lib, None, &gate, || {})
        .unwrap();
    assert_eq!(moved, 1);
    assert!(failed.is_empty());
    assert!(!src_dir.join(organized_rel).exists());
    assert_eq!(
        fs::read(dst_dir.join(organized_rel)).unwrap(),
        b"clip payload"
    );
    let moved_entry = dst_lib.indexed_entry(organized_rel).unwrap();
    let moved_thumb = moved_entry.thumbnail.as_deref().unwrap();
    assert_eq!(
        fs::read(dst_lib.thumbnails().join(moved_thumb)).unwrap(),
        b"thumb payload"
    );

    // 3. Medal import via copy_medal_clip handle-relative rename.
    let medal_clip = medal_dir.join("Clips/Valorant/ace.mp4");
    fs::write(&medal_clip, b"medal clip bytes").unwrap();
    let medal_root_dir = open_plain_dir(&medal_dir).unwrap();
    let dst_root_dir = open_plain_dir(&dst_dir).unwrap();
    let dst_root_final = final_path_of(&dst_root_dir).unwrap();
    let (dest_folder_final, dest_folder_handle) =
        ensure_plain_folder_handle(&dst_root_dir, &dst_root_final, Path::new("clips/Valorant"))
            .unwrap();
    assert!(
        copy_medal_clip(
            Path::new("Clips/Valorant/ace.mp4"),
            &medal_root_dir,
            &dest_folder_final,
            &dest_folder_handle,
            &dst_lib,
            None,
        )
        .unwrap()
    );
    assert_eq!(
        fs::read(dst_dir.join("clips/Valorant/Medal-ace.mp4")).unwrap(),
        b"medal clip bytes"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_media_to_missing_source_returns_zero_without_creating_nested_target() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-missing-src", "dir");
    fs::create_dir_all(&root).unwrap();
    let missing = root.join("missing");
    let dest = root.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let gate = Mutex::new(());

    let mut missing_lib = Library::open(missing.clone());
    let mut dest_lib = Library::open(dest);
    let (moved, failed) = missing_lib
        .move_media_to(&mut dest_lib, None, &gate, || {})
        .unwrap();
    assert_eq!(moved, 0);
    assert!(failed.is_empty());

    let nested_under_missing = missing.join("child");
    let mut nested_lib = Library::open(nested_under_missing.clone());
    assert!(
        missing_lib
            .move_media_to(&mut nested_lib, None, &gate, || {})
            .is_err()
    );
    assert!(!nested_under_missing.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn refresh_if_changed_invalidates_replaced_incompatible_index() {
    let root = unique_path(&std::env::temp_dir(), "nexory-refresh-version", "dir");
    fs::create_dir_all(&root).unwrap();
    let mut library = Library::open(root.clone());
    library.write().unwrap();
    library.check_index().unwrap();
    assert!(!library.refresh_if_changed().unwrap());

    fs::write(
        root.join(".nexory-cache/library.json"),
        br#"{"version":99,"entries":{}}"#,
    )
    .unwrap();
    assert!(library.refresh_if_changed().unwrap());
    assert!(library.check_index().is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn check_move_paths_rejects_missing_case_mismatched_nested_without_creating() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-case-nested", "dir");
    fs::create_dir_all(&root).unwrap();
    let source = root.join("Library");
    let nested = root.join("library").join("Nested");

    assert!(Library::check_move_paths(&source, &nested).is_err());
    assert!(Library::check_move_paths(&nested, &source).is_err());
    assert!(!source.exists());
    assert!(!root.join("library").exists());
    assert!(!nested.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn canonicalize_existing_or_ancestor_returns_err_without_panicking() {
    let invalid = Path::new(r"\\?\InvalidNonExistentDriveNameXYZ:\missing\folder");
    assert!(Library::canonicalize_existing_or_ancestor(invalid).is_err());
}

#[test]
fn check_move_paths_distinguishes_existing_same_vs_distinct_folders() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-same-distinct", "dir");
    let first = root.join("Alpha");
    let second = root.join("Beta");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();

    assert!(Library::check_move_paths(&first, &first).unwrap());
    assert!(Library::check_move_paths(&first, &root.join("alpha")).unwrap());
    assert!(!Library::check_move_paths(&first, &second).unwrap());
    assert!(Library::check_move_paths(&first, &first.join("sub")).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn refresh_if_changed_detects_same_length_same_mtime_index_replacement() {
    let root = unique_path(&std::env::temp_dir(), "nexory-refresh-fileid", "dir");
    fs::create_dir_all(&root).unwrap();
    let mut library = Library::open(root.clone());
    library.write().unwrap();
    library.check_index().unwrap();
    assert!(!library.refresh_if_changed().unwrap());

    let index_path = root.join(".nexory-cache/library.json");
    let original_bytes = fs::read(&index_path).unwrap();
    let original_mtime = fs::metadata(&index_path).unwrap().modified().unwrap();
    let before_stamp = library.primary_stamp().unwrap();

    let replacement = root.join(".nexory-cache/library.replacement.json");
    {
        let mut file = fs::File::create(&replacement).unwrap();
        std::io::Write::write_all(&mut file, &original_bytes).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(original_mtime))
            .unwrap();
    }
    fs::remove_file(&index_path).unwrap();
    fs::rename(&replacement, &index_path).unwrap();

    let after_meta = fs::metadata(&index_path).unwrap();
    assert_eq!(after_meta.len(), original_bytes.len() as u64);
    assert_eq!(after_meta.modified().unwrap(), original_mtime);

    let after_stamp = library.primary_stamp().unwrap();
    assert_ne!(before_stamp, after_stamp);
    assert!(library.refresh_if_changed().unwrap());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn check_move_paths_rejects_missing_unicode_case_aliases_without_creating() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-unicode-case", "dir");
    fs::create_dir_all(&root).unwrap();
    let source = root.join("Ångström");
    let nested = root.join("ångström").join("Nested");

    assert!(Library::check_move_paths(&source, &nested).is_err());
    assert!(Library::check_move_paths(&nested, &source).is_err());
    assert!(Library::check_move_paths(&source, &root.join("ångström")).unwrap());
    assert!(!source.exists());
    assert!(!root.join("ångström").exists());
    assert!(!nested.exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn transfer_reserves_existing_cloud_only_entry_and_picks_suffix() {
    let root = unique_path(
        &std::env::temp_dir(),
        "nexory-transfer-cloud-reserve",
        "dir",
    );
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    fs::create_dir_all(src_dir.join("clips/Valorant")).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let rel = "clips/Valorant/Clip-2026-11-13-1328.mp4";
    let src_clip = src_dir.join(rel);
    fs::write(&src_clip, b"local clip payload").unwrap();
    let (size, mtime) = revision_of(&fs::metadata(&src_clip).unwrap()).unwrap();

    let mut src_lib = Library::open(src_dir);
    src_lib.loaded_mut().entries.insert(
        rel.to_owned(),
        Entry {
            file: rel.to_owned(),
            size,
            mtime,
            duration: 12.0,
            width: 1920,
            height: 1080,
            thumbnail: None,
            title: Some("Local clip".to_owned()),
            game: Some("Valorant".to_owned()),
            kind: Kind::Clip,
            favorite: false,
            audio_tracks: Some(vec![]),
            track_order_version: 0,
            upload_url: None,
            cloud_only: false,
            timeline: None,
            file_id: file_identity(&src_clip),
        },
    );
    src_lib.write().unwrap();

    let mut dst_lib = Library::open(dst_dir.clone());
    dst_lib.loaded_mut().entries.insert(
        rel.to_owned(),
        Entry {
            file: rel.to_owned(),
            size: 42,
            mtime: 1_700_000_000,
            duration: 8.0,
            width: 1920,
            height: 1080,
            thumbnail: None,
            title: Some("Existing cloud clip".to_owned()),
            game: Some("Valorant".to_owned()),
            kind: Kind::Clip,
            favorite: true,
            audio_tracks: Some(vec![]),
            track_order_version: 0,
            upload_url: Some("https://example.invalid/cloud-clip".to_owned()),
            cloud_only: true,
            timeline: None,
            file_id: None,
        },
    );
    dst_lib.write().unwrap();

    let gate = Mutex::new(());
    let (moved, failed) = src_lib
        .move_media_to(&mut dst_lib, None, &gate, || {})
        .unwrap();
    assert_eq!(moved, 1);
    assert!(failed.is_empty());
    assert!(!src_clip.exists());

    let suffixed = "clips/Valorant/Clip-2026-11-13-1328-2.mp4";
    assert!(!dst_dir.join(rel).exists());
    assert_eq!(
        fs::read(dst_dir.join(suffixed)).unwrap(),
        b"local clip payload"
    );

    let cloud_entry = dst_lib.indexed_entry(rel).unwrap();
    assert!(cloud_entry.cloud_only);
    assert_eq!(
        cloud_entry.upload_url.as_deref(),
        Some("https://example.invalid/cloud-clip")
    );
    assert_eq!(cloud_entry.title.as_deref(), Some("Existing cloud clip"));

    let local_entry = dst_lib.indexed_entry(suffixed).unwrap();
    assert!(!local_entry.cloud_only);
    assert_eq!(local_entry.title.as_deref(), Some("Local clip"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn transfer_reserves_case_variant_cloud_only_entry_and_picks_suffix() {
    let root = unique_path(
        &std::env::temp_dir(),
        "nexory-transfer-cloud-reserve-case",
        "dir",
    );
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    fs::create_dir_all(src_dir.join("clips/Unknown")).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let src_rel = "clips/Unknown/Clip-2026-01-01-1200.mp4";
    let cloud_rel = "clips/Unknown/clip-2026-01-01-1200.mp4";
    let src_clip = src_dir.join(src_rel);
    fs::write(&src_clip, b"local clip payload").unwrap();
    let (size, mtime) = revision_of(&fs::metadata(&src_clip).unwrap()).unwrap();

    let mut src_lib = Library::open(src_dir);
    src_lib.loaded_mut().entries.insert(
        src_rel.to_owned(),
        Entry {
            file: src_rel.to_owned(),
            size,
            mtime,
            duration: 12.0,
            width: 1920,
            height: 1080,
            thumbnail: None,
            title: Some("Local clip".to_owned()),
            game: Some("Unknown".to_owned()),
            kind: Kind::Clip,
            favorite: false,
            audio_tracks: Some(vec![]),
            track_order_version: 0,
            upload_url: None,
            cloud_only: false,
            timeline: None,
            file_id: file_identity(&src_clip),
        },
    );
    src_lib.write().unwrap();

    let mut dst_lib = Library::open(dst_dir.clone());
    dst_lib.loaded_mut().entries.insert(
        cloud_rel.to_owned(),
        Entry {
            file: cloud_rel.to_owned(),
            size: 42,
            mtime: 1_700_000_000,
            duration: 8.0,
            width: 1920,
            height: 1080,
            thumbnail: None,
            title: Some("Existing lowercase cloud clip".to_owned()),
            game: Some("Unknown".to_owned()),
            kind: Kind::Clip,
            favorite: true,
            audio_tracks: Some(vec![]),
            track_order_version: 0,
            upload_url: Some("https://example.invalid/cloud-clip-lower".to_owned()),
            cloud_only: true,
            timeline: None,
            file_id: None,
        },
    );
    dst_lib.write().unwrap();

    let gate = Mutex::new(());
    let (moved, failed) = src_lib
        .move_media_to(&mut dst_lib, None, &gate, || {})
        .unwrap();
    assert_eq!(moved, 1);
    assert!(failed.is_empty());
    assert!(!src_clip.exists());

    let suffixed = "clips/Unknown/Clip-2026-01-01-1200-2.mp4";
    assert!(!dst_dir.join(src_rel).exists());
    assert_eq!(
        fs::read(dst_dir.join(suffixed)).unwrap(),
        b"local clip payload"
    );

    let cloud_entry = dst_lib.indexed_entry(cloud_rel).unwrap();
    assert!(cloud_entry.cloud_only);
    assert_eq!(
        cloud_entry.upload_url.as_deref(),
        Some("https://example.invalid/cloud-clip-lower")
    );
    assert_eq!(
        cloud_entry.title.as_deref(),
        Some("Existing lowercase cloud clip")
    );

    let local_entry = dst_lib.indexed_entry(suffixed).unwrap();
    assert!(!local_entry.cloud_only);
    assert_eq!(local_entry.title.as_deref(), Some("Local clip"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn transfer_reserves_cloud_only_entry_when_requested_and_destination_parent_casing_differ() {
    let root = unique_path(
        &std::env::temp_dir(),
        "nexory-transfer-cloud-parent-case",
        "dir",
    );
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    fs::create_dir_all(src_dir.join("clips/unknown")).unwrap();
    fs::create_dir_all(dst_dir.join("clips/Unknown")).unwrap();

    let src_rel = "clips/unknown/Clip-2026-01-01-1200.mp4";
    let cloud_rel = "clips/Unknown/Clip-2026-01-01-1200.mp4";
    let src_clip = src_dir.join(src_rel);
    fs::write(&src_clip, b"local clip payload").unwrap();
    let (size, mtime) = revision_of(&fs::metadata(&src_clip).unwrap()).unwrap();

    let mut src_lib = Library::open(src_dir);
    src_lib.loaded_mut().entries.insert(
        src_rel.to_owned(),
        Entry {
            file: src_rel.to_owned(),
            size,
            mtime,
            duration: 12.0,
            width: 1920,
            height: 1080,
            thumbnail: None,
            title: Some("Local clip".to_owned()),
            game: Some("unknown".to_owned()),
            kind: Kind::Clip,
            favorite: false,
            audio_tracks: Some(vec![]),
            track_order_version: 0,
            upload_url: None,
            cloud_only: false,
            timeline: None,
            file_id: file_identity(&src_clip),
        },
    );
    src_lib.write().unwrap();

    let mut dst_lib = Library::open(dst_dir.clone());
    dst_lib.loaded_mut().entries.insert(
        cloud_rel.to_owned(),
        Entry {
            file: cloud_rel.to_owned(),
            size: 42,
            mtime: 1_700_000_000,
            duration: 8.0,
            width: 1920,
            height: 1080,
            thumbnail: None,
            title: Some("Existing cloud clip".to_owned()),
            game: Some("Unknown".to_owned()),
            kind: Kind::Clip,
            favorite: true,
            audio_tracks: Some(vec![]),
            track_order_version: 0,
            upload_url: Some("https://example.invalid/cloud-clip-parent-case".to_owned()),
            cloud_only: true,
            timeline: None,
            file_id: None,
        },
    );
    dst_lib.write().unwrap();

    const FILE_CASE_SENSITIVE_INFORMATION: u32 = 71;
    const FILE_CS_FLAG_CASE_SENSITIVE_DIR: u32 = 1;
    let unknown_dir_path = dst_dir.join("clips/Unknown");
    let cs_status = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
        };
        let unknown_set_handle = fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES.0 | DELETE.0)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&unknown_dir_path)
            .unwrap();
        let mut iosb = IoStatusBlock {
            status: 0,
            information: 0,
        };
        let flags: u32 = FILE_CS_FLAG_CASE_SENSITIVE_DIR;
        // SAFETY: `unknown_set_handle` is an open directory handle, and `iosb` and `flags`
        // (4 bytes) stay valid for the synchronous `NtSetInformationFile` call.
        unsafe {
            NtSetInformationFile(
                HANDLE(unknown_set_handle.as_raw_handle()),
                &mut iosb,
                (&raw const flags).cast(),
                size_of_val(&flags) as u32,
                FILE_CASE_SENSITIVE_INFORMATION,
            )
        }
    };
    let made_case_sensitive = cs_status == 0;
    eprintln!(
        "NTFS per-directory case sensitivity on {}: {} (status=0x{:08x})",
        unknown_dir_path.display(),
        if made_case_sensitive {
            "enabled"
        } else {
            "not enabled on this host"
        },
        cs_status as u32
    );
    if made_case_sensitive {
        let clips_dir = open_plain_dir(&dst_dir.join("clips")).unwrap();
        let unknown_dir = open_plain_dir(&unknown_dir_path).unwrap();
        assert!(dir_is_case_sensitive(&unknown_dir));
        assert!(!dir_is_case_sensitive(&clips_dir));
    }

    {
        let dst_root_dir = open_plain_dir(&dst_dir).unwrap();
        let dst_root_final = final_path_of(&dst_root_dir).unwrap();
        let (dest_dir_final, _dest_dir_handle) =
            ensure_plain_folder_handle(&dst_root_dir, &dst_root_final, Path::new("clips/unknown"))
                .unwrap();
        let resolved_parent = dest_dir_final
            .strip_prefix(Path::new(&dst_root_final))
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/");
        assert_eq!(resolved_parent, "clips/Unknown");
        let entries = &dst_lib.loaded().entries;
        assert_eq!(
            reserved_leaves_for_dest_dir(entries, &resolved_parent, true),
            vec!["Clip-2026-01-01-1200.mp4"]
        );
        assert!(reserved_leaves_for_dest_dir(entries, "clips/unknown", true).is_empty());
    }

    let gate = Mutex::new(());
    let (moved, failed) = src_lib
        .move_media_to(&mut dst_lib, None, &gate, || {})
        .unwrap();
    assert_eq!(moved, 1);
    assert!(failed.is_empty());
    assert!(!src_clip.exists());

    let suffixed = "clips/Unknown/Clip-2026-01-01-1200-2.mp4";
    assert!(!dst_dir.join(cloud_rel).exists());
    assert_eq!(
        fs::read(dst_dir.join(suffixed)).unwrap(),
        b"local clip payload"
    );

    let cloud_entry = dst_lib.indexed_entry(cloud_rel).unwrap();
    assert!(cloud_entry.cloud_only);
    assert_eq!(
        cloud_entry.upload_url.as_deref(),
        Some("https://example.invalid/cloud-clip-parent-case")
    );
    assert_eq!(cloud_entry.title.as_deref(), Some("Existing cloud clip"));

    let local_entry = dst_lib.indexed_entry(suffixed).unwrap();
    assert!(!local_entry.cloud_only);
    assert_eq!(local_entry.title.as_deref(), Some("Local clip"));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reserved_leaves_for_dest_dir_uses_resolved_parent_and_respects_case_sensitivity() {
    let make_entry = |file: &str| Entry {
        file: file.to_owned(),
        size: 42,
        mtime: 1_700_000_000,
        duration: 8.0,
        width: 1920,
        height: 1080,
        thumbnail: None,
        title: None,
        game: Some("Unknown".to_owned()),
        kind: Kind::Clip,
        favorite: false,
        audio_tracks: Some(vec![]),
        track_order_version: 0,
        upload_url: Some("https://example.invalid/cloud".to_owned()),
        cloud_only: true,
        timeline: None,
        file_id: None,
    };

    let mut entries = BTreeMap::new();
    entries.insert(
        "clips/Unknown/Clip-2026-01-01-1200.mp4".to_owned(),
        make_entry("clips/Unknown/Clip-2026-01-01-1200.mp4"),
    );
    entries.insert(
        "clips/Other/Clip-2026-01-01-1200.mp4".to_owned(),
        make_entry("clips/Other/Clip-2026-01-01-1200.mp4"),
    );

    // Even when the requested parent casing differed ("clips/unknown"), resolving the opened
    // destination handle to "clips/Unknown" matches the saved entry under case-sensitive mode.
    let reserved_cs = reserved_leaves_for_dest_dir(&entries, "clips/Unknown", true);
    assert_eq!(reserved_cs, vec!["Clip-2026-01-01-1200.mp4"]);
    assert!(is_reserved_destination_leaf(
        &reserved_cs,
        "Clip-2026-01-01-1200.mp4",
        true
    ));
    assert!(!is_reserved_destination_leaf(
        &reserved_cs,
        "clip-2026-01-01-1200.mp4",
        true
    ));

    // Under case-insensitive mode, different leaf casing is also reserved.
    let reserved_ci = reserved_leaves_for_dest_dir(&entries, "clips/Unknown", false);
    assert_eq!(reserved_ci, vec!["Clip-2026-01-01-1200.mp4"]);
    assert!(is_reserved_destination_leaf(
        &reserved_ci,
        "Clip-2026-01-01-1200.mp4",
        false
    ));
    assert!(is_reserved_destination_leaf(
        &reserved_ci,
        "clip-2026-01-01-1200.mp4",
        false
    ));

    // Divergent parent casing ("clips/unknown" vs "clips/Unknown"):
    let divergent_cs = reserved_leaves_for_dest_dir(&entries, "clips/unknown", true);
    assert!(divergent_cs.is_empty());
    assert!(!is_reserved_destination_leaf(
        &divergent_cs,
        "Clip-2026-01-01-1200.mp4",
        true
    ));

    let divergent_ci = reserved_leaves_for_dest_dir(&entries, "clips/unknown", false);
    assert_eq!(divergent_ci, vec!["Clip-2026-01-01-1200.mp4"]);
    assert!(is_reserved_destination_leaf(
        &divergent_ci,
        "Clip-2026-01-01-1200.mp4",
        false
    ));
    assert!(is_reserved_destination_leaf(
        &divergent_ci,
        "clip-2026-01-01-1200.mp4",
        false
    ));
}

#[test]
fn publish_index_file_replaces_while_shared_reader_is_open() {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_WRITE};

    let root = unique_path(&std::env::temp_dir(), "nexory-posix-replace", "dir");
    fs::create_dir_all(&root).unwrap();

    let initial_bytes = br#"{"version":1,"entries":{}}"#;
    let new_bytes = br#"{"version":1,"entries":{"replaced":{"file":"replaced"}}}"#;
    publish_index_file(&root, "library.json", initial_bytes, true).unwrap();

    let index_path = root.join(".nexory-cache/library.json");
    let mut reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .open(&index_path)
        .unwrap();

    publish_index_file(&root, "library.json", new_bytes, true).unwrap();

    let mut old_contents = Vec::new();
    reader.read_to_end(&mut old_contents).unwrap();
    assert_eq!(old_contents, initial_bytes);
    drop(reader);

    assert_eq!(fs::read(&index_path).unwrap(), new_bytes);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn move_media_to_with_progress_reports_each_item() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-progress", "dir");
    let from_dir = root.join("from");
    let to_dir = root.join("to");
    fs::create_dir_all(from_dir.join("screenshot")).unwrap();
    fs::create_dir_all(&to_dir).unwrap();
    fs::write(from_dir.join("screenshot/first.png"), b"one").unwrap();
    fs::write(from_dir.join("screenshot/second.png"), b"two").unwrap();

    let mut from = Library::open(from_dir);
    let mut to = Library::open(to_dir);
    let gate = Mutex::new(());
    let mut updates = Vec::new();
    let (moved, failed) = from
        .move_media_to_with_progress(
            &mut to,
            None,
            &gate,
            || {},
            |done, total| updates.push((done, total)),
        )
        .unwrap();
    assert_eq!(moved, 2);
    assert!(failed.is_empty());
    assert_eq!(updates, vec![(0, 2), (1, 2), (2, 2)]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn wal_journals_small_edits_on_a_5000_entry_library() {
    let root = unique_path(&std::env::temp_dir(), "nexory-wal-scale-test", "dir");
    fs::create_dir_all(root.join("clips/Game")).unwrap();
    let real = root.join("clips/Game/Real.mp4");
    fs::write(&real, b"real clip").unwrap();
    let mut library = Library::open(root.clone());
    library
        .add(
            Saved {
                root: root.clone(),
                path: real,
                info: VideoMetadata::default(),
                kind: Kind::Clip,
                game: Some("Game".into()),
            },
            None,
        )
        .unwrap();
    let template: Entry = serde_json::from_value(serde_json::json!({
        "file": "Test.mp4", "size": 48612455, "mtime": 1850000000, "duration": 20.3,
        "width": 1920, "height": 1080, "game": "Example game", "title": "Example clip",
        "kind": "clip", "audio_tracks": ["Game", "Microphone"], "cloud_only": true
    }))
    .unwrap();
    for index in 0..5_000 {
        let mut entry = template.clone();
        entry.file = format!("cloud/{index}/Clip-{index}.mp4");
        library
            .loaded_mut()
            .entries
            .insert(entry.file.clone(), entry);
    }
    library.compact().unwrap();
    let index_path = root.join(".nexory-cache/library.json");
    let wal_path = root.join(".nexory-cache/library.wal.jsonl");
    let index_size = fs::metadata(&index_path).unwrap().len();
    assert!(!wal_path.exists());
    // Debug builds are several times slower; keep the budgets CI-safe there.
    let (open_budget, edit_budget) = if cfg!(debug_assertions) {
        (1500, 50)
    } else {
        (300, 10)
    };

    let started = std::time::Instant::now();
    let listed = Library::open(root.clone()).indexed_entries().len();
    let open_elapsed = started.elapsed();
    assert_eq!(listed, 5_001);
    assert!(
        open_elapsed.as_millis() < open_budget,
        "opening 5000 entries took {open_elapsed:?}"
    );

    let mut other = Library::open(root.clone());
    other.check_index().unwrap();
    let file = "clips/Game/Real.mp4";
    let revision = library.indexed_entry(file).unwrap().revision();
    let timed = |edit: &mut dyn FnMut()| {
        let started = std::time::Instant::now();
        edit();
        started.elapsed()
    };
    let edits = [
        timed(&mut || library.set_favorite(file, &revision, true).unwrap()),
        timed(&mut || {
            library
                .edit(file, "Journaled".into(), "Game".into())
                .unwrap()
        }),
        timed(&mut || {
            library
                .set_favorite("cloud/7/Clip-7.mp4", &template.revision(), true)
                .unwrap()
        }),
    ];
    let wal_size = fs::metadata(&wal_path).unwrap().len();
    println!(
        "5000 entries: opened and listed in {open_elapsed:?}, journaled edits {edits:?}, {wal_size} journal bytes vs {index_size} snapshot bytes"
    );
    for elapsed in edits {
        assert!(
            elapsed.as_millis() < edit_budget,
            "journaled edit took {elapsed:?}"
        );
    }
    assert!(wal_size < 4096, "journal grew to {wal_size} bytes");
    assert!(index_size > 1_000_000);
    assert_eq!(fs::metadata(&index_path).unwrap().len(), index_size);
    assert!(other.refresh_if_changed().unwrap());

    let reopened = Library::open(root.clone());
    let entry = reopened.indexed_entry(file).unwrap();
    assert!(entry.favorite);
    assert_eq!(entry.title.as_deref(), Some("Journaled"));
    assert!(
        reopened
            .indexed_entry("cloud/7/Clip-7.mp4")
            .unwrap()
            .favorite
    );
    assert_eq!(reopened.indexed_entries().len(), 5_001);

    // A torn trailing append is ignored, and the next append starts on a fresh line.
    let mut wal = fs::OpenOptions::new().append(true).open(&wal_path).unwrap();
    std::io::Write::write_all(&mut wal, br#"{"Upsert":{"file":"clips/Ga"#).unwrap();
    drop(wal);
    let mut torn = Library::open(root.clone());
    assert_eq!(
        torn.indexed_entry(file).unwrap().title.as_deref(),
        Some("Journaled")
    );
    torn.edit(file, "After tear".into(), "Game".into()).unwrap();
    assert_eq!(
        Library::open(root.clone())
            .indexed_entry(file)
            .unwrap()
            .title
            .as_deref(),
        Some("After tear")
    );

    torn.compact().unwrap();
    assert!(!wal_path.exists());
    let compacted: Cache = decode_index(&fs::read(&index_path).unwrap()).unwrap();
    assert_eq!(compacted.entries[file].title.as_deref(), Some("After tear"));
    assert!(compacted.entries[file].favorite);
    assert_eq!(
        fs::read(&index_path).unwrap(),
        fs::read(root.join(".nexory-cache/library.backup.json")).unwrap()
    );

    // A journal written against another snapshot is never replayed.
    let mut stale = Vec::new();
    serde_json::to_writer(&mut stale, &WalOp::Base([1, 2])).unwrap();
    stale.push(b'\n');
    let mut changed = compacted.entries[file].clone();
    changed.title = Some("Stale".into());
    serde_json::to_writer(&mut stale, &WalOp::Upsert(Box::new(Cow::Owned(changed)))).unwrap();
    stale.push(b'\n');
    fs::write(&wal_path, stale).unwrap();
    let mut ignored = Library::open(root.clone());
    assert_eq!(
        ignored.indexed_entry(file).unwrap().title.as_deref(),
        Some("After tear")
    );
    ignored.edit(file, "Fresh".into(), "Game".into()).unwrap();
    assert_eq!(
        Library::open(root.clone())
            .indexed_entry(file)
            .unwrap()
            .title
            .as_deref(),
        Some("Fresh")
    );
    ignored.release();
    assert!(!wal_path.exists());
    fs::remove_dir_all(root).unwrap();
}
