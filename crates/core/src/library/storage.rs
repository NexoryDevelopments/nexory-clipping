use std::collections::HashSet;
use std::fs;
use std::path::Path;

use windows::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
use windows::core::HSTRING;

use crate::{Result, unique_path};

use super::*;

impl Library {
    pub fn managed_flat_files(&self) -> Option<HashSet<String>> {
        let (cache, error) = self.cache.get()?;
        if error.is_some() {
            return None;
        }
        Some(
            cache
                .entries
                .keys()
                .filter(|file| !file.contains('/') && !generated_flat_name(file))
                .cloned()
                .collect(),
        )
    }

    pub fn storage_used(&self) -> Result<u64> {
        self.storage_used_with_known_flat(None)
    }

    pub fn storage_used_with_known_flat(
        &self,
        known_flat: Option<&HashSet<String>>,
    ) -> Result<u64> {
        if !self.root.try_exists()? {
            return Ok(0);
        }
        let mut errors = Vec::new();
        let files = self.media_files_with_errors_and_known_flat(&mut errors, known_flat)?;
        if let Some(error) = errors.first() {
            return Err(format!("Could not measure library storage: {error}").into());
        }
        Ok(files
            .into_iter()
            .fold(0u64, |sum, media| sum.saturating_add(media.size)))
    }

    pub fn storage_commit<T>(
        &self,
        max_gb: Option<u32>,
        additional_bytes: u64,
        publish: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let _lock = self.storage_lock()?;
        if let Some(remaining) = self.storage_remaining(max_gb)?
            && additional_bytes > remaining
        {
            return Err(StorageLimit(additional_bytes - remaining).into());
        }
        publish()
    }

    pub fn publish_staged_media(
        &self,
        max_gb: Option<u32>,
        staged: &Path,
        output: &Path,
    ) -> Result<()> {
        self.storage_commit(max_gb, fs::metadata(staged)?.len(), || {
            unsafe {
                MoveFileExW(
                    &HSTRING::from(staged.as_os_str()),
                    &HSTRING::from(output.as_os_str()),
                    MOVEFILE_WRITE_THROUGH,
                )?;
            }
            Ok(())
        })
    }

    pub fn storage_remaining(&self, max_gb: Option<u32>) -> Result<Option<u64>> {
        max_gb
            .map(|gb| Ok((u64::from(gb) * 1_000_000_000).saturating_sub(self.storage_used()?)))
            .transpose()
    }

    pub(super) fn storage_lock(&self) -> Result<fs::File> {
        // The tray and capture workers publish to the same library from separate processes.
        self.cache_lock("storage.lock")
    }

    pub fn delete_files(&mut self, files: &[FileRevision]) -> Result<Vec<String>> {
        self.check_index()?;
        let mut failed = Vec::new();
        let mut changed = false;
        for request in files {
            let file = &request.file;
            let result = (|| -> Result<()> {
                let entry = self
                    .loaded()
                    .entries
                    .get(file)
                    .ok_or("Refresh the library first")?
                    .clone();
                if entry.size != request.size || entry.revision() != request.revision {
                    return Err("File changed after selection".into());
                }
                let (_, handle) = self.open_media(file, true)?;
                Self::verify_entry(&entry, &handle)?;
                let archived = entry.upload_url.is_some();
                if archived {
                    self.remove_uploaded_copy(entry, &handle)?;
                } else {
                    mark_deleted(&handle)?;
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    self.forget(file);
                    changed = true;
                }
                Err(error) => {
                    eprintln!("Deleting {file}: {error}");
                    failed.push(file.clone());
                }
            }
        }
        if changed {
            self.write()?;
        }
        Ok(failed)
    }

    pub(super) fn remove_uploaded_copy(
        &mut self,
        mut entry: Entry,
        handle: &fs::File,
    ) -> Result<()> {
        let unique = unique_path(Path::new(""), "upload", "entry");
        let basename = entry.file.rsplit('/').next().unwrap_or(&entry.file);
        entry.file = format!("cloud/{}/{basename}", unique.display());
        entry.cloud_only = true;
        entry.size = 0;
        entry.file_id = None;
        entry.timeline = None;
        let mut created_thumb: Option<fs::File> = None;
        if let Some(previous) = entry
            .thumbnail
            .as_deref()
            .filter(|name| valid_thumbnail(name))
        {
            let root_dir = open_plain_dir(&self.root)?;
            let root_final = final_path_of(&root_dir)?;
            let (_, thumbs_dir) = ensure_plain_folder_handle(
                &root_dir,
                &root_final,
                Path::new(".nexory-cache/thumbnails"),
            )?;
            let new_name = thumbnail_name(&entry.file);
            match copy_new_file(&thumbs_dir, previous, &thumbs_dir, &new_name) {
                Ok(Some(thumb_handle)) => {
                    entry.thumbnail = Some(new_name);
                    created_thumb = Some(thumb_handle);
                }
                Ok(None) => {
                    return Err("The clip thumbnail destination already exists.".into());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    entry.thumbnail = None;
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            entry.thumbnail = None;
        }
        let key = entry.file.clone();
        self.loaded_mut().entries.insert(key.clone(), entry);
        // Persist the upload and thumbnail before removing the only local copy.
        if let Err(error) = self.write() {
            let _ = self.loaded_mut().entries.remove(&key);
            if let Some(thumb) = created_thumb {
                let _ = mark_deleted(&thumb);
            }
            return Err(error);
        }
        if let Err(error) = mark_deleted(handle) {
            if let Some(archive) = self.loaded_mut().entries.remove(&key) {
                if self.write().is_ok() {
                    if let Some(thumb) = created_thumb {
                        let _ = mark_deleted(&thumb);
                    }
                } else {
                    self.loaded_mut().entries.insert(key, archive);
                }
            }
            return Err(error.into());
        }
        Ok(())
    }
}
