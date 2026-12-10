use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use nexory_encode::TimelineEdit;
use serde::{Deserialize, Serialize};
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;

use crate::{Result, atomic_create, unique_path};

use super::*;

pub(super) const VERSION: u32 = 1;
pub(super) const WAL_MAX_OPS: usize = 64;
pub(super) const WAL_MAX_BYTES: u64 = 256 * 1024;

#[derive(Deserialize, Serialize)]
pub(super) struct Cache {
    pub(super) version: u32,
    pub(super) entries: BTreeMap<String, Entry>,
}

pub(super) fn decode_index(bytes: &[u8]) -> Result<Cache> {
    match serde_json::from_slice::<Cache>(bytes) {
        Ok(cache) if cache.version == VERSION => Ok(cache),
        Ok(cache) => Err(format!("Unsupported library index version {}.", cache.version).into()),
        Err(error) => {
            #[derive(Deserialize)]
            struct Header {
                version: u32,
            }
            if let Ok(header) = serde_json::from_slice::<Header>(bytes)
                && header.version != VERSION
            {
                return Err(
                    format!("Unsupported library index version {}.", header.version).into(),
                );
            }
            Err(error.into())
        }
    }
}

/// A saved entry plus the entry it replaced, if any.
pub type Replaced = (Entry, Option<Entry>);

/// One `library.wal.jsonl` line. `Base` heads the journal and names the snapshot it extends.
#[derive(Deserialize, Serialize)]
pub(super) enum WalOp<'a> {
    Base([u64; 2]),
    Upsert(Box<Cow<'a, Entry>>),
    Remove(Cow<'a, str>),
}

/// Length plus FNV-1a of the snapshot bytes, so a journal is replayed only onto its own base,
/// even when that base was restored from `library.backup.json`.
pub(super) fn snapshot_base(bytes: &[u8]) -> [u64; 2] {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    });
    [bytes.len() as u64, hash]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct IndexStamp {
    pub(super) size: u64,
    pub(super) mtime: u64,
    pub(super) file_id: Option<[u64; 3]>,
}

impl Library {
    pub(super) fn cache_lock(&self, name: &str) -> Result<fs::File> {
        let folder = ensure_folder(&self.root, Path::new(".nexory-cache"))?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(folder.join(name))?;
        lock.lock()?;
        Ok(lock)
    }

    pub(super) fn index_lock(&self) -> Result<fs::File> {
        // Serialize index migration, recovery, and writes without colliding with `storage.lock`.
        // Strict lock order: `cache_gate` -> `storage_lock` -> `index_lock`.
        // Never call `self.index()` / `self.loaded()` while holding `index_lock`.
        self.cache_lock("index.lock")
    }

    /// Folds `library.wal.jsonl` into `library.json` and `library.backup.json`.
    pub fn compact(&mut self) -> Result<()> {
        self.write()
    }

    pub fn refresh_if_changed(&mut self) -> Result<bool> {
        if self.cache.get().is_some() {
            if self.index().1.is_some() || self.index_changed()? {
                self.drop_cache();
                return Ok(true);
            }
            return Ok(false);
        }
        self.index_changed()
    }

    pub(super) fn index_changed(&self) -> Result<bool> {
        Ok(self.primary_stamp()? != self.index_stamp.get()
            || self.wal_disk_stamp()? != self.wal_stamp.get())
    }

    pub(super) fn load_index(&self) -> Result<(Cache, Option<IndexStamp>, Option<[u64; 2]>)> {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_WRITE};

        let open_shared = |path: &Path| {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
                .open(path)
        };
        let path = self.root.join(".nexory-cache/library.json");
        let backup = path.with_file_name("library.backup.json");
        let legacy = self.root.join("library.json");
        let (bytes, index, primary_handle_stamp) = match open_shared(&path) {
            Ok(mut file) => {
                let cap = file
                    .metadata()
                    .map_or(0, |m| m.len().min(64 * 1024 * 1024) as usize);
                let mut bytes = Vec::with_capacity(cap);
                file.read_to_end(&mut bytes)?;
                let stamp = stamp_of_handle(&file)?;
                (bytes, &path, Some(stamp))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match open_shared(&legacy) {
                    Ok(mut file) => {
                        let cap = file
                            .metadata()
                            .map_or(0, |m| m.len().min(64 * 1024 * 1024) as usize);
                        let mut bytes = Vec::with_capacity(cap);
                        file.read_to_end(&mut bytes)?;
                        (bytes, &legacy, None)
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return match fs::read(&backup) {
                            Ok(bytes) => {
                                Ok((decode_index(&bytes)?, None, Some(snapshot_base(&bytes))))
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((
                                Cache {
                                    version: VERSION,
                                    entries: BTreeMap::new(),
                                },
                                None,
                                None,
                            )),
                            Err(error) => Err(error.into()),
                        };
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        match decode_index(&bytes) {
            Ok(cache) => {
                if index == &legacy {
                    let _index = self.index_lock()?;
                    let stamp = publish_index_file(&self.root, "library.json", &bytes, false)?;
                    if let Err(error) = fs::remove_file(&legacy) {
                        eprintln!("Removing migrated library index: {error}");
                    }
                    return Ok((cache, Some(stamp), Some(snapshot_base(&bytes))));
                }
                Ok((cache, primary_handle_stamp, Some(snapshot_base(&bytes))))
            }
            Err(error) if error.is::<serde_json::Error>() => {
                let _index = self.index_lock()?;
                if index == &legacy && self.primary_stamp()?.is_some() {
                    return Err("Library index changed during recovery. Retry the scan.".into());
                }
                let mut current_file = match open_shared(index) {
                    Ok(file) => file,
                    Err(open_err) if open_err.kind() == std::io::ErrorKind::NotFound => {
                        return Err("Library index changed during recovery. Retry the scan.".into());
                    }
                    Err(open_err) => return Err(open_err.into()),
                };
                let mut current_bytes = Vec::new();
                current_file.read_to_end(&mut current_bytes)?;
                let stamp_changed =
                    index == &path && Some(stamp_of_handle(&current_file)?) != primary_handle_stamp;
                if current_bytes != bytes || stamp_changed {
                    return Err("Library index changed during recovery. Retry the scan.".into());
                }
                let restored = fs::read(&backup).ok().and_then(|bytes| {
                    let cache = decode_index(&bytes).ok()?;
                    Some((bytes, cache))
                });
                let (restored, cache) = restored.ok_or(error)?;
                let folder = ensure_folder(&self.root, Path::new(".nexory-cache"))?;
                let damaged = unique_path(&folder, "library-damaged", "json");
                atomic_create(&damaged, &bytes)?;
                let stamp = publish_index_file(&self.root, "library.json", &restored, true)?;
                eprintln!(
                    "Recovered library index. Damaged copy: {}",
                    damaged.display()
                );
                Ok((cache, Some(stamp), Some(snapshot_base(&restored))))
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn wal_path(&self) -> PathBuf {
        self.root.join(".nexory-cache/library.wal.jsonl")
    }

    pub(super) fn wal_disk_stamp(&self) -> Result<Option<IndexStamp>> {
        file_stamp(&self.wal_path())
    }

    /// Applies the journal onto `cache` when it extends `base`. Returns the journal stamp and,
    /// when it applied, the number of operations replayed.
    pub(super) fn replay_wal(
        &self,
        cache: &mut Cache,
        base: Option<[u64; 2]>,
    ) -> Result<(Option<IndexStamp>, Option<usize>)> {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_WRITE};

        let mut file = match fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
            .open(self.wal_path())
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
            Err(error) => return Err(error.into()),
        };
        let cap = file
            .metadata()
            .map_or(0, |m| m.len().min(64 * 1024 * 1024) as usize);
        let mut bytes = Vec::with_capacity(cap);
        file.read_to_end(&mut bytes)?;
        // Record only the bytes read, so a concurrent append still counts as a change.
        let stamp = IndexStamp {
            size: bytes.len() as u64,
            ..stamp_of_handle(&file)?
        };
        // Everything after the last newline is a torn append and is ignored.
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(&[][..], |end| &bytes[..end]);
        let mut lines = complete.split(|byte| *byte == b'\n');
        let matches_base = lines
            .next()
            .and_then(|line| serde_json::from_slice::<WalOp>(line).ok())
            .is_some_and(|op| matches!(op, WalOp::Base(wal_base) if Some(wal_base) == base));
        if !matches_base {
            return Ok((Some(stamp), None));
        }
        let mut ops = 0;
        for line in lines {
            match serde_json::from_slice::<WalOp>(line) {
                Ok(WalOp::Upsert(entry)) => {
                    let entry = entry.into_owned();
                    cache.entries.insert(entry.file.clone(), entry);
                }
                Ok(WalOp::Remove(file)) => {
                    cache.entries.remove(file.as_ref());
                }
                Ok(WalOp::Base(_)) | Err(_) => {
                    eprintln!("Skipping a damaged library journal record.");
                    continue;
                }
            }
            ops += 1;
        }
        Ok((Some(stamp), Some(ops)))
    }

    pub(super) fn index(&self) -> &(Cache, Option<String>) {
        self.cache.get_or_init(|| {
            let loaded = self.load_index().and_then(|(mut cache, stamp, base)| {
                let (wal_stamp, wal_ops) = self.replay_wal(&mut cache, base)?;
                Ok((cache, stamp, base, wal_stamp, wal_ops))
            });
            match loaded {
                Ok((cache, stamp, base, wal_stamp, wal_ops)) => {
                    self.index_stamp.set(stamp);
                    self.snapshot_base.set(base);
                    self.wal_stamp.set(wal_stamp);
                    self.wal_ops.set(wal_ops);
                    (cache, None)
                }
                Err(error) => (
                    Cache {
                        version: VERSION,
                        entries: BTreeMap::new(),
                    },
                    Some(format!(
                        "Library index could not be opened. The existing index is preserved. {error}"
                    )),
                ),
            }
        })
    }

    pub fn check_index(&self) -> Result<()> {
        match &self.index().1 {
            Some(error) => Err(error.clone().into()),
            None if self.index_changed()? => {
                Err("Library index changed on disk. Refresh the library before retrying.".into())
            }
            None => Ok(()),
        }
    }

    pub(super) fn primary_stamp(&self) -> Result<Option<IndexStamp>> {
        file_stamp(&self.root.join(".nexory-cache/library.json"))
    }

    pub(super) fn loaded(&self) -> &Cache {
        &self.index().0
    }

    pub(super) fn loaded_mut(&mut self) -> &mut Cache {
        self.loaded();
        // Invariant, not a fallible path: `loaded()` initialized the cell on the line above.
        &mut self
            .cache
            .get_mut()
            .expect("index() initializes the cache")
            .0
    }

    pub fn add(&mut self, saved: Saved, thumbnail: Option<String>) -> Result<()> {
        self.add_batch([(saved, thumbnail)])?
            .into_iter()
            .next()
            .transpose()
            .map(|_| ())
    }

    pub fn add_batch(
        &mut self,
        saves: impl IntoIterator<Item = (Saved, Option<String>)>,
    ) -> Result<Vec<Result<Replaced>>> {
        self.check_index()?;
        let updates: Vec<_> = saves
            .into_iter()
            .map(|(saved, thumbnail)| self.add_pending(saved, thumbnail))
            .collect();
        if updates.iter().any(Result::is_ok)
            && let Err(error) = self.write()
        {
            let entries = &mut self.loaded_mut().entries;
            for (entry, previous) in updates.into_iter().rev().filter_map(Result::ok) {
                if let Some(previous) = previous {
                    entries.insert(entry.file, previous);
                } else {
                    entries.remove(&entry.file);
                }
            }
            return Err(error);
        }
        Ok(updates)
    }

    pub(super) fn add_pending(
        &mut self,
        saved: Saved,
        thumbnail: Option<String>,
    ) -> Result<(Entry, Option<Entry>)> {
        if saved.root != self.root {
            return Err("Capture belongs to a different library".into());
        }
        let file = relative_name(&self.root, &saved.path)?;
        let (size, mtime) = stat(&saved.path)?;
        let file_id = file_identity(&saved.path);
        let previous = self.loaded().entries.get(&file);
        let entry = Entry {
            file: file.clone(),
            size,
            mtime,
            duration: saved.info.duration,
            width: saved.info.width,
            height: saved.info.height,
            thumbnail: thumbnail.filter(|name| valid_thumbnail(name)),
            title: previous.and_then(|entry| entry.title.clone()),
            game: previous.and_then(|entry| entry.game.clone()).or(saved.game),
            kind: saved.kind,
            favorite: previous.is_some_and(|entry| entry.favorite),
            audio_tracks: Some(saved.info.audio_tracks),
            track_order_version: saved.info.track_order_version,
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
        let previous = self.loaded_mut().entries.insert(file, entry.clone());
        Ok((entry, previous))
    }

    pub fn edit(&mut self, file: &str, title: String, game: String) -> Result<()> {
        self.check_index()?;
        self.path(file)?;
        let entry = self
            .loaded_mut()
            .entries
            .get_mut(file)
            .ok_or("Library entry missing")?;
        entry.title = clean_tag(title);
        entry.game = clean_tag(game);
        self.write_entry(file)
    }

    pub fn set_favorite(&mut self, file: &str, revision: &str, favorite: bool) -> Result<()> {
        self.check_index()?;
        let entry = self
            .indexed_entry(file)
            .ok_or("Media is not indexed")?
            .clone();
        let _lease = if entry.cloud_only {
            None
        } else {
            Some(self.open_indexed(file)?.2)
        };
        if entry.revision() != revision {
            return Err("The file changed. Refresh the library and try again.".into());
        }
        if entry.favorite == favorite {
            return Ok(());
        }
        self.loaded_mut()
            .entries
            .get_mut(file)
            .ok_or("The file is missing from the library index.")?
            .favorite = favorite;
        if let Err(error) = self.write_entry(file) {
            if let Some(current) = self.loaded_mut().entries.get_mut(file) {
                current.favorite = entry.favorite;
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn set_upload_url(&mut self, file: &str, original: &Entry, url: String) -> Result<()> {
        self.check_index()?;
        let (_, current) = self.upload_entry(file)?;
        if (current.size, current.mtime, current.file_id)
            != (original.size, original.mtime, original.file_id)
        {
            return Err("The clip changed during upload.".into());
        }
        self.loaded_mut()
            .entries
            .get_mut(file)
            .ok_or("The clip is missing from the library index.")?
            .upload_url = Some(url);
        self.write_entry(file)
    }

    pub fn save_timeline(
        &mut self,
        file: &str,
        revision: &str,
        timeline: TimelineEdit,
    ) -> Result<()> {
        self.check_index()?;
        let (_, entry, _lease) = self.open_indexed(file)?;
        if entry.kind != Kind::Clip || entry.revision() != revision {
            return Err("The clip changed. Reopen it before saving edits.".into());
        }
        timeline.validate(
            entry.duration,
            entry.audio_tracks.as_ref().map_or(0, Vec::len),
        )?;
        if entry.timeline.as_ref() == Some(&timeline) {
            return Ok(());
        }
        self.loaded_mut()
            .entries
            .get_mut(file)
            .ok_or("Clip is missing")?
            .timeline = Some(timeline);
        if let Err(error) = self.write_entry(file) {
            if let Some(current) = self.loaded_mut().entries.get_mut(file) {
                current.timeline = entry.timeline;
            }
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn forget(&mut self, file: &str) {
        if let Some(entry) = self.loaded_mut().entries.remove(file)
            && let Some(name) = entry.thumbnail
            && valid_thumbnail(&name)
        {
            let _ = fs::remove_file(self.thumbnails().join(name));
        }
    }

    pub(super) fn write(&self) -> Result<()> {
        self.write_index(true)
    }

    /// Journals the current state of one entry instead of rewriting the whole index.
    pub(super) fn write_entry(&self, file: &str) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_WRITE};

        self.check_index()?;
        let op = match self.loaded().entries.get(file) {
            Some(entry) => WalOp::Upsert(Box::new(Cow::Borrowed(entry))),
            None => WalOp::Remove(Cow::Borrowed(file)),
        };
        let mut line = Vec::new();
        let append = self.wal_ops.get();
        if append.is_none() {
            let base = self
                .snapshot_base
                .get()
                .ok_or("Library snapshot is missing")?;
            serde_json::to_writer(&mut line, &WalOp::Base(base))?;
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, &op)?;
        line.push(b'\n');
        let _index = self.index_lock()?;
        if self.index_stamp.get().is_none()
            || self.snapshot_base.get().is_none()
            || append.is_some_and(|ops| ops >= WAL_MAX_OPS)
            || self
                .wal_stamp
                .get()
                .is_some_and(|stamp| stamp.size + line.len() as u64 > WAL_MAX_BYTES)
        {
            return self.write_index_locked(true);
        }
        if self.index_changed()? {
            return Err(
                "Library index changed on disk. Refresh the library before retrying.".into(),
            );
        }
        let mut wal = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
            .open(self.wal_path())?;
        if append.is_none() {
            wal.set_len(0)?;
        } else if wal.seek(SeekFrom::End(0))? > 0 {
            // Terminate a torn append so it stays a single skipped line.
            let mut last = [0u8];
            wal.seek(SeekFrom::End(-1))?;
            wal.read_exact(&mut last)?;
            if last[0] != b'\n' {
                line.insert(0, b'\n');
            }
        }
        wal.seek(SeekFrom::End(0))?;
        wal.write_all(&line)?;
        wal.sync_data()?;
        drop(wal);
        self.wal_stamp.set(self.wal_disk_stamp()?);
        self.wal_ops.set(Some(append.unwrap_or(0) + 1));
        Ok(())
    }

    pub(super) fn write_index(&self, write_backup: bool) -> Result<()> {
        self.check_index()?;
        let _index = self.index_lock()?;
        self.write_index_locked(write_backup)
    }

    /// Persists the in-memory index while `index_lock()` is already held.
    /// Callers must already hold `index_lock()` and have initialized `self.cache`
    /// via `check_index()` or `loaded()`.
    pub(super) fn write_index_locked(&self, write_backup: bool) -> Result<()> {
        if let Some(error) = &self.index().1 {
            return Err(error.clone().into());
        }
        if self.index_changed()? {
            return Err(
                "Library index changed on disk. Refresh the library before retrying.".into(),
            );
        }
        let bytes = serde_json::to_vec(self.loaded())?;
        let stamp = publish_index_file(&self.root, "library.json", &bytes, true)?;
        self.index_stamp.set(Some(stamp));
        self.snapshot_base.set(Some(snapshot_base(&bytes)));
        if write_backup
            && let Err(error) = publish_index_file(&self.root, "library.backup.json", &bytes, true)
        {
            eprintln!("Saving library index backup: {error}");
        }
        // The snapshot now holds every journaled change; a journal left behind is stale.
        self.wal_ops.set(None);
        if self.wal_stamp.get().is_some() {
            match fs::remove_file(self.wal_path()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => eprintln!("Removing library journal: {error}"),
            }
            self.wal_stamp.set(self.wal_disk_stamp().unwrap_or(None));
        }
        Ok(())
    }

    pub(super) fn write_backup(&self) -> Result<()> {
        self.check_index()?;
        let bytes = serde_json::to_vec(self.loaded())?;
        let _index = self.index_lock()?;
        if self.index_changed()? {
            return Err(
                "Library index changed on disk. Refresh the library before retrying.".into(),
            );
        }
        if let Err(error) = publish_index_file(&self.root, "library.backup.json", &bytes, true) {
            eprintln!("Saving library index backup: {error}");
        }
        Ok(())
    }
}

pub(super) fn publish_index_file(
    root: &Path,
    leaf: &str,
    bytes: &[u8],
    replace: bool,
) -> Result<IndexStamp> {
    use std::io::Write;
    use windows::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES};

    let root_dir = open_plain_dir(root)?;
    let root_final = final_path_of(&root_dir)?;
    let (_, cache_dir) =
        ensure_plain_folder_handle(&root_dir, &root_final, Path::new(".nexory-cache"))?;
    let temp_leaf = unique_path(Path::new(""), ".nexory-index", "tmp")
        .to_string_lossy()
        .into_owned();
    let mut output = create_new_file_in(
        &cache_dir,
        &temp_leaf,
        FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES.0 | DELETE.0,
        0,
    )?;
    let rename_result = (|| -> Result<()> {
        output.write_all(bytes)?;
        output.sync_all()?;
        rename_handle_into_with_replace(&output, &cache_dir, leaf, replace)?;
        Ok(())
    })();
    if let Err(error) = rename_result {
        let _ = mark_deleted(&output);
        return Err(error);
    }
    stamp_of_handle(&output)
}

pub(super) fn stamp_of_handle(file: &fs::File) -> Result<IndexStamp> {
    let (size, mtime) = revision_of(&file.metadata()?)?;
    Ok(IndexStamp {
        size,
        mtime,
        file_id: handle_identity(file),
    })
}

fn file_stamp(path: &Path) -> Result<Option<IndexStamp>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_WRITE,
    };
    match fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .open(path)
    {
        Ok(file) => Ok(Some(stamp_of_handle(&file)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
