use std::io::{BufReader, Read, Seek, SeekFrom};

use super::super::Error;
use super::super::id::{self, Id};
use super::super::layout::{Layout, Placed};
use super::elements::NewElement;
use super::rooms::{Room, writes_of_room};
use super::seek_head_plan::{
    SeekHeadPlan, assign_entries, claim_rooms_for_seek_heads, gather_into_first,
    point_to_a_new_seek_head, seek_head_plans,
};
use super::writes::{Piece, Write};

/// The kinds a reader that walks the file from its start needs ahead of the
/// clusters
pub(super) const FRONT_KINDS: [Id; 2] = [id::INFO, id::TRACKS];

/// The largest element other than Info and Tracks that a second pass
/// brings back ahead of the first Cluster
const MOST_RETURNED_BYTES: u64 = 1 << 20;

/// Where a moved element may go
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    /// A room anywhere, else past the end of the Segment. Once an element
    /// bound for the front goes past the end, only a room past the first
    /// Cluster
    AnyRoom,
    /// A room ahead of the first Cluster, else past the end of the Segment.
    /// A second pass then brings it back to the front
    Front,
    /// Past the end of the Segment, out of the way of the front elements
    End,
}

/// An element an edit writes in a new place
#[derive(Debug, Clone)]
pub(super) struct Moved {
    pub(super) id: Id,
    pub(super) element: NewElement,
    pub(super) target: Target,
    /// Whether it lay ahead of the first Cluster. A second pass may bring
    /// it back there from past the end
    pub(super) from_front: bool,
}

impl Moved {
    /// `element` as the file holds it, read from its place when written
    pub(super) fn as_it_is(element: Placed, target: Target) -> Moved {
        let length = element.header.size.unwrap_or(0);
        Moved {
            id: element.header.id,
            element: NewElement {
                header: element.header,
                data: vec![Piece::Kept {
                    from: element.data_at(),
                    length,
                }],
            },
            target,
            from_front: false,
        }
    }

    /// Whether a second pass may bring it back ahead of the first Cluster,
    /// once it lies past the end of the Segment
    pub(super) fn is_bound_for_front(&self) -> bool {
        let small = self.element.length() <= MOST_RETURNED_BYTES;
        self.target == Target::Front || (self.from_front && small)
    }
}

/// The writes that put the moved elements into the file, and what they
/// make of it
#[derive(Debug, Default)]
pub(super) struct Placing {
    /// The writes of the elements into free space
    pub(super) free_space: Vec<Write>,
    /// The writes of Void headers that show the elements in rooms
    pub(super) shown: Vec<Write>,
    /// Each moved element's ID and where it starts in the file
    pub(super) placed: Vec<(Id, u64)>,
    /// The elements no room took, before they are laid out past the end
    pub(super) appended: Vec<Moved>,
    /// The elements past the end of the Segment that are bound for the
    /// front, with where each starts
    pub(super) bound_for_front: Vec<(Id, u64)>,
    /// Where the file ends after the appended elements
    pub(super) end: u64,
    /// The new SeekHead's position in the Segment's data, when the first
    /// SeekHead points to one
    pub(super) new_seek_head: Option<u64>,
}

impl Placing {
    /// Adds the write of `moved` past the elements appended so far
    pub(super) fn append(&mut self, moved: Moved) {
        self.free_space.push(Write {
            at: self.end,
            pieces: moved.element.pieces(),
        });
        self.placed.push((moved.id, self.end));
        if moved.is_bound_for_front() {
            self.bound_for_front.push((moved.id, self.end));
        }

        self.end += moved.element.length();
    }
}

/// How a pass lists the moved elements when the SeekHeads have no room
/// for them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Listing {
    /// The first SeekHead points to a new one past the end
    PointerWhenFull,
    /// The first SeekHead takes the entries of the later ones, which it
    /// points to alone
    GatherIntoFirst,
    /// Each SeekHead keeps its place, so they must hold the entries
    AsTheyFit,
}

/// The rooms of a pass, its SeekHeads, and how the moved elements fill the
/// rooms
pub(super) struct Listed<'a> {
    pub(super) rooms: Vec<Room>,
    pub(super) seek_heads: Vec<SeekHeadPlan<'a>>,
    pub(super) placing: Placing,
}

/// Settles which SeekHeads list `moved`, then puts the elements into
/// `rooms`. The entries of `delisted` leave the SeekHeads. `None` when the
/// SeekHeads cannot list the elements as `listing` allows
pub(super) fn list_and_place<'a, R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &'a Layout,
    mut rooms: Vec<Room>,
    moved: Vec<Moved>,
    delisted: &[Id],
    listing: Listing,
) -> Result<Option<Listed<'a>>, Error> {
    let len = input.seek(SeekFrom::End(0))?;
    let mut seek_heads = seek_head_plans(input, layout, &rooms, len)?;
    let ids: Vec<Id> = moved.iter().map(|moved| moved.id).collect();
    let fits = assign_entries(&mut seek_heads, delisted, &ids)?;
    let listed = match (listing, layout.first_cluster) {
        (Listing::PointerWhenFull, _) if !fits => {
            point_to_a_new_seek_head(&mut seek_heads)?;
            true
        }
        (Listing::GatherIntoFirst, Some(first_cluster)) => {
            gather_into_first(&mut seek_heads, delisted, &ids, first_cluster)?
        }
        (Listing::GatherIntoFirst, None) => false,
        (Listing::PointerWhenFull | Listing::AsTheyFit, _) => fits,
    };
    if !listed {
        return Ok(None);
    }

    claim_rooms_for_seek_heads(&seek_heads, &mut rooms);
    let placing = place_moved(&mut rooms, moved, layout.first_cluster);

    Ok(Some(Listed {
        rooms,
        seek_heads,
        placing,
    }))
}

/// The writes that put `moved` into the rooms its targets allow, Info and
/// Tracks first. Each element goes into the first room that holds it with
/// the elements put there before. The rest wait in `appended`
fn place_moved(rooms: &mut [Room], mut moved: Vec<Moved>, first_cluster: Option<u64>) -> Placing {
    moved.sort_by_key(|moved| !FRONT_KINDS.contains(&moved.id));
    let mut placing = Placing::default();
    let mut front_appended = false;
    for moved in moved {
        let in_front = |room: &Room| first_cluster.is_none_or(|at| room.void.at < at);
        let allowed = |room: &Room| match moved.target {
            Target::AnyRoom => !front_appended || !in_front(room),
            Target::Front => in_front(room),
            Target::End => false,
        };
        let room = (rooms.iter_mut().filter(|room| allowed(room))).find_map(|room| {
            let fill = room.fill_with(&moved.element)?;
            Some((room, fill))
        });
        if let Some((room, fill)) = room {
            room.taken.push((moved.id, moved.element));
            room.fill = Some(fill);
            continue;
        }

        front_appended |= moved.target == Target::Front;
        placing.appended.push(moved);
    }

    for room in rooms.iter() {
        let Some(fill) = &room.fill else {
            continue;
        };

        let room_writes = writes_of_room(room, fill);
        placing.placed.extend(room_writes.placed);
        placing.free_space.push(room_writes.into_void);
        placing.shown.extend(room_writes.shown);
    }

    placing
}
