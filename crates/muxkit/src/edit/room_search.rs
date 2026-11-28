use std::io::{BufReader, Read, Seek, SeekFrom};

use super::super::Error;
use super::super::id::{self, Id};
use super::super::index::seek_entries;
use super::super::layout::{Layout, MOST_SEEK_HEAD_BYTES, Placed, read_placed};
use super::elements::Changes;
use super::front_return::return_to_front;
use super::moved_elements::FRONT_KINDS;
use super::placement::{CuesOnce, PassOne, pass_one};
use super::plan_overlay::PlanOverlay;
use super::seek_head_plan::points_to_seek_head;
use super::voids::front_chain;
use super::writes::Plan;

/// The kinds an edit may move past the clusters to make room in front
const MOVABLE_KINDS: [Id; 4] = [id::TAGS, id::CHAPTERS, id::ATTACHMENTS, id::CUES];

/// The largest element an edit moves out of the way to make room in front
const MOST_MOVED_OUT_BYTES: u64 = 1 << 20;

/// How many elements an edit moves out of the way at most
const MOST_ROOM_MAKERS: usize = 8;

/// How many of the elements it may move out of the way an edit tries in
/// each round, the cheapest first
const MOST_TRIED_A_ROUND: usize = 4;

/// How far a plan leaves the file from what readers that walk it from its
/// start need. Less is better, in the order of the fields
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Score {
    /// The kinds of Info and Tracks the file holds with no instance ahead
    /// of the first Cluster
    front_kinds_away: usize,
    /// Whether the first SeekHead lists another SeekHead
    first_seek_head_points: bool,
    /// The bytes the file grows by
    growth: u64,
}

impl Score {
    /// Whether front-to-back readers find all they need in front
    fn is_whole(&self) -> bool {
        self.front_kinds_away == 0 && !self.first_seek_head_points
    }
}

/// A plan tried in the search for room, with the element it moved out of
/// the way last
struct Trial {
    score: Score,
    plan: Plan,
    room_maker: Option<Placed>,
}

/// The plan that writes `changes` into the file `layout` describes.
///
/// A new value that changes bytes of one block alone is written over the
/// old one. Each other element goes into a Void that holds it, else past
/// the end of the Segment. Info and Tracks go ahead of the first Cluster,
/// through a second pass where need be. So do Info and Tracks that lie
/// past the clusters, where a Void in front holds them. When the Voids in
/// front are too small, small elements beside them move out of the way,
/// the fewest bytes first
pub(super) fn plan<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    changes: Changes,
) -> Result<Plan, Error> {
    let mut cues = CuesOnce::default();
    let first = two_pass_plan(input, layout, &changes, &[], &mut cues)?;
    let mut best = Trial {
        score: score(input, layout, &first)?,
        plan: first,
        room_maker: None,
    };
    let mut room_makers = Vec::new();
    while !best.score.is_whole() && room_makers.len() < MOST_ROOM_MAKERS {
        let mut round: Option<Trial> = None;
        let candidates = candidates_for_room(layout, &changes, &room_makers);
        for candidate in candidates.into_iter().take(MOST_TRIED_A_ROUND) {
            let mut tried = room_makers.clone();
            tried.push(candidate);
            let plan = match two_pass_plan(input, layout, &changes, &tried, &mut cues) {
                Ok(plan) => plan,
                Err(Error::Format(_)) => continue,
                Err(error) => return Err(error),
            };
            let score = score(input, layout, &plan)?;
            let whole = score.is_whole();
            if round.as_ref().is_none_or(|trial| score < trial.score) {
                round = Some(Trial {
                    score,
                    plan,
                    room_maker: Some(candidate),
                });
            }

            if whole {
                break;
            }
        }

        let Some(trial) = round else {
            break;
        };
        room_makers.extend(trial.room_maker);
        if trial.score < best.score {
            best = trial;
        }
    }

    Ok(best.plan)
}

/// The plan of `changes` with `room_makers` moved out of the way. A second
/// pass brings back the front elements the first put past the end, and
/// gathers the SeekHeads again behind a first one that points to others.
/// `cues` holds what the Cues tell, read once for every plan tried
fn two_pass_plan<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    changes: &Changes,
    room_makers: &[Placed],
    cues: &mut CuesOnce,
) -> Result<Plan, Error> {
    let PassOne {
        mut plan,
        bound_for_front,
        first_seek_head_points,
    } = pass_one(input, layout, changes, room_makers, cues)?;
    if bound_for_front.is_empty() && !first_seek_head_points {
        return Ok(plan);
    }

    if let Some(steps) = return_to_front(input, layout, &plan, &bound_for_front)? {
        plan.steps.extend(steps);
    }

    Ok(plan)
}

/// How `plan` leaves the file `layout` describes. The elements from the
/// start of the Segment's data to the first Cluster are what readers that
/// walk the file from its start find
fn score<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    plan: &Plan,
) -> Result<Score, Error> {
    let len = input.seek(SeekFrom::End(0))?;
    let mut overlay = PlanOverlay::reader(input, &plan.steps)?;
    let after_len = overlay.seek(SeekFrom::End(0))?;
    let front_end = layout.first_cluster.unwrap_or(after_len);
    let front = front_chain(&mut overlay, layout.segment.data_at(), front_end)?;
    let first_seek_head = front.iter().find(|e| e.header.id == id::SEEK_HEAD);
    let data = match first_seek_head {
        Some(seek_head) => read_placed(&mut overlay, *seek_head, MOST_SEEK_HEAD_BYTES)?,
        None => None,
    };
    let entries = (data.and_then(|data| seek_entries(&data).ok())).unwrap_or_default();
    let held = |id: &&Id| layout.all(**id).next().is_some();
    let away = |id: &&Id| !front.iter().any(|e| e.header.id == **id);

    Ok(Score {
        front_kinds_away: FRONT_KINDS.iter().filter(held).filter(away).count(),
        first_seek_head_points: points_to_seek_head(&entries),
        growth: after_len.saturating_sub(len),
    })
}

/// The elements an edit may move to make room in front, and Info and
/// Tracks that lie past the clusters alone. Info and Tracks come first,
/// since they come back. The others follow, the smallest first
fn candidates_for_room(layout: &Layout, changes: &Changes, room_makers: &[Placed]) -> Vec<Placed> {
    let Some(first_cluster) = layout.first_cluster else {
        return Vec::new();
    };

    let replaced = (changes.replacements.iter()).flat_map(|replacement| &replacement.old);
    let freed: Vec<u64> = (replaced.map(|old| old.at))
        .chain(room_makers.iter().map(|element| element.at))
        .collect();
    let mut candidates = beside_free_stretches(layout, first_cluster, &freed);
    for element in front_kinds_past_clusters(layout, first_cluster) {
        if !freed.contains(&element.at) && !candidates.contains(&element) {
            candidates.push(element);
        }
    }

    candidates.sort_by_key(|e| (!FRONT_KINDS.contains(&e.header.id), e.len()));
    candidates
}

/// The elements ahead of `first_cluster` right before or after a run of
/// Voids and `freed` spans. Each takes at most `MOST_MOVED_OUT_BYTES`
fn beside_free_stretches(layout: &Layout, first_cluster: u64, freed: &[u64]) -> Vec<Placed> {
    let front: Vec<Placed> = (layout.elements.iter())
        .filter(|e| e.at < first_cluster && !layout.is_searched(**e))
        .copied()
        .collect();
    let free = |e: &Placed| e.header.id == id::VOID || freed.contains(&e.at);
    let movable = |e: &Placed| {
        let id = e.header.id;
        let kind = FRONT_KINDS.contains(&id) || MOVABLE_KINDS.contains(&id);
        let small = e.header.size.is_some() && e.len() <= MOST_MOVED_OUT_BYTES;
        kind && small && !free(e) && layout.all(id).count() == 1
    };

    let mut beside = Vec::new();
    for (n, element) in front.iter().enumerate() {
        if !free(element) {
            continue;
        }

        let Stretch { first, last } = free_stretch(&front, n, free);
        let earlier = first.checked_sub(1).map(|n| front[n]);
        let earlier = earlier.filter(|e| e.end() == Some(front[first].at));
        let later = front.get(last + 1).copied();
        let later = later.filter(|e| front[last].end() == Some(e.at));
        for element in earlier.into_iter().chain(later) {
            if movable(&element) && !beside.contains(&element) {
                beside.push(element);
            }
        }
    }

    beside
}

/// The one Info and the one Tracks that lie past `first_cluster`, where the
/// file holds no other of its kind
fn front_kinds_past_clusters(layout: &Layout, first_cluster: u64) -> Vec<Placed> {
    let alone_past_clusters = |id: Id| {
        let mut instances = layout.all(id);
        let only = instances.next().filter(|_| instances.next().is_none())?;
        let sized = only.header.size.is_some() && !layout.is_searched(only);
        (only.at > first_cluster && sized).then_some(only)
    };

    FRONT_KINDS
        .into_iter()
        .filter_map(alone_past_clusters)
        .collect()
}

/// The first and the last place of elements one after another in a list
struct Stretch {
    first: usize,
    last: usize,
}

/// The stretch of `front` around place `n` whose elements are `free` and
/// follow one another
fn free_stretch(front: &[Placed], n: usize, free: impl Fn(&Placed) -> bool) -> Stretch {
    let joined = |earlier: usize| front[earlier].end() == Some(front[earlier + 1].at);
    let mut first = n;
    while first > 0 && free(&front[first - 1]) && joined(first - 1) {
        first -= 1;
    }

    let mut last = n;
    while last + 1 < front.len() && free(&front[last + 1]) && joined(last) {
        last += 1;
    }

    Stretch { first, last }
}
