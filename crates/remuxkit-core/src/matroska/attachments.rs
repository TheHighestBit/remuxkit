use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::Error;
use super::ebml::{Header, children, uint_child, write_element, write_master, write_uint};
use super::id;
use crate::cover::picture_mime;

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

/// The FileUID of an AttachedFile element. `None` when it has none
fn file_uid(attached_file: &[u8]) -> Result<Option<u64>, Error> {
    let header = Header::parse(attached_file)?;
    let fields = children(&attached_file[header.len()..])?;

    uint_child(&fields, id::FILE_UID)
}

/// The AttachedFile elements of an Attachments element's `data`
pub(super) fn attached_files(data: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
    let files = children(data)?.into_iter();
    let files = files.filter(|c| c.header.id == id::ATTACHED_FILE);

    Ok(files.map(|file| file.bytes.to_vec()).collect())
}

/// The Attachments element of `edits`. `source` holds the source's
/// AttachedFile elements. `None` when no attachment is left
pub(super) fn attachments_element(
    edits: &AttachmentEdits,
    source: &[Vec<u8>],
    with_crc: bool,
) -> Result<Option<Vec<u8>>, Error> {
    let mut kept = Vec::new();
    for file in source {
        if file_uid(file)?.is_some_and(|uid| edits.kept.contains(&uid)) {
            kept.push(file);
        }
    }

    let mut uids: HashSet<u64> = edits.kept.iter().copied().collect();
    let mut data = Vec::new();
    for added in &edits.added {
        let bytes = fs::read(&added.path).map_err(|error| {
            let path = added.path.display();
            Error::Io(io::Error::new(error.kind(), format!("{path}: {error}")))
        })?;

        let uid = new_file_uid(&uids)?;
        uids.insert(uid);

        let mut file = Vec::new();
        write_element(&mut file, id::FILE_NAME, added.name.as_bytes());
        write_element(
            &mut file,
            id::FILE_MEDIA_TYPE,
            media_type(&added.path, &bytes).as_bytes(),
        );
        write_uint(&mut file, id::FILE_UID, uid);
        write_element(&mut file, id::FILE_DATA, &bytes);
        write_element(&mut data, id::ATTACHED_FILE, &file);
    }

    for file in kept {
        data.extend_from_slice(file);
    }

    if data.is_empty() {
        return Ok(None);
    }

    let mut element = Vec::new();
    write_master(
        &mut element,
        Header::new(id::ATTACHMENTS, 0),
        with_crc,
        &data,
    );
    Ok(Some(element))
}

/// The FileMediaType of a file attached from `path`. A JPEG or a PNG is told
/// by its bytes. A font or an XML file is told by its extension, as mkvmerge
/// names them. Any other file takes the first type its extension has
fn media_type(path: &Path, bytes: &[u8]) -> &'static str {
    if let Some(mime) = picture_mime(bytes) {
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
