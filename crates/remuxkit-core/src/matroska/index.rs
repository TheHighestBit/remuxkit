use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Seek, SeekFrom};

use super::Error;
use super::ebml::{
    Child, Header, children, read_uint, rebuild, uint_child, write_element, write_master,
    write_uint, write_void,
};
use super::id::{self, Id};

/// The most cue positions tried, from the last, for the start of a Cluster
const MOST_CUES_TRIED: usize = 64;

/// The most entries the output's SeekHead holds
const SEEK_ENTRIES: usize = 12;

/// A Seek with an eight-byte position: its own header, the SeekID and the
/// SeekPosition
pub(super) const SEEK_LENGTH: usize = 3 + 7 + 11;

/// The span kept at the Segment's start for the SeekHead: its header with a
/// two-byte size, a CRC-32 and twelve Seeks. Every Seek takes the same
/// length, so what the SeekHead leaves is never a single byte.
pub(super) const SEEK_HEAD_SPAN: usize = 6 + 6 + SEEK_ENTRIES * SEEK_LENGTH;

/// The top-level elements a SeekHead lists
pub(super) fn listed(id: Id) -> bool {
    matches!(
        id,
        id::INFO | id::TRACKS | id::CHAPTERS | id::CUES | id::ATTACHMENTS | id::TAGS
    )
}

/// A SeekHead's entries: each element's ID and its position in the Segment
pub(super) fn seek_entries(data: &[u8]) -> Result<Vec<(Id, u64)>, Error> {
    let mut entries = Vec::new();
    for seek in children(data)? {
        if seek.header.id != id::SEEK {
            continue;
        }

        let (mut target, mut position) = (None, None);
        for field in children(seek.data)? {
            match field.header.id {
                id::SEEK_ID if field.data.len() <= 4 => {
                    target = Some(read_uint(field.data)? as Id);
                }
                id::SEEK_POSITION => position = Some(read_uint(field.data)?),
                _ => {}
            }
        }
        if let (Some(target), Some(position)) = (target, position) {
            entries.push((target, position));
        }
    }

    Ok(entries)
}

/// The SeekHead listing `entries`, and a Void after it, in exactly
/// `SEEK_HEAD_SPAN` bytes
pub(super) fn write_seek_head(
    out: &mut Vec<u8>,
    entries: &[(Id, u64)],
    crc: bool,
) -> Result<(), Error> {
    if entries.len() > SEEK_ENTRIES {
        return Err(Error::Format(format!(
            "the output has {} elements to list, more than a SeekHead of {SEEK_ENTRIES}",
            entries.len()
        )));
    }
    if entries.is_empty() {
        write_void(out, SEEK_HEAD_SPAN);
        return Ok(());
    }

    let mut data = Vec::with_capacity(entries.len() * SEEK_LENGTH);
    for &(target, position) in entries {
        write_seek(&mut data, target, position);
    }

    let start = out.len();
    let header = Header {
        id: id::SEEK_HEAD,
        size: Some(0),
        size_length: 2,
    };
    write_master(out, header, crc, &data);

    let rest = SEEK_HEAD_SPAN - (out.len() - start);
    if rest > 0 {
        write_void(out, rest);
    }
    Ok(())
}

/// A Seek of the element `target` at `position` in the Segment's data. It
/// takes `SEEK_LENGTH` bytes
pub(super) fn write_seek(out: &mut Vec<u8>, target: Id, position: u64) {
    let mut seek = Vec::with_capacity(SEEK_LENGTH);
    write_element(&mut seek, id::SEEK_ID, &target.to_be_bytes());
    write_element(&mut seek, id::SEEK_POSITION, &position.to_be_bytes());
    write_master(out, Header::new(id::SEEK, 0), false, &seek);
}

/// The track, cluster position and relative position a CueTrackPositions
/// names, where it has them
type Named = (Option<u64>, Option<u64>, Option<u64>);

/// What the CueTrackPositions `data` names
fn named(data: &[u8]) -> Result<Named, Error> {
    let (mut track, mut cluster, mut relative) = (None, None, None);
    for field in children(data)? {
        match field.header.id {
            id::CUE_TRACK => track = Some(read_uint(field.data)?),
            id::CUE_CLUSTER_POSITION => cluster = Some(read_uint(field.data)?),
            id::CUE_RELATIVE_POSITION => relative = Some(read_uint(field.data)?),
            _ => {}
        }
    }

    Ok((track, cluster, relative))
}

/// The positions of the clusters the Cues `data` name, in the Segment's
/// data, in order and each once
pub(super) fn cued_clusters(data: &[u8]) -> Result<Vec<u64>, Error> {
    let mut positions = Vec::new();
    for point in children(data)? {
        if point.header.id != id::CUE_POINT {
            continue;
        }

        let fields = children(point.data)?;
        let track_positions = fields
            .iter()
            .filter(|f| f.header.id == id::CUE_TRACK_POSITIONS);
        for track_positions in track_positions {
            let (_, cluster, _) = named(track_positions.data)?;
            positions.extend(cluster);
        }
    }

    positions.sort_unstable();
    positions.dedup();
    Ok(positions)
}

/// Where a walk over the elements past the clusters starts. That is the
/// last of the `cued` clusters, else `first_cluster`. A cued position where
/// no Cluster starts is passed over, and the one before it is tried, up to
/// `MOST_CUES_TRIED`. Each position counts from `segment_data`, and the
/// Segment's data ends at `end`
pub(super) fn walk_past_clusters_start<R: Read + Seek>(
    input: &mut BufReader<R>,
    cued: &[u64],
    segment_data: u64,
    first_cluster: u64,
    end: u64,
) -> Result<u64, Error> {
    for position in cued.iter().rev().take(MOST_CUES_TRIED) {
        let at = segment_data.checked_add(*position);
        let Some(at) = at.filter(|at| *at >= first_cluster && *at < end) else {
            continue;
        };

        input.seek(SeekFrom::Start(at))?;
        let header = Header::read(input).ok().flatten();
        if header.is_some_and(|header| header.id == id::CLUSTER) {
            return Ok(at);
        }
    }

    Ok(first_cluster)
}

/// Where the output has a cued block
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Found {
    /// The cluster's position in the Segment
    pub(super) cluster: u64,
    /// From the first byte of the cluster's data to the block's element
    pub(super) relative: u64,
    /// Among the cluster's blocks, from 1
    pub(super) number: u64,
    /// The block's track, by its output number
    pub(super) track: u64,
}

/// A block of a source cluster
#[derive(Debug, Clone, Copy)]
pub(super) struct CuedBlock {
    /// The cluster's position in the source's Segment
    pub(super) cluster: u64,
    pub(super) relative: u64,
    pub(super) track: u64,
    pub(super) time: u64,
    /// Among the cluster's blocks of its track and time, from 0
    pub(super) rank: usize,
}

/// The source's Cues, and where the output has each cued block
#[derive(Debug, Default)]
pub(super) struct Cues {
    /// The first Cues element's header, and whether it has a CRC-32
    header: Option<Header>,
    crc: bool,
    /// Each CuePoint as the source has it
    points: Vec<Vec<u8>>,
    /// For each CueTrackPositions in turn: its track and time, and where
    /// its block went
    positions: Vec<(Option<u64>, Option<u64>, Option<Found>)>,
    by_position: HashMap<(u64, u64), Vec<usize>>,
    /// Those without a CueRelativePosition, by cluster, track, time and
    /// rank among the cues of that cluster, track and time
    by_rank: HashMap<(u64, u64, u64, usize), Vec<usize>>,
    ranks: HashMap<(u64, u64, u64), usize>,
    /// The source clusters any cue names
    clusters: HashSet<u64>,
    /// Cue points the source does not have, in the order of their times.
    /// Each holds its block's time and where the output has that block
    added: Vec<(u64, Found)>,
}

impl Cues {
    /// Adds the CuePoints of a Cues element of the source. One that cannot
    /// be read adds nothing
    pub(super) fn read(&mut self, header: Header, data: &[u8]) -> Result<(), Error> {
        let elements = children(data)?;
        // each CuePoint, its time and the blocks it names
        let mut points = Vec::new();
        for point in elements.iter().filter(|c| c.header.id == id::CUE_POINT) {
            let fields = children(point.data)?;
            let time = match fields.iter().find(|f| f.header.id == id::CUE_TIME) {
                Some(time) => Some(read_uint(time.data)?),
                None => None,
            };
            let named: Result<Vec<Named>, Error> = (fields.iter())
                .filter(|f| f.header.id == id::CUE_TRACK_POSITIONS)
                .map(|positions| named(positions.data))
                .collect();
            points.push((point.bytes, time, named?));
        }

        if self.header.is_none() {
            self.header = Some(header);
            self.crc = elements.first().is_some_and(|c| c.header.id == id::CRC_32);
        }
        for (bytes, time, named) in points {
            for block in named {
                self.file(time, block);
            }

            self.points.push(bytes.to_vec());
        }

        Ok(())
    }

    /// Files the next CueTrackPositions under the block it names. One
    /// without a time, track or cluster names no block
    fn file(&mut self, time: Option<u64>, (track, cluster, relative): Named) {
        let k = self.positions.len();
        self.positions.push((track, time, None));
        let (Some(time), Some(track), Some(cluster)) = (time, track, cluster) else {
            return;
        };

        self.clusters.insert(cluster);
        match relative {
            Some(relative) => self
                .by_position
                .entry((cluster, relative))
                .or_default()
                .push(k),
            None => {
                let rank = self.ranks.entry((cluster, track, time)).or_default();
                let key = (cluster, track, time, *rank);
                self.by_rank.entry(key).or_default().push(k);
                *rank += 1;
            }
        }
    }

    /// Whether a cue names a block of the source cluster at `cluster`
    pub(super) fn names(&self, cluster: u64) -> bool {
        self.clusters.contains(&cluster)
    }

    /// `block` went where `found` says. A cue naming it at another track or
    /// time is left out
    pub(super) fn found(&mut self, block: CuedBlock, found: Found) {
        let by_position = self.by_position.get(&(block.cluster, block.relative));
        let key = (block.cluster, block.track, block.time, block.rank);
        let by_rank = self.by_rank.get(&key);

        for &k in by_position.into_iter().chain(by_rank).flatten() {
            let (track, time, at) = &mut self.positions[k];
            if *track == Some(block.track) && *time == Some(block.time) {
                *at = Some(found);
            }
        }
    }

    /// Adds a cue point for a block the source does not have. The block is
    /// at `time`, and the output has it where `found` says
    pub(super) fn add(&mut self, time: u64, found: Found) {
        let after = self.added.partition_point(|(added, _)| *added <= time);
        self.added.insert(after, (time, found));
    }

    /// The cues whose blocks the output has, and the added ones. Each
    /// added cue point goes before the first source cue point with a later
    /// time. `false` when there is none, and nothing is written
    pub(super) fn write(&self, out: &mut Vec<u8>) -> Result<bool, Error> {
        let mut data = Vec::new();
        let mut added = self.added.iter().peekable();
        let mut k = 0;
        for point in &self.points {
            let point_header = Header::parse(point)?;
            let point_data = &point[point_header.len()..];
            let point_time = uint_child(&children(point_data)?, id::CUE_TIME)?;
            let is_earlier = |added_time: u64| point_time.is_some_and(|time| added_time < time);
            while let Some((time, found)) = added.next_if(|(time, _)| is_earlier(*time)) {
                write_cue_point(&mut data, *time, *found);
            }

            let mut written = Vec::new();
            let mut kept = false;
            rebuild(&mut written, point_header, point_data, |out, child| {
                match child.header.id {
                    id::CUE_TRACK_POSITIONS => {
                        if let (.., Some(found)) = self.positions[k] {
                            write_positions(out, &child, found)?;
                            kept = true;
                        }
                        k += 1;
                    }
                    _ => out.extend_from_slice(child.bytes),
                }
                Ok(())
            })?;
            if kept {
                data.extend(written);
            }
        }
        for (time, found) in added {
            write_cue_point(&mut data, *time, *found);
        }

        if data.is_empty() {
            return Ok(false);
        }

        // a source without Cues gets the element for the added cue points
        let header = self.header.unwrap_or(Header::new(id::CUES, 0));
        write_master(out, header, self.crc, &data);
        Ok(true)
    }
}

/// A CuePoint for the block at `time` that the output has where `found`
/// says
fn write_cue_point(out: &mut Vec<u8>, time: u64, found: Found) {
    let mut positions = Vec::new();
    write_uint(&mut positions, id::CUE_TRACK, found.track);
    write_uint(&mut positions, id::CUE_CLUSTER_POSITION, found.cluster);
    write_uint(&mut positions, id::CUE_RELATIVE_POSITION, found.relative);
    let mut point = Vec::new();
    write_uint(&mut point, id::CUE_TIME, time);
    write_element(&mut point, id::CUE_TRACK_POSITIONS, &positions);
    write_element(out, id::CUE_POINT, &point);
}

/// `positions` pointing at `found`. A missing CueRelativePosition is added
/// after CueClusterPosition. CueCodecState becomes 0, and CueReference is
/// left out
fn write_positions(out: &mut Vec<u8>, positions: &Child, found: Found) -> Result<(), Error> {
    let fields = children(positions.data)?;
    let relative = fields
        .iter()
        .any(|f| f.header.id == id::CUE_RELATIVE_POSITION);

    rebuild(out, positions.header, positions.data, |out, field| {
        match field.header.id {
            id::CUE_TRACK => write_uint(out, field.header.id, found.track),
            id::CUE_CLUSTER_POSITION => {
                write_uint(out, field.header.id, found.cluster);
                if !relative {
                    write_uint(out, id::CUE_RELATIVE_POSITION, found.relative);
                }
            }
            id::CUE_RELATIVE_POSITION => write_uint(out, field.header.id, found.relative),
            id::CUE_BLOCK_NUMBER => write_uint(out, field.header.id, found.number),
            id::CUE_CODEC_STATE => write_uint(out, field.header.id, 0),
            id::CUE_REFERENCE => {}
            _ => out.extend_from_slice(field.bytes),
        }
        Ok(())
    })
}
