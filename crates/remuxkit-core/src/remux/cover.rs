use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use imagesize::{ImageError, ImageType};

/// The stems players look for, as JPEG or PNG: `cover` for a portrait or
/// square image, `cover_land` for a landscape one
const RESERVED_STEMS: [&str; 4] = ["cover", "cover_land", "small_cover", "small_cover_land"];

/// The slot a reserved cover name fills: `cover` for `cover.jpg` and
/// `cover.png` alike, `cover_land` for the landscape pair
pub fn cover_slot(filename: &str) -> Option<&str> {
    let (stem, ext) = filename.rsplit_once('.')?;
    (RESERVED_STEMS.contains(&stem) && matches!(ext, "jpg" | "png")).then_some(stem)
}

/// Whether an attachment named `filename` shows as cover art
pub fn is_cover_name(filename: &str) -> bool {
    cover_slot(filename).is_some()
}

/// The MIME type a reserved cover name stands for.
pub fn cover_mime(filename: &str) -> Option<&'static str> {
    cover_slot(filename)?;
    match filename.rsplit_once('.')?.1 {
        "jpg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        _ => None,
    }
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
    let ext = match format {
        ImageType::Jpeg => "jpg",
        ImageType::Png => "png",
        _ => {
            return Err(CoverError::NotAnImage {
                path: path.to_owned(),
            });
        }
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

    /// A PNG signature and IHDR chunk: all a header read looks at
    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend(13u32.to_be_bytes());
        bytes.extend(b"IHDR");
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0]); // depth, colour type, compression, filter, interlace
        bytes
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
        let wide = write("wide.png", &png_bytes(300, 200));
        let tall = write("tall.png", &png_bytes(200, 300));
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
