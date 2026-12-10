use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use nexory_core::{Entry, Kind, Library, Result};
use nexory_encode::MediaFoundation;
use serde::{Deserialize, Serialize};

use crate::diagnostics::Issue;
use crate::service::{AppService, WorkSlot, log_issues};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryPage {
    pub kind: Kind,
    pub query: String,
    pub game: String,
    /// `""`, `"clip"`, `"record"`, `"screenshot"` or `"snip"`.
    pub media_type: String,
    #[serde(default)]
    pub favorites_only: bool,
    /// Localized titles for generated `Clip`, `Recording`, `Trim`, `Screenshot` and `Snip` names.
    pub generated_titles: [String; 5],
    pub offset: usize,
    pub version: Option<u64>,
    pub scan: bool,
    pub target: Option<String>,
}

pub(crate) struct LibraryCatalog {
    version: u64,
    generation: u64,
    root: PathBuf,
    entries: Vec<Entry>,
    games: BTreeMap<String, usize>,
    skipped: usize,
}

fn catalog_game(entry: &Entry) -> Option<&str> {
    if entry.kind == Kind::Clip {
        entry.game.as_deref()
    } else {
        None
    }
}

impl LibraryCatalog {
    fn upsert(&mut self, entry: Entry, previous: Option<&Entry>) {
        let previous_index = previous.and_then(|previous| {
            self.entries
                .binary_search_by(|entry| entry.newest_first(previous))
                .ok()
        });
        let previous_game = previous_index.and_then(|index| catalog_game(&self.entries[index]));
        let next_game = catalog_game(&entry);
        if previous_game != next_game {
            if let Some(game) = previous_game
                && let Some(count) = self.games.get_mut(game)
            {
                *count -= 1;
                if *count == 0 {
                    self.games.remove(game);
                }
            }
            if let Some(game) = next_game {
                *self.games.entry(game.to_owned()).or_default() += 1;
            }
        }
        if let Some(index) = previous_index {
            if self.entries[index].newest_first(&entry).is_eq() {
                self.entries[index] = entry;
                return;
            }
            self.entries.remove(index);
        }
        let index = self
            .entries
            .partition_point(|other| other.newest_first(&entry).is_lt());
        self.entries.insert(index, entry);
    }
}

#[cfg(test)]
mod catalog_update_tests {
    use super::*;

    #[test]
    fn audit_library_updates_large_catalogs_in_place() {
        let base: Entry = serde_json::from_value(serde_json::json!({
            "file": "Test.mp4", "size": 1000, "mtime": 0, "duration": 20.0,
            "width": 1920, "height": 1080, "game": "Original game", "kind": "clip"
        }))
        .unwrap();
        for count in [1_000u64, 10_000] {
            let mut catalog = LibraryCatalog {
                version: 0,
                generation: 0,
                root: PathBuf::new(),
                entries: (0..count)
                    .rev()
                    .map(|index| {
                        let mut entry = base.clone();
                        entry.file = format!("Clip-{index}.mp4");
                        entry.mtime = index;
                        entry
                    })
                    .collect(),
                games: BTreeMap::from([("Original game".into(), count as usize)]),
                skipped: 0,
            };
            let index = count as usize / 2;
            let old = catalog.entries[index].clone();
            let mut edited = old.clone();
            edited.game = Some("Edited game".into());
            catalog.upsert(edited.clone(), Some(&old));
            assert_eq!(catalog.entries[index], edited);
            assert_eq!(catalog.games["Original game"], count as usize - 1);
            assert_eq!(catalog.games["Edited game"], 1);

            let mut replaced = edited.clone();
            replaced.mtime = count;
            replaced.game = old.game;
            catalog.upsert(replaced.clone(), Some(&edited));
            assert_eq!(catalog.entries[0], replaced);
            assert_eq!(catalog.entries.len(), count as usize);
            assert!(
                catalog
                    .entries
                    .windows(2)
                    .all(|pair| pair[0].newest_first(&pair[1]).is_lt())
            );
            assert_eq!(
                catalog.games,
                BTreeMap::from([("Original game".into(), count as usize)])
            );
        }
    }
}

pub(crate) fn update_catalog(
    state: &AppService,
    root: &Path,
    changes: impl IntoIterator<Item = (Entry, Option<Entry>)>,
) {
    let mut catalog = state.catalog.lock();
    let previous_version = state.library_version.fetch_add(1, Ordering::AcqRel);
    if let Some(catalog) = catalog.as_mut()
        && catalog.version == previous_version
        && catalog.root == root
        && catalog.generation == state.media_generation.load(Ordering::Relaxed)
    {
        for (entry, previous) in changes {
            catalog.upsert(entry, previous.as_ref());
        }
        catalog.version = previous_version.wrapping_add(1);
    }
}

pub(crate) fn update_catalog_entry(
    state: &AppService,
    library: &Library,
    file: &str,
    previous: Option<Entry>,
) {
    if let Some(entry) = library.indexed_entry(file) {
        update_catalog(state, &library.root, [(entry.clone(), previous)]);
    } else {
        state.invalidate_library(true);
    }
}

impl AppService {
    /// One page of library cards matching `request`, rescanning the folder when needed.
    pub fn list_library(&self, request: LibraryPage) -> Result<LibraryCards> {
        static BUSY: AtomicBool = AtomicBool::new(false);
        if request.query.len() > 1024
            || request.game.len() > 1024
            || request
                .generated_titles
                .iter()
                .any(|title| title.len() > 256)
            || !matches!(
                request.media_type.as_str(),
                "" | "clip" | "record" | "screenshot" | "snip"
            )
        {
            return Err("Invalid library filter".into());
        }
        let _job = WorkSlot::take(&BUSY)?;
        let window = self.library_window.load(Ordering::Acquire);
        {
            let version = self.library_version.load(Ordering::Acquire);
            let mut stale = self
                .catalog
                .lock()
                .as_ref()
                .is_none_or(|cached| cached.version != version);
            if !request.scan
                && !stale
                && !self.scan_required.load(Ordering::Acquire)
                && self.library.lock().refresh_if_changed()?
            {
                self.catalog.lock().take();
                self.library_version.fetch_add(1, Ordering::AcqRel);
                stale = true;
            }
            if request.scan || stale || self.scan_required.load(Ordering::Acquire) {
                let _cache = self.cache_gate.lock();
                let version = self.library_version.load(Ordering::Acquire);
                let (root, generation) = {
                    let library = self.library.lock();
                    (
                        library.root.clone(),
                        self.media_generation.load(Ordering::Relaxed),
                    )
                };
                let should_scan = self.scan_required.swap(false, Ordering::AcqRel) || request.scan;
                let (entries, skipped) = if should_scan {
                    let _media = MediaFoundation::start().inspect_err(|_| {
                        self.scan_required.store(true, Ordering::Release);
                        self.log_issue(Issue::Library);
                    })?;
                    let mut scanned = Library::open(root.clone());
                    let result = scanned
                        .scan_with_prober(crate::probe_media_isolated)
                        .inspect_err(|_| {
                            self.scan_required.store(true, Ordering::Release);
                            self.log_issue(Issue::Library);
                        })?;
                    let mut library = self.library.lock();
                    if library.root != root
                        || self.media_generation.load(Ordering::Relaxed) != generation
                        || self.library_window.load(Ordering::Acquire) != window
                    {
                        self.scan_required.store(true, Ordering::Release);
                        return Err("The library folder changed. Refresh to continue.".into());
                    }
                    *library = scanned;
                    log_issues(&*self.sink, Issue::Library, result.1);
                    (result.0, result.1)
                } else {
                    let library = self.library.lock();
                    if library.root != root
                        || self.media_generation.load(Ordering::Relaxed) != generation
                    {
                        return Err("The library folder changed. Refresh to continue.".into());
                    }
                    library.check_index()?;
                    (library.indexed_entries(), 0)
                };
                if window != self.library_window.load(Ordering::Acquire) {
                    return Err("Library window closed".into());
                }
                let mut games = BTreeMap::new();
                for game in entries.iter().filter_map(catalog_game) {
                    *games.entry(game.to_owned()).or_default() += 1;
                }
                let version = if should_scan {
                    self.library_version
                        .fetch_add(1, Ordering::AcqRel)
                        .wrapping_add(1)
                } else {
                    version
                };
                let scanned_storage = should_scan.then(|| {
                    (
                        root.clone(),
                        std::time::Instant::now(),
                        entries
                            .iter()
                            .filter(|entry| !entry.cloud_only)
                            .map(|entry| entry.size)
                            .sum::<u64>(),
                    )
                });
                {
                    let mut catalog = self.catalog.lock();
                    if self.library_window.load(Ordering::Acquire) != window {
                        return Err("Library window closed".into());
                    }
                    *catalog = Some(LibraryCatalog {
                        version,
                        generation,
                        root,
                        entries,
                        games,
                        skipped,
                    });
                }
                // Populate `storage_used_cache` after releasing `catalog` (both are Tier 4 leaves)
                // so the concurrent cold-open `disk_space()` query avoids a second directory walk.
                if let Some((scanned_root, measured_at, bytes)) = scanned_storage
                    && self.library_version.load(Ordering::Acquire) == version
                {
                    *self.storage_used_cache.lock() =
                        Some((scanned_root, version, measured_at, bytes));
                }
            }
            let catalog = self.catalog.lock();
            if self.library_window.load(Ordering::Acquire) != window {
                return Err("Library window closed".into());
            }
            let catalog = catalog.as_ref().ok_or("Refresh the library first")?;
            if catalog.generation != self.media_generation.load(Ordering::Acquire) {
                return Err("The library folder changed. Refresh to continue.".into());
            }
            let offset = if request.version == Some(catalog.version) {
                request.offset
            } else {
                0
            };
            let query = request.query.trim();
            let query_lower = (!query.is_ascii()).then(|| query.to_lowercase());
            let generated_matches = request
                .generated_titles
                .each_ref()
                .map(|title| matches_query(title, query, query_lower.as_deref()));
            let target = request
                .target
                .as_deref()
                .map(|raw| normalize_target(raw, &catalog.root));
            let entries = catalog.entries.iter();
            let mut matches = entries
                .clone()
                .filter(|entry| entry.favorite)
                .chain(entries.filter(|entry| {
                    !entry.favorite && (!request.favorites_only || target.is_some())
                }))
                .filter(|entry| {
                    if let Some(target) = target.as_deref() {
                        return entry.file.eq_ignore_ascii_case(target);
                    }
                    entry_matches_filters(
                        entry,
                        &request,
                        query,
                        query_lower.as_deref(),
                        &generated_matches,
                    )
                })
                .skip(offset)
                .peekable();
            let limit = if target.is_some() { 1 } else { 96 };
            let cards: Vec<_> = matches
                .by_ref()
                .take(limit)
                .map(|entry| Card {
                    revision: entry.revision(),
                    has_thumbnail: entry.thumbnail.is_some(),
                    entry: entry.clone(),
                    media_path: catalog.root.join(&entry.file),
                    media_generation: catalog.generation,
                })
                .collect();
            let next = matches.peek().map(|_| offset + cards.len());
            Ok(LibraryCards {
                cards,
                offset,
                next,
                version: catalog.version,
                games: if offset == 0 && target.is_none() {
                    catalog.games.keys().cloned().collect()
                } else {
                    Vec::new()
                },
                skipped: catalog.skipped,
            })
        }
    }

    /// Returns the `(previous, next)` local library keys adjacent to `target` in the filtered
    /// library order, falling back to unfiltered entries of the same `kind` if `target` is outside
    /// the active filter.
    pub fn library_neighbors(
        &self,
        request: LibraryPage,
        target: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let catalog = self.catalog.lock();
        let Some(catalog) = catalog.as_ref() else {
            return Ok((None, None));
        };
        if catalog.generation != self.media_generation.load(Ordering::Acquire) {
            return Ok((None, None));
        }
        let target = normalize_target(target, &catalog.root);
        let filtered = neighbor_pair(catalog, &request, &target, true);
        if filtered.is_some() {
            return Ok(filtered.unwrap_or((None, None)));
        }
        Ok(neighbor_pair(catalog, &request, &target, false).unwrap_or((None, None)))
    }
}

fn normalize_target(raw: &str, root: &Path) -> String {
    let normalized = raw.replace('\\', "/");
    let root_slash = root.to_string_lossy().replace('\\', "/");
    let root_trimmed = root_slash.trim_end_matches('/');
    if normalized.len() > root_trimmed.len()
        && normalized.is_char_boundary(root_trimmed.len())
        && normalized[..root_trimmed.len()].eq_ignore_ascii_case(root_trimmed)
        && normalized.as_bytes()[root_trimmed.len()] == b'/'
    {
        normalized[root_trimmed.len() + 1..].to_owned()
    } else {
        normalized
    }
}

fn matches_query(haystack: &str, query: &str, query_lower: Option<&str>) -> bool {
    if query.is_empty() {
        return true;
    }
    if query_lower.is_none() {
        let needle = query.as_bytes();
        let bytes = haystack.as_bytes();
        if needle.len() > bytes.len() {
            return false;
        }
        return bytes
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle));
    }
    haystack
        .to_lowercase()
        .contains(query_lower.unwrap_or_default())
}

fn entry_matches_filters(
    entry: &Entry,
    request: &LibraryPage,
    query: &str,
    query_lower: Option<&str>,
    generated_matches: &[bool; 5],
) -> bool {
    entry.kind == request.kind
        && (request.game.is_empty() || entry.game.as_deref() == Some(request.game.as_str()))
        && (request.media_type.is_empty() || library_media_type(entry) == request.media_type)
        && (query.is_empty()
            || [
                entry.title.as_deref(),
                entry.game.as_deref(),
                Some(entry.file.as_str()),
            ]
            .into_iter()
            .flatten()
            .any(|field| matches_query(field, query, query_lower))
            || (entry.title.is_none()
                && generated_title(&entry.file).is_some_and(|index| generated_matches[index])))
}

fn neighbor_pair(
    catalog: &LibraryCatalog,
    request: &LibraryPage,
    target: &str,
    apply_filters: bool,
) -> Option<(Option<String>, Option<String>)> {
    let query = request.query.trim();
    let query_lower = (!query.is_ascii()).then(|| query.to_lowercase());
    let generated_matches = request
        .generated_titles
        .each_ref()
        .map(|title| matches_query(title, query, query_lower.as_deref()));
    let entries = catalog.entries.iter();
    let ordered = entries
        .clone()
        .filter(|entry| entry.favorite)
        .chain(
            entries.filter(|entry| !entry.favorite && (!apply_filters || !request.favorites_only)),
        )
        .filter(|entry| {
            if entry.cloud_only || entry.kind != request.kind {
                return false;
            }
            if !apply_filters {
                return true;
            }
            entry_matches_filters(
                entry,
                request,
                query,
                query_lower.as_deref(),
                &generated_matches,
            )
        });
    let mut prev: Option<&str> = None;
    let mut iter = ordered;
    while let Some(entry) = iter.next() {
        if entry.file.eq_ignore_ascii_case(target) {
            let next = iter.next().map(|entry| entry.file.clone());
            return Some((prev.map(str::to_owned), next));
        }
        prev = Some(entry.file.as_str());
    }
    None
}

fn library_media_type(entry: &Entry) -> &'static str {
    let name = entry.file.rsplit('/').next().unwrap_or(&entry.file);
    let prefix = name.split_once('-').map(|(prefix, _)| prefix);
    match (entry.kind, prefix) {
        (Kind::Clip, Some(prefix)) if prefix.eq_ignore_ascii_case("recording") => "record",
        (Kind::Clip, _) => "clip",
        (Kind::Screenshot, Some(prefix)) if prefix.eq_ignore_ascii_case("snip") => "snip",
        _ => "screenshot",
    }
}

/// Which generated name `file` has: 0 `Clip`, 1 `Recording`, 2 `Trim`, 3 `Screenshot`, 4 `Snip`.
pub fn generated_title(file: &str) -> Option<usize> {
    let stem = file.rsplit('/').next()?.rsplit_once('.')?.0;
    let (prefix, time) = stem.split_once('-')?;
    let mut parts = time.split('-');
    let valid = |part: &str, width| part.len() == width && part.bytes().all(|b| b.is_ascii_digit());
    let first = parts.next()?;
    if valid(first, 13) {
        let sequence = parts.next()?;
        if sequence.is_empty()
            || !sequence.bytes().all(|b| b.is_ascii_digit())
            || parts.next().is_some()
        {
            return None;
        }
    } else {
        if !valid(first, 4)
            || !valid(parts.next()?, 2)
            || !valid(parts.next()?, 2)
            || !valid(parts.next()?, 4)
            || parts
                .next()
                .is_some_and(|n| n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()))
            || parts.next().is_some()
        {
            return None;
        }
    }
    ["Clip", "Recording", "Trim", "Screenshot", "Snip"]
        .iter()
        .position(|name| *name == prefix)
}

#[test]
fn generated_names_search_by_the_displayed_title() {
    assert_eq!(
        generated_title("clips/Game/Clip-2026-11-16-0920-3.mp4"),
        Some(0)
    );
    assert_eq!(
        generated_title("screenshot/Screenshot-1760000000000-1.webp"),
        Some(3)
    );
    assert_eq!(generated_title("clips/Game/Clip-final.mp4"), None);
}

#[test]
fn library_neighbors_follow_favorite_first_order_and_skip_cloud_only() {
    let make = |file: &str, mtime: u64, favorite: bool, cloud_only: bool, game: Option<&str>| {
        let mut entry = serde_json::from_value::<Entry>(serde_json::json!({
            "file": file,
            "size": 1000,
            "mtime": mtime,
            "duration": 20.0,
            "width": 1920,
            "height": 1080,
            "game": game,
            "kind": "clip",
            "favorite": favorite,
        }))
        .unwrap();
        entry.cloud_only = cloud_only;
        entry
    };
    let catalog = LibraryCatalog {
        version: 1,
        generation: 1,
        root: PathBuf::from("C:\\Clips"),
        entries: vec![
            make("Clip-4.mp4", 400, false, false, Some("GameA")),
            make("Clip-3.mp4", 300, false, true, Some("GameA")),
            make("Clip-2.mp4", 200, true, false, Some("GameB")),
            make("Clip-1.mp4", 100, false, false, Some("GameA")),
        ],
        games: BTreeMap::new(),
        skipped: 0,
    };
    let request = LibraryPage {
        kind: Kind::Clip,
        query: String::new(),
        game: String::new(),
        media_type: String::new(),
        favorites_only: false,
        generated_titles: Default::default(),
        offset: 0,
        version: None,
        scan: false,
        target: None,
    };
    // Order: Clip-2 (favorite), Clip-4, Clip-1 (Clip-3 is cloud_only and skipped).
    assert_eq!(
        neighbor_pair(&catalog, &request, "Clip-2.mp4", true),
        Some((None, Some("Clip-4.mp4".into())))
    );
    assert_eq!(
        neighbor_pair(&catalog, &request, "Clip-4.mp4", true),
        Some((Some("Clip-2.mp4".into()), Some("Clip-1.mp4".into())))
    );
    assert_eq!(
        neighbor_pair(&catalog, &request, "Clip-1.mp4", true),
        Some((Some("Clip-4.mp4".into()), None))
    );
    // Filtered to GameA excludes Clip-2, leaving Clip-4 -> Clip-1.
    let filtered_req = LibraryPage {
        game: "GameA".into(),
        ..request
    };
    assert_eq!(
        neighbor_pair(&catalog, &filtered_req, "Clip-4.mp4", true),
        Some((None, Some("Clip-1.mp4".into())))
    );
    assert_eq!(
        neighbor_pair(&catalog, &filtered_req, "Clip-2.mp4", true),
        None
    );
    // Target normalization strips catalog root with either slash style.
    assert_eq!(
        normalize_target("C:\\Clips\\Clip-4.mp4", Path::new("C:\\Clips")),
        "Clip-4.mp4"
    );
}

#[derive(Clone, Debug, Serialize)]
pub struct Card {
    #[serde(flatten)]
    pub entry: Entry,
    pub media_path: PathBuf,
    pub has_thumbnail: bool,
    pub media_generation: u64,
    pub revision: String,
}

#[derive(Serialize)]
pub struct LibraryCards {
    pub cards: Vec<Card>,
    pub offset: usize,
    pub next: Option<usize>,
    pub version: u64,
    pub games: Vec<String>,
    pub skipped: usize,
}
