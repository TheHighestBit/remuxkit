use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::{self, BufRead, Cursor, Seek};
use std::path::{Path, PathBuf};

use iced::widget::image::Handle;
use remuxkit_core::probe::{Attachment, MediaInfo};

/// The thumbnail's height at the end of a row, in logical pixels.
/// width comes from the image itself
pub const THUMB: f32 = 28.0;

/// The longest side of the tooltip preview, in logical pixels
pub const PREVIEW: f32 = 320.0;

/// The decoder's budget for the pixels; an image needing more is refused
/// on its header, before anything is allocated
const MAX_ALLOC: u64 = 128 << 20;

/// The largest input attachment read as a cover
const MOST_ATTACHMENT_BYTES: u64 = 64 << 20;

/// Where a cover's bytes come from, and so what its rasters are cached by
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CoverKey {
    /// An input attachment, by its Matroska UID
    Uid(u64),
    /// An MP4 input's cover, by the file and its place there from 1. It has
    /// no UID
    Mp4Cover { source: PathBuf, place: u64 },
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
}

/// The key of an input attachment that shows as a cover: an image with a
/// UID in a Matroska file, or an MP4 file's cover. `source` is the input,
/// whose probe is `info`
pub fn key_for(info: &MediaInfo, source: &Path, a: &Attachment) -> Option<CoverKey> {
    if info.container.is_mp4() && a.is_image() {
        return Some(CoverKey::Mp4Cover {
            source: source.to_owned(),
            place: a.id,
        });
    }

    (info.container.is_matroska() && a.is_image())
        .then_some(a.uid?)
        .map(CoverKey::Uid)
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

/// Read the attachment `id` of the input `source`, whose probe is `info`,
/// and decode it off the UI thread; `None` when it is not a picture the
/// app can read. An MP4 file's attachments are its `covr` images
pub fn load_attached(
    info: &MediaInfo,
    source: PathBuf,
    id: u64,
) -> impl Future<Output = Option<Cover>> + use<> {
    let read: fn(&Path, u64, u64) -> io::Result<Vec<u8>> = match info.container.is_mp4() {
        true => remuxkit_core::cover::mp4_cover,
        false => remuxkit_core::cover::attached_file,
    };

    async move {
        let decoded = tokio::task::spawn_blocking(move || {
            let bytes = read(&source, id, MOST_ATTACHMENT_BYTES);
            picture(image::ImageReader::new(Cursor::new(bytes.ok()?)))
        });

        decoded.await.ok()?
    }
}

fn decode(path: &Path) -> Option<Cover> {
    picture(image::ImageReader::open(path).ok()?)
}

fn picture<R: BufRead + Seek>(reader: image::ImageReader<R>) -> Option<Cover> {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_ALLOC);

    let mut reader = reader.with_guessed_format().ok()?;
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

    fn container(format: &str) -> MediaInfo {
        MediaInfo {
            chapters: remuxkit_core::probe::SourceChapters::None,
            attachments: Vec::new(),
            container: remuxkit_core::probe::ContainerInfo {
                format: Some(format.to_owned()),
                ..Default::default()
            },
            tracks: Vec::new(),
        }
    }

    #[test]
    fn images_with_a_uid_in_a_matroska_file_and_mp4_covers_get_a_key() {
        let mkv = container("matroska,webm");
        let input = Path::new("in.mkv");
        assert_eq!(
            key_for(&mkv, input, &attachment("image/png", 861, Some(7))),
            Some(CoverKey::Uid(7))
        );
        let font = attachment("font/ttf", 15, Some(8));
        assert_eq!(key_for(&mkv, input, &font), None);
        let no_uid = attachment("image/jpeg", 861, None);
        assert_eq!(key_for(&mkv, input, &no_uid), None);

        // an MP4 cover has no UID. Its file and its place key it
        let mp4 = container("mov,mp4,m4a,3gp,3g2,mj2");
        let input = Path::new("in.mp4");
        let cover = Attachment {
            id: 2,
            ..attachment("image/jpeg", 861, None)
        };
        assert_eq!(
            key_for(&mp4, input, &cover),
            Some(CoverKey::Mp4Cover {
                source: input.to_owned(),
                place: 2
            })
        );

        let ts = container("mpegts");
        assert_eq!(key_for(&ts, input, &cover), None);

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
        assert_eq!(size(&small.thumb), (37, 56));

        // a large landscape is scaled to the preview's longest side
        let wide = decode(&write("wide.png", 2000, 1000)).unwrap();
        assert_eq!(size(&wide.preview), (640, 320));
        assert_eq!(wide.preview_size, (320.0, 160.0));
        assert_eq!(size(&wide.thumb), (56, 28));

        // a header promising more pixels than the budget is refused: the
        // PNG signature and IHDR chunk are all the decoder reads first
        let mut bomb = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bomb.extend(13u32.to_be_bytes());
        bomb.extend(b"IHDR");
        bomb.extend(16000u32.to_be_bytes());
        bomb.extend(16000u32.to_be_bytes());
        bomb.extend([8, 6, 0, 0, 0]);
        let huge = dir.path().join("huge.png");
        std::fs::write(&huge, bomb).unwrap();
        assert!(decode(&huge).is_none());

        let text = dir.path().join("notes.txt");
        std::fs::write(&text, b"not a picture").unwrap();
        assert!(decode(&text).is_none());
        assert!(decode(&dir.path().join("missing.png")).is_none());
    }
}
