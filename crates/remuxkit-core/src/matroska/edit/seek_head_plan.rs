use std::io::{BufReader, Read, Seek};

use super::super::Error;
use super::super::chain::cluster_at;
use super::super::ebml::{
    Header, Rebuilt, children, read_uint, rebuild_to_end, void_header, write_element, write_master,
};
use super::super::id::{self, Id};
use super::super::layout::{Layout, ListedBySeekHead, MOST_SEEK_HEAD_BYTES, Placed, read_placed};
use super::elements::NewElement;
use super::moved_elements::Placing;
use super::refused;
use super::rooms::Room;
use super::writes::{Piece, Write, in_one_block};

/// The longest header a Void takes
const MOST_VOID_HEADER: u64 = 9;

/// The bytes of a Seek beside its SeekPosition's value: the Seek's header,
/// the whole SeekID and the SeekPosition's header
const SEEK_BESIDE_POSITION: u64 = 3 + 7 + 3;

/// The bytes the longest Seek an edit writes takes
pub(super) const MOST_SEEK_BYTES: u64 = SEEK_BESIDE_POSITION + 8;

/// How many bytes the SeekPositions an edit writes take
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PositionWidth(u8);

impl PositionWidth {
    /// Enough for any position up to `most`
    pub(super) fn for_positions_up_to(most: u64) -> PositionWidth {
        let bytes = (64 - most.leading_zeros()).div_ceil(8).max(1);
        PositionWidth(bytes as u8)
    }

    pub(super) fn holds(self, position: u64) -> bool {
        PositionWidth::for_positions_up_to(position).0 <= self.0
    }

    /// The bytes a Seek of this width takes
    fn seek_length(self) -> u64 {
        SEEK_BESIDE_POSITION + u64::from(self.0)
    }
}

/// What an edit writes where a SeekHead was
#[derive(Debug)]
pub(super) enum SeekHeadFate {
    Kept,
    /// Rewritten from its start without some entries. The entries of the
    /// replaced elements go, and so do the stale ones. With `gathered`, the
    /// entries of later SeekHeads, those come at its end in place of its
    /// own entries of SeekHeads. The moved elements' entries come last
    Rewritten {
        listed: Vec<Id>,
        gathered: Option<Vec<(Id, u64)>>,
    },
    /// Rewritten to list a new SeekHead at the end alone. That one lists
    /// every element
    Pointer,
    Voided,
}

/// A SeekHead of the file with what the edit makes of it
#[derive(Debug)]
pub(super) struct SeekHeadPlan<'a> {
    pub(super) read: &'a ListedBySeekHead,
    data: Vec<u8>,
    /// Its entries that name no element of their ID
    pub(super) stale: Vec<(Id, u64)>,
    /// The Void right after it, among the rooms
    room: Option<usize>,
    /// Its span and the span of that Void
    capacity: u64,
    pub(super) fate: SeekHeadFate,
    /// The bytes its rewrite takes
    rewritten_length: u64,
    /// How many bytes the positions of the entries it gains take
    width: PositionWidth,
}

/// A SeekHead's rewrite without the entries that leave it, with how many
/// entries stay
struct KeptEntries {
    rewrite: NewElement,
    count: usize,
}

/// Each SeekHead with its stale entries and the room right after it. The
/// positions of the entries they gain take `width`
pub(super) fn seek_head_plans<'a, R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &'a Layout,
    rooms: &[Room],
    len: u64,
    width: PositionWidth,
) -> Result<Vec<SeekHeadPlan<'a>>, Error> {
    let mut plans = Vec::new();
    for read in &layout.seek_heads {
        let data = read_placed(input, read.seek_head, MOST_SEEK_HEAD_BYTES)?
            .ok_or_else(|| refused("a SeekHead is too large to rewrite".to_owned()))?;
        let end = read.seek_head.at + read.seek_head.len();
        let room = rooms.iter().position(|room| room.void.at == end);
        let after = room.map_or(0, |room| rooms[room].void.len());
        plans.push(SeekHeadPlan {
            read,
            data,
            stale: stale_entries(input, layout, read, len)?,
            room,
            capacity: read.seek_head.len() + after,
            fate: SeekHeadFate::Kept,
            rewritten_length: 0,
            width,
        });
    }

    Ok(plans)
}

/// The entries of `read` that name no element of their ID. A Cluster's
/// entry is checked by its header
fn stale_entries<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    read: &ListedBySeekHead,
    len: u64,
) -> Result<Vec<(Id, u64)>, Error> {
    let segment_data = layout.segment.data_at();
    let mut stale = Vec::new();
    for &(target, position) in &read.entries {
        let at = segment_data.checked_add(position).filter(|at| *at < len);
        let found = match (target, at) {
            (_, None) => false,
            (id::SEEK_HEAD, Some(at)) => layout.seek_heads.iter().any(|r| r.seek_head.at == at),
            (id::CLUSTER, Some(at)) => cluster_at(input, at)?.is_some(),
            (_, Some(at)) => (layout.elements.iter()).any(|e| e.at == at && e.header.id == target),
        };
        if !found {
            stale.push((target, position));
        }
    }

    Ok(stale)
}

/// Settles what becomes of each SeekHead. The entries of `delisted` leave
/// every one, and so do the stale ones. Each of `listed` goes to the first
/// SeekHead with room for it. A SeekHead left with no entry becomes a Void.
/// Returns whether every entry found room
pub(super) fn assign_entries(
    seek_heads: &mut [SeekHeadPlan],
    delisted: &[Id],
    listed: &[Id],
) -> Result<bool, Error> {
    let mut assigned: Vec<Vec<Id>> = vec![Vec::new(); seek_heads.len()];
    let mut kept_entries = Vec::new();
    for plan in seek_heads.iter() {
        let leaves = |entry: &&(Id, u64)| delisted.contains(&entry.0) || plan.stale.contains(entry);
        kept_entries.push(KeptEntries {
            rewrite: rewritten_seek_head(plan, delisted, &[])?,
            count: plan.read.entries.iter().filter(|e| !leaves(e)).count(),
        });
    }

    let mut everything_fits = true;
    for &id in listed {
        let room = (0..seek_heads.len()).find(|&n| {
            let kept = &kept_entries[n].rewrite;
            let width = seek_heads[n].width;
            grown_length(kept, assigned[n].len() + 1, width) <= seek_heads[n].capacity
        });
        match room {
            Some(n) => assigned[n].push(id),
            None => everything_fits = false,
        }
    }

    for (n, plan) in seek_heads.iter_mut().enumerate() {
        let removes = plan
            .read
            .entries
            .iter()
            .any(|(id, _)| delisted.contains(id));
        let touched = removes || !plan.stale.is_empty();
        let kept = &kept_entries[n];
        let added = assigned[n].len();
        plan.rewritten_length = grown_length(&kept.rewrite, added, plan.width);
        plan.fate = match (kept.count + added, touched || added > 0) {
            (0, true) => SeekHeadFate::Voided,
            (_, true) => SeekHeadFate::Rewritten {
                listed: std::mem::take(&mut assigned[n]),
                gathered: None,
            },
            (_, false) => SeekHeadFate::Kept,
        };
    }

    Ok(everything_fits)
}

/// The bytes `kept` takes with `added` Seeks more, their positions of
/// `width`
fn grown_length(kept: &NewElement, added: usize, width: PositionWidth) -> u64 {
    let data = kept.data_length() + width.seek_length() * added as u64;
    kept.header.resized(data).len() as u64 + data
}

/// Makes a first SeekHead that points to later ones list what they do in
/// place of its entries of them, and the moved elements of `listed`. The
/// later SeekHeads must lie past `first_cluster`, and the first's room must
/// hold the entries. The later ones become Voids. Returns whether it did
pub(super) fn gather_into_first(
    seek_heads: &mut [SeekHeadPlan],
    delisted: &[Id],
    listed: &[Id],
    first_cluster: u64,
) -> Result<bool, Error> {
    let Some((first, later)) = seek_heads.split_first_mut() else {
        return Ok(false);
    };
    let points = points_to_seek_head(&first.read.entries);
    let past_clusters = (later.iter()).all(|plan| plan.read.seek_head.at > first_cluster);
    if !points || later.is_empty() || !past_clusters || first.read.seek_head.at > first_cluster {
        return Ok(false);
    }

    let mut gathered = entries_for_a_new_seek_head(later, delisted);
    gathered.retain(|entry| !first.read.entries.contains(entry));
    let mut left_out = delisted.to_vec();
    left_out.push(id::SEEK_HEAD);
    let rewrite = rewritten_seek_head(first, &left_out, &gathered)?;
    let length = grown_length(&rewrite, listed.len(), first.width);
    if length > first.capacity {
        return Ok(false);
    }

    first.rewritten_length = length;
    first.fate = SeekHeadFate::Rewritten {
        listed: listed.to_vec(),
        gathered: Some(gathered),
    };
    for plan in later {
        plan.fate = SeekHeadFate::Voided;
    }

    Ok(true)
}

/// Whether `entries` list a SeekHead
pub(super) fn points_to_seek_head(entries: &[(Id, u64)]) -> bool {
    entries.iter().any(|(id, _)| *id == id::SEEK_HEAD)
}

/// The entries of `seek_heads` a SeekHead that lists every element keeps.
/// The entries of `delisted`, the stale ones and those that name a
/// SeekHead stay out
pub(super) fn entries_for_a_new_seek_head(
    seek_heads: &[SeekHeadPlan],
    delisted: &[Id],
) -> Vec<(Id, u64)> {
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

    entries
}

/// Makes the first SeekHead point to a new one at the end. The new one
/// lists every element. The later SeekHeads become Voids. Fails without a
/// SeekHead, or when the first has no room for one entry
pub(super) fn point_to_a_new_seek_head(seek_heads: &mut [SeekHeadPlan]) -> Result<(), Error> {
    let Some((first, later)) = seek_heads.split_first_mut() else {
        return Err(refused(
            "the file has no SeekHead to list the elements the edit moves".to_owned(),
        ));
    };

    first.rewritten_length = pointer_seek_head(0, first.width).length();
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

/// A SeekHead that lists the SeekHead at `position` alone, the position
/// of `width`
fn pointer_seek_head(position: u64, width: PositionWidth) -> NewElement {
    new_seek_head(&[(id::SEEK_HEAD, position)], width)
}

/// A SeekHead of `entries`, their positions of `width`. Each position
/// counts from the start of the Segment's data
pub(super) fn new_seek_head(entries: &[(Id, u64)], width: PositionWidth) -> NewElement {
    let mut data = Vec::new();
    for &(id, position) in entries {
        write_seek(&mut data, id, position, width);
    }

    NewElement {
        header: Header::new(id::SEEK_HEAD, data.len() as u64),
        data: vec![Piece::Bytes(data)],
    }
}

/// The bytes a new SeekHead of `count` entries takes, their positions of
/// `width`
pub(super) fn new_seek_head_length(count: usize, width: PositionWidth) -> u64 {
    grown_length(&new_seek_head(&[], width), count, width)
}

/// A Seek of the element `target` at `position`, the position in `width`
/// bytes. A position too large for them takes as many as it needs
fn write_seek(out: &mut Vec<u8>, target: Id, position: u64, width: PositionWidth) {
    let needs = PositionWidth::for_positions_up_to(position).0.max(width.0);
    let mut seek = Vec::new();
    write_element(&mut seek, id::SEEK_ID, &target.to_be_bytes());
    let position = position.to_be_bytes();
    write_element(
        &mut seek,
        id::SEEK_POSITION,
        &position[8 - needs as usize..],
    );
    write_master(out, Header::new(id::SEEK, 0), false, &seek);
}

/// Gives each rewritten SeekHead the start of the Void after it, as much as
/// its rewrite needs. Moved elements may take the rest from the Void's end
pub(super) fn claim_rooms_for_seek_heads(seek_heads: &[SeekHeadPlan], rooms: &mut [Room]) {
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
        room.seek_head_at = at;
        room.seek_head_end = at + plan.rewritten_length;
        room.floor = room.floor.max(room.seek_head_end);
        room.shown_whole = in_one_block(at, plan.rewritten_length + MOST_VOID_HEADER);
    }
}

/// The rewrites of the SeekHeads. The span of each voided SeekHead joins
/// `old_spans`
pub(super) fn seek_head_writes(
    seek_heads: &[SeekHeadPlan],
    rooms: &[Room],
    placing: &Placing,
    delisted: &[Id],
    old_spans: &mut Vec<Placed>,
    segment_data: u64,
) -> Result<Vec<Write>, Error> {
    let mut writes = Vec::new();
    for plan in seek_heads {
        let element = match (&plan.fate, placing.new_seek_head) {
            (SeekHeadFate::Kept, _) | (SeekHeadFate::Pointer, None) => continue,
            (SeekHeadFate::Voided, _) => {
                old_spans.push(plan.read.seek_head);
                continue;
            }
            (SeekHeadFate::Pointer, Some(position)) => pointer_seek_head(position, plan.width),
            (SeekHeadFate::Rewritten { listed, gathered }, _) => {
                let placed = (placing.placed.iter())
                    .filter(|(id, _)| listed.contains(id))
                    .map(|(id, at)| (*id, at - segment_data));
                let later = gathered.iter().flatten().copied();
                let entries: Vec<(Id, u64)> = later.chain(placed).collect();
                let mut left_out = delisted.to_vec();
                if gathered.is_some() {
                    left_out.push(id::SEEK_HEAD);
                }

                rewritten_seek_head(plan, &left_out, &entries)?
            }
        };

        let room = plan.room.map(|room| &rooms[room]);
        writes.push(seek_head_write(plan, element, room)?);
    }

    Ok(writes)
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
        None => at + plan.read.seek_head.len(),
    };
    let outgrew = || refused("a SeekHead outgrew its room".to_owned());
    let mut element = element;
    let mut gap = (until.checked_sub(at + element.length())).ok_or_else(outgrew)?;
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

    // elements right behind the rewrite get their first header with it
    let fill = room.and_then(|room| room.fill.as_ref().filter(|f| f.start < room.void.at));
    if let Some(fill) = fill {
        pieces.push(Piece::Bytes(fill.elements[0].header_bytes()));
    }

    Ok(Write { at, pieces })
}

/// The SeekHead `plan` reads with `added` at its end. The entries of
/// `delisted` and the stale ones leave it
fn rewritten_seek_head(
    plan: &SeekHeadPlan,
    delisted: &[Id],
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
                    let entry = seek_entry(seek.data)?;
                    let removes = entry.0.is_some_and(|target| delisted.contains(&target));
                    let stale = matches!(entry, (Some(target), Some(position))
                        if plan.stale.contains(&(target, position)));
                    if !removes && !stale {
                        out.extend_from_slice(seek.bytes);
                    }
                }
                Rebuilt::Child(other) => out.extend_from_slice(other.bytes),
                Rebuilt::End => {
                    for &(id, position) in added {
                        write_seek(out, id, position, plan.width);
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

/// The ID and the position a Seek's data names, where it has them
fn seek_entry(data: &[u8]) -> Result<(Option<Id>, Option<u64>), Error> {
    let (mut target, mut position) = (None, None);
    for field in children(data)? {
        match field.header.id {
            id::SEEK_ID => target = Some(read_uint(field.data)? as Id),
            id::SEEK_POSITION => position = Some(read_uint(field.data)?),
            _ => {}
        }
    }

    Ok((target, position))
}
