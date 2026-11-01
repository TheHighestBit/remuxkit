use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};

use super::ExtractError;
use crate::matroska::Error;
use crate::matroska::copy::unknown_size;
use crate::matroska::id;
use crate::matroska::identify::read_children;
use crate::matroska::layout::{Layout, Placed};

/// The FileData of each AttachedFile, by its place from 1. The places count
/// over the Attachments in the order the read finds them. An AttachedFile
/// without a FileData has `None`
pub(super) fn file_data<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
) -> Result<Vec<Option<Placed>>, Error> {
    let mut found = Vec::new();
    for attachments in layout.all_as_found(id::ATTACHMENTS) {
        for file in read_children(input, attachments)? {
            if file.header.id != id::ATTACHED_FILE {
                continue;
            }

            let fields = read_children(input, file)?;
            found.push(fields.into_iter().find(|f| f.header.id == id::FILE_DATA));
        }
    }

    Ok(found)
}

/// The FileData of the attachment at `place`, from 1, among `file_data`.
/// Fails when the file has none there
pub(super) fn find(file_data: &[Option<Placed>], place: u64) -> Result<Placed, ExtractError> {
    let index = place
        .checked_sub(1)
        .and_then(|index| usize::try_from(index).ok());
    let found = index.and_then(|index| file_data.get(index).copied().flatten());

    found.ok_or_else(|| ExtractError::Attachment {
        place,
        reason: "is not in the file".to_owned(),
    })
}

/// Copies the data of `file_data`, a FileData, from `input` into `out`.
/// Fails when the file ends inside it
pub(super) fn copy_file_data<R: Read + Seek>(
    input: &mut BufReader<R>,
    file_data: Placed,
    out: &mut impl Write,
) -> Result<(), Error> {
    let size = (file_data.header.size).ok_or_else(|| unknown_size(file_data.header.id))?;
    input.seek(SeekFrom::Start(file_data.data_at()))?;
    let copied = io::copy(&mut input.by_ref().take(size), out)?;
    if copied < size {
        return Err(Error::Format(
            "the file ends inside an attachment".to_owned(),
        ));
    }

    Ok(())
}
