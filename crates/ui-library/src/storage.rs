//! Storage cleanup choices: which clips to suggest and which an age filter shows.

use nexory_service::StorageClip;

const DAY_MS: i64 = 86_400_000;

/// Files of the oldest clips that free at least `bytes_needed`, skipping favorites and uploaded
/// clips. `clips` is oldest first.
pub fn suggest_oldest_clips(clips: &[StorageClip], bytes_needed: u64) -> Vec<String> {
    let mut remaining = bytes_needed;
    let mut files = Vec::new();
    for clip in clips {
        if remaining == 0 {
            break;
        }
        if clip.entry.favorite || clip.entry.upload_url.is_some() {
            continue;
        }
        files.push(clip.entry.file.clone());
        remaining = remaining.saturating_sub(clip.entry.size);
    }
    files
}

/// Clips last modified strictly before `days` days ago, keeping their order. `None` keeps every
/// clip; fewer than one day keeps none.
pub fn filter_clips_by_age(
    clips: &[StorageClip],
    days: Option<u32>,
    now_ms: i64,
) -> Vec<StorageClip> {
    let Some(days) = days else {
        return clips.to_vec();
    };
    if days < 1 {
        return Vec::new();
    }
    // `mtime` is in nanoseconds; compare in nanoseconds so the cutoff itself stays excluded.
    let cutoff_ns = i128::from(now_ms - i64::from(days) * DAY_MS) * 1_000_000;
    clips
        .iter()
        .filter(|clip| i128::from(clip.entry.mtime) < cutoff_ns)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(file: &str, size: u64, mtime: u64, favorite: bool, uploaded: bool) -> StorageClip {
        let entry = serde_json::from_value(serde_json::json!({
            "file": file,
            "size": size,
            "mtime": mtime,
            "duration": 0.0,
            "width": 0,
            "height": 0,
            "kind": "clip",
            "favorite": favorite,
            "upload_url": uploaded.then_some("https://example.test/clip"),
        }))
        .unwrap();
        StorageClip {
            entry,
            revision: String::new(),
            media_path: file.into(),
            media_generation: 0,
        }
    }

    #[test]
    fn suggests_only_enough_oldest_unprotected_clips() {
        let clips = [
            clip("favorite", 1000, 0, true, false),
            clip("uploaded", 1000, 0, false, true),
            clip("first", 20, 0, false, false),
            clip("second", 40, 0, false, false),
            clip("third", 80, 0, false, false),
        ];
        assert_eq!(suggest_oldest_clips(&clips, 42), ["first", "second"]);
        assert!(suggest_oldest_clips(&clips, 0).is_empty());
        assert!(suggest_oldest_clips(&clips[..2], 42).is_empty());
    }

    #[test]
    fn age_filtering_keeps_the_oldest_order_and_excludes_the_exact_cutoff() {
        let now = 120 * DAY_MS;
        let clips: Vec<_> = [100, 40, 30, 12]
            .map(|age: i64| {
                let mtime = ((now - age * DAY_MS) * 1_000_000) as u64;
                clip(&age.to_string(), 0, mtime, false, false)
            })
            .into();
        let ages = |days| {
            filter_clips_by_age(&clips, days, now)
                .into_iter()
                .map(|clip| clip.entry.file)
                .collect::<Vec<_>>()
        };
        assert_eq!(ages(Some(30)), ["100", "40"]);
        assert_eq!(ages(Some(90)), ["100"]);
        assert_eq!(ages(Some(11)), ["100", "40", "30", "12"]);
        assert_eq!(ages(None), ["100", "40", "30", "12"]);
        assert!(ages(Some(0)).is_empty());
    }
}
