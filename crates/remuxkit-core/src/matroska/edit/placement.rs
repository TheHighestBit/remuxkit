use std::io::{BufReader, Read, Seek, SeekFrom};

use super::super::Error;
use super::super::copy::ends_cluster;
use super::super::ebml::{
    Header, Rebuilt, all_ones, children, read_uint, rebuild_to_end, void_header, write_master,
};
use super::super::id::{self, Id};
use super::super::index::{SEEK_LENGTH, write_seek};
use super::super::layout::{Layout, ListedBySeekHead, MOST_SEEK_HEAD_BYTES, Placed, read_placed};
use super::elements::{Changes, NewElement, Replacement};
use super::refused;
use super::writes::{CutBack, Piece, Plan, Step, Write};

/// A drive writes a block of this many bytes whole or not at all. So a
/// write within one block cannot tear
const ATOMIC_BLOCK: u64 = 512;

/// The largest element whose new bytes are compared with its old ones
const MOST_COMPARED_BYTES: u64 = 64 << 20;

/// The longest header a Void takes
const MOST_VOID_HEADER: u64 = 9;

/// What becomes of the replaced elements before any is placed
#[derive(Debug, Default)]
struct Sorted {
    /// New values written over the old ones in their own bytes
    values: Vec<Write>,
    /// Elements written into free space
    moved: Vec<(Id, NewElement)>,
    /// The IDs whose old instances leave the SeekHeads
    removed: Vec<Id>,
    /// The spans that become Voids last
    old_spans: Vec<Placed>,
}

/// A Void that moved elements may take. Until a write at the Void's start
/// shows them, the elements stay inside the Void and no reader sees them
#[derive(Debug, Clone)]
struct Room {
    void: Placed,
    /// The lowest place the elements may start
    floor: u64,
    /// The SeekHead right before the Void, when the edit rewrites it. The
    /// rewrite takes the Void's start and shows the elements
    seek_head: Option<usize>,
    /// Whether the rewrite of that SeekHead lies in one block
    shown_whole: bool,
    /// The elements it holds, in file order
    taken: Vec<(Id, NewElement)>,
    /// How those elements fill it
    fill: Option<Fill>,
}

/// Elements in a Void, one after another
#[derive(Debug, Clone)]
struct Fill {
    /// Where the first element starts
    start: u64,
    /// The elements as written, a size field widened where it had to be
    elements: Vec<NewElement>,
    /// The bytes after the elements that become a Void
    leftover: u64,
}

impl Room {
    fn end(&self) -> u64 {
        self.void.at + span(&self.void)
    }

    /// Where the elements start. The Void's end when it holds none
    fn start(&self) -> u64 {
        self.fill.as_ref().map_or(self.end(), |fill| fill.start)
    }

    /// How `elements` fill the Void. They go at its end, where a shorter
    /// Void's header shows them. When they do not fit there, they go at the
    /// Void's start, where the first header covers the Void's and shows
    /// them. Each write that shows them lies in one block. `None` when they
    /// do not fit
    fn fill(&self, mut elements: Vec<NewElement>) -> Option<Fill> {
        let length: u64 = elements.iter().map(NewElement::length).sum();
        let lowest = self.floor.max(self.void.data_at());
        let at_end = (self.end().checked_sub(length)).filter(|start| *start >= lowest);
        let shown = |length: u64| in_one_block(self.void.at, length);
        if let Some(start) = at_end {
            let whole = match self.seek_head {
                Some(_) => self.shown_whole,
                None => shown(self.void.header.len() as u64),
            };
            return whole.then_some(Fill {
                start,
                elements,
                leftover: 0,
            });
        }

        if self.seek_head.is_some() {
            return None;
        }

        while elements[0].header.len() < self.void.header.len() {
            elements[0] = elements[0].widened()?;
        }

        let length: u64 = elements.iter().map(NewElement::length).sum();
        let mut leftover = span(&self.void).checked_sub(length)?;
        if leftover == 1 {
            let last = elements.len() - 1;
            elements[last] = elements[last].widened()?;
            leftover = 0;
        }

        shown(elements[0].header.len() as u64).then_some(Fill {
            start: self.void.at,
            elements,
            leftover,
        })
    }

    /// The elements of the room with `element` after them
    fn with(&self, element: &NewElement) -> Vec<NewElement> {
        let taken = self.taken.iter().map(|(_, taken)| taken.clone());
        taken.chain([element.clone()]).collect()
    }
}

/// What an edit writes where a SeekHead was
#[derive(Debug)]
enum SeekHeadFate {
    Kept,
    /// Rewritten from its start, without the entries of the replaced
    /// elements and with the entries of the moved ones
    Rewritten {
        listed: Vec<Id>,
    },
    /// Rewritten to list a new SeekHead at the end alone. That one lists
    /// every element
    Pointer,
    /// Turned into a Void
    Voided,
}

/// A SeekHead of the file with what the edit makes of it
#[derive(Debug)]
struct SeekHeadPlan<'a> {
    read: &'a ListedBySeekHead,
    data: Vec<u8>,
    /// The Void right after it, among the rooms
    room: Option<usize>,
    /// Its span and the span of that Void
    capacity: u64,
    fate: SeekHeadFate,
    /// The bytes its rewrite takes
    rewritten_length: u64,
}

/// The plan that writes `changes` into the file `layout` describes.
///
/// A new value that changes bytes of one block alone is written over the
/// old one. Each other element goes into the end of a Void that holds it,
/// else past the end of the Segment. The Void's header or the SeekHead
/// before it then shows the element, and the SeekHeads list it. Then the
/// old spans become Voids
pub(super) fn plan<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    changes: Changes,
) -> Result<Plan, Error> {
    let len = input.seek(SeekFrom::End(0))?;
    let mut sorted = sorted(input, changes.replacements)?;
    sorted.values.extend(changes.in_place);
    let mut rooms = rooms(input, layout, len)?;
    let mut seek_heads = seek_head_plans(input, layout, &rooms)?;

    let moved_ids: Vec<Id> = sorted.moved.iter().map(|(id, _)| *id).collect();
    let fits = assign_entries(&mut seek_heads, &sorted.removed, &moved_ids)?;
    if !fits {
        point_to_a_new_seek_head(&mut seek_heads)?;
    }

    claim_rooms_for_seek_heads(&seek_heads, &mut rooms);

    let segment_data = layout.segment.data_at();
    let segment_end = layout.segment.header.size.map(|size| segment_data + size);
    let append_at = segment_end.unwrap_or(len).min(len);
    let mut end = append_at;
    let mut free_space = Vec::new();
    let mut placed = Vec::new();
    for (id, element) in take_room(&mut rooms, std::mem::take(&mut sorted.moved)) {
        free_space.push(Write {
            at: end,
            pieces: element.pieces(),
        });
        placed.push((id, end));
        end += element.length();
    }

    let mut shown = Vec::new();
    for room in &rooms {
        let Some(fill) = &room.fill else {
            continue;
        };

        let (write, shown_by, room_placed) = room_writes(room, fill);
        free_space.push(write);
        shown.extend(shown_by);
        placed.extend(room_placed);
    }

    let pointed = (seek_heads.first()).is_some_and(|p| matches!(p.fate, SeekHeadFate::Pointer));
    let mut new_seek_head = None;
    if pointed {
        let bytes = every_entry_seek_head(&seek_heads, &sorted.removed, segment_data, &placed);
        new_seek_head = Some(end - segment_data);
        free_space.push(Write {
            at: end,
            pieces: vec![Piece::Bytes(bytes.clone())],
        });
        end += bytes.len() as u64;
    }

    let mut index = Vec::new();
    for plan in &seek_heads {
        let element = match (&plan.fate, new_seek_head) {
            (SeekHeadFate::Kept, _) | (SeekHeadFate::Pointer, None) => continue,
            (SeekHeadFate::Voided, _) => {
                sorted.old_spans.push(plan.read.seek_head);
                continue;
            }
            (SeekHeadFate::Pointer, Some(position)) => pointer_seek_head(position),
            (SeekHeadFate::Rewritten { listed }, _) => {
                let entries: Vec<(Id, u64)> = (placed.iter())
                    .filter(|(id, _)| listed.contains(id))
                    .map(|(id, at)| (*id, at - segment_data))
                    .collect();
                rewritten_seek_head(plan, &sorted.removed, &entries)?
            }
        };
        let room = plan.room.map(|room| &rooms[room]);
        index.push(seek_head_write(plan, element, room)?);
    }

    let mut values = sorted.values;
    let appended = end > append_at;
    if appended {
        let (last_sized, segment_sized) = appending_writes(input, layout, len, end)?;
        values.extend(last_sized);
        // ahead of the SeekHeads, so a stop between them leaves nothing
        // listed past the Segment
        if let Some(write) = segment_sized {
            index.insert(0, write);
        }
    }

    let voids = (sorted.old_spans.iter()).map(|old| Write {
        at: old.at,
        pieces: vec![Piece::Bytes(void_header_in_block(old.at, span(old)))],
    });
    let mut plan = Plan::default();
    plan.add_phase(values);
    plan.add_phase(free_space);
    plan.add_phase(shown);
    let unlisted_writes = plan.writes().count();
    plan.add_phase(index);
    plan.add_phase(voids.collect());
    if appended {
        plan.cut_back = Some(CutBack {
            length: len,
            unlisted_writes,
        });
        if end < len {
            plan.steps.push(Step::Truncate(end));
        }
    }

    Ok(plan)
}

/// The bytes `element` takes, its header included
fn span(element: &Placed) -> u64 {
    element.header.len() as u64 + element.header.size.unwrap_or(0)
}

/// Whether `length` bytes from `at` lie in one block
fn in_one_block(at: u64, length: u64) -> bool {
    length == 0 || at / ATOMIC_BLOCK == (at + length - 1) / ATOMIC_BLOCK
}

/// Each replacement as a change of values in place, or as an element to
/// move
fn sorted<R: Read + Seek>(
    input: &mut BufReader<R>,
    replacements: Vec<Replacement>,
) -> Result<Sorted, Error> {
    let mut sorted = Sorted::default();
    for replacement in replacements {
        let Some(new) = replacement.new else {
            sorted.removed.push(replacement.id);
            sorted.old_spans.extend(replacement.old);
            continue;
        };

        match value_change(input, &replacement.old, &new)? {
            Some(write) => sorted.values.extend(write),
            None => {
                sorted.removed.push(replacement.id);
                sorted.moved.push((replacement.id, new));
                sorted.old_spans.extend(replacement.old);
            }
        }
    }

    Ok(sorted)
}

/// The write of the bytes where `new` differs from the one element `old`
/// names. `Some(None)` when it does not differ. `None` when the two differ
/// in length, or in bytes of more than one block
fn value_change<R: Read + Seek>(
    input: &mut BufReader<R>,
    old: &[Placed],
    new: &NewElement,
) -> Result<Option<Option<Write>>, Error> {
    let [old] = old else {
        return Ok(None);
    };
    let Some(new_bytes) = new.bytes().filter(|bytes| bytes.len() as u64 == span(old)) else {
        return Ok(None);
    };
    let Some(data) = read_placed(input, *old, MOST_COMPARED_BYTES)? else {
        return Ok(None);
    };

    let mut old_bytes = Vec::with_capacity(new_bytes.len());
    old.header.write(&mut old_bytes);
    old_bytes.extend(data);
    let differs = |n: &usize| old_bytes[*n] != new_bytes[*n];
    let Some(first) = (0..new_bytes.len()).find(differs) else {
        return Ok(Some(None));
    };
    let last = (0..new_bytes.len()).rev().find(differs).unwrap_or(first);
    let at = old.at + first as u64;
    if !in_one_block(at, (last - first + 1) as u64) {
        return Ok(None);
    }

    Ok(Some(Some(Write {
        at,
        pieces: vec![Piece::Bytes(new_bytes[first..=last].to_vec())],
    })))
}

/// The Voids moved elements may take: those the layout found, and those
/// that follow an element past the first Cluster. A Void that overlaps an
/// element the layout found, or runs past the Segment, is left alone
fn rooms<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    len: u64,
) -> Result<Vec<Room>, Error> {
    let segment_data = layout.segment.data_at();
    let segment_end = layout.segment.header.size.map(|size| segment_data + size);
    let segment_end = segment_end.unwrap_or(len).min(len);
    let first_cluster = layout.first_cluster.unwrap_or(segment_end);
    let mut voids: Vec<Placed> = (layout.elements.iter())
        .filter(|e| e.header.id == id::VOID)
        .copied()
        .collect();

    for element in layout.elements.iter().filter(|e| e.at > first_cluster) {
        let mut at = element.at + span(element);
        while at < segment_end {
            input.seek(SeekFrom::Start(at))?;
            let Ok(Some(header)) = Header::read(input) else {
                break;
            };
            if header.id != id::VOID || header.size.is_none() {
                break;
            }

            let void = Placed { at, header };
            voids.push(void);
            at += span(&void);
        }
    }

    let overlaps = |void: &Placed| {
        let end = void.at + span(void);
        let mut found = layout.elements.iter().filter(|e| e.at != void.at);
        let into_clusters = void.at < first_cluster && end > first_cluster;
        into_clusters || end > segment_end || found.any(|e| e.at < end && void.at < e.at + span(e))
    };
    voids.retain(|void| void.header.size.is_some() && !overlaps(void));
    voids.sort_by_key(|void| void.at);
    voids.dedup_by_key(|void| void.at);

    let rooms = voids.into_iter().map(|void| Room {
        void,
        floor: void.data_at(),
        seek_head: None,
        shown_whole: false,
        taken: Vec::new(),
        fill: None,
    });
    Ok(rooms.collect())
}

/// Each SeekHead with the room right after it
fn seek_head_plans<'a, R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &'a Layout,
    rooms: &[Room],
) -> Result<Vec<SeekHeadPlan<'a>>, Error> {
    let mut plans = Vec::new();
    for read in &layout.seek_heads {
        let data = read_placed(input, read.seek_head, MOST_SEEK_HEAD_BYTES)?
            .ok_or_else(|| refused("a SeekHead is too large to rewrite".to_owned()))?;
        let end = read.seek_head.at + span(&read.seek_head);
        let room = rooms.iter().position(|room| room.void.at == end);
        let after = room.map_or(0, |room| span(&rooms[room].void));
        plans.push(SeekHeadPlan {
            read,
            data,
            room,
            capacity: span(&read.seek_head) + after,
            fate: SeekHeadFate::Kept,
            rewritten_length: 0,
        });
    }

    Ok(plans)
}

/// Settles what becomes of each SeekHead. The entries of `removed` leave
/// every one. Each of `listed` goes to the first SeekHead with room for
/// it. A SeekHead left with no entry becomes a Void. Returns whether every
/// entry found room
fn assign_entries(
    seek_heads: &mut [SeekHeadPlan],
    removed: &[Id],
    listed: &[Id],
) -> Result<bool, Error> {
    let mut assigned: Vec<Vec<Id>> = vec![Vec::new(); seek_heads.len()];
    let mut kept_entries = Vec::new();
    for plan in seek_heads.iter() {
        let kept = rewritten_seek_head(plan, removed, &[])?;
        let entries = (plan.read.entries.iter())
            .filter(|(id, _)| !removed.contains(id))
            .count();
        kept_entries.push((kept, entries));
    }

    let grown_length = |kept: &NewElement, added: usize| {
        let data = kept.data_length() + (SEEK_LENGTH * added) as u64;
        kept.header.resized(data).len() as u64 + data
    };
    let mut everything_fits = true;
    for &id in listed {
        let room = (0..seek_heads.len()).find(|&n| {
            let (kept, _) = &kept_entries[n];
            grown_length(kept, assigned[n].len() + 1) <= seek_heads[n].capacity
        });
        match room {
            Some(n) => assigned[n].push(id),
            None => everything_fits = false,
        }
    }

    for (n, plan) in seek_heads.iter_mut().enumerate() {
        let touched = plan.read.entries.iter().any(|(id, _)| removed.contains(id));
        let (kept, entries) = &kept_entries[n];
        let added = assigned[n].len();
        plan.rewritten_length = grown_length(kept, added);
        plan.fate = match (entries + added, touched || added > 0) {
            (0, true) => SeekHeadFate::Voided,
            (_, true) => SeekHeadFate::Rewritten {
                listed: std::mem::take(&mut assigned[n]),
            },
            (_, false) => SeekHeadFate::Kept,
        };
    }

    Ok(everything_fits)
}

/// Makes the first SeekHead point to a new one at the end, which lists
/// every element. The later SeekHeads become Voids. Fails without a
/// SeekHead, or when the first has no room for one entry
fn point_to_a_new_seek_head(seek_heads: &mut [SeekHeadPlan]) -> Result<(), Error> {
    let Some((first, later)) = seek_heads.split_first_mut() else {
        return Err(refused(
            "the file has no SeekHead to list the elements the edit moves".to_owned(),
        ));
    };

    first.rewritten_length = pointer_seek_head(0).length();
    if first.rewritten_length > first.capacity {
        return Err(refused(
            "the first SeekHead has no room to point to another".to_owned(),
        ));
    }

    first.fate = SeekHeadFate::Pointer;
    for plan in later {
        plan.fate = SeekHeadFate::Voided;
    }

    Ok(())
}

/// A SeekHead that lists the SeekHead at `position` alone
fn pointer_seek_head(position: u64) -> NewElement {
    let mut pointer = Vec::new();
    write_seek(&mut pointer, id::SEEK_HEAD, position);

    NewElement {
        header: Header::new(id::SEEK_HEAD, pointer.len() as u64),
        data: vec![Piece::Bytes(pointer)],
    }
}

/// A SeekHead with every entry of `seek_heads` but those of `removed` and
/// those that name a SeekHead. Then the entries of the elements `placed`
/// puts in the file. Each position counts from `segment_data`
fn every_entry_seek_head(
    seek_heads: &[SeekHeadPlan],
    removed: &[Id],
    segment_data: u64,
    placed: &[(Id, u64)],
) -> Vec<u8> {
    let mut entries = Vec::new();
    for plan in seek_heads {
        for &(id, position) in &plan.read.entries {
            let named = id == id::SEEK_HEAD || removed.contains(&id);
            if !named && !entries.contains(&(id, position)) {
                entries.push((id, position));
            }
        }
    }

    entries.extend(placed.iter().map(|(id, at)| (*id, at - segment_data)));

    let mut data = Vec::new();
    for (id, position) in entries {
        write_seek(&mut data, id, position);
    }

    let mut bytes = Vec::new();
    write_master(&mut bytes, Header::new(id::SEEK_HEAD, 0), false, &data);
    bytes
}

/// Gives each rewritten SeekHead the start of the Void after it, as much as
/// its rewrite needs. Moved elements may take the rest from the Void's end
fn claim_rooms_for_seek_heads(seek_heads: &[SeekHeadPlan], rooms: &mut [Room]) {
    for (n, plan) in seek_heads.iter().enumerate() {
        let rewritten = matches!(
            plan.fate,
            SeekHeadFate::Rewritten { .. } | SeekHeadFate::Pointer
        );
        let Some(room) = plan.room.filter(|_| rewritten) else {
            continue;
        };

        let at = plan.read.seek_head.at;
        let room = &mut rooms[room];
        room.seek_head = Some(n);
        room.floor = room.floor.max(at + plan.rewritten_length);
        room.shown_whole = in_one_block(at, plan.rewritten_length + MOST_VOID_HEADER);
    }
}

/// Puts each of `moved` into the first room that holds it with the
/// elements put there before. Info and Tracks go first. Returns the
/// elements no room holds
fn take_room(rooms: &mut [Room], mut moved: Vec<(Id, NewElement)>) -> Vec<(Id, NewElement)> {
    moved.sort_by_key(|(id, _)| ![id::INFO, id::TRACKS].contains(id));
    let mut left = Vec::new();
    for (id, element) in moved {
        let room = (rooms.iter_mut()).find_map(|room| {
            let fill = room.fill(room.with(&element))?;
            Some((room, fill))
        });
        match room {
            Some((room, fill)) => {
                room.taken.push((id, element));
                room.fill = Some(fill);
            }
            None => left.push((id, element)),
        }
    }

    left
}

/// The writes of a room's elements: the one into the Void, and the one at
/// the Void's start that shows them. A rewritten SeekHead shows them in
/// place of the second. Returns where each element lands too
fn room_writes(room: &Room, fill: &Fill) -> (Write, Option<Write>, Vec<(Id, u64)>) {
    let mut placed = Vec::new();
    let mut at = fill.start;
    for ((id, _), element) in room.taken.iter().zip(&fill.elements) {
        placed.push((*id, at));
        at += element.length();
    }

    if fill.start > room.void.at {
        let pieces = fill.elements.iter().flat_map(NewElement::pieces).collect();
        let write = Write {
            at: fill.start,
            pieces,
        };
        let shown = room
            .seek_head
            .is_none()
            .then(|| shrunk_void(room, fill.start));
        return (write, shown, placed);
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

    let write = Write {
        at: room.void.at + first.header.len() as u64,
        pieces,
    };
    let shown = Write {
        at: room.void.at,
        pieces: vec![Piece::Bytes(first.header_bytes())],
    };
    (write, Some(shown), placed)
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

/// The rewrite of a SeekHead as `element`. A Void's header covers what is
/// left up to the elements of its room, or up to the room's end. A single
/// byte left widens the SeekHead's size field
fn seek_head_write(
    plan: &SeekHeadPlan,
    element: NewElement,
    room: Option<&Room>,
) -> Result<Write, Error> {
    let at = plan.read.seek_head.at;
    let until = match room {
        Some(room) => room.start(),
        None => at + span(&plan.read.seek_head),
    };
    let outgrew = || refused("a SeekHead outgrew its room".to_owned());
    let mut element = element;
    let mut gap = until
        .checked_sub(at + element.length())
        .ok_or_else(outgrew)?;
    if gap == 1 {
        element = element.widened().ok_or_else(outgrew)?;
        gap = 0;
    }

    let mut pieces = element.pieces();
    if gap > 0 {
        let mut header = Vec::new();
        void_header(gap).write(&mut header);
        pieces.push(Piece::Bytes(header));
    }

    Ok(Write { at, pieces })
}

/// The writes that go with elements appended up to `end`: the last
/// element's real size when it has none, and the Segment's size. Fails
/// when another Segment follows, when the file ends inside the Segment, or
/// when a size field is too short
fn appending_writes<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    len: u64,
    end: u64,
) -> Result<(Option<Write>, Option<Write>), Error> {
    let segment = layout.segment;
    let Some(size) = segment.header.size else {
        return Ok((last_element_sized(input, layout, len)?, None));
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

    Ok((
        last_element_sized(input, layout, segment_end)?,
        Some(segment_sized),
    ))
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

/// The SeekHead `plan` reads without the entries of `removed` and with
/// `added`
fn rewritten_seek_head(
    plan: &SeekHeadPlan,
    removed: &[Id],
    added: &[(Id, u64)],
) -> Result<NewElement, Error> {
    let mut body = Vec::new();
    let header = rebuild_to_end(
        &mut body,
        plan.read.seek_head.header,
        &plan.data,
        |out, rebuilt| {
            match rebuilt {
                Rebuilt::Child(seek) if seek.header.id == id::SEEK => {
                    let target = seek_target(seek.data)?;
                    if !target.is_some_and(|target| removed.contains(&target)) {
                        out.extend_from_slice(seek.bytes);
                    }
                }
                Rebuilt::Child(other) => out.extend_from_slice(other.bytes),
                Rebuilt::End => {
                    for &(id, position) in added {
                        write_seek(out, id, position);
                    }
                }
            }
            Ok(())
        },
    )?;

    Ok(NewElement {
        header,
        data: vec![Piece::Bytes(body)],
    })
}

/// The ID a Seek's data names. `None` without one
fn seek_target(data: &[u8]) -> Result<Option<Id>, Error> {
    let fields = children(data)?;
    let target = fields.iter().find(|f| f.header.id == id::SEEK_ID);

    target
        .map(|t| read_uint(t.data).map(|id| id as Id))
        .transpose()
}

/// The size field of the last top-level element before `end`, written with
/// its real size when it has none. `None` when its size is known. Fails
/// when the field is too short for the size. The walk to it starts at the
/// last element the layout knows past the first Cluster
fn last_element_sized<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    end: u64,
) -> Result<Option<Write>, Error> {
    let Some(first_cluster) = layout.first_cluster else {
        return Ok(None);
    };

    let known =
        (layout.elements.iter()).filter(|e| e.at > first_cluster && e.header.size.is_some());
    let mut at = known.map(|e| e.at).max().unwrap_or(first_cluster);
    let mut last = None;
    while at < end {
        input.seek(SeekFrom::Start(at))?;
        let Some(header) = Header::read(input)? else {
            break;
        };

        last = Some(Placed { at, header });
        at = match header.size {
            Some(size) => at + header.len() as u64 + size,
            None => end_of_unknown_size(input, at + header.len() as u64, end)?,
        };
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

/// Where an element of unknown size ends. Its data starts at `at`. It ends
/// at the first child that cannot be its own, or at `end`
fn end_of_unknown_size<R: Read + Seek>(
    input: &mut BufReader<R>,
    mut at: u64,
    end: u64,
) -> Result<u64, Error> {
    while at < end {
        input.seek(SeekFrom::Start(at))?;
        let Some(header) = Header::read(input)? else {
            return Ok(end);
        };
        if ends_cluster(header.id) {
            return Ok(at);
        }

        let size = header.size.ok_or_else(|| {
            refused(format!(
                "element {:#x} of unknown size lies in another",
                header.id
            ))
        })?;
        at += header.len() as u64 + size;
    }

    Ok(end)
}
