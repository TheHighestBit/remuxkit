use std::io::{self, BufReader, Read, Seek, SeekFrom};

use super::Warning;
use super::clusters::MOST_HEADER_BYTES;
use crate::Error;
use crate::ebml::Header;
use crate::id::{self, Id};
use crate::layout::{Layout, Placed};
use crate::read::{seek_to, unknown_size};

/// The bytes read at a time while looking for a place to go on past damage
const RESYNC_CHUNK: usize = 1 << 16;

/// The elements of a Segment that a read goes on at past bytes that are no
/// element. ffmpeg's Matroska demuxer looks for the same eight
const GOES_ON_AT: [Id; 8] = [
    id::SEEK_HEAD,
    id::INFO,
    id::TRACKS,
    id::CHAPTERS,
    id::CLUSTER,
    id::CUES,
    id::ATTACHMENTS,
    id::TAGS,
];

/// Walks the Segment's children of `layout` from the start of its data to
/// its first Cluster, as `Layout::read` does, and mends what it can on the
/// way. Each mend and each stop short of a Cluster goes into `warnings`.
///
/// Bytes that are no element are passed over to the next element of the
/// Segment (`next_element_start`). An element of `GOES_ON_AT` that starts
/// where the Segment's stated size ends says that the size is damaged. The
/// layout then takes the Segment's size as unknown, and the walk goes on
/// to the file's end. A walk that ends short of the Segment's end without
/// a Cluster warns
pub(crate) fn walk_to_first_cluster_mending<R: Read + Seek>(
    layout: &mut Layout,
    input: &mut BufReader<R>,
    warnings: &mut Vec<Warning>,
) -> Result<(), Error> {
    let len = layout.len();
    let mut followed = Vec::new();
    let mut at = layout.segment.data_at();
    loop {
        if at >= layout.segment_end() {
            let damaged = layout.segment.header.size.is_some() && at < len;
            if damaged && goes_on_at_what_starts_at(input, at)? {
                let reason = "an element of the Segment lies behind the Segment's end";
                warnings.push(Warning::DamagedSize {
                    at,
                    reason: reason.to_owned(),
                });
                layout.segment.header.size = None;
                continue;
            }
            // the Segment's stated end lies past the file's
            if layout.segment.end().is_some_and(|end| end > len) {
                warnings.push(Warning::CutShort { at });
            }

            return Ok(());
        }

        seek_to(input, at)?;
        let header = match Header::read(input) {
            Ok(Some(header)) => header,
            Ok(None) => return Ok(()),
            Err(Error::Io(error)) => return Err(Error::Io(error)),
            // a header cut short by the file's end
            Err(_) if at.saturating_add(MOST_HEADER_BYTES) > len => {
                warnings.push(Warning::CutShort { at });
                return Ok(());
            }
            Err(error) => {
                let resumed_at = next_element_start(input, at + 1, len)?;
                warnings.push(Warning::Damaged {
                    at,
                    reason: error.to_string(),
                    resumed_at,
                });
                match resumed_at {
                    Some(next) => at = next,
                    None => return Ok(()),
                }
                continue;
            }
        };
        if header.id == id::CLUSTER {
            layout.first_cluster = Some(at);
            return Ok(());
        }

        let element = Placed { at, header };
        layout.note(element);
        if header.id == id::SEEK_HEAD {
            layout.follow_seek_head(input, at, &mut followed)?;
        }
        match element.end() {
            Some(end) if end <= len => at = end,
            Some(_) => {
                warnings.push(Warning::CutShort { at });
                return Ok(());
            }
            None => {
                warnings.push(Warning::Damaged {
                    at,
                    reason: unknown_size(header.id).to_string(),
                    resumed_at: None,
                });
                return Ok(());
            }
        }
    }
}

/// Whether a read goes on at an element `id` past bytes that are no
/// element, or past a Segment's size that ends ahead of it. A Void and a
/// CRC-32 are no such element. Each has an ID of one byte, which bytes that
/// are no element start with too often
pub(super) fn goes_on_at(id: Id) -> bool {
    GOES_ON_AT.contains(&id)
}

/// Whether an element of `GOES_ON_AT` starts at `at` on `input`, with a
/// header that reads
fn goes_on_at_what_starts_at<R: Read + Seek>(
    input: &mut BufReader<R>,
    at: u64,
) -> Result<bool, Error> {
    seek_to(input, at)?;
    match Header::read(input) {
        Ok(header) => Ok(header.is_some_and(|header| goes_on_at(header.id))),
        Err(Error::Io(error)) => Err(Error::Io(error)),
        Err(_) => Ok(false),
    }
}

/// The first place at `from` or after on `input` where a cluster starts
/// (`starts_cluster`)
pub(super) fn next_cluster_start<R: Read + Seek>(
    input: &mut R,
    from: u64,
) -> io::Result<Option<u64>> {
    next_start(input, from, &[id::CLUSTER], |bytes, _| {
        starts_cluster(bytes)
    })
}

/// The first place at `from` or after on `input` where an element of
/// `GOES_ON_AT` starts. A cluster starts as `starts_cluster` tells. Any
/// other element has a header that reads, and a known size that ends
/// within the `len` bytes of the file
fn next_element_start<R: Read + Seek>(
    input: &mut R,
    from: u64,
    len: u64,
) -> io::Result<Option<u64>> {
    next_start(input, from, &GOES_ON_AT, |bytes, at| {
        match Header::parse(bytes) {
            Ok(header) if header.id == id::CLUSTER => starts_cluster(bytes),
            Ok(header) => {
                let end = (header.size).and_then(|size| at.checked_add(header.len() as u64 + size));
                end.is_some_and(|end| end <= len)
            }
            Err(_) => false,
        }
    })
}

/// The first place at `from` or after on `input` where the ID of one of
/// `ids` lies, and `starts` takes the bytes from there and their place in
/// the file
fn next_start<R: Read + Seek>(
    input: &mut R,
    from: u64,
    ids: &[Id],
    starts: impl Fn(&[u8], u64) -> bool,
) -> io::Result<Option<u64>> {
    input.seek(SeekFrom::Start(from))?;
    let ids: Vec<[u8; 4]> = ids.iter().map(|id| id.to_be_bytes()).collect();
    // each ID of a Segment's child takes four bytes, the first of them
    // 0x1_
    let is_id = |bytes: &[u8]| bytes[0] & 0xF0 == 0x10 && ids.iter().any(|id| bytes == &id[..]);
    let mut window = Vec::with_capacity(2 * RESYNC_CHUNK);
    let mut window_at = from;
    loop {
        let read = (input.by_ref())
            .take(RESYNC_CHUNK as u64)
            .read_to_end(&mut window)?;
        let at_end = read == 0;

        let mut search = 0;
        while let Some(found) = window[search..].windows(4).position(is_id) {
            let candidate = search + found;
            // an element's header and its first child's need 2 * 12 bytes
            if window.len() - candidate < 2 * MOST_HEADER_BYTES as usize && !at_end {
                break;
            }

            let place = window_at + candidate as u64;
            if starts(&window[candidate..], place) {
                return Ok(Some(place));
            }

            search = candidate + 1;
        }

        if at_end {
            return Ok(None);
        }

        // keep what may hold the start of an element's header
        let kept = window.len().saturating_sub(2 * MOST_HEADER_BYTES as usize);
        window.drain(..kept);
        window_at += kept as u64;
    }
}

/// Whether `bytes` start with a Cluster's header and a Timestamp or a
/// CRC-32 header after it
fn starts_cluster(bytes: &[u8]) -> bool {
    let Ok(header) = Header::parse(bytes) else {
        return false;
    };
    let first_child = bytes
        .get(header.len()..)
        .and_then(|after| Header::parse(after).ok());

    header.id == id::CLUSTER
        && first_child.is_some_and(|child| matches!(child.id, id::TIMESTAMP | id::CRC_32))
}
