use std::io::{self, BufReader, Read, Seek, SeekFrom};

use super::Error;
use super::ebml::{Header, first_child, read_uint};
use super::id::{self, Id};

/// An element read whole past this size is taken for a damaged size
pub(super) const MAX_READ: u64 = 1 << 28;

/// Matroska's TimestampScale where Info gives none: a tick lasts a
/// millisecond
pub(super) const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;

/// Info's TimestampScale, nanoseconds per tick
pub(super) fn timestamp_scale(info: &[u8]) -> Result<u64, Error> {
    match first_child(info, id::TIMESTAMP_SCALE)? {
        Some(scale) => read_uint(scale.data),
        None => Ok(DEFAULT_TIMESTAMP_SCALE),
    }
}

/// Moves `input` to byte `at`. A place inside the buffer keeps what is read
/// ahead, where a seek from the start would drop it and read it again
pub(super) fn seek_to<R: Read + Seek>(input: &mut BufReader<R>, at: u64) -> io::Result<()> {
    let from = input.stream_position()?;
    match i64::try_from(i128::from(at) - i128::from(from)) {
        Ok(by) => input.seek_relative(by),
        Err(_) => input.seek(SeekFrom::Start(at)).map(drop),
    }
}

/// Reads past the element of `header`
pub(super) fn skip(input: &mut BufReader<impl Read + Seek>, header: Header) -> Result<(), Error> {
    let size = header.size.ok_or_else(|| unknown_size(header.id))?;
    let size = i64::try_from(size)
        .map_err(|_| Error::Format(format!("element {:#x} is too large", header.id)))?;
    input.seek_relative(size)?;

    Ok(())
}

/// The most a read reserves ahead of the bytes it has
const MOST_RESERVED: u64 = 1 << 20;

/// The data of `header`'s element, read whole
pub(super) fn read_data(input: &mut impl Read, header: Header) -> Result<Vec<u8>, Error> {
    read_data_into(input, header, Vec::new())
}

/// `read_data` into `data`, in place of what it held
pub(super) fn read_data_into(
    input: &mut impl Read,
    header: Header,
    mut data: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let size = header.size.ok_or_else(|| unknown_size(header.id))?;
    if size > MAX_READ {
        return Err(too_large(header.id, MAX_READ));
    }

    data.clear();
    // a size may claim more than the input holds, so the buffer grows past
    // this as the bytes come
    data.reserve_exact(size.min(MOST_RESERVED) as usize);
    input.take(size).read_to_end(&mut data)?;
    if (data.len() as u64) < size {
        return Err(cut_short(header.id));
    }
    Ok(data)
}

/// A Segment's children, and what starts a file or a Segment. Any of them
/// ends a cluster of unknown size
pub(super) fn ends_cluster(id: Id) -> bool {
    matches!(
        id,
        id::SEEK_HEAD
            | id::INFO
            | id::TRACKS
            | id::CHAPTERS
            | id::CLUSTER
            | id::CUES
            | id::ATTACHMENTS
            | id::TAGS
            | id::EBML
            | id::SEGMENT
    )
}

/// Whether an element `id` may be a child of a Segment
pub(super) fn segment_child(id: Id) -> bool {
    matches!(
        id,
        id::SEEK_HEAD
            | id::INFO
            | id::TRACKS
            | id::CHAPTERS
            | id::CLUSTER
            | id::CUES
            | id::ATTACHMENTS
            | id::TAGS
            | id::VOID
            | id::CRC_32
    )
}

/// Where an element of unknown size ends. Its data starts at `at`. It ends
/// at the first child that cannot be its own, or at `end`
pub(super) fn end_of_unknown_size<R: Read + Seek>(
    input: &mut BufReader<R>,
    mut at: u64,
    end: u64,
) -> Result<u64, Error> {
    seek_to(input, at)?;
    while at < end {
        let Some(header) = Header::read(input)? else {
            return Ok(end);
        };
        if ends_cluster(header.id) {
            return Ok(at);
        }

        let size = header.size.ok_or_else(|| {
            Error::Format(format!(
                "element {:#x} of unknown size lies in another",
                header.id
            ))
        })?;
        at += header.len() as u64 + size;
        // a seek that stays in the buffer keeps what is read ahead
        match i64::try_from(size) {
            Ok(size) => input.seek_relative(size)?,
            Err(_) => drop(input.seek(SeekFrom::Start(at))?),
        }
    }

    Ok(end)
}

/// The failure of a read that needs the size of element `id`, which is
/// unknown
pub(super) fn unknown_size(id: Id) -> Error {
    Error::Format(format!("element {id:#x} has an unknown size"))
}

pub(super) fn cut_short(id: Id) -> Error {
    Error::Format(format!("the file ends inside element {id:#x}"))
}

/// Why an element `id` is not read: it is larger than `most` bytes
pub(super) fn too_large(id: Id, most: u64) -> Error {
    Error::Format(format!(
        "element {id:#x} is larger than {most} bytes, likely a damaged size"
    ))
}
