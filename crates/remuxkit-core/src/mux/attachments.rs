use std::fs::File;
use std::io::{self, Cursor, Read};
use std::sync::{Arc, Mutex};

use muxkit::{AddedAttachment, AttachedFile, Attachment, AttachmentData, Head, MatroskaFile};

use super::reading::Part;
use super::{Mux, MuxError};
use crate::backends::mkvmerge::font_media_type;
use crate::cover::attachment_media_type;
use crate::watched::Watched;

/// The bytes of an attached file's start that its media type is told by
const START_BYTES: u64 = 64;

/// The media type of a kept attachment whose own a FileMediaType cannot
/// hold
const UNTOLD_MEDIA_TYPE: &str = "application/octet-stream";

/// A file to attach, opened
struct Attached<'a> {
    added: &'a AddedAttachment,
    file: File,
    length: u64,
    /// The bytes the file starts with, which tell its media type
    start: Vec<u8>,
    /// The FileUID of the kept attachment the file is over again
    twin: Option<u64>,
}

/// Adds the attachments of `job` to `head`: the attached files, then the
/// kept ones of the input in its order. Returns the FileUIDs of the
/// input's attachments that the output holds a file under.
///
/// Two rules are mkvmerge's, which wrote these files before:
///
/// - a kept attachment's legacy font media type takes its current name
///   (`src/input/r_matroska.cpp:923`);
/// - a kept attachment that is an attached file over again is stored
///   once, as the attached file. It is one that has the attached file's
///   name, no description as that has none, and its bytes. mkvmerge goes
///   by the size and looks at no byte, and it takes the path it was given
///   for the attached file's name, so its rule holds for a file attached
///   by its bare name alone (`src/merge/mkvmerge.cpp:1764`,
///   `src/merge/output_control.cpp:386-394`). Here the file that is
///   stored takes the kept attachment's FileUID, so that a tag of the
///   attachment still names it, where mkvmerge draws a new one.
pub(super) fn attachments(
    job: &Mux,
    mut reader: Option<&mut MatroskaFile<Watched<'_, '_>>>,
    head: &mut Head,
    warnings: &mut Vec<String>,
) -> Result<Vec<u64>, MuxError> {
    let kept = |file: &&AttachedFile| job.kept_attachments.contains(&file.place);
    let of_input = reader.as_deref().map(MatroskaFile::attachments);
    let kept: Vec<AttachedFile> = (of_input.unwrap_or_default().iter())
        .filter(kept)
        // a probe lists no attachment without data
        .filter(|file| file.data.as_ref().is_some_and(|data| data.end > data.start))
        .cloned()
        .collect();
    let length_of = |file: &AttachedFile| file.data.as_ref().map_or(0, |d| d.end - d.start);
    let described =
        |file: &AttachedFile| file.description.as_deref().is_some_and(|d| !d.is_empty());

    let mut attached = Vec::with_capacity(job.attached.len());
    for added in &job.attached {
        let path = added.path.display();
        let named = |error: io::Error| io::Error::new(error.kind(), format!("{path}: {error}"));
        let mut file = File::open(&added.path).map_err(named)?;
        let length = file.metadata().map_err(named)?.len();
        // mkvmerge attaches no empty file, and a probe lists none
        if length == 0 {
            return Err(MuxError::Failed(format!("the file {path} is empty")));
        }
        let mut start = Vec::with_capacity(START_BYTES as usize);
        let read = (&mut file).take(START_BYTES).read_to_end(&mut start);
        read.map_err(named)?;

        // the kept attachment the file is over again, where no file
        // before it is that one
        let taken = |uid: Option<u64>| attached.iter().any(|a: &Attached| a.twin == uid);
        let alike = kept.iter().filter(|file| {
            let same_name = file.name.as_deref() == Some(added.name.as_str());
            same_name && length_of(file) == length && !described(file) && file.uid.is_some()
        });
        let mut twin = None;
        for file in alike.filter(|file| !taken(file.uid)) {
            let Some(reader) = reader.as_deref_mut() else {
                break;
            };
            let mut bytes = Vec::with_capacity(length as usize);
            reader.copy_attachment(file, &mut bytes)?;
            if std::fs::read(&added.path).map_err(named)? == bytes {
                twin = file.uid;
                break;
            }
        }
        attached.push(Attached {
            added,
            file,
            length,
            start,
            twin,
        });
    }

    let mut kept_files = Vec::new();
    let twins: Vec<u64> = attached.iter().filter_map(|a| a.twin).collect();
    for file in attached {
        let media_type = attachment_media_type(&file.added.path, &file.start);
        let uid = head.add_attachment(Attachment {
            name: file.added.name.clone(),
            media_type: media_type.to_owned(),
            description: None,
            uid: file.twin,
            data: AttachmentData::Stream {
                length: file.length,
                data: Box::new(Cursor::new(file.start).chain(file.file)),
            },
        })?;
        if file.twin == Some(uid) {
            kept_files.push(uid);
        }
    }

    let stored_already = |file: &&AttachedFile| file.uid.is_some_and(|uid| twins.contains(&uid));
    let mut rest = kept.iter().filter(|file| !stored_already(file)).peekable();
    if rest.peek().is_none() {
        return Ok(kept_files);
    }
    let source = Arc::new(Mutex::new(File::open(job.input())?));
    for file in rest {
        let Some(data) = file.data.clone() else {
            continue;
        };
        let name = file.name.clone().unwrap_or_default();
        let stated = file.media_type.as_deref().unwrap_or_default();
        let printable = stated.bytes().all(|byte| (0x20..=0x7E).contains(&byte));
        let media_type = match printable {
            true => font_media_type(stated),
            false => {
                warnings.push(format!(
                    "the attachment {name:?} has the media type {stated:?}, which no \
                     FileMediaType holds. It is written as {UNTOLD_MEDIA_TYPE}"
                ));
                UNTOLD_MEDIA_TYPE
            }
        };
        let part = Part {
            file: Arc::clone(&source),
            at: data.start,
            end: data.end,
        };
        let uid = head.add_attachment(Attachment {
            name,
            media_type: media_type.to_owned(),
            description: file.description.clone().filter(|d| !d.is_empty()),
            uid: file.uid,
            data: AttachmentData::Stream {
                length: data.end - data.start,
                data: Box::new(part),
            },
        })?;
        if file.uid == Some(uid) {
            kept_files.push(uid);
        }
    }

    Ok(kept_files)
}
