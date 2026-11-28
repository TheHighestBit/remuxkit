use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;

use memchr::memmem;

use super::super::Error;
use super::super::chain::{CuedClusters, walk_chain};
use super::super::ebml::{Header, all_ones};
use super::super::id::{self, Id};
use super::super::layout::{Layout, Placed, passed_over};
use super::refused;
use super::rooms::meets_chain;
use super::writes::{Piece, Write};

/// The kinds of the elements an edit writes past the end of a Segment
const APPENDED_KINDS: [Id; 8] = [
    id::SEEK_HEAD,
    id::INFO,
    id::TRACKS,
    id::TAGS,
    id::CHAPTERS,
    id::ATTACHMENTS,
    id::CUES,
    id::VOID,
];

/// What starts a file, a Segment or a cluster
const NEVER_APPENDED: [Id; 3] = [id::EBML, id::SEGMENT, id::CLUSTER];

/// The writes that go with elements appended past the Segment's end
#[derive(Debug, Default)]
pub(super) struct AppendingWrites {
    /// The real size of the last element, when it has an unknown size
    pub(super) last_sized: Option<Write>,
    /// The Segment's new size, when it has a size
    pub(super) segment_sized: Option<Write>,
}

/// Fails when bytes that are not an edit's leftovers follow the Segment of
/// known size, so an edit may not write past the Segment's end.
///
/// Leftovers are elements of the kinds an edit appends, one after another
/// up to the file's end. The last may run past the file's end, as a stop
/// inside its write leaves it, when `may_be_cut_short` allows it. No file,
/// Segment or cluster start lies among their bytes
pub(super) fn may_write_past_segment<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    len: u64,
) -> Result<(), Error> {
    let foreign = || refused("bytes follow the Segment, where the edit would write".to_owned());
    let Some(end) = layout.segment.end().filter(|end| *end < len) else {
        return Ok(());
    };

    let segment_size = end - layout.segment.data_at();
    let mut leftovers = true;
    let mut cut_short = false;
    let walked = walk_chain(input, end, len, |_, element| {
        let appended = APPENDED_KINDS.contains(&element.header.id);
        let Some(element_end) = element.end() else {
            leftovers = false;
            return Ok(ControlFlow::Break(()));
        };

        cut_short = element_end > len && may_be_cut_short(element, segment_size);
        leftovers &= appended && element_end <= len;
        match leftovers {
            true => Ok(ControlFlow::Continue(())),
            false => Ok(ControlFlow::Break(())),
        }
    });
    let reached = passed_over(walked.map(Some))?;
    let to_the_end = (leftovers && reached == Some(len)) || cut_short;
    if !to_the_end || holds_a_start(input, end, len)? {
        return Err(foreign());
    }

    Ok(())
}

/// Whether `element` may be the last of an edit's leftovers, cut short by a
/// stop inside its write. It is of a kind an edit appends with a four-byte
/// ID, so never a Void. Its size is no larger than `segment_size`, the
/// Segment's. An appended element is mostly a rewrite of one in the Segment.
/// A larger one cut short counts as foreign bytes, so a later edit refuses
fn may_be_cut_short(element: Placed, segment_size: u64) -> bool {
    let id = element.header.id;
    let four_byte_id = id != id::VOID && APPENDED_KINDS.contains(&id);

    four_byte_id && element.header.size.is_some_and(|size| size <= segment_size)
}

/// Whether the bytes from `from` to `to` hold the ID of an EBML header, a
/// Segment or a Cluster anywhere
fn holds_a_start<R: Read + Seek>(
    input: &mut BufReader<R>,
    from: u64,
    to: u64,
) -> Result<bool, Error> {
    const PART: usize = 1 << 20;
    let ids = NEVER_APPENDED.map(u32::to_be_bytes);
    input.seek(SeekFrom::Start(from))?;
    let mut bytes = vec![0; PART + 3];
    let mut kept = 0;
    let mut left = to - from;
    while left > 0 {
        let length = (PART as u64).min(left) as usize;
        input.read_exact(&mut bytes[kept..kept + length])?;
        let read = &bytes[..kept + length];
        if ids.iter().any(|id| memmem::find(read, id).is_some()) {
            return Ok(true);
        }

        // an ID may straddle two parts
        kept = read.len().min(3);
        let tail = read.len() - kept;
        bytes.copy_within(tail..tail + kept, 0);
        left -= length as u64;
    }

    Ok(false)
}

/// The writes that go with elements appended up to `end`. Fails when the
/// file ends inside the Segment, and when a size field is too short
pub(super) fn appending_writes<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    len: u64,
    end: u64,
    cued: Option<&CuedClusters>,
) -> Result<AppendingWrites, Error> {
    let segment = layout.segment;
    let Some(size) = segment.header.size else {
        return Ok(AppendingWrites {
            last_sized: last_element_sized(input, layout, len, cued)?,
            segment_sized: None,
        });
    };

    let segment_end = segment.data_at() + size;
    if segment_end > len {
        return Err(refused("the file ends inside its Segment".to_owned()));
    }

    let size = size + (end - segment_end);
    let resized = segment.header.resized(size);
    if resized.size_length != segment.header.size_length {
        let length = segment.header.size_length;
        return Err(refused(format!(
            "the Segment's size takes {length} bytes, too few for {size}"
        )));
    }

    let mut bytes = Vec::new();
    resized.write(&mut bytes);
    let segment_sized = Write {
        at: segment.at,
        pieces: vec![Piece::Bytes(bytes)],
    };

    Ok(AppendingWrites {
        last_sized: last_element_sized(input, layout, segment_end, cued)?,
        segment_sized: Some(segment_sized),
    })
}

/// The size field of the last top-level element before `end`, written with
/// its real size when it has none. `None` when its size is known.
///
/// The walk to it starts at the last cued Cluster. A listed element past
/// the first Cluster may start it further on, when it ends where a chain
/// goes on. Fails when an element runs past `end`, and when the field is
/// too short for the size
fn last_element_sized<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    end: u64,
    cued: Option<&CuedClusters>,
) -> Result<Option<Write>, Error> {
    let (Some(first_cluster), Some(cued)) = (layout.first_cluster, cued) else {
        return Ok(None);
    };

    let mut from = cued.last;
    for element in &layout.elements {
        let listed = element.at > first_cluster && layout.is_listed(*element);
        let Some(element_end) = element.end().filter(|_| listed) else {
            continue;
        };
        if meets_chain(input, cued, element_end, &[], end)? {
            from = from.max(element.at);
        }
    }

    let mut last = None;
    let reached = walk_chain(input, from, end, |_, element| {
        last = Some(element);
        Ok(ControlFlow::Continue(()))
    })?;
    if reached > end {
        return Err(refused(
            "the last element runs past the end of the file".to_owned(),
        ));
    }

    let Some(last) = last.filter(|last| last.header.size.is_none()) else {
        return Ok(None);
    };
    let size = end - last.data_at();
    if size >= all_ones(last.header.size_length) {
        let id = last.header.id;
        return Err(refused(format!(
            "the last element, {id:#x}, has an unknown size that its size field cannot replace"
        )));
    }

    let sized = Header {
        size: Some(size),
        ..last.header
    };
    let mut bytes = Vec::new();
    sized.write(&mut bytes);

    Ok(Some(Write {
        at: last.at,
        pieces: vec![Piece::Bytes(bytes)],
    }))
}
