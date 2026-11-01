use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::Error;
use super::ebml::{Header, write_element, write_uint};
use super::id;
use crate::cover::picture_mime;

/// The bytes of a file's start that tell a picture's format
const PICTURE_HEAD: u64 = 64;

/// The bytes a stream moves at a time
const STREAM_PART: usize = 1 << 20;

/// What the copy makes of the attachments. The output holds them in one
/// Attachments element, after the Void that follows Tracks. The added files
/// come first. The kept ones follow in the source's order
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AttachmentEdits {
    /// The FileUIDs of the source's attachments the output keeps
    pub(crate) kept: Vec<u64>,
    pub(crate) added: Vec<AddedAttachment>,
}

/// A file attached to the output
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddedAttachment {
    pub(crate) path: PathBuf,
    /// The FileName the output stores
    pub(crate) name: String,
}

/// An added file, opened, with the bytes its AttachedFile holds ahead of
/// the file's own: the AttachedFile's header, FileName, FileMediaType,
/// FileUID and the header of FileData
#[derive(Debug)]
pub(super) struct AddedFile {
    pub(super) file: File,
    /// The file's length in bytes
    pub(super) length: u64,
    pub(super) head: Vec<u8>,
}

impl AddedFile {
    /// Opens `added`. Its FileUID is drawn anew while `taken` has it, and
    /// `taken` gains it
    pub(super) fn open(
        added: &AddedAttachment,
        taken: &mut HashSet<u64>,
    ) -> Result<AddedFile, Error> {
        let named = |error: io::Error| {
            let path = added.path.display();
            Error::Io(io::Error::new(error.kind(), format!("{path}: {error}")))
        };
        let mut file = File::open(&added.path).map_err(named)?;
        let length = file.metadata().map_err(named)?.len();
        let mut start = Vec::new();
        (&mut file)
            .take(PICTURE_HEAD)
            .read_to_end(&mut start)
            .map_err(named)?;
        file.seek(SeekFrom::Start(0)).map_err(named)?;

        let uid = new_file_uid(taken)?;
        taken.insert(uid);

        let mut fields = Vec::new();
        write_element(&mut fields, id::FILE_NAME, added.name.as_bytes());
        let media_type = media_type(&added.path, &start);
        write_element(&mut fields, id::FILE_MEDIA_TYPE, media_type.as_bytes());
        write_uint(&mut fields, id::FILE_UID, uid);
        Header::new(id::FILE_DATA, length).write(&mut fields);

        let mut head = Vec::new();
        Header::new(id::ATTACHED_FILE, fields.len() as u64 + length).write(&mut head);
        head.extend(fields);

        Ok(AddedFile { file, length, head })
    }

    /// The bytes the AttachedFile takes, its header included
    pub(super) fn element_length(&self) -> u64 {
        self.head.len() as u64 + self.length
    }
}

/// The FileMediaType of a file attached from `path`. A JPEG or a PNG is told
/// by `start`, the start of its bytes. A font or an XML file is told by its
/// extension, as mkvmerge names them. Any other file takes the first type
/// its extension has
fn media_type(path: &Path, start: &[u8]) -> &'static str {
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

/// Copies `length` bytes of `from` to `to`, `hasher` taking each part. A
/// source that ends first fails
pub(super) fn stream(
    from: &mut impl Read,
    to: &mut impl Write,
    length: u64,
    hasher: &mut crc32fast::Hasher,
) -> Result<(), Error> {
    let mut part = vec![0; STREAM_PART.min(length as usize)];
    let mut left = length;
    while left > 0 {
        let wanted = part.len().min(left as usize);
        let read = from.read(&mut part[..wanted])?;
        if read == 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "a file ends before the bytes read from it",
            )));
        }

        hasher.update(&part[..read]);
        to.write_all(&part[..read])?;
        left -= read as u64;
    }

    Ok(())
}

/// A FileUID no attachment in `taken` has, drawn at random
fn new_file_uid(taken: &HashSet<u64>) -> Result<u64, Error> {
    loop {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).map_err(io::Error::from)?;
        let uid = u64::from_be_bytes(bytes);
        // a FileUID is never 0
        if uid != 0 && !taken.contains(&uid) {
            return Ok(uid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert_eq!(media_type(Path::new(name), bytes), expected, "{name}");
        }
    }
}
