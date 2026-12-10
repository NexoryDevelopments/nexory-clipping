use std::fs;

use nexory_core::{Library, unique_path};

use super::commands::{
    record_upload_url, replace_clip, returned_link_allowed, validate_move_paths_before_prepare,
};
use super::*;

#[test]
fn elevated_hotkey_retry_respects_decline_and_game_exit() {
    assert!(matches!(
        elevated_phase_after_attempt(true, true),
        ElevatedPhase::Declined
    ));
    assert!(matches!(
        elevated_phase_after_attempt(false, true),
        ElevatedPhase::Retry
    ));
    assert!(matches!(
        elevated_phase_after_attempt(false, false),
        ElevatedPhase::Unavailable
    ));
}

#[test]
fn replacing_a_clip_preserves_original_bytes() {
    let folder = unique_path(&std::env::temp_dir(), "nexory-replace-test", "dir");
    fs::create_dir(&folder).unwrap();
    let input = folder.join("input.mp4");
    let staged = folder.join("staged.mp4");
    let backup = folder.join("original.mp4");
    fs::write(&input, b"original").unwrap();
    fs::write(&staged, b"edit").unwrap();
    replace_clip(&input, &staged, &backup).unwrap();
    assert_eq!(fs::read(input).unwrap(), b"edit");
    assert_eq!(fs::read(backup).unwrap(), b"original");
    assert!(!staged.exists());
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn move_validation_rejects_nested_target_without_creating_folder_and_allows_missing_source() {
    let root = unique_path(&std::env::temp_dir(), "nexory-move-validate-test", "dir");
    fs::create_dir(&root).unwrap();
    let nested = root.join("nested").join("deep");
    assert!(validate_move_paths_before_prepare(&root, &nested, false).is_err());
    assert!(!root.join("nested").exists());

    let missing_source = root.join("missing-source");
    let sibling_target = root.join("sibling-target");
    assert!(validate_move_paths_before_prepare(&missing_source, &sibling_target, false).is_ok());
    assert!(!sibling_target.exists());
    assert!(validate_move_paths_before_prepare(&missing_source, &sibling_target, true).is_err());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn inflight_start_cancelled_by_release_is_rejected_without_leak() {
    let mut slot: MicMeterSlot<&'static str> = MicMeterSlot::default();
    let gen0 = slot.register_owner("record-monitor");
    assert_eq!(gen0, 0);

    // Stop happens while AudioInput::open is in flight.
    assert_eq!(slot.release_owner("record-monitor"), None);
    assert_eq!(slot.generation, 1);
    assert!(slot.owners.is_empty());

    // In-flight open finishes with stale generation -> rejected and returned for drop outside lock.
    let rejected = slot.install("record-monitor", gen0, false, "stale-meter");
    assert_eq!(rejected, Some("stale-meter"));
    assert_eq!(slot.meter, None);

    // Even if the same window restarts before the old open returns, gen0 is still rejected.
    let gen1 = slot.register_owner("record-monitor");
    assert_eq!(gen1, 1);
    assert_eq!(
        slot.install("record-monitor", gen0, false, "old-open"),
        Some("old-open")
    );
    assert_eq!(slot.meter, None);
    assert_eq!(
        slot.install("record-monitor", gen1, false, "fresh-open"),
        None
    );
    assert_eq!(slot.meter, Some("fresh-open"));
}

#[test]
fn closing_record_monitor_keeps_meter_active_while_library_owns_it() {
    let mut slot: MicMeterSlot<&'static str> = MicMeterSlot::default();
    let generation = slot.register_owner("library");
    assert_eq!(
        slot.install("library", generation, false, "shared-meter"),
        None
    );
    let generation2 = slot.register_owner("record-monitor");
    assert_eq!(generation2, generation);

    // Closing record-monitor must NOT drop the meter while library still owns it.
    assert_eq!(slot.release_owner("record-monitor"), None);
    assert_eq!(slot.meter, Some("shared-meter"));
    assert_eq!(slot.generation, generation);

    // Closing library afterwards drops the meter and advances generation.
    assert_eq!(slot.release_owner("library"), Some("shared-meter"));
    assert_eq!(slot.meter, None);
    assert!(slot.owners.is_empty());
    assert_eq!(slot.generation, generation + 1);
}

#[test]
fn stop_all_clears_owners_advances_generation_and_blocks_inflight_install() {
    let mut slot: MicMeterSlot<&'static str> = MicMeterSlot::default();
    let generation = slot.register_owner("library");
    slot.register_owner("record-monitor");
    assert_eq!(
        slot.install("library", generation, false, "active-meter"),
        None
    );

    assert_eq!(slot.stop_all(), Some("active-meter"));
    assert!(slot.owners.is_empty());
    assert_eq!(slot.meter, None);
    assert_eq!(slot.generation, generation + 1);

    // Quitting or stale generation rejects install.
    assert_eq!(
        slot.install("library", generation, true, "quitting-meter"),
        Some("quitting-meter")
    );
    assert_eq!(slot.meter, None);
}

#[test]
fn lru_cache_keeps_recent_hits_and_evicts_the_oldest() {
    let mut cache = Lru::<u32, u32, 2>::default();
    cache.put(1, 10);
    cache.put(2, 20);
    assert_eq!(cache.get(&1), Some(&10));
    cache.put(3, 30);
    assert_eq!(cache.get(&2), None);
    assert_eq!(cache.get(&1), Some(&10));
    assert_eq!(cache.get(&3), Some(&30));
    cache.put(3, 31);
    assert_eq!(cache.0.len(), 2);
    assert_eq!(cache.get(&3), Some(&31));
}

#[test]
fn copy_returned_link_accepts_only_recorded_upload_urls() {
    let root = nexory_core::unique_path(&std::env::temp_dir(), "nexory-link-library", "dir");
    let library = TieredMutex::new(Library::open(root));
    let recorded = TieredMutex::default();
    let url = "https://cdn.example.com/clips/clip.mp4";
    assert!(!returned_link_allowed(&recorded, &library, url));
    record_upload_url(&mut recorded.lock(), url);
    assert!(returned_link_allowed(&recorded, &library, url));
    assert!(!returned_link_allowed(
        &recorded,
        &library,
        "https://evil.example/phish"
    ));
    for index in 0..300 {
        record_upload_url(
            &mut recorded.lock(),
            &format!("https://cdn.example.com/{index}"),
        );
    }
    assert_eq!(recorded.lock().len(), 256);
}
