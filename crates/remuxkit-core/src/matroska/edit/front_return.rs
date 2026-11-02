use std::io::{BufReader, Read, Seek};

use super::super::Error;
use super::super::id::Id;
use super::super::layout::{Layout, Placed};
use super::moved_elements::{Listing, Moved, Target, list_and_place};
use super::pass_phases::{PassCut, PassWrites, pass_steps};
use super::plan_overlay::PlanOverlay;
use super::rooms::{Room, rooms_for_moved_elements};
use super::seek_head_plan::seek_head_writes;
use super::writes::{Plan, Step};

/// What one try at bringing elements back to the front comes to
enum FrontReturn {
    Steps(Vec<Step>),
    /// These IDs found no room ahead of the first Cluster
    LeftOut(Vec<Id>),
    /// The SeekHeads cannot list the elements this way
    Unlisted,
}

/// The steps that bring what a first pass put past the end of the Segment
/// back ahead of the first Cluster. `bound_for_front` names each element
/// with where it starts once `first` is done. `None` when nothing comes
/// back.
///
/// Each element goes into a Void ahead of the first Cluster, and the
/// SeekHeads then list it there. A first SeekHead that points to others
/// past the clusters lists every element again, where its room holds them.
/// The copies past the end are cut off where they end the file, and become
/// Voids elsewhere
pub(super) fn return_to_front<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    first: &Plan,
    bound_for_front: &[(Id, u64)],
) -> Result<Option<Vec<Step>>, Error> {
    let Some(first_cluster) = layout.first_cluster else {
        return Ok(None);
    };

    let mut overlay = PlanOverlay::reader(input, &first.steps)?;
    // the copies and the SeekHeads past the clusters are all listed
    let after = match Layout::read_listed(&mut overlay) {
        Ok(after) => after,
        Err(Error::Format(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let bound: Vec<Placed> = (bound_for_front.iter())
        .filter_map(|&(id, at)| {
            let mut found = after.elements.iter();
            found.find(|e| e.at == at && e.header.id == id).copied()
        })
        .collect();

    // gathering the SeekHeads again is worth a pass of its own
    for listing in [Listing::GatherIntoFirst, Listing::AsTheyFit] {
        let mut still_bound = bound.clone();
        while listing == Listing::GatherIntoFirst || !still_bound.is_empty() {
            match steps_home(&mut overlay, &after, &still_bound, first_cluster, listing) {
                Ok(FrontReturn::Steps(steps)) => return Ok(Some(steps)),
                Ok(FrontReturn::LeftOut(ids)) => {
                    still_bound.retain(|element| !ids.contains(&element.header.id))
                }
                Ok(FrontReturn::Unlisted) | Err(Error::Format(_)) => break,
                Err(error) => return Err(error),
            }
        }
    }

    Ok(None)
}

/// The steps that bring `bound` back ahead of `first_cluster` in the file
/// `after` describes, its SeekHeads listed as `listing` allows
fn steps_home<R: Read + Seek>(
    input: &mut BufReader<R>,
    after: &Layout,
    bound: &[Placed],
    first_cluster: u64,
    listing: Listing,
) -> Result<FrontReturn, Error> {
    let rooms = rooms_for_moved_elements(input, after, None)?;
    let rooms: Vec<Room> = (rooms.into_iter())
        .filter(|room| room.void.at < first_cluster)
        .collect();
    let moved = (bound.iter()).map(|element| Moved::as_it_is(*element, Target::Front));
    let ids: Vec<Id> = bound.iter().map(|element| element.header.id).collect();
    let Some(listed) = list_and_place(input, after, rooms, moved.collect(), &ids, listing)? else {
        return Ok(FrontReturn::Unlisted);
    };
    if !listed.placing.appended.is_empty() {
        let left_out = listed
            .placing
            .appended
            .iter()
            .map(|moved| moved.id)
            .collect();
        return Ok(FrontReturn::LeftOut(left_out));
    }

    let segment_data = after.segment.data_at();
    let mut freed = bound.to_vec();
    let placing = &listed.placing;
    let seek_heads = &listed.seek_heads;
    let index = seek_head_writes(
        seek_heads,
        &listed.rooms,
        placing,
        &ids,
        &mut freed,
        segment_data,
    )?;
    let writes = PassWrites {
        free_space: listed.placing.free_space,
        shown: listed.placing.shown,
        index,
        ..PassWrites::default()
    };
    let plan = pass_steps(input, after, writes, freed, PassCut::DeadEnd)?;

    Ok(FrontReturn::Steps(plan.steps))
}
