use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;

use super::super::Error;
use super::super::chain::{CuedClusters, cluster_at, walk_chain};
use super::super::copy::{ends_cluster, segment_child};
use super::super::ebml::{Header, void_header};
use super::super::id::{self, Id};
use super::super::layout::{Layout, Placed, passed_over};
use super::elements::NewElement;
use super::writes::{Piece, Write, in_one_block};

/// A Void that moved elements may take. A write at its start shows them
#[derive(Debug, Clone)]
pub(super) struct Room {
    pub(super) void: Placed,
    /// The lowest place the elements may start
    pub(super) floor: u64,
    /// The SeekHead right before the Void, when the edit rewrites it. The
    /// rewrite takes the Void's start and shows the elements
    pub(super) seek_head: Option<usize>,
    /// Where that SeekHead starts
    pub(super) seek_head_at: u64,
    /// Where the rewrite of that SeekHead ends
    pub(super) seek_head_end: u64,
    /// Whether the rewrite of that SeekHead lies in one block
    pub(super) shown_whole: bool,
    /// The elements it holds, in file order
    pub(super) taken: Vec<(Id, NewElement)>,
    pub(super) fill: Option<Fill>,
}

/// Elements in a Void, one after another
#[derive(Debug, Clone)]
pub(super) struct Fill {
    /// Where the first element starts
    pub(super) start: u64,
    /// The elements as written. A size field may be widened
    pub(super) elements: Vec<NewElement>,
    /// The bytes after the elements that become a Void
    pub(super) leftover: u64,
}

impl Room {
    fn new(void: Placed) -> Room {
        Room {
            void,
            floor: void.data_at(),
            seek_head: None,
            seek_head_at: 0,
            seek_head_end: 0,
            shown_whole: false,
            taken: Vec::new(),
            fill: None,
        }
    }

    pub(super) fn end(&self) -> u64 {
        self.void.at + self.void.len()
    }

    /// Where the elements start. The Void's end when it holds none
    pub(super) fn start(&self) -> u64 {
        self.fill.as_ref().map_or(self.end(), |fill| fill.start)
    }

    /// How the room's elements and `element` after them fill the Void.
    /// `None` when they do not fit.
    ///
    /// They go at the Void's end, and a shorter Void header shows them.
    /// Else they go at its start, and the first one's header covers the
    /// Void's. Else they go right behind a SeekHead rewrite that ends ahead
    /// of the Void, its write the one that shows them. The write that shows
    /// them must lie in one block. The Void's header stays whole until then
    pub(super) fn fill_with(&self, element: &NewElement) -> Option<Fill> {
        self.fill_at_end_or_start(element)
            .or_else(|| self.fill_behind_seek_head(element))
    }

    /// `fill_with` at the Void's end or its start
    fn fill_at_end_or_start(&self, element: &NewElement) -> Option<Fill> {
        let taken = self.taken.iter().map(|(_, taken)| taken);
        let length: u64 = taken.chain([element]).map(NewElement::length).sum();
        let lowest = self.floor.max(self.void.data_at());
        let at_end = (self.end().checked_sub(length)).filter(|start| *start >= lowest);
        let shown = |length: u64| in_one_block(self.void.at, length);
        if let Some(start) = at_end {
            let whole = match self.seek_head {
                Some(_) => self.shown_whole,
                None => shown(self.void.header.len() as u64),
            };
            return whole.then(|| Fill {
                start,
                elements: self.with(element),
                leftover: 0,
            });
        }

        // a SeekHead rewrite that reaches into the Void leaves its start
        // to the SeekHead
        let into_void = self.seek_head.is_some() && self.seek_head_end > self.void.at;
        if into_void || length > self.void.len() {
            return None;
        }

        let mut elements = self.with(element);
        while elements[0].header.len() < self.void.header.len() {
            elements[0] = elements[0].widened()?;
        }

        let length: u64 = elements.iter().map(NewElement::length).sum();
        let mut leftover = self.void.len().checked_sub(length)?;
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

    /// `fill_with` right behind the SeekHead's rewrite, where it ends ahead
    /// of the Void. The first element's header reaches past the Void's, so
    /// the rest of the elements lies in the Void. The SeekHead's rewrite
    /// and that header go in one write, in one block
    fn fill_behind_seek_head(&self, element: &NewElement) -> Option<Fill> {
        let start = self.seek_head_end;
        if self.seek_head.is_none() || start >= self.void.at {
            return None;
        }

        let mut elements = self.with(element);
        while start + (elements[0].header.len() as u64) < self.void.data_at() {
            elements[0] = elements[0].widened()?;
        }

        let length: u64 = elements.iter().map(NewElement::length).sum();
        let mut leftover = self.end().checked_sub(start + length)?;
        if leftover == 1 {
            let last = elements.len() - 1;
            elements[last] = elements[last].widened()?;
            leftover = 0;
        }

        let header_end = start + elements[0].header.len() as u64;
        let whole = in_one_block(self.seek_head_at, header_end - self.seek_head_at);
        whole.then_some(Fill {
            start,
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

/// The writes that put a room's elements into its Void and show them, with
/// where each element starts
pub(super) struct RoomWrites {
    pub(super) placed: Vec<(Id, u64)>,
    /// The elements' bytes, written where no reader sees them yet
    pub(super) into_void: Write,
    /// The Void header that shows them. `None` when the rewrite of the
    /// SeekHead before the room shows them
    pub(super) shown: Option<Write>,
}

/// The writes that put the elements of `room` into its Void as `fill` lays
/// them out. When they lie at the Void's end, a shorter Void header shows
/// them. When they start where the Void does, the first one's header goes
/// last, over the Void's. When they start ahead of the Void, the rewrite of
/// the SeekHead writes the first one's header
pub(super) fn writes_of_room(room: &Room, fill: &Fill) -> RoomWrites {
    let mut placed = Vec::new();
    let mut at = fill.start;
    for ((id, _), element) in room.taken.iter().zip(&fill.elements) {
        placed.push((*id, at));
        at += element.length();
    }

    if fill.start > room.void.at {
        let pieces = fill.elements.iter().flat_map(NewElement::pieces).collect();
        return RoomWrites {
            placed,
            into_void: Write {
                at: fill.start,
                pieces,
            },
            shown: room
                .seek_head
                .is_none()
                .then(|| shrunk_void(room, fill.start)),
        };
    }

    let first = &fill.elements[0];
    let mut pieces = first.data.clone();
    pieces.extend(fill.elements[1..].iter().flat_map(NewElement::pieces));
    if fill.leftover > 0 {
        let mut header = Vec::new();
        void_header(fill.leftover).write(&mut header);
        pieces.push(Piece::Bytes(header));
    }

    let shown = (fill.start == room.void.at).then(|| Write {
        at: room.void.at,
        pieces: vec![Piece::Bytes(first.header_bytes())],
    });
    RoomWrites {
        placed,
        into_void: Write {
            at: fill.start + first.header.len() as u64,
            pieces,
        },
        shown,
    }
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

/// The Voids on a chain of top-level elements, with where each element of
/// the chain starts
#[derive(Debug, Default)]
struct ChainedVoids {
    voids: Vec<Placed>,
    starts: Vec<u64>,
}

/// The Voids moved elements may take, in file order. Each lies on the chain
/// of top-level elements, and an element or the end of the Segment follows
/// it. A Void that overlaps an element the layout found is left alone. So
/// is one that may lie in a cluster, and anything only the search of the
/// file's end found
pub(super) fn rooms_for_moved_elements<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    cued: Option<&CuedClusters>,
) -> Result<Vec<Room>, Error> {
    let end = layout.segment_end();
    let mut voids = voids_ahead_of_clusters(input, layout, end)?;
    if let Some(cued) = cued {
        voids.extend(voids_past_clusters(input, layout, end, cued)?);
    }

    let kept = without_overlaps(input, layout, end, cued, voids)?;
    Ok(kept.into_iter().map(Room::new).collect())
}

/// The Voids ahead of the first Cluster that the read stepped over
fn voids_ahead_of_clusters<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    end: u64,
) -> Result<Vec<Placed>, Error> {
    let first_cluster = layout.first_cluster.unwrap_or(end);
    let ahead = (layout.elements.iter())
        .filter(|e| e.header.id == id::VOID && e.at < first_cluster && !layout.is_searched(**e));
    let mut voids = Vec::new();
    for void in ahead {
        if void_may_end_at(input, void.at + void.len(), end)? {
            voids.push(*void);
        }
    }

    Ok(voids)
}

/// The Voids on the chain from the last cued Cluster, and on the chain
/// from each listed element past the first Cluster. The chain from a
/// listed element counts when the element ends where a chain goes on. So
/// a wrong size cannot lead into a cluster
fn voids_past_clusters<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    end: u64,
    cued: &CuedClusters,
) -> Result<Vec<Placed>, Error> {
    let mut chained = ChainedVoids::default();
    if !cued.positions.is_empty() {
        chained = chained_voids(input, cued.last, end, true)?;
    }

    let first_cluster = layout.first_cluster.unwrap_or(end);
    let listed = (layout.elements.iter()).filter(|e| e.at > first_cluster && layout.is_listed(**e));
    let mut voids = chained.voids;
    for element in listed {
        if chained.starts.contains(&element.at) {
            continue;
        }

        let Some(element_end) = element.end() else {
            continue;
        };
        if meets_chain(input, cued, element_end, &chained.starts, end)? {
            voids.extend(chained_voids(input, element.at, end, false)?.voids);
        }
    }

    Ok(voids)
}

/// `voids` but those that overlap an element the layout found, run past
/// `end` or into the first Cluster, or may lie in a cued cluster. In file
/// order, each once
fn without_overlaps<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    end: u64,
    cued: Option<&CuedClusters>,
    voids: Vec<Placed>,
) -> Result<Vec<Placed>, Error> {
    let first_cluster = layout.first_cluster.unwrap_or(end);
    let mut kept = Vec::new();
    for void in voids {
        let void_end = void.at + void.len();
        let into_clusters = void.at < first_cluster && void_end > first_cluster;
        let over = |e: &Placed| e.at != void.at && e.at < void_end && void.at < e.at + e.len();
        let overlaps = into_clusters || void_end > end || layout.elements.iter().any(over);
        if overlaps {
            continue;
        }

        let in_cluster = match cued {
            Some(cued) => may_lie_in_cued_cluster(input, void, cued)?,
            None => false,
        };
        if !in_cluster {
            kept.push(void);
        }
    }

    kept.sort_by_key(|void| void.at);
    kept.dedup_by_key(|void| void.at);
    Ok(kept)
}

/// Whether an element that ends at `at` meets the chain of top-level
/// elements. It meets it at the Segment's `end`, at an element that starts
/// at one of `chain`, or at a Cluster a cue names
pub(super) fn meets_chain<R: Read + Seek>(
    input: &mut BufReader<R>,
    cued: &CuedClusters,
    at: u64,
    chain: &[u64],
    end: u64,
) -> Result<bool, Error> {
    if at == end || chain.contains(&at) {
        return Ok(true);
    }

    cued.cluster_starts_at(input, at)
}

/// Whether `void` may lie in a cluster, by the last cue at its start or
/// before it. A cluster of unknown size may hold it, since its end goes
/// unread. A cue that names no Cluster may point into one
fn may_lie_in_cued_cluster<R: Read + Seek>(
    input: &mut BufReader<R>,
    void: Placed,
    cued: &CuedClusters,
) -> Result<bool, Error> {
    let Some(position) = cued.position_at_or_before(void.at) else {
        return Ok(false);
    };

    let cluster = cluster_at(input, position)?;
    Ok(match cluster.map(|cluster| cluster.end()) {
        Some(Some(cluster_end)) => void.at < cluster_end,
        Some(None) | None => true,
    })
}

/// The Voids on the chain of top-level elements that starts at `from`, up
/// to `end`. Each Void is followed by an element or `end`. The chain steps
/// over Clusters with `over_clusters`, else stops at the first. It stops at
/// an element of unknown size, at one it cannot read, and at one that
/// cannot be a child of a Segment
fn chained_voids<R: Read + Seek>(
    input: &mut BufReader<R>,
    from: u64,
    end: u64,
    over_clusters: bool,
) -> Result<ChainedVoids, Error> {
    let mut chained = ChainedVoids::default();
    let walked = walk_chain(input, from, end, |input, element| {
        let id = element.header.id;
        let stops_here = id == id::CLUSTER && element.at != from && !over_clusters;
        let next = element.end().filter(|next| *next <= end);
        let Some(next) = next.filter(|_| segment_child(id) && !stops_here) else {
            return Ok(ControlFlow::Break(()));
        };

        chained.starts.push(element.at);
        if id == id::VOID && void_may_end_at(input, next, end)? {
            chained.voids.push(element);
        }
        Ok(ControlFlow::Continue(()))
    });
    passed_over(walked.map(Some))?;

    Ok(chained)
}

/// Whether a Void may end at `at`. It may at the Segment's `end`, and where
/// an element starts that may follow a Void in a Segment
fn void_may_end_at<R: Read + Seek>(
    input: &mut BufReader<R>,
    at: u64,
    end: u64,
) -> Result<bool, Error> {
    if at == end {
        return Ok(true);
    }

    input.seek(SeekFrom::Start(at))?;
    let next = Header::read(input).ok().flatten();

    Ok(next.is_some_and(|header| ends_cluster(header.id) || header.id == id::VOID))
}
