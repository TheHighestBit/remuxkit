use super::Error;
use super::ebml::{Header, children, read_uint, write_element, write_master, write_void};
use super::id::{self, Id};

/// The most entries the output's SeekHead holds
const SEEK_ENTRIES: usize = 12;

/// The bytes a Seek takes beside its SeekPosition's value. The Seek's ID
/// takes 2 and its size 1. The SeekID takes 7: its ID 2, its size 1 and the
/// four-byte ID it names. The SeekPosition's ID takes 2 and its size 1
const SEEK_BESIDE_POSITION: usize = 3 + 7 + 3;

/// A Seek with the widest position
pub(super) const SEEK_LENGTH: usize = SEEK_BESIDE_POSITION + PositionWidth::WIDEST.0 as usize;

/// How many bytes a SeekPosition takes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PositionWidth(u8);

impl PositionWidth {
    /// Eight bytes, a whole `u64`
    pub(super) const WIDEST: PositionWidth = PositionWidth(8);

    /// Enough for any position up to `most`
    pub(super) fn for_positions_up_to(most: u64) -> PositionWidth {
        let bytes = (64 - most.leading_zeros()).div_ceil(8).max(1);
        PositionWidth(bytes as u8)
    }

    /// Every width, the narrowest first
    pub(super) fn narrowest_first() -> impl Iterator<Item = PositionWidth> {
        (1..=PositionWidth::WIDEST.0).map(PositionWidth)
    }

    pub(super) fn holds(self, position: u64) -> bool {
        PositionWidth::for_positions_up_to(position).0 <= self.0
    }

    /// The bytes a Seek of this width takes
    pub(super) fn seek_length(self) -> u64 {
        (SEEK_BESIDE_POSITION + usize::from(self.0)) as u64
    }
}

/// The span kept at the Segment's start for the SeekHead: its header with a
/// two-byte size, a CRC-32 and twelve Seeks. Every Seek takes the same
/// length, so what the SeekHead leaves is never a single byte.
pub(super) const SEEK_HEAD_SPAN: usize = 6 + 6 + SEEK_ENTRIES * SEEK_LENGTH;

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
        write_seek(&mut data, target, position, PositionWidth::WIDEST);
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

/// A Seek of the element `target` at `position` in the Segment's data. The
/// position takes `width` bytes, or as many as it needs when they do not
/// hold it
pub(super) fn write_seek(out: &mut Vec<u8>, target: Id, position: u64, width: PositionWidth) {
    let needs = PositionWidth::for_positions_up_to(position).0.max(width.0);
    let position = position.to_be_bytes();
    let mut seek = Vec::with_capacity(SEEK_LENGTH);
    write_element(&mut seek, id::SEEK_ID, &target.to_be_bytes());
    write_element(
        &mut seek,
        id::SEEK_POSITION,
        &position[position.len() - usize::from(needs)..],
    );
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

/// Where each cue point of track `track` in the Cues `data` puts its
/// block: its cluster's position in the Segment's data, and the block's
/// place in that cluster's data. In the file's order, and each place once.
/// `None` when a cue point of the track names no cluster, or no place in
/// it, as the cue points of older files do
pub(super) fn cued_blocks_of(data: &[u8], track: u64) -> Result<Option<Vec<(u64, u64)>>, Error> {
    let mut places = Vec::new();
    for point in children(data)? {
        if point.header.id != id::CUE_POINT {
            continue;
        }

        let fields = children(point.data)?;
        let track_positions = fields
            .iter()
            .filter(|f| f.header.id == id::CUE_TRACK_POSITIONS);
        for track_positions in track_positions {
            match named(track_positions.data)? {
                (Some(of), Some(cluster), Some(relative)) if of == track => {
                    places.push((cluster, relative));
                }
                (Some(of), ..) if of == track => return Ok(None),
                _ => {}
            }
        }
    }

    places.sort_unstable();
    places.dedup();
    Ok(Some(places))
}
