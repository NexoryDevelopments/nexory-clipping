use std::collections::HashSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_READ};

use crate::{Result, unique_path};

use super::*;

pub(super) struct TransferRequest<'a> {
    pub source_relative: &'a str,
    pub source_root_dir: &'a fs::File,
    pub name: &'a str,
    pub entry: Option<Entry>,
    pub cache_gate: Option<(&'a Mutex<()>, &'a mut dyn FnMut())>,
    pub max_gb: Option<u32>,
    pub write_backup: bool,
}

impl Library {
    pub fn canonicalize_existing_or_ancestor(path: &Path) -> Result<PathBuf> {
        let absolute = if path.is_relative() {
            std::env::current_dir()?.join(path)
        } else {
            path.to_path_buf()
        };
        let first_err = match fs::canonicalize(&absolute) {
            Ok(resolved) => return Ok(resolved),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => error,
            Err(error) => return Err(error.into()),
        };
        let mut current = absolute;
        let mut tail = Vec::new();
        loop {
            match current.components().next_back() {
                Some(Component::Normal(part)) => {
                    tail.push(part.to_os_string());
                    current.pop();
                }
                Some(Component::CurDir) => {
                    current.pop();
                }
                _ => return Err(first_err.into()),
            }
            match fs::canonicalize(&current) {
                Ok(mut resolved) => {
                    for part in tail.into_iter().rev() {
                        resolved.push(part);
                    }
                    return Ok(resolved);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub fn check_move_paths(source: &Path, target: &Path) -> Result<bool> {
        if source.try_exists()? && target.try_exists()? {
            let src_dir = open_plain_dir(source)?;
            let dst_dir = open_plain_dir(target)?;
            let src_id = handle_identity(&src_dir);
            let dst_id = handle_identity(&dst_dir);
            if src_id.is_some() && src_id == dst_id {
                return Ok(true);
            }
            let src_final = final_path_of(&src_dir)?;
            let dst_final = final_path_of(&dst_dir)?;
            let src_path = Path::new(&src_final);
            let dst_path = Path::new(&dst_final);
            if dst_path.starts_with(src_path) || src_path.starts_with(dst_path) {
                return Err("Choose a destination outside the current library folder.".into());
            }
            return Ok(false);
        }

        let src = resolve_move_path(source)?;
        let dst = resolve_move_path(target)?;
        let src_existing_len = src.ancestor_components.len();
        let dst_existing_len = dst.ancestor_components.len();
        let src_total = src_existing_len + src.tail.len();
        let dst_total = dst_existing_len + dst.tail.len();
        let common_len = src_total.min(dst_total);

        fn component_at(resolved: &ResolvedMovePath, index: usize) -> &std::ffi::OsStr {
            if index < resolved.ancestor_components.len() {
                resolved.ancestor_components[index].as_os_str()
            } else {
                resolved.tail[index - resolved.ancestor_components.len()].as_os_str()
            }
        }

        for index in 0..common_len {
            let a = component_at(&src, index);
            let b = component_at(&dst, index);
            let matched = if index < src_existing_len && index < dst_existing_len {
                a == b
            } else {
                let case_sensitive = if index < src_existing_len {
                    dst.ancestor_case_sensitive
                } else if index < dst_existing_len {
                    src.ancestor_case_sensitive
                } else {
                    src.ancestor_case_sensitive || dst.ancestor_case_sensitive
                };
                if case_sensitive {
                    a == b
                } else {
                    nt_eq_ignore_case(a, b)
                }
            };
            if !matched {
                return Ok(false);
            }
        }
        if src_total == dst_total {
            Ok(true)
        } else {
            Err("Choose a destination outside the current library folder.".into())
        }
    }

    pub fn move_media_to(
        &mut self,
        destination: &mut Self,
        max_gb: Option<u32>,
        cache_gate: &Mutex<()>,
        on_commit: impl FnMut(),
    ) -> Result<(usize, Vec<String>)> {
        self.move_media_to_with_progress(destination, max_gb, cache_gate, on_commit, |_, _| {})
    }

    pub fn move_media_to_with_progress(
        &mut self,
        destination: &mut Self,
        max_gb: Option<u32>,
        cache_gate: &Mutex<()>,
        mut on_commit: impl FnMut(),
        mut on_progress: impl FnMut(usize, usize),
    ) -> Result<(usize, Vec<String>)> {
        if Self::check_move_paths(&self.root, &destination.root)? {
            return Ok((0, Vec::new()));
        }
        if !self.root.try_exists()? {
            return Ok((0, Vec::new()));
        }
        let source_root_dir = open_plain_dir(&self.root)?;
        let source_root_final = final_path_of(&source_root_dir)?;
        let dest_root_dir = open_plain_dir(&destination.root)?;
        let dest_root_final = final_path_of(&dest_root_dir)?;
        let source_root_id = handle_identity(&source_root_dir);
        let dest_root_id = handle_identity(&dest_root_dir);
        if source_root_id.is_some() && source_root_id == dest_root_id {
            return Ok((0, Vec::new()));
        }
        if Path::new(&dest_root_final).starts_with(Path::new(&source_root_final))
            || Path::new(&source_root_final).starts_with(Path::new(&dest_root_final))
        {
            return Err("Choose a destination outside the current library folder.".into());
        }
        self.check_index()?;
        destination.check_index()?;
        let mut moved = 0;
        let mut dest_index_written = false;
        let mut failed = Vec::new();
        let files = self.media_files_with_errors(&mut failed)?;
        let cloud_entries: Vec<(String, Entry)> = self
            .loaded()
            .entries
            .iter()
            .filter(|(_, entry)| entry.cloud_only)
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect();
        let total = files.len() + cloud_entries.len();
        let mut done = 0usize;
        on_progress(0, total);
        for MediaFile {
            file: name, kind, ..
        } in files
        {
            let entry = self.loaded().entries.get(&name).cloned();
            let has_entry = entry.is_some();
            let target = organized_name(&name, kind, entry.as_ref());
            let result = destination.transfer(TransferRequest {
                source_relative: &name,
                source_root_dir: &source_root_dir,
                name: &target,
                entry,
                cache_gate: Some((cache_gate, &mut on_commit)),
                max_gb,
                write_backup: false,
            });
            match result {
                Ok(()) => {
                    if has_entry {
                        dest_index_written = true;
                    }
                    self.forget(&name);
                    moved += 1;
                }
                Err(error) => {
                    failed.push(format!("{name}: {error}"));
                }
            }
            done += 1;
            on_progress(done, total);
        }
        let mut transferred_cloud = Vec::new();
        let mut dest_backup_written = false;
        if !cloud_entries.is_empty() {
            let _gate = cache_gate.lock().unwrap_or_else(PoisonError::into_inner);
            on_commit();
            let lock_and_index = (|| -> Result<fs::File> {
                let lock = destination.storage_lock()?;
                destination.refresh_if_changed()?;
                destination.check_index()?;
                Ok(lock)
            })();
            match lock_and_index {
                Err(error) => {
                    for (name, _) in cloud_entries {
                        failed.push(format!("{name}: {error}"));
                    }
                }
                Ok(_storage) => {
                    let mut created_thumbs: Vec<fs::File> = Vec::new();
                    let mut inserted_keys: Vec<String> = Vec::new();
                    let mut updated_existing: Vec<(String, Entry)> = Vec::new();
                    let mut pending_write_sources: Vec<String> = Vec::new();
                    let mut already_present_sources: Vec<String> = Vec::new();

                    for (source_key, mut entry) in cloud_entries {
                        let existing = destination.loaded().entries.get(&source_key).cloned();
                        if let Some(existing) = existing {
                            if existing.cloud_only
                                && existing.upload_url.is_some()
                                && existing.upload_url == entry.upload_url
                            {
                                // Retry of a partially completed move: preserve destination's entry
                                // and working thumbnail reference; only copy from source if
                                // destination's thumbnail is missing on disk and source exists.
                                let retry_result = (|| -> Result<bool> {
                                    let existing_thumb = existing
                                        .thumbnail
                                        .as_deref()
                                        .filter(|name| valid_thumbnail(name));
                                    if existing_thumb.is_some_and(|name| {
                                        destination
                                            .thumbnails()
                                            .join(name)
                                            .try_exists()
                                            .unwrap_or(true)
                                    }) {
                                        return Ok(false);
                                    }
                                    let Some(src_thumb) = entry
                                        .thumbnail
                                        .as_deref()
                                        .filter(|name| valid_thumbnail(name))
                                    else {
                                        return Ok(false);
                                    };
                                    let Some((_, source_thumbs_dir)) = open_plain_subpath(
                                        &source_root_dir,
                                        &source_root_final,
                                        Path::new(".nexory-cache/thumbnails"),
                                    )?
                                    else {
                                        return Ok(false);
                                    };
                                    let (dest_thumbs_final, dest_thumbs_dir) =
                                        ensure_plain_folder_handle(
                                            &dest_root_dir,
                                            &dest_root_final,
                                            Path::new(".nexory-cache/thumbnails"),
                                        )?;
                                    if let Some(dest_thumb) = existing_thumb {
                                        // Existing index already references dest_thumb;
                                        // restore it without overwriting if it appeared.
                                        match copy_new_file(
                                            &source_thumbs_dir,
                                            src_thumb,
                                            &dest_thumbs_dir,
                                            dest_thumb,
                                        ) {
                                            Ok(_) => Ok(false),
                                            Err(error)
                                                if error.kind() == std::io::ErrorKind::NotFound =>
                                            {
                                                Ok(false)
                                            }
                                            Err(error) => Err(error.into()),
                                        }
                                    } else {
                                        let preferred = thumbnail_name(&source_key);
                                        let final_thumb = copy_cloud_thumbnail_file(
                                            &source_thumbs_dir,
                                            src_thumb,
                                            &dest_thumbs_final,
                                            &dest_thumbs_dir,
                                            &preferred,
                                            &mut created_thumbs,
                                        )?;
                                        if let Some(final_thumb) = final_thumb {
                                            updated_existing.push((source_key.clone(), existing));
                                            destination
                                                .loaded_mut()
                                                .entries
                                                .get_mut(&source_key)
                                                .ok_or("The destination index entry is missing.")?
                                                .thumbnail = Some(final_thumb);
                                            Ok(true)
                                        } else {
                                            Ok(false)
                                        }
                                    }
                                })();
                                match retry_result {
                                    Ok(true) => pending_write_sources.push(source_key),
                                    Ok(false) => already_present_sources.push(source_key),
                                    Err(error) => failed.push(format!("{source_key}: {error}")),
                                }
                                continue;
                            }

                            // Collision with a different entry: allocate a fresh unique cloud key.
                            let basename = entry.file.rsplit('/').next().unwrap_or(&entry.file);
                            let new_key = loop {
                                let unique = unique_path(Path::new(""), "upload", "entry");
                                let candidate = format!("cloud/{}/{basename}", unique.display());
                                if !destination.loaded().entries.contains_key(&candidate) {
                                    break candidate;
                                }
                            };
                            entry.file = new_key.clone();
                            let preferred_thumb = thumbnail_name(&new_key);
                            match copy_cloud_thumbnail(
                                &source_root_dir,
                                &source_root_final,
                                &dest_root_dir,
                                &dest_root_final,
                                entry.thumbnail.as_deref(),
                                &preferred_thumb,
                                &mut created_thumbs,
                            ) {
                                Ok(new_thumb) => {
                                    entry.thumbnail = new_thumb;
                                    destination
                                        .loaded_mut()
                                        .entries
                                        .insert(new_key.clone(), entry);
                                    inserted_keys.push(new_key);
                                    pending_write_sources.push(source_key);
                                }
                                Err(error) => failed.push(format!("{source_key}: {error}")),
                            }
                            continue;
                        }

                        // No key collision in destination.
                        let preferred_thumb = entry
                            .thumbnail
                            .as_deref()
                            .filter(|name| valid_thumbnail(name))
                            .map(str::to_owned)
                            .unwrap_or_else(|| thumbnail_name(&source_key));
                        match copy_cloud_thumbnail(
                            &source_root_dir,
                            &source_root_final,
                            &dest_root_dir,
                            &dest_root_final,
                            entry.thumbnail.as_deref(),
                            &preferred_thumb,
                            &mut created_thumbs,
                        ) {
                            Ok(new_thumb) => {
                                entry.thumbnail = new_thumb;
                                destination
                                    .loaded_mut()
                                    .entries
                                    .insert(source_key.clone(), entry);
                                inserted_keys.push(source_key.clone());
                                pending_write_sources.push(source_key);
                            }
                            Err(error) => failed.push(format!("{source_key}: {error}")),
                        }
                    }

                    for name in already_present_sources {
                        transferred_cloud.push(name);
                        moved += 1;
                    }
                    if !inserted_keys.is_empty() || !updated_existing.is_empty() {
                        match destination.write() {
                            Ok(()) => {
                                dest_backup_written = true;
                                for name in pending_write_sources {
                                    transferred_cloud.push(name);
                                    moved += 1;
                                }
                            }
                            Err(error) => {
                                for key in inserted_keys {
                                    destination.loaded_mut().entries.remove(&key);
                                }
                                for (key, previous) in updated_existing {
                                    destination.loaded_mut().entries.insert(key, previous);
                                }
                                for handle in created_thumbs {
                                    let _ = mark_deleted(&handle);
                                }
                                for name in pending_write_sources {
                                    failed.push(format!("{name}: {error}"));
                                }
                            }
                        }
                    }
                }
            }
            if done < total {
                done = total;
                on_progress(done, total);
            }
        }
        if dest_index_written && !dest_backup_written {
            let _gate = cache_gate.lock().unwrap_or_else(PoisonError::into_inner);
            if let Ok(_storage) = destination.storage_lock()
                && destination.refresh_if_changed().is_ok()
            {
                let _ = destination.write_backup();
            }
        }
        if moved != 0 || !transferred_cloud.is_empty() {
            let _gate = cache_gate.lock().unwrap_or_else(PoisonError::into_inner);
            // A recording may have finished in the old folder while the files were copied.
            let mut current = Library::open(self.root.clone());
            current.check_index()?;
            let mut source_thumbs = Vec::new();
            for name in &transferred_cloud {
                if let Some(entry) = current.loaded_mut().entries.remove(name)
                    && let Some(thumb) = entry.thumbnail
                    && valid_thumbnail(&thumb)
                {
                    source_thumbs.push(thumb);
                }
            }
            current.loaded_mut().entries.retain(|name, entry| {
                entry.cloud_only || self.root.join(name).try_exists().unwrap_or(true)
            });
            current.write()?;
            let still_referenced: HashSet<String> = current
                .loaded()
                .entries
                .values()
                .filter_map(|entry| entry.thumbnail.clone())
                .collect();
            for thumb in source_thumbs {
                if !still_referenced.contains(&thumb) {
                    let _ = fs::remove_file(self.thumbnails().join(thumb));
                }
            }
            self.release();
        }
        Ok((moved, failed))
    }

    pub fn import_medal(
        &self,
        source: &Path,
        max_gb: Option<u32>,
        mut progress: impl FnMut(usize, usize),
    ) -> Result<(usize, usize, Vec<String>)> {
        let source = fs::canonicalize(source)?;
        let target = fs::canonicalize(&self.root)?;
        if target.starts_with(&source) || source.starts_with(&target) {
            return Err("Choose a Medal folder outside the Nexory library.".into());
        }
        let clips = source.join("Clips");
        let edits = source.join("Edits");
        let mut pending = Vec::new();
        for folder in [&clips, &edits] {
            if plain_directory(folder)? {
                pending.push(folder.to_owned());
            }
        }
        if pending.is_empty() {
            return Err("Choose the Medal folder containing Clips or Edits.".into());
        }
        let mut candidates = Vec::new();
        let mut failed = Vec::new();
        while let Some(folder) = pending.pop() {
            let files = match fs::read_dir(&folder) {
                Ok(files) => files,
                Err(error) => {
                    failed.push(format!("{}: {error}", folder.display()));
                    continue;
                }
            };
            for file in files {
                let result = (|| -> Result<()> {
                    let path = file?.path();
                    if plain_directory(&path)? {
                        pending.push(path);
                    } else if Kind::of(&path) == Some(Kind::Clip) && plain_file(&path)? {
                        candidates.push(path);
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    failed.push(format!("{}: {error}", folder.display()));
                }
            }
        }
        let total = candidates.len();
        let mut imported = 0;
        let mut skipped = 0;
        let source_root_dir = open_plain_dir(&source)?;
        let dest_root_dir = open_plain_dir(&self.root)?;
        let dest_root_final = final_path_of(&dest_root_dir)?;
        progress(0, total);
        for (index, path) in candidates.into_iter().enumerate() {
            let game = path
                .strip_prefix(&clips)
                .ok()
                .and_then(|relative| relative.parent()?.components().next()?.as_os_str().to_str());
            let result = (|| -> Result<bool> {
                let source_relative = path.strip_prefix(&source)?;
                let (folder_final, folder_handle) = ensure_plain_folder_handle(
                    &dest_root_dir,
                    &dest_root_final,
                    &Path::new("clips").join(game_folder(game)),
                )?;
                copy_medal_clip(
                    source_relative,
                    &source_root_dir,
                    &folder_final,
                    &folder_handle,
                    self,
                    max_gb,
                )
            })();
            match result {
                Ok(true) => imported += 1,
                Ok(false) => skipped += 1,
                Err(error) => failed.push(format!("{}: {error}", path.display())),
            }
            progress(index + 1, total);
        }
        Ok((imported, skipped, failed))
    }

    pub(super) fn transfer(&mut self, request: TransferRequest<'_>) -> Result<()> {
        let TransferRequest {
            source_relative,
            source_root_dir,
            name,
            entry,
            cache_gate,
            max_gb,
            write_backup,
        } = request;
        use windows::Win32::Storage::FileSystem::{
            DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ,
        };

        let relative = Path::new(name);
        let dest_root_dir = open_plain_dir(&self.root)?;
        let dest_root_id = handle_identity(&dest_root_dir);
        let dest_root_final = final_path_of(&dest_root_dir)?;
        let dest_parent_rel = relative.parent().ok_or("Invalid media name")?;
        let (dest_dir_final, dest_dir_handle) =
            ensure_plain_folder_handle(&dest_root_dir, &dest_root_final, dest_parent_rel)?;
        let stem = relative
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("Invalid media name")?;
        let extension = relative
            .extension()
            .and_then(|s| s.to_str())
            .ok_or("Invalid media extension")?;
        let mut cached = false;
        let mut inserted_filename: Option<String> = None;
        let mut previous_entry: Option<Entry> = None;
        let mut gate = None;
        let mut _storage: Option<fs::File> = None;
        let mut _index_guard: Option<fs::File> = None;
        let cross_folder = cache_gate.is_some();
        let mut staged_output: Option<fs::File> = None;
        let mut created_thumbnail: Option<fs::File> = None;
        let result = (|| -> Result<()> {
            let source_root_id = handle_identity(source_root_dir);
            let source_root_final = final_path_of(source_root_dir)?;
            let source_rel = Path::new(source_relative);
            let source_parent_rel = source_rel.parent().unwrap_or_else(|| Path::new(""));
            let source_leaf = source_rel
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Invalid source filename")?;
            let (source_parent_final, source_parent_dir) =
                open_plain_subpath(source_root_dir, &source_root_final, source_parent_rel)?
                    .ok_or("The source file is not a regular file inside the library.")?;
            let mut source_handle = open_file_in(
                &source_parent_dir,
                source_leaf,
                FILE_GENERIC_READ.0 | DELETE.0,
                FILE_SHARE_READ.0,
            )?;
            let source_info = source_handle.metadata()?;
            let source_final = final_path_of(&source_handle)?;
            if !source_info.is_file()
                || source_info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
                || Path::new(&source_final).parent() != Some(source_parent_final.as_path())
                || final_path_of(&source_parent_dir)? != source_parent_final.as_os_str()
                || final_path_of(source_root_dir)? != source_root_final
                || source_root_id.is_none()
                || handle_identity(source_root_dir) != source_root_id
            {
                return Err("The source file is not a regular file inside the library.".into());
            }
            if cross_folder {
                if let Some(remaining) = self.storage_remaining(max_gb)?
                    && source_info.len() > remaining
                {
                    return Err(STORAGE_LIMIT_REACHED.into());
                }
                let temp_leaf = unique_path(Path::new(""), ".nexory-move", "tmp")
                    .to_string_lossy()
                    .into_owned();
                let mut output = create_new_file_in(
                    &dest_dir_handle,
                    &temp_leaf,
                    FILE_GENERIC_WRITE.0 | FILE_GENERIC_READ.0 | DELETE.0,
                    0,
                )?;
                let output_info = output.metadata()?;
                let output_final = final_path_of(&output)?;
                if !output_info.is_file()
                    || output_info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
                    || Path::new(&output_final).parent() != Some(dest_dir_final.as_path())
                    || final_path_of(&dest_dir_handle)? != dest_dir_final.as_os_str()
                {
                    let _ = mark_deleted(&output);
                    return Err("The destination folder changed during the copy.".into());
                }
                if let Err(error) = std::io::copy(&mut source_handle, &mut output)
                    .and_then(|_| {
                        output.set_times(fs::FileTimes::new().set_modified(source_info.modified()?))
                    })
                    .and_then(|_| output.sync_all())
                {
                    let _ = mark_deleted(&output);
                    return Err(error.into());
                }
                staged_output = Some(output);
            }
            if let Some((lock, invalidate)) = cache_gate {
                gate = Some(lock.lock().unwrap_or_else(PoisonError::into_inner));
                invalidate();
            }
            _storage = Some(self.storage_lock()?);
            if cross_folder {
                self.refresh_if_changed()?;
                if let Some(remaining) = self.storage_remaining(max_gb)?
                    && staged_output
                        .as_ref()
                        .ok_or("The staged copy is missing.")?
                        .metadata()?
                        .len()
                        > remaining
                {
                    return Err(STORAGE_LIMIT_REACHED.into());
                }
            }
            self.check_index()?;
            if final_path_of(&dest_root_dir)? != dest_root_final
                || dest_root_id.is_none()
                || handle_identity(&dest_root_dir) != dest_root_id
                || final_path_of(&dest_dir_handle)? != dest_dir_final.as_os_str()
            {
                return Err("The destination folder changed during the copy.".into());
            }
            let dest_case_sensitive = dir_is_case_sensitive(&dest_dir_handle);
            let resolved_dest_parent = dest_dir_final
                .strip_prefix(Path::new(&dest_root_final))?
                .to_str()
                .ok_or("Invalid media name")?
                .replace('\\', "/");
            let reserved_leaves = reserved_leaves_for_dest_dir(
                &self.loaded().entries,
                &resolved_dest_parent,
                dest_case_sensitive,
            );
            let target = available_media_path_with(
                &dest_dir_final,
                stem,
                extension,
                |_, candidate_leaf| {
                    is_reserved_destination_leaf(
                        &reserved_leaves,
                        candidate_leaf,
                        dest_case_sensitive,
                    )
                },
            )?;
            let target_leaf = target
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Invalid target filename")?
                .to_owned();
            let filename = relative_name(Path::new(&dest_root_final), &target)?;
            if let Some(mut entry) = entry {
                let staged_handle = staged_output.as_ref().unwrap_or(&source_handle);
                let (size, mtime) = revision_of(&staged_handle.metadata()?)?;
                let unchanged = entry.size == size && entry.mtime == mtime;
                entry.file = filename.clone();
                entry.file_id = handle_identity(staged_handle);
                if !unchanged {
                    entry.audio_tracks = None;
                    entry.track_order_version = 0;
                    entry.upload_url = None;
                    entry.timeline = None;
                }
                entry.thumbnail = entry
                    .thumbnail
                    .as_deref()
                    .filter(|name| unchanged && valid_thumbnail(name))
                    .and_then(|old| {
                        let (_, source_thumbs_dir) = open_plain_subpath(
                            source_root_dir,
                            &source_root_final,
                            Path::new(".nexory-cache/thumbnails"),
                        )
                        .ok()??;
                        let new = thumbnail_name(&filename);
                        let (_, dest_thumbs_dir) = ensure_plain_folder_handle(
                            &dest_root_dir,
                            &dest_root_final,
                            Path::new(".nexory-cache/thumbnails"),
                        )
                        .ok()?;
                        let handle = copy_new_file(&source_thumbs_dir, old, &dest_thumbs_dir, &new)
                            .ok()??;
                        created_thumbnail = Some(handle);
                        Some(new)
                    });
                _index_guard = Some(self.index_lock()?);
                if self.index_changed()? {
                    return Err(
                        "Library index changed on disk. Refresh the library before retrying."
                            .into(),
                    );
                }
                previous_entry = self.loaded_mut().entries.insert(filename.clone(), entry);
                inserted_filename = Some(filename);
                cached = true;
                self.write_index_locked(write_backup)?;
            }
            if let Some(output) = staged_output.as_ref() {
                rename_handle_into(output, &dest_dir_handle, &target_leaf)?;
                if let Err(error) = mark_deleted(&source_handle) {
                    if mark_deleted(output).is_err() {
                        cached = false;
                        created_thumbnail = None;
                    }
                    staged_output.take();
                    return Err(error.into());
                }
                staged_output.take();
            } else {
                rename_handle_into(&source_handle, &dest_dir_handle, &target_leaf)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            if let Some(output) = staged_output {
                let _ = mark_deleted(&output);
            }
            let mut rollback_error = None;
            if cached && let Some(filename) = inserted_filename {
                if let Some(previous) = previous_entry {
                    self.loaded_mut().entries.insert(filename, previous);
                } else {
                    let _ = self.loaded_mut().entries.remove(&filename);
                }
                if let Err(index_error) = self.write_index_locked(write_backup) {
                    rollback_error = Some(index_error);
                }
            }
            if rollback_error.is_none()
                && let Some(thumb) = created_thumbnail
            {
                let _ = mark_deleted(&thumb);
            }
            if let Some(index_error) = rollback_error {
                return Err(format!(
                    "{error}; additionally failed to roll back library index: {index_error}"
                )
                .into());
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn remove_saved_media(&mut self) -> Result<()> {
        if !self.root.try_exists()? {
            return Ok(());
        }
        if !plain_directory(&self.root)? {
            return Err("The configured library folder is not a regular directory.".into());
        }
        self.check_index()?;
        let mut errors = Vec::new();
        let mut changed = false;
        for MediaFile { file, .. } in self.media_files_with_errors(&mut errors)? {
            let name = file.rsplit('/').next().unwrap_or(&file);
            let entry = self.indexed_entry(&file);
            let original_backup = file.starts_with("trim/")
                && name
                    .strip_prefix("Original-")
                    .is_some_and(|suffix| generated_flat_name(&format!("Trim-{suffix}")));
            if entry.is_none() && !generated_flat_name(name) && !original_backup {
                continue;
            }
            let result = (|| -> Result<()> {
                let (_, handle) = self.open_media(&file, true)?;
                if let Some(entry) = entry {
                    Self::verify_entry(entry, &handle)?;
                }
                mark_deleted(&handle)?;
                Ok(())
            })();
            match result {
                Ok(()) if entry.is_some() => {
                    self.forget(&file);
                    changed = true;
                }
                Ok(()) => {}
                Err(error) => errors.push(format!("{file}: {error}")),
            }
        }
        if changed {
            self.write()?;
        }
        if !errors.is_empty() {
            return Err(errors.join("\n").into());
        }
        Ok(())
    }
}

pub(super) fn copy_new_file(
    source_dir: &fs::File,
    source_name: &str,
    dest_dir: &fs::File,
    dest_name: &str,
) -> std::io::Result<Option<fs::File>> {
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES,
    };

    let source_dir_final =
        final_path_of(source_dir).map_err(|error| std::io::Error::other(error.to_string()))?;
    let dest_dir_final =
        final_path_of(dest_dir).map_err(|error| std::io::Error::other(error.to_string()))?;

    let mut input = open_file_in(
        source_dir,
        source_name,
        FILE_GENERIC_READ.0,
        FILE_SHARE_READ.0,
    )?;
    let info = input.metadata()?;
    let input_final =
        final_path_of(&input).map_err(|error| std::io::Error::other(error.to_string()))?;
    if !info.is_file()
        || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || Path::new(&input_final).parent() != Some(Path::new(&source_dir_final))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Source is not a regular file",
        ));
    }
    let mut output = match create_new_file_in(
        dest_dir,
        dest_name,
        FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES.0 | DELETE.0 | NT_SYNCHRONIZE,
        0,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
        Err(error) => return Err(error),
    };
    let copy_result = (|| -> std::io::Result<()> {
        let output_info = output.metadata()?;
        let output_final =
            final_path_of(&output).map_err(|error| std::io::Error::other(error.to_string()))?;
        if !output_info.is_file()
            || output_info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || Path::new(&output_final).parent() != Some(Path::new(&dest_dir_final))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Destination is not a regular file",
            ));
        }
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()
    })();
    if let Err(error) = copy_result {
        let _ = mark_deleted(&output);
        return Err(error);
    }
    Ok(Some(output))
}

pub(super) fn copy_medal_clip(
    source_relative: &Path,
    source_root_dir: &fs::File,
    dest_folder_final: &Path,
    dest_folder_handle: &fs::File,
    library: &Library,
    max_gb: Option<u32>,
) -> Result<bool> {
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES,
    };

    let source_root_id = handle_identity(source_root_dir);
    let source_root_final = final_path_of(source_root_dir)?;
    let source_parent_rel = source_relative.parent().unwrap_or_else(|| Path::new(""));
    let source_leaf = source_relative
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("Medal clip has no filename")?;
    let (source_parent_final, source_parent_dir) =
        open_plain_subpath(source_root_dir, &source_root_final, source_parent_rel)?
            .ok_or("The Medal clip is not a regular file inside the Medal folder.")?;
    let mut input = open_file_in(
        &source_parent_dir,
        source_leaf,
        FILE_GENERIC_READ.0,
        FILE_SHARE_READ.0,
    )?;
    let info = input.metadata()?;
    let input_final = final_path_of(&input)?;
    if !info.is_file()
        || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
        || Path::new(&input_final).parent() != Some(source_parent_final.as_path())
        || final_path_of(&source_parent_dir)? != source_parent_final.as_os_str()
        || final_path_of(source_root_dir)? != source_root_final
        || source_root_id.is_none()
        || handle_identity(source_root_dir) != source_root_id
    {
        return Err("The Medal clip is not a regular file inside the Medal folder.".into());
    }
    let stem = source_relative
        .file_stem()
        .ok_or("Medal clip has no filename")?
        .to_string_lossy();
    let stem: String = stem.trim_start_matches('.').chars().take(100).collect();
    let stem = format!("Medal-{stem}");
    let mut index = 1;
    let target_leaf = loop {
        let name = if index == 1 {
            format!("{stem}.mp4")
        } else {
            format!("{stem}-{index}.mp4")
        };
        let path = dest_folder_final.join(&name);
        match fs::symlink_metadata(&path) {
            Ok(existing)
                if existing.is_file()
                    && existing.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                    && existing.len() == info.len()
                    && existing.last_write_time() == info.last_write_time() =>
            {
                return Ok(false);
            }
            Ok(_) => index += 1,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break name,
            Err(error) => return Err(error.into()),
        }
    };
    if let Some(remaining) = library.storage_remaining(max_gb)?
        && info.len() > remaining
    {
        return Err(StorageLimit(info.len() - remaining).into());
    }
    let temp_leaf = unique_path(Path::new(""), ".nexory-import", "tmp")
        .to_string_lossy()
        .into_owned();
    let mut output = create_new_file_in(
        dest_folder_handle,
        &temp_leaf,
        FILE_GENERIC_WRITE.0 | FILE_READ_ATTRIBUTES.0 | DELETE.0,
        0,
    )?;
    let result = (|| -> Result<()> {
        let output_info = output.metadata()?;
        let output_final = final_path_of(&output)?;
        if !output_info.is_file()
            || output_info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || Path::new(&output_final).parent() != Some(dest_folder_final)
            || final_path_of(dest_folder_handle)? != dest_folder_final.as_os_str()
        {
            return Err("The destination folder changed during import.".into());
        }
        std::io::copy(&mut input, &mut output)?;
        output.set_times(fs::FileTimes::new().set_modified(info.modified()?))?;
        output.sync_all()?;
        library.storage_commit(max_gb, info.len(), || {
            rename_handle_into(&output, dest_folder_handle, &target_leaf)?;
            Ok(())
        })
    })();
    if result.is_err() {
        let _ = mark_deleted(&output);
    }
    result.map(|()| true)
}
