use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;

use super::super::Error;
use super::super::chain::{CuedClusters, walk_chain};
use super::super::ebml::{Header, all_ones, void_header, write_master};
use super::super::id::{self, Id};
use super::super::index::write_seek;
use super::super::layout::{Layout, Placed, read_placed};
use super::elements::{Changes, NewElement, Replacement};
use super::refused;
use super::rooms::{Fill, Room, meets_chain, rooms_for_moved_elements};
use super::seek_head_plan::{
    SeekHeadFate, SeekHeadPlan, assign_entries, claim_rooms_for_seek_heads,
    point_to_a_new_seek_head, seek_head_plans, seek_head_writes,
};
use super::writes::{CutBack, Piece, Plan, Step, Write, in_one_block};

/// The largest element an edit compares with its new bytes
const MOST_COMPARED_BYTES: u64 = 64 << 20;

/// What becomes of the replaced elements before any is placed
#[derive(Debug, Default)]
struct SortedReplacements {
    /// New values written over the old ones in their own bytes
    values: Vec<Write>,
    /// Elements written into free space
    moved: Vec<(Id, NewElement)>,
    /// The IDs whose entries leave the SeekHeads
    delisted: Vec<Id>,
    /// The spans that become Voids last
    old_spans: Vec<Placed>,
}

/// What the new bytes of a replaced element make of the old
enum ValueChange {
    Unchanged,
    /// The bytes that differ lie in one block. The write puts them over the
    /// old ones
    InPlace(Write),
    Moves,
}

/// The writes that put the moved elements into the file, and what they
/// make of it
#[derive(Debug, Default)]
pub(super) struct Placing {
    /// The writes of the elements into free space
    free_space: Vec<Write>,
    /// The writes of Void headers that show the elements in rooms
    shown: Vec<Write>,
    /// Each moved element's ID and where it starts in the file
    pub(super) placed: Vec<(Id, u64)>,
    /// Where the file ends after the appended elements
    end: u64,
    /// The new SeekHead's position in the Segment's data, when the first
    /// SeekHead points to one
    pub(super) new_seek_head: Option<u64>,
}

/// The writes that go with elements appended past the Segment's end
#[derive(Debug, Default)]
struct AppendingWrites {
    /// The real size of the last element, when it has an unknown size
    last_sized: Option<Write>,
    /// The Segment's new size, when it has a size
    segment_sized: Option<Write>,
}

/// The plan that writes `changes` into the file `layout` describes.
///
/// A new value that changes bytes of one block alone is written over the
/// old one. Each other element goes into a Void that holds it, else past
/// the end of the Segment. A Void header or the SeekHead before it then
/// shows the element. The Segment's size follows, then the SeekHeads that
/// list the element. Then the old spans become Voids
pub(super) fn plan<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    changes: Changes,
) -> Result<Plan, Error> {
    let len = input.seek(SeekFrom::End(0))?;
    let mut replaced = sort_replacements(input, changes.replacements)?;
    replaced.values.extend(changes.in_place);
    let cued = cued_clusters_of(input, layout)?;
    let mut rooms = rooms_for_moved_elements(input, layout, cued.as_ref())?;
    let mut seek_heads = seek_head_plans(input, layout, &rooms, len)?;

    let moved_ids: Vec<Id> = replaced.moved.iter().map(|(id, _)| *id).collect();
    if !assign_entries(&mut seek_heads, &replaced.delisted, &moved_ids)? {
        point_to_a_new_seek_head(&mut seek_heads)?;
    }

    claim_rooms_for_seek_heads(&seek_heads, &mut rooms);

    let segment_data = layout.segment.data_at();
    let append_at = layout.segment_end();
    let moved = std::mem::take(&mut replaced.moved);
    let mut placing = place_moved(&mut rooms, moved, append_at);
    if (seek_heads.first()).is_some_and(|plan| matches!(plan.fate, SeekHeadFate::Pointer)) {
        append_new_seek_head(&mut placing, &seek_heads, &replaced.delisted, segment_data);
    }

    let index = seek_head_writes(
        &seek_heads,
        &rooms,
        &placing,
        &replaced.delisted,
        &mut replaced.old_spans,
        segment_data,
    )?;
    let appended = placing.end > append_at;
    let mut appending = AppendingWrites::default();
    if appended {
        appending = appending_writes(input, layout, len, placing.end, cued.as_ref())?;
        replaced.values.extend(appending.last_sized.take());
    }

    Ok(phased_plan(
        replaced,
        placing,
        appending.segment_sized,
        index,
        appended.then_some(len),
    ))
}

/// The plan's writes in their phases, a sync after each.
///
/// The values go first. The elements go into free space, and the Void
/// headers then show the ones in rooms. The Segment's size follows, then
/// the SeekHeads, and the Voids over the old spans last. With
/// `appended_to`, the file's length before the edit, a failure before the
/// Segment's size cuts the file back
fn phased_plan(
    replaced: SortedReplacements,
    placing: Placing,
    segment_sized: Option<Write>,
    index: Vec<Write>,
    appended_to: Option<u64>,
) -> Plan {
    let voids = (replaced.old_spans.iter()).map(|old| Write {
        at: old.at,
        pieces: vec![Piece::Bytes(void_header_in_block(old.at, old.len()))],
    });
    let mut plan = Plan::default();
    plan.add_phase(replaced.values);
    plan.add_phase(placing.free_space);
    plan.add_phase(placing.shown);
    let unlisted_writes = plan.writes().count();
    // a phase of its own, so no SeekHead on the drive lists an element past
    // the Segment
    plan.add_phase(segment_sized.into_iter().collect());
    plan.add_phase(index);
    plan.add_phase(voids.collect());

    if let Some(length) = appended_to {
        plan.cut_back = Some(CutBack {
            length,
            unlisted_writes,
        });
        if placing.end < length {
            plan.steps.push(Step::Truncate(placing.end));
        }
    }

    plan
}

/// Each replacement as a change of values in place, or as an element to
/// move
fn sort_replacements<R: Read + Seek>(
    input: &mut BufReader<R>,
    replacements: Vec<Replacement>,
) -> Result<SortedReplacements, Error> {
    let mut sorted = SortedReplacements::default();
    for replacement in replacements {
        let Some(new) = replacement.new else {
            sorted.delisted.push(replacement.id);
            sorted.old_spans.extend(replacement.old);
            continue;
        };

        match value_change(input, &replacement.old, &new)? {
            ValueChange::Unchanged => {}
            ValueChange::InPlace(write) => sorted.values.push(write),
            ValueChange::Moves => {
                sorted.delisted.push(replacement.id);
                sorted.moved.push((replacement.id, new));
                sorted.old_spans.extend(replacement.old);
            }
        }
    }

    Ok(sorted)
}

/// What `new` makes of the one element `old` names. It moves when the two
/// differ in length, or in bytes of more than one block
fn value_change<R: Read + Seek>(
    input: &mut BufReader<R>,
    old: &[Placed],
    new: &NewElement,
) -> Result<ValueChange, Error> {
    let [old] = old else {
        return Ok(ValueChange::Moves);
    };
    let Some(new_bytes) = new.bytes().filter(|bytes| bytes.len() as u64 == old.len()) else {
        return Ok(ValueChange::Moves);
    };
    let Some(data) = read_placed(input, *old, MOST_COMPARED_BYTES)? else {
        return Ok(ValueChange::Moves);
    };

    let mut old_bytes = Vec::with_capacity(new_bytes.len());
    old.header.write(&mut old_bytes);
    old_bytes.extend(data);
    let differs = |n: &usize| old_bytes[*n] != new_bytes[*n];
    let Some(first) = (0..new_bytes.len()).find(differs) else {
        return Ok(ValueChange::Unchanged);
    };
    let last = (0..new_bytes.len()).rev().find(differs).unwrap_or(first);
    let at = old.at + first as u64;
    if !in_one_block(at, (last - first + 1) as u64) {
        return Ok(ValueChange::Moves);
    }

    Ok(ValueChange::InPlace(Write {
        at,
        pieces: vec![Piece::Bytes(new_bytes[first..=last].to_vec())],
    }))
}

/// What the listed Cues tell of the clusters. `None` for a file without a
/// Cluster
fn cued_clusters_of<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
) -> Result<Option<CuedClusters>, Error> {
    let Some(first_cluster) = layout.first_cluster else {
        return Ok(None);
    };

    let cues = layout.all(id::CUES).find(|cues| layout.is_listed(*cues));
    let segment_data = layout.segment.data_at();
    let end = layout.segment_end();

    CuedClusters::read(input, cues, segment_data, first_cluster, end).map(Some)
}

/// Appends a SeekHead with every entry of `seek_heads` but some. The
/// entries of `delisted`, the stale ones and those that name a SeekHead
/// stay out. Then come the entries of the moved elements
fn append_new_seek_head(
    placing: &mut Placing,
    seek_heads: &[SeekHeadPlan],
    delisted: &[Id],
    segment_data: u64,
) {
    let mut entries = Vec::new();
    for plan in seek_heads {
        for &(id, position) in &plan.read.entries {
            let left_out = id == id::SEEK_HEAD
                || delisted.contains(&id)
                || plan.stale.contains(&(id, position));
            if !left_out && !entries.contains(&(id, position)) {
                entries.push((id, position));
            }
        }
    }

    let placed = placing.placed.iter();
    entries.extend(placed.map(|(id, at)| (*id, at - segment_data)));
    let mut data = Vec::new();
    for (id, position) in entries {
        write_seek(&mut data, id, position);
    }

    let mut bytes = Vec::new();
    write_master(&mut bytes, Header::new(id::SEEK_HEAD, 0), false, &data);
    let length = bytes.len() as u64;
    placing.new_seek_head = Some(placing.end - segment_data);
    placing.free_space.push(Write {
        at: placing.end,
        pieces: vec![Piece::Bytes(bytes)],
    });
    placing.end += length;
}

/// The writes that put `moved` into the rooms, Info and Tracks first. Each
/// element goes into the first room that holds it with the elements put
/// there before. The rest go past the Segment's end at `append_at`
fn place_moved(rooms: &mut [Room], mut moved: Vec<(Id, NewElement)>, append_at: u64) -> Placing {
    moved.sort_by_key(|(id, _)| ![id::INFO, id::TRACKS].contains(id));
    let mut placing = Placing {
        end: append_at,
        ..Placing::default()
    };
    for (id, element) in moved {
        let room = (rooms.iter_mut()).find_map(|room| {
            let fill = room.fill_with(&element)?;
            Some((room, fill))
        });
        if let Some((room, fill)) = room {
            room.taken.push((id, element));
            room.fill = Some(fill);
            continue;
        }

        placing.free_space.push(Write {
            at: placing.end,
            pieces: element.pieces(),
        });
        placing.placed.push((id, placing.end));
        placing.end += element.length();
    }

    for room in rooms.iter() {
        if let Some(fill) = &room.fill {
            room_writes(room, fill, &mut placing);
        }
    }

    placing
}

/// Adds the writes of a room's elements to `placing`. One puts them into
/// the Void, and one at the Void's start shows them. A rewritten SeekHead
/// shows them in place of the second
fn room_writes(room: &Room, fill: &Fill, placing: &mut Placing) {
    let mut at = fill.start;
    for ((id, _), element) in room.taken.iter().zip(&fill.elements) {
        placing.placed.push((*id, at));
        at += element.length();
    }

    if fill.start > room.void.at {
        let pieces = fill.elements.iter().flat_map(NewElement::pieces).collect();
        placing.free_space.push(Write {
            at: fill.start,
            pieces,
        });
        if room.seek_head.is_none() {
            placing.shown.push(shrunk_void(room, fill.start));
        }

        return;
    }

    // the first header goes last, over the Void's
    let first = &fill.elements[0];
    let mut pieces = first.data.clone();
    pieces.extend(fill.elements[1..].iter().flat_map(NewElement::pieces));
    if fill.leftover > 0 {
        let mut header = Vec::new();
        void_header(fill.leftover).write(&mut header);
        pieces.push(Piece::Bytes(header));
    }

    placing.free_space.push(Write {
        at: room.void.at + first.header.len() as u64,
        pieces,
    });
    placing.shown.push(Write {
        at: room.void.at,
        pieces: vec![Piece::Bytes(first.header_bytes())],
    });
}

/// The room's Void header, shrunk to end at `start`. Its size field keeps
/// its length, so only the size changes
fn shrunk_void(room: &Room, start: u64) -> Write {
    let header = Header {
        size: Some(start - room.void.data_at()),
        ..room.void.header
    };
    let mut bytes = Vec::new();
    header.write(&mut bytes);

    Write {
        at: room.void.at,
        pieces: vec![Piece::Bytes(bytes)],
    }
}

/// The writes that go with elements appended up to `end`. Fails when
/// another Segment follows, when the file ends inside the Segment, or when
/// a size field is too short
fn appending_writes<R: Read + Seek>(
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

    if segment_end < len {
        input.seek(SeekFrom::Start(segment_end))?;
        let next = Header::read(input).ok().flatten().map(|header| header.id);
        if matches!(next, Some(id::EBML | id::SEGMENT)) {
            return Err(refused(
                "another Segment follows, where the edit would write".to_owned(),
            ));
        }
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

/// A Void's header for `length` bytes at `at`. Its size field takes a
/// length that keeps the header in one block, where one does
fn void_header_in_block(at: u64, length: u64) -> Vec<u8> {
    let fits = |size_length: u8| {
        let size = length.checked_sub(1 + u64::from(size_length))?;
        let header = Header {
            id: id::VOID,
            size: Some(size),
            size_length,
        };
        (size < all_ones(size_length)).then_some(header)
    };
    let mut headers = (1..=8).filter_map(fits);
    let shortest = headers.clone().next();
    let in_block = headers.find(|header| in_one_block(at, header.len() as u64));
    let header = in_block.or(shortest).unwrap_or_else(|| void_header(length));

    let mut bytes = Vec::new();
    header.write(&mut bytes);
    bytes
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
