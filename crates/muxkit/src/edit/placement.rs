use std::io::{BufReader, Read, Seek, SeekFrom};

use super::super::Error;
use super::super::chain::CuedClusters;
use super::super::id::{self, Id};
use super::super::index::{PositionWidth, SEEK_LENGTH};
use super::super::layout::{Layout, Placed, read_placed};
use super::appending::{AppendingWrites, appending_writes, may_write_past_segment};
use super::elements::{Changes, NewElement, Replacement};
use super::moved_elements::{
    FRONT_KINDS, Listed, Listing, Moved, Target, append_moved, list_and_place,
};
use super::pass_phases::{PassCut, PassWrites, pass_steps};
use super::refused;
use super::rooms::rooms_for_moved_elements;
use super::seek_head_plan::{
    SeekHeadFate, entries_for_a_new_seek_head, points_to_seek_head, seek_head_writes,
};
use super::writes::{CutBack, Piece, Plan, Write, in_one_block};

/// The largest element an edit compares with its new bytes
const MOST_COMPARED_BYTES: u64 = 64 << 20;

/// What becomes of the replaced elements before any is placed
#[derive(Debug, Default)]
struct SortedReplacements {
    /// New values written over the old ones in their own bytes
    values: Vec<Write>,
    /// Elements written into free space
    moved: Vec<Moved>,
    /// The IDs whose entries leave the SeekHeads
    delisted: Vec<Id>,
    /// The spans that become Voids last
    old_spans: Vec<Placed>,
}

impl SortedReplacements {
    /// Moves `element` out of its place as it is. Info and Tracks go to the
    /// front. Any other kind goes past the end of the Segment, and comes
    /// back only where room is left
    fn make_room(&mut self, element: Placed) {
        let id = element.header.id;
        let target = match FRONT_KINDS.contains(&id) {
            true => Target::Front,
            false => Target::End,
        };
        let mut moved = Moved::as_it_is(element, target);
        moved.from_front = true;
        self.delisted.push(id);
        self.old_spans.push(element);
        self.moved.push(moved);
    }
}

/// What the new bytes of a replaced element make of the old
enum ValueChange {
    Unchanged,
    /// The bytes that differ lie in one block. The write puts them over the
    /// old ones
    InPlace(Write),
    Moves,
}

/// What the listed Cues tell of the clusters, read from the file when a
/// pass first needs it and kept for the passes after it. A plan tries
/// several passes on one file, and the Cues of a film take megabytes
#[derive(Debug, Default)]
pub(super) struct CuesOnce {
    /// `None` until the Cues are read
    read: Option<Option<CuedClusters>>,
}

impl CuesOnce {
    /// `cued_clusters_of` the file `layout` describes
    fn get<R: Read + Seek>(
        &mut self,
        input: &mut BufReader<R>,
        layout: &Layout,
    ) -> Result<Option<&CuedClusters>, Error> {
        if self.read.is_none() {
            self.read = Some(cued_clusters_of(input, layout)?);
        }

        Ok(self.read.as_ref().and_then(Option::as_ref))
    }
}

/// The first pass of a plan, with what a second pass may finish
pub(super) struct PassOne {
    pub(super) plan: Plan,
    /// The elements the pass put past the end of the Segment that are bound
    /// for the front, with where each starts
    pub(super) bound_for_front: Vec<(Id, u64)>,
    /// Whether the first SeekHead points to others once the pass is done
    pub(super) first_seek_head_points: bool,
}

/// The first pass of the plan of `changes`, with `room_makers` moved out of
/// the way. The elements go into rooms, else past the end of the Segment.
/// A failure before the Segment's size lists them cuts the file back to its
/// length before the edit. `cues` reads the Cues for the first pass that
/// needs them
pub(super) fn pass_one<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    changes: &Changes,
    room_makers: &[Placed],
    cues: &mut CuesOnce,
) -> Result<PassOne, Error> {
    let len = input.seek(SeekFrom::End(0))?;
    let mut replaced = sort_replacements(input, &changes.replacements, layout.first_cluster)?;
    replaced.values.extend(changes.in_place.iter().cloned());
    for element in room_makers {
        replaced.make_room(*element);
    }

    let past_segment = may_write_past_segment(input, layout, len);
    let cued = cues.get(input, layout)?;
    let width = position_width(layout, &replaced.moved, len);
    let may_append = past_segment.is_ok();
    let mut listed = settle_moved(input, layout, &mut replaced, cued, may_append, width)?;
    let first_fate = listed.seek_heads.first().map(|plan| &plan.fate);
    let pointer_made = matches!(first_fate, Some(SeekHeadFate::Pointer));
    let first_points =
        (listed.seek_heads.first()).is_some_and(|p| points_to_seek_head(&p.read.entries));
    let to_append = AppendingNeeds {
        delisted: &replaced.delisted,
        pointer_made,
        width,
    };
    let appending =
        append_past_segment(input, layout, &mut listed, &to_append, cued, past_segment)?;
    let bound_for_front = std::mem::take(&mut listed.placing.bound_for_front);
    let plan = finish_pass(input, layout, listed, replaced, appending, len)?;

    Ok(PassOne {
        plan,
        bound_for_front,
        first_seek_head_points: pointer_made || first_points,
    })
}

/// The width of the positions the SeekHeads gain in a pass of `moved` on a
/// file of `len` bytes. It holds the end of the file once every moved
/// element, every SeekHead and a new SeekHead with every entry go past it
fn position_width(layout: &Layout, moved: &[Moved], len: u64) -> PositionWidth {
    let moved_bytes: u64 = moved.iter().map(|moved| moved.element.length()).sum();
    let seek_heads: u64 = layout
        .seek_heads
        .iter()
        .map(|read| read.seek_head.len())
        .sum();
    // the extra entry is the one a pointer gives the new SeekHead itself
    let new_entries = (moved.len() as u64 + 1) * SEEK_LENGTH as u64;

    PositionWidth::for_positions_up_to(len + moved_bytes + seek_heads + new_entries)
}

/// Lists the moved elements of `replaced` and puts them into rooms. Without
/// `may_append`, nothing may go past the end of the Segment. An element
/// bound for the front then takes any room
fn settle_moved<'a, R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &'a Layout,
    replaced: &mut SortedReplacements,
    cued: Option<&CuedClusters>,
    may_append: bool,
    width: PositionWidth,
) -> Result<Listed<'a>, Error> {
    let rooms = rooms_for_moved_elements(input, layout, cued)?;
    let mut moved = std::mem::take(&mut replaced.moved);
    if !may_append {
        let front = moved
            .iter_mut()
            .filter(|moved| moved.target == Target::Front);
        front.for_each(|moved| moved.target = Target::AnyRoom);
    }

    let listing = Listing::PointerWhenFull;
    let delisted = &replaced.delisted;
    let listed = list_and_place(input, layout, rooms, moved, delisted, listing, width)?;

    listed.ok_or_else(|| refused("the SeekHeads cannot list the moved elements".to_owned()))
}

/// What the appending of a first pass needs to know
struct AppendingNeeds<'a> {
    /// The IDs whose entries leave the SeekHeads
    delisted: &'a [Id],
    /// Whether the first SeekHead points to a new one past the end
    pointer_made: bool,
    width: PositionWidth,
}

/// Lays out past the end of the Segment the moved elements no room took,
/// with a new SeekHead when the first points to one. Returns the writes
/// that go with them. `None` when nothing goes there. Fails with the error
/// of `past_segment` when bytes follow the Segment that are not an edit's
/// leftovers
fn append_past_segment<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    listed: &mut Listed,
    to_append: &AppendingNeeds,
    cued: Option<&CuedClusters>,
    past_segment: Result<(), Error>,
) -> Result<Option<AppendingWrites>, Error> {
    if listed.placing.appended.is_empty() && !to_append.pointer_made {
        return Ok(None);
    }

    past_segment?;
    let new_seek_head = (to_append.pointer_made)
        .then(|| entries_for_a_new_seek_head(&listed.seek_heads, to_append.delisted));
    let segment_data = layout.segment.data_at();
    let append_at = layout.segment_end();
    let placing = &mut listed.placing;
    append_moved(
        placing,
        append_at,
        segment_data,
        new_seek_head,
        to_append.width,
    );
    let len = input.seek(SeekFrom::End(0))?;

    appending_writes(input, layout, len, placing.end, cued).map(Some)
}

/// The steps of a first pass from where its elements go. With `appending`,
/// a failure before the Segment's size cuts the file back to `len`
fn finish_pass<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    listed: Listed,
    mut replaced: SortedReplacements,
    appending: Option<AppendingWrites>,
    len: u64,
) -> Result<Plan, Error> {
    let Listed {
        rooms,
        seek_heads,
        placing,
    } = listed;
    let segment_data = layout.segment.data_at();
    let index = seek_head_writes(
        &seek_heads,
        &rooms,
        &placing,
        &replaced.delisted,
        &mut replaced.old_spans,
        segment_data,
    )?;
    let mut writes = PassWrites {
        values: replaced.values,
        free_space: placing.free_space,
        shown: placing.shown,
        segment_grown: None,
        index,
    };
    let appended = appending.is_some();
    let cut = match appending {
        Some(appending) => {
            writes.values.extend(appending.last_sized);
            writes.segment_grown = appending.segment_sized;
            PassCut::To(placing.end)
        }
        None => PassCut::DeadEnd,
    };

    let unlisted_writes = writes.unlisted();
    let mut plan = pass_steps(input, layout, writes, replaced.old_spans, cut)?;
    if appended {
        plan.cut_back = Some(CutBack {
            length: len,
            unlisted_writes,
        });
    }

    Ok(plan)
}

/// Each replacement as a change of values in place, or as an element to
/// move. Info and Tracks are bound for the front, ahead of `first_cluster`
fn sort_replacements<R: Read + Seek>(
    input: &mut BufReader<R>,
    replacements: &[Replacement],
    first_cluster: Option<u64>,
) -> Result<SortedReplacements, Error> {
    let mut sorted = SortedReplacements::default();
    for replacement in replacements {
        let Some(new) = &replacement.new else {
            sorted.delisted.push(replacement.id);
            sorted.old_spans.extend(&replacement.old);
            continue;
        };

        let change = match replacement.listed_anew {
            true => ValueChange::Moves,
            false => value_change(input, &replacement.old, new)?,
        };
        match change {
            ValueChange::Unchanged => {}
            ValueChange::InPlace(write) => sorted.values.push(write),
            ValueChange::Moves => {
                let target = match FRONT_KINDS.contains(&replacement.id) {
                    true => Target::Front,
                    false => Target::AnyRoom,
                };
                let front = |old: &Placed| first_cluster.is_some_and(|at| old.at < at);
                sorted.delisted.push(replacement.id);
                sorted.moved.push(Moved {
                    id: replacement.id,
                    element: new.clone(),
                    target,
                    from_front: replacement.old.iter().any(front),
                });
                sorted.old_spans.extend(&replacement.old);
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
