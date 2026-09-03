use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};

use iced::widget::image::Handle;
use remuxkit_core::probe::Attachment;
use tempfile::TempDir;

/// The thumbnail's height at the end of a row, in logical pixels.
/// width comes from the image itself
pub const THUMB: f32 = 56.0;

/// The longest side of the tooltip preview, in logical pixels
pub const PREVIEW: f32 = 320.0;

/// Cap on the compressed size of an input cover before decoding
pub const SIZE_CAP: u64 = 10 << 20;

/// Decoding limits
const MAX_SIDE: u32 = 8192;
const MAX_ALLOC: u64 = 128 << 20;

/// Where a cover's bytes come from, and so what its rasters are cached by
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CoverKey {
    /// An input attachment, by its Matroska UID
    Uid(u64),
    /// An attached file
    File(PathBuf),
}

/// A cover's rasters, made at twice their display size for HiDPI screens
#[derive(Debug, Clone)]
pub struct Cover {
    pub thumb: Handle,
    pub preview: Handle,
    /// The preview's display size, in logical pixels
    pub preview_size: (f32, f32),
}

/// The covers loaded this session, one entry per source of bytes
#[derive(Debug, Default)]
pub struct Covers {
    /// Claimed keys, with their cover once it is decoded
    entries: HashMap<CoverKey, Option<Cover>>,
    /// Where input covers are extracted to for the lifetime of the app
    dir: Option<TempDir>,
}

impl Covers {
    /// Whether `key` still needs loading
    pub fn claim(&mut self, key: CoverKey) -> bool {
        match self.entries.entry(key) {
            Entry::Vacant(e) => {
                e.insert(None);
                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub fn insert(&mut self, key: CoverKey, cover: Option<Cover>) {
        self.entries.insert(key, cover);
    }

    pub fn get(&self, key: &CoverKey) -> Option<&Cover> {
        self.entries.get(key)?.as_ref()
    }

    /// The extraction directory, made on first use
    pub fn dir(&mut self) -> Option<&Path> {
        if self.dir.is_none() {
            self.dir = tempfile::Builder::new()
                .prefix("remuxkit-covers-")
                .tempdir()
                .ok();
        }

        self.dir.as_ref().map(TempDir::path)
    }
}

/// The key of an input attachment that shows as a cover
pub fn key_for(a: &Attachment) -> Option<CoverKey> {
    if !a.is_image() || a.size.is_some_and(|size| size > SIZE_CAP) {
        return None;
    }

    a.uid.map(CoverKey::Uid)
}

/// The key of an attached file that shows as a cover
pub fn attached_key(path: &Path, name: Option<&str>) -> Option<CoverKey> {
    name.map(|_| CoverKey::File(path.to_owned()))
}

/// Decode the image at `path` off the UI thread; `None` when it is not a
/// picture the app can read
pub async fn load(path: PathBuf) -> Option<Cover> {
    tokio::task::spawn_blocking(move || decode(&path))
        .await
        .ok()?
}

fn decode(path: &Path) -> Option<Cover> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);

    let mut reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    reader.limits(limits);
    let full = reader.decode().ok()?;

    let preview = fit(full, (PREVIEW * 2.0) as u32);
    let preview_size = (preview.width() as f32 / 2.0, preview.height() as f32 / 2.0);
    let thumb = fit(preview.clone(), (THUMB * 2.0) as u32);

    Some(Cover {
        thumb: handle(thumb),
        preview: handle(preview),
        preview_size,
    })
}

/// `img` within a `side` square
fn fit(img: image::DynamicImage, side: u32) -> image::DynamicImage {
    if img.width() <= side && img.height() <= side {
        img
    } else {
        img.thumbnail(side, side)
    }
}

fn handle(img: image::DynamicImage) -> Handle {
    let rgba = img.into_rgba8();
    let (width, height) = rgba.dimensions();

    Handle::from_rgba(width, height, rgba.into_raw())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attachment(mimetype: &str, size: u64, uid: Option<u64>) -> Attachment {
        Attachment {
            id: 1,
            filename: Some("x".to_owned()),
            mimetype: Some(mimetype.to_owned()),
            size: Some(size),
            description: None,
            uid,
        }
    }

    #[test]
    fn only_images_under_the_cap_with_a_uid_get_a_key() {
        assert_eq!(
            key_for(&attachment("image/png", 861, Some(7))),
            Some(CoverKey::Uid(7))
        );
        assert_eq!(key_for(&attachment("font/ttf", 15, Some(8))), None);
        assert_eq!(
            key_for(&attachment("image/jpeg", SIZE_CAP + 1, Some(9))),
            None
        );
        assert_eq!(key_for(&attachment("image/jpeg", 861, None)), None);

        let path = Path::new("art.png");
        assert_eq!(
            attached_key(path, Some("cover.png")),
            Some(CoverKey::File(path.to_owned()))
        );
        assert_eq!(attached_key(Path::new("a.ttf"), None), None);
    }

    #[test]
    fn a_key_is_claimed_once() {
        let mut covers = Covers::default();
        assert!(covers.claim(CoverKey::Uid(1)));
        assert!(!covers.claim(CoverKey::Uid(1)), "claimed while loading");
        assert!(covers.get(&CoverKey::Uid(1)).is_none());

        covers.insert(CoverKey::Uid(1), None);
        assert!(
            !covers.claim(CoverKey::Uid(1)),
            "a failed load is not retried"
        );
    }

    fn size(handle: &Handle) -> (u32, u32) {
        match handle {
            Handle::Rgba { width, height, .. } => (*width, *height),
            other => panic!("expected decoded pixels, got {other:?}"),
        }
    }

    #[test]
    fn covers_decode_to_bounded_rasters() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, width, height| {
            let path = dir.path().join(name);
            image::RgbaImage::from_pixel(width, height, image::Rgba([40, 200, 255, 255]))
                .save(&path)
                .unwrap();
            path
        };

        // a small portrait keeps its pixels, its thumb fits the box
        let small = decode(&write("small.png", 400, 600)).unwrap();
        assert_eq!(size(&small.preview), (400, 600), "never scaled up");
        assert_eq!(small.preview_size, (200.0, 300.0));
        assert_eq!(size(&small.thumb), (75, 112));

        // a large landscape is scaled to the preview's longest side
        let wide = decode(&write("wide.png", 2000, 1000)).unwrap();
        assert_eq!(size(&wide.preview), (640, 320));
        assert_eq!(wide.preview_size, (320.0, 160.0));
        assert_eq!(size(&wide.thumb), (112, 56));

        let text = dir.path().join("notes.txt");
        std::fs::write(&text, b"not a picture").unwrap();
        assert!(decode(&text).is_none());
        assert!(decode(&dir.path().join("missing.png")).is_none());
    }
}
