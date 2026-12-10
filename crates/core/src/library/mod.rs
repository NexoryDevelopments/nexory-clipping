use std::cell::{Cell, OnceCell};
use std::fs;
use std::path::{Path, PathBuf};

use nexory_encode::{TimelineEdit, VideoMetadata};
use serde::{Deserialize, Serialize};

use crate::Result;

mod fs_security;
mod index;
mod migrate;
mod scanner;
mod storage;
#[cfg(test)]
mod tests;
mod thumbnails;

pub(super) use fs_security::handle_identity;
pub use fs_security::open_library_preview;
use fs_security::*;
use index::*;
use migrate::*;
use scanner::*;
pub use scanner::{media_path, relative_name};
pub use thumbnails::thumbnail;
use thumbnails::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Clip,
    Screenshot,
}

impl Kind {
    fn of(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "mp4" => Some(Self::Clip),
            "webp" | "png" | "jpg" | "jpeg" => Some(Self::Screenshot),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Entry {
    pub file: String,
    pub size: u64,
    pub mtime: u64,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub thumbnail: Option<String>,
    pub title: Option<String>,
    pub game: Option<String>,
    pub kind: Kind,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub audio_tracks: Option<Vec<String>>,
    #[serde(default)]
    pub track_order_version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_url: Option<String>,
    #[serde(default)]
    pub cloud_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline: Option<TimelineEdit>,
    #[serde(default)]
    file_id: Option<[u64; 3]>,
}

impl Entry {
    pub fn newest_first(&self, other: &Self) -> std::cmp::Ordering {
        other
            .mtime
            .cmp(&self.mtime)
            .then_with(|| self.file.cmp(&other.file))
    }

    pub fn upload_identity(&self, root: &Path) -> String {
        match self.file_id {
            Some(id) => format!("{id:?}:{}:{}", self.size, self.mtime),
            None => format!(
                "{}:{}:{}:{}",
                root.display(),
                self.file,
                self.size,
                self.mtime
            ),
        }
    }

    pub fn revision(&self) -> String {
        format!("{}:{:?}", self.mtime, self.file_id)
    }
}

pub struct FileRevision {
    pub file: String,
    pub size: u64,
    pub revision: String,
}

/// A validated library file that can be opened without holding the `Library`.
pub struct PreviewTarget {
    root: PathBuf,
    path: PathBuf,
    parent_rel: PathBuf,
    leaf: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Saved {
    pub root: PathBuf,
    pub path: PathBuf,
    pub info: VideoMetadata,
    pub kind: Kind,
    pub game: Option<String>,
}

pub const STORAGE_LIMIT_REACHED: &str =
    "Storage limit reached. Delete saved media or change the limit in Settings → Storage.";

#[derive(Debug)]
pub struct StorageLimit(pub u64);

impl std::fmt::Display for StorageLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(STORAGE_LIMIT_REACHED)
    }
}

impl std::error::Error for StorageLimit {}

pub struct Library {
    pub root: PathBuf,
    cache: OnceCell<(Cache, Option<String>)>,
    index_stamp: Cell<Option<IndexStamp>>,
    wal_stamp: Cell<Option<IndexStamp>>,
    /// `None` when the on-disk journal (if any) does not extend the loaded snapshot.
    wal_ops: Cell<Option<usize>>,
    snapshot_base: Cell<Option<[u64; 2]>>,
    cache_dirty: bool,
}

impl Library {
    pub fn open(root: PathBuf) -> Self {
        Self {
            root,
            cache: OnceCell::new(),
            index_stamp: Cell::new(None),
            wal_stamp: Cell::new(None),
            wal_ops: Cell::new(None),
            snapshot_base: Cell::new(None),
            cache_dirty: false,
        }
    }

    /// Drops the in-memory index, folding a pending journal into `library.json` first.
    pub fn release(&mut self) {
        if self.wal_ops.get().is_some_and(|ops| ops > 0)
            && self.cache.get().is_some_and(|(_, error)| error.is_none())
            && let Err(error) = self.write()
        {
            eprintln!("Compacting library journal: {error}");
        }
        self.drop_cache();
    }

    fn drop_cache(&mut self) {
        self.cache.take();
        self.cache_dirty = false;
    }

    pub fn indexed_entries(&self) -> Vec<Entry> {
        let mut entries: Vec<_> = self.loaded().entries.values().cloned().collect();
        entries.sort_by(Entry::newest_first);
        entries
    }

    pub fn indexed_entry(&self, file: &str) -> Option<&Entry> {
        self.loaded().entries.get(file)
    }

    pub fn has_upload_url(&self, url: &str) -> bool {
        self.loaded()
            .entries
            .values()
            .any(|entry| entry.upload_url.as_deref() == Some(url))
    }

    pub fn upload_entry(&self, file: &str) -> Result<(PathBuf, Entry)> {
        let (path, entry) = self.checked_entry(file)?;
        if entry.kind != Kind::Clip {
            return Err("Select a clip".into());
        }
        Ok((path, entry))
    }

    pub fn open_indexed(&self, file: &str) -> Result<(PathBuf, Entry, fs::File)> {
        let entry = self
            .loaded()
            .entries
            .get(file)
            .ok_or("Refresh the library first")?;
        let (path, handle) = self.open_media(file, false)?;
        Self::verify_entry(entry, &handle)?;
        Ok((path, entry.clone(), handle))
    }

    pub fn path(&self, file: &str) -> Result<PathBuf> {
        media_kind(file).ok_or("Invalid library filename")?;
        if !self.manages(file) {
            return Err("File is outside Nexory's managed library".into());
        }
        let mut path = self.root.clone();
        let (parents, name) = file.rsplit_once('/').unwrap_or(("", file));
        for part in parents.split('/').filter(|part| !part.is_empty()) {
            path.push(part);
            if !plain_directory(&path)? {
                return Err("Library folder is missing".into());
            }
        }
        path.push(name);
        if !plain_file(&path)? {
            return Err("Library file is missing".into());
        }
        Ok(path)
    }

    pub fn preview_path(&self, file: &str, thumbnail: bool) -> Result<PathBuf> {
        let entry = self.indexed_entry(file).ok_or("Media is not indexed")?;
        if !thumbnail {
            return self.path(file);
        }
        if !entry.cloud_only {
            self.path(file)?;
        }
        let name = entry
            .thumbnail
            .as_deref()
            .filter(|name| valid_thumbnail(name))
            .ok_or("Thumbnail is unavailable")?;
        let folder = self.thumbnails();
        let path = folder.join(name);
        if !plain_directory(&self.root.join(".nexory-cache"))?
            || !plain_directory(&folder)?
            || !plain_file(&path)?
        {
            return Err("Thumbnail is unavailable".into());
        }
        Ok(path)
    }

    /// Validates a preview request against the in-memory index without touching the disk.
    pub fn preview_target(&self, file: &str, thumbnail: bool) -> Result<PreviewTarget> {
        let entry = self.indexed_entry(file).ok_or("Media is not indexed")?;
        if !thumbnail || !entry.cloud_only {
            media_kind(file).ok_or("Invalid library filename")?;
            if !self.manages(file) {
                return Err("File is outside Nexory's managed library".into());
            }
        }
        let (path, parent_rel, leaf) = if !thumbnail {
            let (parents, name) = file.rsplit_once('/').unwrap_or(("", file));
            (
                self.root.join(file),
                PathBuf::from(parents),
                name.to_owned(),
            )
        } else {
            let name = entry
                .thumbnail
                .as_deref()
                .filter(|name| valid_thumbnail(name))
                .ok_or("Thumbnail is unavailable")?;
            (
                self.thumbnails().join(name),
                PathBuf::from(".nexory-cache/thumbnails"),
                name.to_owned(),
            )
        };
        Ok(PreviewTarget {
            root: self.root.clone(),
            path,
            parent_rel,
            leaf,
        })
    }
}
