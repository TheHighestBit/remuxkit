use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use imagesize::{ImageError, ImageType};

use crate::matroska::extract::{self, ExtractError};

/// The stems players look for, as JPEG or PNG: `cover` for a portrait or
/// square image, `cover_land` for a landscape one
const RESERVED_STEMS: [&str; 4] = ["cover", "cover_land", "small_cover", "small_cover_land"];

/// The picture formats a cover takes, each with its extension and its MIME
/// type
const PICTURES: [(ImageType, &str, &str); 2] = [
    (ImageType::Jpeg, "jpg", "image/jpeg"),
    (ImageType::Png, "png", "image/png"),
];

/// The slot a reserved cover name fills: `cover` for `cover.jpg` and
/// `cover.png` alike, `cover_land` for the landscape pair
pub fn cover_slot(filename: &str) -> Option<&str> {
    let (stem, ext) = filename.rsplit_once('.')?;
    let picture = PICTURES.iter().any(|(_, picture, _)| *picture == ext);
    (RESERVED_STEMS.contains(&stem) && picture).then_some(stem)
}

/// Whether an attachment named `filename` shows as cover art
pub fn is_cover_name(filename: &str) -> bool {
    cover_slot(filename).is_some()
}

/// The MIME type a reserved cover name stands for.
pub fn cover_mime(filename: &str) -> Option<&'static str> {
    cover_slot(filename)?;
    let ext = filename.rsplit_once('.')?.1;
    let picture = PICTURES.iter().find(|(_, picture, _)| *picture == ext);
    picture.map(|(.., mime)| *mime)
}

/// The bytes of the attachment `id`, its place from 1, of the Matroska file
/// `source`. Fails for one of more than `most` bytes
pub fn attached_file(source: &Path, id: u64, most: u64) -> io::Result<Vec<u8>> {
    extract::read_attachment(source, id, most).map_err(io_error)
}

/// The bytes of the cover `id`, its place from 1, of the MP4 file `source`:
/// its `covr` image. Fails for one of more than `most` bytes
pub fn mp4_cover(source: &Path, id: u64, most: u64) -> io::Result<Vec<u8>> {
    extract::read_mp4_cover(source, id, most).map_err(io_error)
}

fn io_error(error: ExtractError) -> io::Error {
    match error {
        ExtractError::Io(error) => error,
        other => io::Error::other(other.to_string()),
    }
}

/// The FileMediaType of a file attached from `path`. A JPEG or a PNG is told
/// by `start`, the start of its bytes. A font or an XML file is told by its
/// extension, as mkvmerge names them. Any other file takes the first type
/// its extension has
pub(crate) fn attachment_media_type(path: &Path, start: &[u8]) -> &'static str {
    if let Some(mime) = picture_mime(start) {
        return mime;
    }

    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    match extension.as_deref() {
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("ttc") => "font/collection",
        Some("xml") => "application/xml",
        _ => mime_guess::from_path(path)
            .first_raw()
            .unwrap_or("application/octet-stream"),
    }
}

/// The MIME type of the JPEG or the PNG that `bytes` start. `None` for
/// anything else
pub fn picture_mime(bytes: &[u8]) -> Option<&'static str> {
    let format = imagesize::image_type(bytes).ok()?;
    let picture = PICTURES.iter().find(|(picture, ..)| *picture == format);
    picture.map(|(.., mime)| *mime)
}

#[derive(Debug, thiserror::Error)]
pub enum CoverError {
    #[error("Failed to read `{}`", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("`{}` is not a JPEG or PNG", path.display())]
    NotAnImage { path: PathBuf },
}

impl CoverError {
    fn from_imagesize(path: &Path, e: ImageError) -> CoverError {
        let path = path.to_owned();
        match e {
            // a file shorter than the header probe is no image either
            ImageError::IoError(source) if source.kind() != io::ErrorKind::UnexpectedEof => {
                CoverError::Read { path, source }
            }
            ImageError::IoError(_) | ImageError::NotSupported | ImageError::CorruptedImage => {
                CoverError::NotAnImage { path }
            }
        }
    }
}

/// The reserved name for the image at `path`: `cover.*` for portrait and
/// square, `cover_land.*` for landscape, the extension by the format found
/// in the file rather than its name.
pub fn cover_name(path: &Path) -> Result<String, CoverError> {
    let file = File::open(path).map_err(|source| CoverError::Read {
        path: path.to_owned(),
        source,
    })?;
    let mut reader = BufReader::new(file);
    let fail = |e| CoverError::from_imagesize(path, e);

    let format = imagesize::reader_type(&mut reader).map_err(fail)?;
    let picture = PICTURES.iter().find(|(picture, ..)| *picture == format);
    let Some((_, ext, _)) = picture else {
        return Err(CoverError::NotAnImage {
            path: path.to_owned(),
        });
    };

    let size = format.reader_size(&mut reader).map_err(fail)?;
    let stem = if size.width > size.height {
        "cover_land"
    } else {
        "cover"
    };

    Ok(format!("{stem}.{ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::png_header;

    #[test]
    fn a_picture_is_told_by_its_bytes_and_other_files_by_their_extension() {
        let jpeg = b"\xFF\xD8\xFF\xE0\0\x10JFIF\0\x01";
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01";
        let cases: [(&str, &[u8], &str); 10] = [
            ("cover.bin", jpeg, "image/jpeg"),
            ("cover.jpg", png, "image/png"),
            ("font.ttf", b"\0\x01\0\0", "font/ttf"),
            ("FONTS.TTC", b"ttcf", "font/collection"),
            ("font.otf", b"OTTO", "font/otf"),
            ("meta.xml", b"<a/>", "application/xml"),
            ("notes.txt", b"notes", "text/plain"),
            ("forced.srt", b"1", "application/x-subrip"),
            ("photo.webp", b"RIFF", "image/webp"),
            ("blob", b"blob", "application/octet-stream"),
        ];
        for (name, bytes, expected) in cases {
            assert_eq!(
                attachment_media_type(Path::new(name), bytes),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn cover_name_reads_the_file() {
        let dir = std::env::temp_dir().join("remuxkit-cover-name");
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let wide = write("wide.png", &png_header(300, 200));
        let tall = write("tall.png", &png_header(200, 300));
        let gif = write("anim.gif", b"GIF89a\x01\x00\x01\x00\x00\x00\x00");
        let text = write("notes.txt", b"not an image");
        let short = write("tiny.txt", b"hi");

        assert_eq!(cover_name(&wide).unwrap(), "cover_land.png");
        assert_eq!(cover_name(&tall).unwrap(), "cover.png");
        for other in [&gif, &text, &short] {
            assert!(
                matches!(cover_name(other), Err(CoverError::NotAnImage { path }) if &path == other),
                "{other:?}"
            );
        }
        assert!(matches!(
            cover_name(&dir.join("missing.jpg")),
            Err(CoverError::Read { .. })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reserved_names_are_exact() {
        for name in [
            "cover.jpg",
            "cover.png",
            "cover_land.jpg",
            "small_cover.png",
            "small_cover_land.jpg",
        ] {
            assert!(is_cover_name(name), "{name}");
        }
        for name in [
            "Cover.jpg",
            "cover.jpeg",
            "cover.JPG",
            "poster.png",
            "cover",
            "front_cover.jpg",
        ] {
            assert!(!is_cover_name(name), "{name}");
            assert_eq!(cover_slot(name), None);
            assert_eq!(cover_mime(name), None);
        }

        assert_eq!(cover_slot("cover.jpg"), Some("cover"));
        assert_eq!(
            cover_slot("cover.png"),
            Some("cover"),
            "one slot, two formats"
        );
        assert_eq!(cover_slot("cover_land.png"), Some("cover_land"));
        assert_eq!(cover_mime("cover.jpg"), Some("image/jpeg"));
        assert_eq!(cover_mime("cover_land.png"), Some("image/png"));
    }
}
