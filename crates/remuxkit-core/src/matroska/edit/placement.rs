use std::io::{BufReader, Read, Seek, SeekFrom};

use super::super::Error;
use super::super::copy::{end_of_unknown_size, ends_cluster, segment_child};
use super::super::ebml::{
    Header, Rebuilt, all_ones, children, read_uint, rebuild_to_end, void_header, write_master,
};
use super::super::id::{self, Id};
use super::super::index::{SEEK_LENGTH, cued_clusters, walk_past_clusters_start, write_seek};
use super::super::layout::{Layout, ListedBySeekHead, MOST_SEEK_HEAD_BYTES, Placed, read_placed};
use super::elements::{Changes, NewElement, Replacement};
use super::refused;
use super::writes::{CutBack, Piece, Plan, Step, Write};

/// A drive writes a block of this many bytes whole or not at all
const ATOMIC_BLOCK: u64 = 512;

/// The largest element an edit compares with its new bytes
const MOST_COMPARED_BYTES: u64 = 64 << 20;

/// The largest Cues an edit reads for the position of the last cluster
const MOST_CUES_BYTES: u64 = 256 << 20;

/// The longest header a Void takes
const MOST_VOID_HEADER: u64 = 9;

/// What becomes of the replaced elements before any is placed
#[derive(Debug, Default)]
struct Sorted {
    /// New values written over the old ones in their own bytes
    values: Vec<Write>,
    /// Elements written into free space
    moved: Vec<(Id, NewElement)>,
    /// The IDs to drop from the SeekHeads
    removed: Vec<Id>,
    /// The spans that become Voids last
    old_spans: Vec<Placed>,
}

/// A Void that moved elements may take. No reader sees the elements inside
/// it until a write at the Void's start shows them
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
    /// The elements as written. A size field may be widened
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

    /// How `elements` fill the Void. They go at its end, and a shorter Void
    /// header shows them. When they do not fit there, they go at the Void's
    /// start. Then the first one's header covers the Void's and shows them.
    /// The write that shows them must lie in one block. `None` when they do
    /// not fit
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
    /// Rewritten from its start without some entries. The entries of the
    /// replaced elements go, and so do the stale ones. The moved elements'
    /// entries come at its end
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
    /// Its entries that name no element of their ID
    stale: Vec<(Id, u64)>,
    /// The Void right after it, among the rooms
    room: Option<usize>,
    /// Its span and the span of that Void
    capacity: u64,
    fate: SeekHeadFate,
    /// The bytes its rewrite takes
    rewritten_length: u64,
}

/// The writes that put the moved elements into the file, and what they
/// make of it
#[derive(Debug, Default)]
struct Placing {
    /// The writes of the elements into free space
    free_space: Vec<Write>,
    /// The writes of Void headers that show the elements in rooms
    shown: Vec<Write>,
    /// Each moved element's ID and where it starts in the file
    placed: Vec<(Id, u64)>,
    /// Where the file ends after the appended elements
    end: u64,
    /// The new SeekHead's position in the Segment's data, when the first
    /// SeekHead points to one
    new_seek_head: Option<u64>,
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
    let mut sorted = sorted(input, changes.replacements)?;
    sorted.values.extend(changes.in_place);
    let past_clusters = past_clusters_of(input, layout, len)?;
    let mut rooms = rooms(input, layout, len, past_clusters.as_ref())?;
    let mut seek_heads = seek_head_plans(input, layout, &rooms, len)?;

    let moved_ids: Vec<Id> = sorted.moved.iter().map(|(id, _)| *id).collect();
    if !assign_entries(&mut seek_heads, &sorted.removed, &moved_ids)? {
        point_to_a_new_seek_head(&mut seek_heads)?;
    }

    claim_rooms_for_seek_heads(&seek_heads, &mut rooms);

    let segment_data = layout.segment.data_at();
    let append_at = segment_end(layout, len);
    let moved = std::mem::take(&mut sorted.moved);
    let mut placing = place_moved(&mut rooms, moved, append_at);
    if (seek_heads.first()).is_some_and(|plan| matches!(plan.fate, SeekHeadFate::Pointer)) {
        append_new_seek_head(&mut placing, &seek_heads, &sorted.removed, segment_data);
    }

    let index = seek_head_writes(&seek_heads, &rooms, &placing, &mut sorted, segment_data)?;
    let appended = placing.end > append_at;
    let mut segment_sized = None;
    if appended {
        let past = past_clusters.as_ref();
        let (last_sized, sized) = appending_writes(input, layout, len, placing.end, past)?;
        sorted.values.extend(last_sized);
        segment_sized = sized;
    }

    Ok(phases(
        sorted,
        placing,
        segment_sized,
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
fn phases(
    sorted: Sorted,
    placing: Placing,
    segment_sized: Option<Write>,
    index: Vec<Write>,
    appended_to: Option<u64>,
) -> Plan {
    let voids = (sorted.old_spans.iter()).map(|old| Write {
        at: old.at,
        pieces: vec![Piece::Bytes(void_header_in_block(old.at, span(old)))],
    });
    let mut plan = Plan::default();
    plan.add_phase(sorted.values);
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

/// The bytes `element` takes, its header included
fn span(element: &Placed) -> u64 {
    element.header.len() as u64 + element.header.size.unwrap_or(0)
}

/// Whether `length` bytes from `at` lie in one block
fn in_one_block(at: u64, length: u64) -> bool {
    length == 0 || at / ATOMIC_BLOCK == (at + length - 1) / ATOMIC_BLOCK
}

/// Where the Segment's data ends. A Segment of unknown size ends with the
/// file
fn segment_end(layout: &Layout, len: u64) -> u64 {
    let segment = layout.segment;
    let end = segment.header.size.map(|size| segment.data_at() + size);

    end.unwrap_or(len).min(len)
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

/// What the Cues tell of the elements past the clusters
#[derive(Debug, Clone, Default)]
struct PastClusters {
    /// Where a walk over them starts
    start: u64,
    /// Where each cluster the listed Cues name starts in the file, in order
    cued: Vec<u64>,
}

impl PastClusters {
    /// Whether an element that ends at `at` meets the chain of top-level
    /// elements. It meets it at a cued cluster, at an element of `chain`, or
    /// at the Segment's `end`
    fn meets(&self, at: u64, chain: &[u64], end: u64) -> bool {
        at == end || self.cued.binary_search(&at).is_ok() || chain.contains(&at)
    }
}

/// What the Cues tell of the elements past the clusters. `None` for a file
/// without a Cluster
fn past_clusters_of<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    len: u64,
) -> Result<Option<PastClusters>, Error> {
    let Some(first_cluster) = layout.first_cluster else {
        return Ok(None);
    };

    let segment_data = layout.segment.data_at();
    let cues = layout.all(id::CUES).find(|cues| layout.is_listed(*cues));
    let data = match cues {
        Some(cues) => read_placed(input, cues, MOST_CUES_BYTES)?,
        None => None,
    };
    let positions = data
        .as_deref()
        .map(cued_clusters)
        .transpose()?
        .unwrap_or_default();
    let end = segment_end(layout, len);
    let start = walk_past_clusters_start(input, &positions, segment_data, first_cluster, end)?;
    let cued = positions
        .iter()
        .filter_map(|position| segment_data.checked_add(*position));

    Ok(Some(PastClusters {
        start,
        cued: cued.collect(),
    }))
}

/// The Voids moved elements may take. Each lies on the chain of top-level
/// elements. It lies ahead of the first Cluster, or after the last cued
/// Cluster. Or it lies after a listed element whose end meets that chain,
/// a cued cluster or the end of the Segment, so a wrong size cannot lead
/// into a cluster. Each is followed by an element or the end of the
/// Segment. A Void that overlaps an element the layout found, or lies in a
/// cued cluster, is left alone. So is anything only the search of the
/// file's end found
fn rooms<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    len: u64,
    past_clusters: Option<&PastClusters>,
) -> Result<Vec<Room>, Error> {
    let end = segment_end(layout, len);
    let first_cluster = layout.first_cluster.unwrap_or(end);
    let mut voids = Vec::new();
    let walked = (layout.elements.iter())
        .filter(|e| e.header.id == id::VOID && e.at < first_cluster && !layout.is_searched(**e));
    for void in walked {
        if followed(input, void.at + span(void), end)? {
            voids.push(*void);
        }
    }

    let empty = PastClusters::default();
    let past = past_clusters.unwrap_or(&empty);
    let mut chain = Vec::new();
    if !past.cued.is_empty() {
        let (chained, starts) = chained_voids(input, past.start, end, true)?;
        voids.extend(chained);
        chain = starts;
    }

    let listed = (layout.elements.iter()).filter(|e| e.at > first_cluster && layout.is_listed(**e));
    for element in listed {
        let meets = (element.end()).is_some_and(|at| past.meets(at, &chain, end));
        if meets && !chain.contains(&element.at) {
            voids.extend(chained_voids(input, element.at, end, false)?.0);
        }
    }

    let mut kept = Vec::new();
    for void in voids {
        let void_end = void.at + span(&void);
        let mut found = layout.elements.iter().filter(|e| e.at != void.at);
        let into_clusters = void.at < first_cluster && void_end > first_cluster;
        let over = |e: &Placed| e.at < void_end && void.at < e.at + span(e);
        let overlaps = into_clusters || void_end > end || found.any(over);
        if !overlaps && !in_cued_cluster(input, void, &past.cued)? {
            kept.push(void);
        }
    }

    kept.sort_by_key(|void| void.at);
    kept.dedup_by_key(|void| void.at);
    let rooms = kept.into_iter().map(|void| Room {
        void,
        floor: void.data_at(),
        seek_head: None,
        shown_whole: false,
        taken: Vec::new(),
        fill: None,
    });
    Ok(rooms.collect())
}

/// Whether `void` lies inside the last of the `cued` clusters that starts
/// before it
fn in_cued_cluster<R: Read + Seek>(
    input: &mut BufReader<R>,
    void: Placed,
    cued: &[u64],
) -> Result<bool, Error> {
    let before = cued.partition_point(|at| *at < void.at);
    let Some(&cluster) = before.checked_sub(1).and_then(|n| cued.get(n)) else {
        return Ok(false);
    };

    input.seek(SeekFrom::Start(cluster))?;
    let header = Header::read(input).ok().flatten();
    let cluster = header
        .filter(|header| header.id == id::CLUSTER)
        .map(|header| Placed {
            at: cluster,
            header,
        });
    let end = cluster.map(|cluster| cluster.end());

    Ok(match end {
        Some(Some(end)) => void.at < end,
        // the end of a cluster of unknown size goes unread, so the Void may lie in it
        Some(None) => true,
        None => false,
    })
}

/// The Voids on the chain of top-level elements that starts at `from`, up
/// to `end`, and where each element of the chain starts. Each Void is
/// followed by an element or `end`. The chain steps over Clusters with
/// `over_clusters`, else stops at the first. It stops at an element of
/// unknown size, at one it cannot read, and at one that cannot be a child
/// of a Segment
fn chained_voids<R: Read + Seek>(
    input: &mut BufReader<R>,
    from: u64,
    end: u64,
    over_clusters: bool,
) -> Result<(Vec<Placed>, Vec<u64>), Error> {
    let mut voids = Vec::new();
    let mut starts = Vec::new();
    let mut at = from;
    while at < end {
        input.seek(SeekFrom::Start(at))?;
        let Ok(Some(header)) = Header::read(input) else {
            break;
        };
        let stops_here = header.id == id::CLUSTER && at != from && !over_clusters;
        if !segment_child(header.id) || stops_here {
            break;
        }

        let element = Placed { at, header };
        let Some(next) = element.end().filter(|next| *next <= end) else {
            break;
        };

        starts.push(at);
        if header.id == id::VOID && followed(input, next, end)? {
            voids.push(element);
        }

        at = next;
    }

    Ok((voids, starts))
}

/// Whether `at` is `end`, or the start of an element that may follow a
/// Void in a Segment
fn followed<R: Read + Seek>(input: &mut BufReader<R>, at: u64, end: u64) -> Result<bool, Error> {
    if at == end {
        return Ok(true);
    }

    input.seek(SeekFrom::Start(at))?;
    let next = Header::read(input).ok().flatten();

    Ok(next.is_some_and(|header| ends_cluster(header.id) || header.id == id::VOID))
}

/// Each SeekHead with its stale entries and the room right after it
fn seek_head_plans<'a, R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &'a Layout,
    rooms: &[Room],
    len: u64,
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
            stale: stale_entries(input, layout, read, len)?,
            room,
            capacity: span(&read.seek_head) + after,
            fate: SeekHeadFate::Kept,
            rewritten_length: 0,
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
            (id::CLUSTER, Some(at)) => {
                input.seek(SeekFrom::Start(at))?;
                let header = Header::read(input).ok().flatten();
                header.is_some_and(|header| header.id == id::CLUSTER)
            }
            (_, Some(at)) => (layout.elements.iter()).any(|e| e.at == at && e.header.id == target),
        };
        if !found {
            stale.push((target, position));
        }
    }

    Ok(stale)
}

/// Settles what becomes of each SeekHead. The entries of `removed` leave
/// every one, and so do the stale ones. Each of `listed` goes to the first
/// SeekHead with room for it. A SeekHead left with no entry becomes a Void.
/// Returns whether every entry found room
fn assign_entries(
    seek_heads: &mut [SeekHeadPlan],
    removed: &[Id],
    listed: &[Id],
) -> Result<bool, Error> {
    let mut assigned: Vec<Vec<Id>> = vec![Vec::new(); seek_heads.len()];
    let mut kept_entries = Vec::new();
    for plan in seek_heads.iter() {
        let kept = rewritten_seek_head(plan, removed, &[])?;
        let leaves = |entry: &&(Id, u64)| removed.contains(&entry.0) || plan.stale.contains(entry);
        let entries = plan.read.entries.iter().filter(|e| !leaves(e)).count();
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
        let removes = plan.read.entries.iter().any(|(id, _)| removed.contains(id));
        let touched = removes || !plan.stale.is_empty();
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

/// Makes the first SeekHead point to a new one at the end. The new one
/// lists every element. The later SeekHeads become Voids. Fails without a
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

/// Appends a SeekHead with every entry of `seek_heads` but some. The
/// entries of `removed`, the stale ones and those that name a SeekHead stay
/// out. Then come the entries of the moved elements
fn append_new_seek_head(
    placing: &mut Placing,
    seek_heads: &[SeekHeadPlan],
    removed: &[Id],
    segment_data: u64,
) {
    let mut entries = Vec::new();
    for plan in seek_heads {
        for &(id, position) in &plan.read.entries {
            let left_out = id == id::SEEK_HEAD
                || removed.contains(&id)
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
    placing.new_seek_head = Some(placing.end - segment_data);
    placing.free_space.push(Write {
        at: placing.end,
        pieces: vec![Piece::Bytes(bytes.clone())],
    });
    placing.end += bytes.len() as u64;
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
            let fill = room.fill(room.with(&element))?;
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

/// The rewrites of the SeekHeads. A voided SeekHead's span joins the old
/// spans of `sorted`
fn seek_head_writes(
    seek_heads: &[SeekHeadPlan],
    rooms: &[Room],
    placing: &Placing,
    sorted: &mut Sorted,
    segment_data: u64,
) -> Result<Vec<Write>, Error> {
    let mut writes = Vec::new();
    for plan in seek_heads {
        let element = match (&plan.fate, placing.new_seek_head) {
            (SeekHeadFate::Kept, _) | (SeekHeadFate::Pointer, None) => continue,
            (SeekHeadFate::Voided, _) => {
                sorted.old_spans.push(plan.read.seek_head);
                continue;
            }
            (SeekHeadFate::Pointer, Some(position)) => pointer_seek_head(position),
            (SeekHeadFate::Rewritten { listed }, _) => {
                let entries: Vec<(Id, u64)> = (placing.placed.iter())
                    .filter(|(id, _)| listed.contains(id))
                    .map(|(id, at)| (*id, at - segment_data))
                    .collect();
                rewritten_seek_head(plan, &sorted.removed, &entries)?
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
        None => at + span(&plan.read.seek_head),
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

    Ok(Write { at, pieces })
}

/// The writes that go with elements appended up to `end`. One gives the
/// last element its real size when it has none. One gives the Segment its
/// new size. Fails when another Segment follows, when the file ends inside
/// the Segment, or when a size field is too short
fn appending_writes<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    len: u64,
    end: u64,
    past_clusters: Option<&PastClusters>,
) -> Result<(Option<Write>, Option<Write>), Error> {
    let segment = layout.segment;
    let Some(size) = segment.header.size else {
        return Ok((last_element_sized(input, layout, len, past_clusters)?, None));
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
    let last_sized = last_element_sized(input, layout, segment_end, past_clusters)?;

    Ok((last_sized, Some(segment_sized)))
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

/// The SeekHead `plan` reads with `added` at its end. The entries of
/// `removed` and the stale ones leave it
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
                    let entry = seek_entry(seek.data)?;
                    let removes = entry.0.is_some_and(|target| removed.contains(&target));
                    let stale = matches!(entry, (Some(target), Some(position))
                        if plan.stale.contains(&(target, position)));
                    if !removes && !stale {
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

/// The size field of the last top-level element before `end`, written with
/// its real size when it has none. `None` when its size is known.
///
/// The walk to it starts where `past_clusters` says. A listed element past
/// the first Cluster that ends at `end` or at a cued cluster may start it
/// further on. Fails when an element runs past `end`, and when the field is
/// too short for the size
fn last_element_sized<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    end: u64,
    past_clusters: Option<&PastClusters>,
) -> Result<Option<Write>, Error> {
    let (Some(first_cluster), Some(past)) = (layout.first_cluster, past_clusters) else {
        return Ok(None);
    };

    let listed = (layout.elements.iter()).filter(|e| {
        let meets = e.end().is_some_and(|at| past.meets(at, &[], end));
        e.at > first_cluster && meets && layout.is_listed(**e)
    });
    let mut at = listed.map(|e| e.at).fold(past.start, u64::max);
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

    if at > end {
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
