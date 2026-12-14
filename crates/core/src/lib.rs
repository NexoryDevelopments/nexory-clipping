mod config;
mod library;
mod raw_hotkeys;
mod shell;

pub use config::{AudioMode, BufferMode, Config, Encoder, ImageType, ReplayShortcut, data_dir};
pub use library::{
    Entry, FileRevision, Kind, Library, PreviewTarget, STORAGE_LIMIT_REACHED, Saved, StorageLimit,
    media_path, open_library_preview, relative_name, thumbnail,
};
pub use raw_hotkeys::PrintScreenCapture;
pub use shell::{
    Action, Hotkeys, copy_file, copy_image, copy_text, is_current_layout_oem_key, set_startup,
    startup_enabled,
};

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::core::HSTRING;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

static FILE_ID: AtomicU64 = AtomicU64::new(0);

pub fn unique_path(root: &Path, label: &str, extension: &str) -> PathBuf {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let serial = FILE_ID.fetch_add(1, Ordering::Relaxed);
    root.join(format!("{label}-{time}-{serial}.{extension}"))
}

pub fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    atomic_publish(path, contents, true)
}

pub fn atomic_create(path: &Path, contents: &[u8]) -> Result<()> {
    atomic_publish(path, contents, false)
}

fn atomic_publish(path: &Path, contents: &[u8], replace: bool) -> Result<()> {
    atomic_output(path, replace, |file| Ok(file.write_all(contents)?))
}

pub fn download_file(source: &mut fs::File, path: &Path) -> Result<()> {
    let replace = match fs::File::open(path) {
        Ok(target) => {
            let source_id =
                library::handle_identity(source).ok_or("Cannot identify download source")?;
            let target_id =
                library::handle_identity(&target).ok_or("Cannot identify download destination")?;
            if source_id == target_id {
                return Ok(());
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    atomic_output(path, replace, |target| {
        std::io::copy(source, target)?;
        Ok(())
    })
}

fn atomic_output(
    path: &Path,
    replace: bool,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    let temp = unique_path(
        path.parent().ok_or("Missing output folder")?,
        ".nexory",
        "tmp",
    );
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    let result = (|| -> Result<()> {
        let mut file = file;
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        unsafe {
            MoveFileExW(
                &HSTRING::from(temp.as_os_str()),
                &HSTRING::from(path.as_os_str()),
                if replace {
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
                } else {
                    MOVEFILE_WRITE_THROUGH
                },
            )?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_download_preserves_existing_file_and_hard_link() {
        let folder = unique_path(&std::env::temp_dir(), "nexory-download-test", "dir");
        fs::create_dir(&folder).unwrap();
        let source = folder.join("source.mp4");
        let alias = folder.join("alias.mp4");
        let target = folder.join("target.mp4");
        fs::write(&source, b"source data").unwrap();
        fs::hard_link(&source, &alias).unwrap();
        fs::write(&target, b"old data").unwrap();
        let result = atomic_output(&target, true, |output| {
            output.write_all(b"truncated copy")?;
            Err("injected disk error".into())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old data");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 3);
        let mut input = fs::File::open(&source).unwrap();
        download_file(&mut input, &alias).unwrap();
        assert_eq!(
            library::handle_identity(&input),
            library::handle_identity(&fs::File::open(&alias).unwrap())
        );
        download_file(&mut input, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"source data");
        drop(input);
        fs::remove_dir_all(folder).unwrap();
    }
}
