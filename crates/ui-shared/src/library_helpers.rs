//! Library helpers the media pages share: card titles, queued listing and image upload.

use std::io::BufReader;
use std::sync::{Arc, Mutex, PoisonError};

use gpui_kit::{App, ElementId, RenderImage, SharedString};
use image::imageops::FilterType;
use nexory_core::{Entry, Result};
use nexory_service::AppService;
use nexory_service::catalog_query::{LibraryCards, LibraryPage, generated_title};

use crate::t;

/// A namespaced element ID so repeated controls keep stable identity across reorders.
pub fn child_id(name: &'static str, key: impl Into<SharedString>) -> ElementId {
    ElementId::NamedChild(Arc::new(ElementId::Name(name.into())), key.into())
}

/// Localized names for generated `Clip`, `Recording`, `Trim`, `Screenshot` and `Snip` files, in
/// [`generated_title`] order.
const GENERATED_TITLES: [&str; 5] = [
    "untitled_clip",
    "recording",
    "trimmed_clip",
    "screenshot",
    "snip",
];

pub fn generated_titles(cx: &App) -> [String; 5] {
    GENERATED_TITLES.map(|key| t(cx, key))
}

/// The card title: the user's title, a localized generated name, or the file name.
pub fn title_of(entry: &Entry, cx: &App) -> String {
    if let Some(title) = entry.title.as_ref().filter(|title| !title.is_empty()) {
        return title.clone();
    }
    if let Some(ix) = generated_title(&entry.file) {
        return t(cx, GENERATED_TITLES[ix]);
    }
    let name = entry.file.rsplit('/').next().unwrap_or(&entry.file);
    name.rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .to_owned()
}

/// `list_library` allows one request at a time, so this process queues its own requests.
static LISTING: Mutex<()> = Mutex::new(());

/// One library page, waiting for any earlier request. Blocking.
pub fn list_library(service: &AppService, page: LibraryPage) -> Result<LibraryCards> {
    let _queue = LISTING.lock().unwrap_or_else(PoisonError::into_inner);
    service.list_library(page)
}

/// GPUI draws `RenderImage` frames as BGRA, so RGBA pixels swap red and blue first.
pub fn render_image(mut rgba: image::RgbaImage) -> Arc<RenderImage> {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]))
}

/// Wraps an existing tightly-packed BGRA pixel buffer in a GPUI `RenderImage` without copying.
pub fn bgra_render_image(width: u32, height: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let pixels = image::RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

/// Streams and decodes a library media image (or thumbnail) via `BufReader`, capping dimensions
/// to `max_size` so oversized captures do not bloat RAM or the GPU sprite atlas. Blocking.
pub fn decode_media_image(
    service: &AppService,
    generation: u64,
    file: &str,
    thumbnail: bool,
    (max_w, max_h): (u32, u32),
) -> Option<Arc<RenderImage>> {
    let source = service.open_media(generation, file, thumbnail)?;
    let decoded = image::ImageReader::new(BufReader::new(source))
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let rgba = if decoded.width() > max_w || decoded.height() > max_h {
        decoded
            .resize(max_w, max_h, FilterType::Triangle)
            .into_rgba8()
    } else {
        decoded.into_rgba8()
    };
    Some(render_image(rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_images_hold_bgra_pixels() {
        let red = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
        let image = render_image(red);
        assert_eq!(image.as_bytes(0), Some(&[0, 0, 255, 255][..]));
    }
}
