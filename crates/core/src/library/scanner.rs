use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use nexory_encode::{VideoMetadata, media_info};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES,
    SetFileAttributesW,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTimeEx};
use windows::core::HSTRING;

use crate::Result;

use super::*;

pub(super) struct MediaFile {
    pub(super) file: String,
    pub(super) kind: Kind,
    pub(super) size: u64,
    pub(super) mtime: u64,
}

impl Library {
    #[cfg(test)]
    pub(super) fn organize(&mut self) -> Result<()> {
        let files = self.media_files()?;
        self.organize_files(&files)?;
        Ok(())
    }

    pub(super) fn organize_files(&mut self, files: &[MediaFile]) -> Result<bool> {
        let mut moved = false;
        let mut source_root_dir = None;
        for media in files {
            let entry = self.loaded().entries.get(&media.file).cloned();
            let target = organized_name(&media.file, media.kind, entry.as_ref());
            if target == media.file {
                continue;
            }
            let root_dir = match &source_root_dir {
                Some(root) => root,
                None => source_root_dir.insert(open_plain_dir(&self.root)?),
            };
            let result = self.transfer(super::migrate::TransferRequest {
                source_relative: &media.file,
                source_root_dir: root_dir,
                name: &target,
                entry,
                cache_gate: None,
                max_gb: None,
                write_backup: true,
            });
            match result {
                Ok(()) => {
                    self.forget(&media.file);
                    self.cache_dirty = true;
                    moved = true;
                }
                Err(error) => eprintln!("Organizing {}: {error}", media.file),
            }
        }
        Ok(moved)
    }

    pub fn scan(&mut self) -> Result<(Vec<Entry>, usize)> {
        self.scan_with_prober(media_info)
    }

    /// Scans like [`Self::scan`], reading new clips' metadata with `probe`.
    pub fn scan_with_prober<E>(
        &mut self,
        probe: impl Fn(&Path) -> std::result::Result<VideoMetadata, E>,
    ) -> Result<(Vec<Entry>, usize)> {
        self.check_index()?;
        let mut skipped = 0;
        let mut errors = Vec::new();
        let mut files = self.media_files_with_errors(&mut errors)?;
        self.reconcile_renames(&files);
        if self.organize_files(&files)? {
            errors.clear();
            files = self.media_files_with_errors(&mut errors)?;
        }
        // Batch-read the thumbnail directory once instead of running an NTFS stat per entry.
        let existing_thumbnails: Option<HashSet<OsString>> =
            fs::read_dir(self.thumbnails()).ok().map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                    .map(|entry| entry.file_name())
                    .collect()
            });
        let mut entries = BTreeMap::new();
        for MediaFile {
            file,
            kind,
            size,
            mtime,
        } in files
        {
            let path = self.root.join(&file);
            let previous = self.loaded().entries.get(&file);
            if let Some(entry) = previous.filter(|entry| {
                entry.size == size
                    && entry.mtime == mtime
                    && (kind != Kind::Clip || entry.audio_tracks.is_some())
                    && (entry.timeline.is_none() || entry.file_id == file_identity(&path))
            }) {
                let mut entry = entry.clone();
                entry.file_id = entry.file_id.or_else(|| file_identity(&path));
                if entry.width == 0 {
                    skipped += 1;
                }
                let thumb_exists = |name: &str| match &existing_thumbnails {
                    Some(set) => set.contains(std::ffi::OsStr::new(name)),
                    None => self.thumbnails().join(name).is_file(),
                };
                if entry
                    .thumbnail
                    .as_ref()
                    .is_some_and(|name| !valid_thumbnail(name) || !thumb_exists(name))
                    || (entry.thumbnail.is_none() && entry.width > 0)
                {
                    entry.thumbnail = thumbnail(&self.root, &path, kind).ok();
                }
                entries.insert(file, entry);
                continue;
            }
            let info = match kind {
                Kind::Clip => probe(&path).ok(),
                Kind::Screenshot => {
                    image::image_dimensions(&path)
                        .ok()
                        .map(|(width, height)| VideoMetadata {
                            width,
                            height,
                            ..Default::default()
                        })
                }
            };
            let probed = info.is_some();
            if !probed {
                skipped += 1;
                eprintln!("Could not read media metadata: {}", path.display());
            }
            let info = info.unwrap_or_default();
            let file_id = file_identity(&path);
            let entry = Entry {
                file: file.clone(),
                size,
                mtime,
                duration: info.duration,
                width: info.width,
                height: info.height,
                thumbnail: thumbnail(&self.root, &path, kind).ok(),
                title: previous.and_then(|entry| entry.title.clone()),
                game: previous.map(|entry| entry.game.clone()).unwrap_or_else(|| {
                    let parts: Vec<_> = file.split('/').collect();
                    match parts.as_slice() {
                        ["clips" | "trim", game, _] if *game != "Unknown" => {
                            Some((*game).to_owned())
                        }
                        _ => None,
                    }
                }),
                kind,
                favorite: previous.is_some_and(|entry| entry.favorite),
                audio_tracks: probed.then_some(info.audio_tracks),
                track_order_version: info.track_order_version,
                upload_url: previous
                    .filter(|entry| entry.size == size && entry.mtime == mtime)
                    .and_then(|entry| entry.upload_url.clone()),
                cloud_only: false,
                timeline: previous
                    .filter(|entry| {
                        entry.size == size && entry.mtime == mtime && entry.file_id == file_id
                    })
                    .and_then(|entry| entry.timeline.clone()),
                file_id,
            };
            entries.insert(file, entry);
        }
        let mut list: Vec<_> = entries.values().cloned().collect();
        for (file, entry) in &self.loaded().entries {
            if entry.cloud_only {
                entries.insert(file.clone(), entry.clone());
                list.push(entry.clone());
                continue;
            }
            if !entries.contains_key(file) && self.root.join(file).try_exists().unwrap_or(true) {
                entries.insert(file.clone(), entry.clone());
                continue;
            }
            if !entries.contains_key(file)
                && let Some(name) = &entry.thumbnail
                && valid_thumbnail(name)
            {
                let _ = fs::remove_file(self.thumbnails().join(name));
            }
        }
        if self.loaded().entries != entries
            || self.cache_dirty
            || self.wal_stamp.get().is_some()
            || !self.root.join(".nexory-cache/library.json").is_file()
            || !self
                .root
                .join(".nexory-cache/library.backup.json")
                .is_file()
        {
            self.loaded_mut().entries = entries;
            self.cache_dirty = false;
            if let Err(error) = self.write() {
                self.cache_dirty = true;
                eprintln!("Saving library index: {error}");
                skipped += 1;
            }
        }
        list.sort_by(Entry::newest_first);
        for error in &errors {
            eprintln!("Scanning library: {error}");
        }
        Ok((list, skipped + errors.len()))
    }

    pub(super) fn reconcile_renames(&mut self, files: &[MediaFile]) {
        let present: HashSet<&str> = files.iter().map(|media| media.file.as_str()).collect();
        let mut missing = BTreeMap::new();
        for entry in self.loaded().entries.values() {
            if !entry.cloud_only
                && let Some(id) = entry.file_id
                && !present.contains(entry.file.as_str())
            {
                missing
                    .entry(id)
                    .or_insert_with(Vec::new)
                    .push(entry.file.clone());
            }
        }
        if missing.is_empty() {
            return;
        }
        for media in files {
            if self.loaded().entries.contains_key(&media.file) {
                continue;
            }
            let Some(id) = file_identity(&self.root.join(&media.file)) else {
                continue;
            };
            let Some(names) = missing.remove(&id) else {
                continue;
            };
            if let [old] = names.as_slice()
                && let Some(mut entry) = self.loaded_mut().entries.remove(old)
            {
                entry.file = media.file.clone();
                entry.kind = media.kind;
                self.loaded_mut().entries.insert(media.file.clone(), entry);
                self.cache_dirty = true;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn media_files(&self) -> Result<Vec<MediaFile>> {
        self.media_files_with_errors(&mut Vec::new())
    }

    pub(super) fn media_files_with_errors(
        &self,
        errors: &mut Vec<String>,
    ) -> Result<Vec<MediaFile>> {
        self.media_files_with_errors_and_known_flat(errors, None)
    }

    pub(super) fn media_files_with_errors_and_known_flat(
        &self,
        errors: &mut Vec<String>,
        known_flat: Option<&HashSet<String>>,
    ) -> Result<Vec<MediaFile>> {
        let mut files = Vec::new();
        self.read_media(&self.root, &mut files, errors, known_flat)?;
        for folder in ["screenshot", "snip", "clips", "trim"] {
            let path = self.root.join(folder);
            let result = (|| -> Result<()> {
                if plain_directory(&path)? {
                    self.read_media(&path, &mut files, errors, known_flat)?;
                    if matches!(folder, "clips" | "trim") {
                        for item in fs::read_dir(&path)? {
                            let result = (|| -> Result<()> {
                                let game = item?.path();
                                if plain_directory(&game)? {
                                    self.read_media(&game, &mut files, errors, known_flat)?;
                                }
                                Ok(())
                            })();
                            if let Err(error) = result {
                                errors.push(format!("{folder}: {error}"));
                            }
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                errors.push(format!("{folder}: {error}"));
            }
        }
        Ok(files)
    }

    pub(super) fn read_media(
        &self,
        directory: &Path,
        files: &mut Vec<MediaFile>,
        errors: &mut Vec<String>,
        known_flat: Option<&HashSet<String>>,
    ) -> Result<()> {
        for item in fs::read_dir(directory)? {
            let result = (|| -> Result<()> {
                let entry = item?;
                let path = entry.path();
                if let Ok(file) = relative_name(&self.root, &path)
                    && let Some(kind) = media_kind(&file)
                    && self.manages_with_known_flat(&file, known_flat)
                {
                    // On Windows, DirEntry::metadata uses WIN32_FIND_DATAW directly without an extra stat syscall.
                    let info = entry.metadata()?;
                    if info.is_file()
                        && info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                    {
                        let (size, mtime) = revision_of(&info)?;
                        files.push(MediaFile {
                            file,
                            kind,
                            size,
                            mtime,
                        });
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                errors.push(format!("{}: {error}", directory.display()));
            }
        }
        Ok(())
    }

    pub(super) fn manages(&self, file: &str) -> bool {
        self.manages_with_known_flat(file, None)
    }

    pub(super) fn manages_with_known_flat(
        &self,
        file: &str,
        known_flat: Option<&HashSet<String>>,
    ) -> bool {
        file.contains('/')
            || generated_flat_name(file)
            || match known_flat {
                Some(flat) => flat.contains(file),
                None => self.loaded().entries.contains_key(file),
            }
    }
}

pub(super) fn media_kind(file: &str) -> Option<Kind> {
    let parts: Vec<_> = file.split('/').collect();
    if parts.iter().any(|part| {
        part.is_empty()
            || part.starts_with('.')
            || part.ends_with(['.', ' '])
            || part.contains(['\\', ':'])
            || !matches!(
                Path::new(part).components().next(),
                Some(Component::Normal(_))
            )
    }) {
        return None;
    }
    match (parts.as_slice(), Kind::of(Path::new(file))?) {
        ([_], kind) => Some(kind),
        (["clips" | "trim", _] | ["clips" | "trim", _, _], Kind::Clip) => Some(Kind::Clip),
        (["screenshot" | "snip", _], Kind::Screenshot) => Some(Kind::Screenshot),
        _ => None,
    }
}

pub(super) fn organized_name(file: &str, kind: Kind, entry: Option<&Entry>) -> String {
    let (parent, name) = file.rsplit_once('/').unwrap_or(("", file));
    let formatted = legacy_media_name(name);
    let name = formatted.as_deref().unwrap_or(name);
    if parent.contains('/') || matches!(parent, "screenshot" | "snip") {
        return format!("{parent}/{name}");
    }
    let prefix = name.split_once('-').map_or("", |(prefix, _)| prefix);
    match kind {
        Kind::Clip => {
            let folder = if parent == "trim" || prefix.eq_ignore_ascii_case("Trim") {
                "trim"
            } else {
                "clips"
            };
            let game = game_folder(entry.and_then(|e| e.game.as_deref()));
            format!("{folder}/{game}/{name}")
        }
        Kind::Screenshot => {
            let folder = if prefix.eq_ignore_ascii_case("Snip") {
                "snip"
            } else {
                "screenshot"
            };
            format!("{folder}/{name}")
        }
    }
}

pub(super) fn media_timestamp(time: SYSTEMTIME) -> String {
    format!(
        "{:04}-{:02}-{:02}-{:02}{:02}",
        time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute
    )
}

pub(super) fn legacy_media_name(name: &str) -> Option<String> {
    let (stem, extension) = name.rsplit_once('.')?;
    let (label, rest) = stem.split_once('-')?;
    let (millis, serial) = rest.split_once('-')?;
    if !matches!(label, "Clip" | "Recording" | "Trim" | "Screenshot" | "Snip")
        || millis.len() != 13
        || !millis.bytes().all(|b| b.is_ascii_digit())
        || serial.parse::<u64>().is_err()
    {
        return None;
    }
    // FILETIME counts 100 ns intervals from 1601. Convert the capture instant using its local DST offset.
    let ticks = (millis.parse::<u64>().ok()? + 11_644_473_600_000) * 10_000;
    let file_time = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        FileTimeToSystemTime(&file_time, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTimeEx(None, &utc, &mut local).ok()?;
    }
    Some(format!("{label}-{}.{extension}", media_timestamp(local)))
}

pub(super) fn generated_flat_name(name: &str) -> bool {
    if legacy_media_name(name).is_some() {
        return true;
    }
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    let mut parts = stem.split('-');
    let label = parts.next().unwrap_or_default();
    matches!(
        (label, Kind::of(Path::new(name))),
        ("Clip" | "Recording" | "Trim", Some(Kind::Clip))
            | ("Screenshot" | "Snip", Some(Kind::Screenshot))
    ) && [4, 2, 2, 4].into_iter().all(|length| {
        parts.next().is_some_and(|part| {
            part.len() == length && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    }) && parts.next().is_none_or(|part| part.parse::<u64>().is_ok())
        && parts.next().is_none()
}

pub(super) fn available_media_path_with(
    folder: &Path,
    stem: &str,
    extension: &str,
    mut is_reserved: impl FnMut(&Path, &str) -> bool,
) -> Result<PathBuf> {
    for number in 1.. {
        let name = if number == 1 {
            format!("{stem}.{extension}")
        } else {
            let short_stem: String = stem.chars().take(120).collect();
            format!("{short_stem}-{number}.{extension}")
        };
        let path = folder.join(&name);
        if !is_reserved(&path, &name) && !path.try_exists()? {
            return Ok(path);
        }
    }
    Err("No free media file name".into())
}

pub(super) fn available_media_path(
    folder: &Path,
    stem: &str,
    extension: &str,
    reserved: Option<&HashSet<PathBuf>>,
) -> Result<PathBuf> {
    available_media_path_with(folder, stem, extension, |path, _| {
        reserved.is_some_and(|paths| paths.contains(path))
    })
}

pub(super) fn reserved_leaves_for_dest_dir<'a>(
    entries: &'a BTreeMap<String, Entry>,
    resolved_dest_parent: &str,
    dest_case_sensitive: bool,
) -> Vec<&'a str> {
    entries
        .keys()
        .filter_map(|key| {
            let (parent, leaf) = key.rsplit_once('/').unwrap_or(("", key));
            let parent_matches = parent == resolved_dest_parent
                || (!dest_case_sensitive
                    && nt_eq_ignore_case(
                        std::ffi::OsStr::new(parent),
                        std::ffi::OsStr::new(resolved_dest_parent),
                    ));
            parent_matches.then_some(leaf)
        })
        .collect()
}

pub(super) fn is_reserved_destination_leaf(
    reserved_leaves: &[&str],
    candidate_leaf: &str,
    dest_case_sensitive: bool,
) -> bool {
    reserved_leaves.iter().any(|existing| {
        if dest_case_sensitive {
            *existing == candidate_leaf
        } else {
            nt_eq_ignore_case(
                std::ffi::OsStr::new(existing),
                std::ffi::OsStr::new(candidate_leaf),
            )
        }
    })
}

pub fn relative_name(root: &Path, path: &Path) -> Result<String> {
    let relative = path
        .strip_prefix(root)?
        .to_str()
        .ok_or("Invalid media name")?;
    let name = relative.replace('\\', "/");
    media_kind(&name).ok_or("Invalid library filename")?;
    Ok(name)
}

pub(super) fn ensure_folder(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut path = root.to_owned();
    for part in relative {
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists && plain_directory(&path)? => {
            }
            Err(error) => return Err(error.into()),
        }
        if part == ".nexory-cache" {
            let attributes = fs::symlink_metadata(&path)?.file_attributes();
            if attributes & FILE_ATTRIBUTE_HIDDEN.0 == 0 {
                unsafe {
                    SetFileAttributesW(
                        &HSTRING::from(path.as_os_str()),
                        FILE_FLAGS_AND_ATTRIBUTES(attributes | FILE_ATTRIBUTE_HIDDEN.0),
                    )?;
                }
            }
        }
    }
    Ok(path)
}

pub fn media_path(
    root: &Path,
    label: &str,
    extension: &str,
    game: Option<&str>,
) -> Result<PathBuf> {
    let folder = match label {
        "Clip" | "Recording" => PathBuf::from("clips").join(game_folder(game)),
        "Trim" | "Original" => PathBuf::from("trim").join(game_folder(game)),
        "Screenshot" => PathBuf::from("screenshot"),
        "Snip" => PathBuf::from("snip"),
        _ => return Err("Unknown media type".into()),
    };
    let folder = ensure_folder(root, &folder)?;
    let timestamp = media_timestamp(unsafe { GetLocalTime() });
    let stem = format!("{label}-{timestamp}");
    // Replay saves can overlap before either MP4 is published.
    static RESERVED: LazyLock<Mutex<(String, HashSet<PathBuf>)>> = LazyLock::new(Mutex::default);
    let mut reserved = RESERVED.lock().unwrap_or_else(PoisonError::into_inner);
    if reserved.0 != timestamp {
        reserved.0 = timestamp;
        reserved.1.clear();
    }
    let path = available_media_path(&folder, &stem, extension, Some(&reserved.1))?;
    reserved.1.insert(path.clone());
    Ok(path)
}

pub(super) fn game_folder(game: Option<&str>) -> String {
    let name: String = game
        .unwrap_or_default()
        .chars()
        .take(80)
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = name.trim_matches(['.', ' ']);
    if name.is_empty() {
        return "Unknown".into();
    }
    // Windows treats device names as reserved even when they have an extension.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    }) {
        return format!("_{name}");
    }
    name.to_owned()
}

pub(super) fn clean_tag(value: String) -> Option<String> {
    let value: String = value.trim().chars().take(120).collect();
    (!value.is_empty()).then_some(value)
}

pub(super) fn stat(path: &Path) -> Result<(u64, u64)> {
    revision_of(&path.metadata()?)
}

pub(super) fn revision_of(stat: &fs::Metadata) -> Result<(u64, u64)> {
    let mtime = stat
        .modified()?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    Ok((stat.len(), mtime.min(u64::MAX as u128) as u64))
}
