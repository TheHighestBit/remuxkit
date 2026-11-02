use std::cmp::Reverse;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;

use memchr::memmem;

use super::super::Error;
use super::super::chain::{CuedClusters, walk_chain};
use super::super::ebml::{Header, all_ones};
use super::super::id::{self, Id};
use super::super::layout::{Layout, passed_over};
use super::moved_elements::{Placing, Target};
use super::refused;
use super::rooms::meets_chain;
use super::seek_head_plan::{new_seek_head, new_seek_head_length};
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

/// Lays out the elements no room took past the end of the Segment at
/// `append_at`. With `new_seek_head`, the entries a new SeekHead keeps, the
/// new SeekHead follows the elements that stay there and lists every
/// element. The elements bound for the front go last, Info and Tracks at
/// the very end, so that a second pass can cut them off again
pub(super) fn append_moved(
    placing: &mut Placing,
    append_at: u64,
    segment_data: u64,
    new_seek_head_entries: Option<Vec<(Id, u64)>>,
) {
    let mut appended = std::mem::take(&mut placing.appended);
    // the smaller an element, the likelier it finds room, so it goes later
    appended.sort_by_key(|moved| {
        let front = moved.target == Target::Front;
        (
            moved.is_bound_for_front(),
            front,
            Reverse(moved.element.length()),
        )
    });
    let staying = appended.iter().filter(|m| !m.is_bound_for_front()).count();
    let bound_for_front = appended.split_off(staying);
    placing.end = append_at;
    for moved in appended {
        placing.append(moved);
    }

    let seek_head_at = placing.end;
    if let Some(entries) = &new_seek_head_entries {
        let count = entries.len() + placing.placed.len() + bound_for_front.len();
        placing.end += new_seek_head_length(count);
    }

    for moved in bound_for_front {
        placing.append(moved);
    }

    let Some(mut entries) = new_seek_head_entries else {
        return;
    };
    entries.extend((placing.placed.iter()).map(|(id, at)| (*id, at - segment_data)));
    placing.new_seek_head = Some(seek_head_at - segment_data);
    placing.free_space.push(Write {
        at: seek_head_at,
        pieces: new_seek_head(&entries).pieces(),
    });
}

/// Fails when bytes that are not an edit's leftovers follow the Segment of
/// known size, so an edit may not write past the Segment's end. Leftovers
/// are whole elements of the kinds an edit appends, one after another up to
/// the file's end, with no file, Segment or cluster start among their bytes
pub(super) fn may_write_past_segment<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    len: u64,
) -> Result<(), Error> {
    let foreign = || refused("bytes follow the Segment, where the edit would write".to_owned());
    let Some(end) = layout.segment.end().filter(|end| *end < len) else {
        return Ok(());
    };

    let mut leftovers = true;
    let walked = walk_chain(input, end, len, |_, element| {
        let id = element.header.id;
        let whole = element.end().is_some_and(|element_end| element_end <= len);
        leftovers &= whole && APPENDED_KINDS.contains(&id);
        match leftovers {
            true => Ok(ControlFlow::Continue(())),
            false => Ok(ControlFlow::Break(())),
        }
    });
    let reached = passed_over(walked.map(Some))?;
    if !leftovers || reached != Some(len) || holds_a_start(input, end, len)? {
        return Err(foreign());
    }

    Ok(())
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
