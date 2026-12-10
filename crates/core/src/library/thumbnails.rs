use std::fs;
use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageFormat, RgbaImage};
use nexory_encode::thumbnail_rgba;

use crate::{Result, atomic_write, unique_path};

use super::*;

impl Library {
    pub fn thumbnails(&self) -> PathBuf {
        self.root.join(".nexory-cache").join("thumbnails")
    }
}

pub(super) fn copy_cloud_thumbnail_file(
    source_thumbs_dir: &fs::File,
    source_name: &str,
    dest_dir_final: &Path,
    dest_thumbs_dir: &fs::File,
    preferred_name: &str,
    created_thumbs: &mut Vec<fs::File>,
) -> Result<Option<String>> {
    match copy_new_file(
        source_thumbs_dir,
        source_name,
        dest_thumbs_dir,
        preferred_name,
    ) {
        Ok(Some(handle)) => {
            created_thumbs.push(handle);
            Ok(Some(preferred_name.to_owned()))
        }
        Ok(None) => {
            let fallback = unique_path(dest_dir_final, "media", "webp");
            let name = fallback
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("Invalid thumbnail path")?
                .to_owned();
            if let Some(handle) =
                copy_new_file(source_thumbs_dir, source_name, dest_thumbs_dir, &name)?
            {
                created_thumbs.push(handle);
                Ok(Some(name))
            } else {
                Ok(None)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn copy_cloud_thumbnail(
    source_root_dir: &fs::File,
    source_root_final: &std::ffi::OsStr,
    dest_root_dir: &fs::File,
    dest_root_final: &std::ffi::OsStr,
    src_thumb: Option<&str>,
    preferred_name: &str,
    created_thumbs: &mut Vec<fs::File>,
) -> Result<Option<String>> {
    let Some(src_thumb) = src_thumb.filter(|name| valid_thumbnail(name)) else {
        return Ok(None);
    };
    let Some((_, source_thumbs_dir)) = open_plain_subpath(
        source_root_dir,
        source_root_final,
        Path::new(".nexory-cache/thumbnails"),
    )?
    else {
        return Ok(None);
    };
    let (dest_thumbs_final, dest_thumbs_dir) = ensure_plain_folder_handle(
        dest_root_dir,
        dest_root_final,
        Path::new(".nexory-cache/thumbnails"),
    )?;
    copy_cloud_thumbnail_file(
        &source_thumbs_dir,
        src_thumb,
        &dest_thumbs_final,
        &dest_thumbs_dir,
        preferred_name,
        created_thumbs,
    )
}

pub(super) fn valid_thumbnail(name: &str) -> bool {
    !name.contains(['/', '\\', ':']) && name.ends_with(".webp")
}

pub(super) fn thumbnail_name(file: &str) -> String {
    if !file.contains('/') {
        return format!("{file}.webp");
    }
    let id = std::hash::BuildHasher::hash_one(
        &std::hash::BuildHasherDefault::<std::hash::DefaultHasher>::default(),
        file,
    );
    format!("media-{id:016x}.webp")
}

pub fn thumbnail(root: &Path, path: &Path, kind: Kind) -> Result<String> {
    let directory = ensure_folder(root, Path::new(".nexory-cache/thumbnails"))?;
    let name = thumbnail_name(&relative_name(root, path)?);
    let image = match kind {
        Kind::Clip => {
            let (width, height, bytes) = thumbnail_rgba(path, 320)?;
            DynamicImage::ImageRgba8(
                RgbaImage::from_raw(width, height, bytes).ok_or("Invalid thumbnail dimensions")?,
            )
        }
        Kind::Screenshot => image::open(path)?.thumbnail(320, 320),
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    image.write_to(&mut bytes, ImageFormat::WebP)?;
    atomic_write(&directory.join(&name), &bytes.into_inner())?;
    Ok(name)
}
