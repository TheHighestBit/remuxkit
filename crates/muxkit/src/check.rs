use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, Write};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::Error;
use super::attachments::stream;
use super::block::{MAX_BLOCK_HEAD, block_head};
use super::chain::{CuedClusters, element_end, segment_end, walk_chain};
use super::ebml::{Header, children, crc_32_holds, read_child_header, read_uint, uint_child};
use super::id::{self, Id};
use super::index::seek_entries;
use super::layout::{MOST_SEEK_HEAD_BYTES, Placed};
use super::read::{read_data, seek_to, skip};

/// Small, since the check reads headers and skips what lies between them
const READ_BUFFER: usize = 4 << 10;

/// How many positions a check confirmed
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    /// SeekHead entries
    pub seeks: usize,
    /// CueTrackPositions, one per track of each CuePoint
    pub cues: usize,
}

/// A Matroska file a check reads, past its Segment's header
struct OpenedSegment {
    input: BufReader<File>,
    /// Where the Segment's data starts
    start: u64,
    /// Where the Segment's data ends. The file's end for an unknown size
    end: u64,
    len: u64,
}

/// The top-level elements of a Segment, with the data of its SeekHeads and
/// Cues
#[derive(Default)]
struct TopLevel {
    /// Each element's ID, by where it starts in the Segment's data
    elements: HashMap<u64, Id>,
    seek_heads: Vec<Vec<u8>>,
    cues: Vec<Vec<u8>>,
}

/// What lies ahead of the first Cluster
struct AheadOfClusters {
    /// Where the first Cluster starts. The Segment's end without one
    first_cluster: u64,
    /// Where each SeekHead starts
    seek_heads: Vec<u64>,
}

/// What the SeekHeads of an edited file list
struct Listed {
    /// How many entries landed on an element of their ID
    seeks: usize,
    /// The listed elements but SeekHeads and Clusters
    elements: Vec<Placed>,
}

/// Confirms the positions seeking depends on, and the CRC-32s.
///
/// Every SeekPosition must land on an element with its SeekID. Every
/// CueClusterPosition must land on a Cluster. Every CueRelativePosition
/// must land on a block of its CueTrack at its CueTime. Every cue must have
/// a CueTime, CueTrack and CueClusterPosition. The top-level elements must
/// end where the next one starts, and the last where the file does. An
/// element of unknown size ends where an element that cannot be its child
/// starts. Each top-level master but a Cluster that starts with a CRC-32
/// must match it. A set `stop` ends the check with an interrupted error
pub fn check_positions(path: &Path, stop: &AtomicBool) -> Result<Checked, Error> {
    let OpenedSegment {
        mut input,
        start,
        end,
        len,
    } = open(path)?;
    if end != len {
        return Err(Error::Format(format!(
            "the Segment ends at byte {end}, the file at {len}"
        )));
    }

    let top_level = read_top_level(&mut input, start, end, stop)?;
    let seeks = confirm_seek_entries(&top_level)?;
    let cues = confirm_cues(&mut input, &top_level, start, end, stop)?;

    Ok(Checked { seeks, cues })
}

/// `check_positions` without a way to stop it
#[cfg(any(test, feature = "test-util"))]
pub fn check(path: &Path) -> Result<Checked, Error> {
    check_positions(path, &AtomicBool::new(false))
}

/// Confirms the positions an edit in place may change, and the CRC-32s of
/// what it writes.
///
/// An edit never moves a cluster, so the cues stay unchecked. Bytes past a
/// Segment of known size stay unread. The elements of the IDs in `written`
/// must match their CRC-32s. A set `stop` ends the check with an
/// interrupted error
pub fn check_edited_positions(
    path: &Path,
    written: &[Id],
    stop: &AtomicBool,
) -> Result<Checked, Error> {
    let OpenedSegment {
        mut input,
        start,
        end,
        ..
    } = open(path)?;
    let ahead = walk_to_first_cluster(&mut input, start, end, stop)?;
    let listed = confirm_listed(&mut input, ahead.seek_heads, start, end, written)?;
    let first_cluster = ahead.first_cluster;
    confirm_chain_past_clusters(
        &mut input,
        &listed.elements,
        first_cluster,
        start,
        end,
        stop,
    )?;

    Ok(Checked {
        seeks: listed.seeks,
        cues: 0,
    })
}

/// Opens the file at `path` and reads past its Segment's header
fn open(path: &Path) -> Result<OpenedSegment, Error> {
    let len = std::fs::metadata(path)?.len();
    let mut input = BufReader::with_capacity(READ_BUFFER, File::open(path)?);
    let ebml = expect(Header::read(&mut input)?, id::EBML)?;
    read_data(&mut input, ebml)?;
    let at = input.stream_position()?;
    let header = expect(Header::read(&mut input)?, id::SEGMENT)?;
    let segment = Placed { at, header };
    let (start, end) = (segment.data_at(), segment_end(segment, len));
    if end > len {
        return Err(Error::Format(format!(
            "the Segment ends at byte {end}, past the file's end at {len}"
        )));
    }

    Ok(OpenedSegment {
        input,
        start,
        end,
        len,
    })
}

/// Steps over the top-level elements from `start` to `end`. Each master
/// but a Cluster must match its CRC-32. The last element must end at `end`
fn read_top_level(
    input: &mut BufReader<File>,
    start: u64,
    end: u64,
    stop: &AtomicBool,
) -> Result<TopLevel, Error> {
    let mut top_level = TopLevel::default();
    let reached = walk_chain(input, start, end, |input, element| {
        fail_if_stopped(stop)?;
        top_level
            .elements
            .insert(element.at - start, element.header.id);
        match element.header.id {
            id::SEEK_HEAD | id::CUES => {
                let data = read_data(input, element.header)?;
                crc_holds_in(&data, element)?;
                match element.header.id {
                    id::SEEK_HEAD => top_level.seek_heads.push(data),
                    _ => top_level.cues.push(data),
                }
            }
            id::CLUSTER | id::VOID => {}
            _ => crc_holds(input, element)?,
        }
        Ok(ControlFlow::Continue(()))
    })?;
    if reached != end {
        return Err(Error::Format(format!(
            "the last element ends at byte {reached}, past the Segment's end at {end}"
        )));
    }

    Ok(top_level)
}

/// How many SeekHead entries land on an element with their SeekID. Fails
/// at the first that does not
fn confirm_seek_entries(top_level: &TopLevel) -> Result<usize, Error> {
    let mut seeks = 0;
    for data in &top_level.seek_heads {
        for (target, position) in seek_entries(data)? {
            match top_level.elements.get(&position) {
                Some(&found) if found == target => seeks += 1,
                found => return Err(misplaced(target, position, found.copied())),
            }
        }
    }

    Ok(seeks)
}

/// How many CueTrackPositions land on a block of their track at their
/// time. Fails at the first that does not
fn confirm_cues(
    input: &mut BufReader<File>,
    top_level: &TopLevel,
    start: u64,
    end: u64,
    stop: &AtomicBool,
) -> Result<usize, Error> {
    let mut confirmed = 0;
    let mut cluster = CuedCluster::default();
    for data in &top_level.cues {
        for point in children(data)? {
            if point.header.id != id::CUE_POINT {
                continue;
            }

            fail_if_stopped(stop)?;
            let fields = children(point.data)?;
            let time = uint_child(&fields, id::CUE_TIME)?;
            let positions = fields
                .iter()
                .filter(|f| f.header.id == id::CUE_TRACK_POSITIONS);
            for positions in positions {
                let fields = children(positions.data)?;
                let (Some(time), Some(track), Some(at)) = (
                    time,
                    uint_child(&fields, id::CUE_TRACK)?,
                    uint_child(&fields, id::CUE_CLUSTER_POSITION)?,
                ) else {
                    return Err(Error::Format(
                        "a cue lacks one of CueTime, CueTrack and CueClusterPosition".to_owned(),
                    ));
                };
                if top_level.elements.get(&at) != Some(&id::CLUSTER) {
                    return Err(Error::Format(format!(
                        "a cue puts a Cluster at {at}, where none is"
                    )));
                }

                if let Some(relative) = uint_child(&fields, id::CUE_RELATIVE_POSITION)? {
                    cluster.read(input, start + at, end)?;
                    let block = cluster.block(input, relative)?;
                    if block != (track, time) {
                        return Err(Error::Format(format!(
                            "a cue of track {track} at {time} names a block of track {} at {}",
                            block.0, block.1
                        )));
                    }
                }

                confirmed += 1;
            }
        }
    }

    Ok(confirmed)
}

/// Steps over the top-level elements from `start` to the first Cluster.
/// Fails when one runs past `end`
fn walk_to_first_cluster(
    input: &mut BufReader<File>,
    start: u64,
    end: u64,
    stop: &AtomicBool,
) -> Result<AheadOfClusters, Error> {
    let mut seek_heads = Vec::new();
    let first_cluster = walk_chain(input, start, end, |_, element| {
        fail_if_stopped(stop)?;
        match element.header.id {
            id::CLUSTER => return Ok(ControlFlow::Break(())),
            id::SEEK_HEAD => seek_heads.push(element.at),
            _ => {}
        }
        Ok(ControlFlow::Continue(()))
    })?;
    if first_cluster > end {
        return Err(Error::Format(format!(
            "an element ends at byte {first_cluster}, past the Segment's end at {end}"
        )));
    }

    Ok(AheadOfClusters {
        first_cluster,
        seek_heads,
    })
}

/// Follows the SeekHeads from `seek_heads`. Every SeekPosition must land on
/// an element with its SeekID, inside the Segment. A SeekHead and each
/// element it lists of the IDs in `written` must match its CRC-32. A
/// SeekHead too large or malformed stays as the file had it
fn confirm_listed(
    input: &mut BufReader<File>,
    mut seek_heads: Vec<u64>,
    start: u64,
    end: u64,
    written: &[Id],
) -> Result<Listed, Error> {
    let mut listed = Listed {
        seeks: 0,
        elements: Vec::new(),
    };
    let mut read = Vec::new();
    while let Some(at) = seek_heads.pop() {
        if read.contains(&at) {
            continue;
        }

        read.push(at);
        seek_to(input, at)?;
        let header = Header::read(input)?.filter(|h| h.id == id::SEEK_HEAD);
        let header = header.ok_or_else(|| misplaced(id::SEEK_HEAD, at - start, None))?;
        if header.size.is_none_or(|size| size > MOST_SEEK_HEAD_BYTES) {
            continue;
        }

        let data = read_data(input, header)?;
        let Ok(entries) = seek_entries(&data) else {
            continue;
        };
        if written.contains(&id::SEEK_HEAD) {
            crc_holds_in(&data, Placed { at, header })?;
        }

        for (target, position) in entries {
            let at = (start.checked_add(position)).filter(|at| *at < end);
            let at = at.ok_or_else(|| misplaced(target, position, None))?;
            seek_to(input, at)?;
            let found = Header::read(input).ok().flatten();
            let Some(header) = found.filter(|found| found.id == target) else {
                return Err(misplaced(target, position, found.map(|h| h.id)));
            };

            listed.seeks += 1;
            let element = Placed { at, header };
            match target {
                id::SEEK_HEAD => seek_heads.push(at),
                id::CLUSTER => {}
                _ => listed.elements.push(element),
            }

            if written.contains(&target) {
                crc_holds(input, element)?;
            }
        }
    }

    Ok(listed)
}

/// Walks from the last Cluster the cues name, else from `first_cluster`,
/// to the end of the Segment. Every element must end where the next one
/// starts, and the last at `end`. Each element of `listed` past that
/// Cluster must lie on the walk
fn confirm_chain_past_clusters(
    input: &mut BufReader<File>,
    listed: &[Placed],
    first_cluster: u64,
    start: u64,
    end: u64,
    stop: &AtomicBool,
) -> Result<(), Error> {
    let past_clusters = || listed.iter().filter(|e| e.at > first_cluster);
    if past_clusters().next().is_none() || first_cluster >= end {
        return Ok(());
    }

    let cues = listed.iter().copied().find(|e| e.header.id == id::CUES);
    let cued = CuedClusters::read(input, cues, start, first_cluster, end)?;
    let mut chained = HashSet::new();
    let reached = walk_chain(input, cued.last, end, |_, element| {
        fail_if_stopped(stop)?;
        chained.insert(element.at);
        Ok(ControlFlow::Continue(()))
    })?;
    if reached != end {
        return Err(Error::Format(format!(
            "an element ends at byte {reached}, past the Segment's end at {end}"
        )));
    }

    let off_chain = past_clusters().find(|e| e.at > cued.last && !chained.contains(&e.at));
    if let Some(element) = off_chain {
        return Err(Error::Format(format!(
            "the SeekHead puts element {:#x} at {}, inside the element before it",
            element.header.id,
            element.at - start
        )));
    }

    Ok(())
}

/// Fails with an interrupted error once `stop` is set
fn fail_if_stopped(stop: &AtomicBool) -> Result<(), Error> {
    match stop.load(Relaxed) {
        true => Err(Error::Io(io::Error::new(
            io::ErrorKind::Interrupted,
            "the check was stopped",
        ))),
        false => Ok(()),
    }
}

/// Fails when `element` starts with a CRC-32 that the rest of its data
/// does not match. The data streams from `input`
pub(super) fn crc_holds<R: Read + Seek>(
    input: &mut BufReader<R>,
    element: Placed,
) -> Result<(), Error> {
    crc_holds_to(input, element, &mut io::sink())
}

/// `crc_holds`, with the data past the CRC-32 written to `to` as it
/// streams. Nothing is written for an element that starts with none
pub(super) fn crc_holds_to<R: Read + Seek>(
    input: &mut BufReader<R>,
    element: Placed,
    to: &mut impl Write,
) -> Result<(), Error> {
    let Some(mut left) = element.header.size.filter(|size| *size > 0) else {
        return Ok(());
    };

    seek_to(input, element.data_at())?;
    let first = read_child_header(input, &mut left)?;
    if first.id != id::CRC_32 || first.size != Some(4) {
        return Ok(());
    }

    let mut value = [0; 4];
    input.read_exact(&mut value)?;
    let mut hasher = crc32fast::Hasher::new();
    stream(input, to, left, &mut hasher)?;

    crc_matches(hasher.finalize(), value, element)
}

/// `crc_holds` of `element`. `data` is its data
pub(super) fn crc_holds_in(data: &[u8], element: Placed) -> Result<(), Error> {
    match crc_32_holds(data)? {
        true => Ok(()),
        false => Err(crc_mismatch(element)),
    }
}

/// Fails when `computed` is not the CRC-32 `value` holds, little-endian
fn crc_matches(computed: u32, value: [u8; 4], element: Placed) -> Result<(), Error> {
    if computed.to_le_bytes() == value {
        return Ok(());
    }

    Err(crc_mismatch(element))
}

/// The failure of `element`, whose data does not match its CRC-32
fn crc_mismatch(element: Placed) -> Error {
    Error::Format(format!(
        "the CRC-32 of element {:#x} at byte {} does not match its data",
        element.header.id, element.at
    ))
}

/// The failure of a SeekHead entry that names `target` at `position`,
/// where `found` is
fn misplaced(target: Id, position: u64, found: Option<Id>) -> Error {
    let found = match found {
        Some(found) => format!("element {found:#x} is"),
        None => "no element is".to_owned(),
    };

    Error::Format(format!(
        "the SeekHead puts element {target:#x} at {position}, where {found}"
    ))
}

/// The cluster a cue named last, since cues follow each other through the
/// file. Only its header and Timestamp are read
#[derive(Default)]
struct CuedCluster {
    at: Option<u64>,
    /// Where its data starts in the file
    data: u64,
    size: u64,
    timestamp: u64,
}

impl CuedCluster {
    fn read(&mut self, input: &mut BufReader<File>, at: u64, end: u64) -> Result<(), Error> {
        if self.at == Some(at) {
            return Ok(());
        }

        seek_to(input, at)?;
        let header = expect(Header::read(input)?, id::CLUSTER)?;
        let data = at + header.len() as u64;
        let size = element_end(input, Placed { at, header }, end)? - data;
        seek_to(input, data)?;
        let timestamp = find_child_header(input, size, id::TIMESTAMP)?
            .ok_or_else(|| Error::Format("a cluster has no Timestamp".to_owned()))?;
        *self = CuedCluster {
            at: Some(at),
            data,
            size,
            timestamp: read_uint(&read_data(input, timestamp)?)?,
        };
        Ok(())
    }

    /// The track and time of the block at `relative`
    fn block(&self, input: &mut BufReader<File>, relative: u64) -> Result<(u64, u64), Error> {
        let none = || Error::Format(format!("a cue names no block at {relative}"));
        if relative >= self.size {
            return Err(none());
        }

        seek_to(input, self.data + relative)?;
        let header = Header::read(input)?.ok_or_else(none)?;
        let size = header.size.ok_or_else(none)?;
        if relative + header.len() as u64 + size > self.size {
            return Err(none());
        }

        let size = match header.id {
            id::SIMPLE_BLOCK => size,
            id::BLOCK_GROUP => find_child_header(input, size, id::BLOCK)?
                .and_then(|block| block.size)
                .ok_or_else(|| Error::Format("a BlockGroup has no Block".to_owned()))?,
            _ => return Err(none()),
        };
        let mut head = Vec::new();
        input
            .take(size.min(MAX_BLOCK_HEAD as u64))
            .read_to_end(&mut head)?;
        let head = block_head(&head)?;

        Ok((
            head.track,
            self.timestamp.saturating_add_signed(head.timecode.into()),
        ))
    }
}

/// Reads the headers of a master's children, from its data's start, up to
/// the first with `id`. The input is left at that child's data
fn find_child_header(
    input: &mut BufReader<File>,
    size: u64,
    id: Id,
) -> Result<Option<Header>, Error> {
    let mut left = size;
    while left > 0 {
        let header = read_child_header(input, &mut left)?;
        if header.id == id {
            return Ok(Some(header));
        }

        skip(input, header)?;
    }

    Ok(None)
}

fn expect(header: Option<Header>, id: Id) -> Result<Header, Error> {
    header
        .filter(|h| h.id == id)
        .ok_or_else(|| Error::Format(format!("element {id:#x} is not where it belongs")))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::testing::{
        Element, cluster, cue_point, ebml_header, matroska, seek_head, simple_block,
    };

    fn info() -> Element {
        Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        )
    }

    fn length(element: &Element) -> u64 {
        element.bytes().len() as u64
    }

    /// A SeekHead listing Info at `info_at`, Info, a cluster with a block of
    /// track 1 and one of track 2, and Cues naming the first at `cluster_at`
    /// and `relative`
    fn file(info_at: u64, cluster_at: u64, relative: u64) -> Vec<u8> {
        matroska(vec![
            seek_head(&[(id::INFO, info_at)]),
            info(),
            cluster(
                0,
                vec![simple_block(1, 0, b"video"), simple_block(2, 0, b"audio")],
            ),
            Element::Master(id::CUES, vec![cue_point(0, 1, cluster_at, Some(relative))]),
        ])
    }

    /// A file of `segment`, its size unknown. It ends where the file does
    fn unsized_file(segment: Vec<Element>) -> Vec<u8> {
        let mut file = ebml_header("matroska", 4, 8).bytes();
        file.extend(Element::Unsized(id::SEGMENT, segment).bytes());
        file
    }

    fn written(file: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        fs::write(&path, file).unwrap();
        (dir, path)
    }

    fn checked(file: &[u8]) -> Result<Checked, Error> {
        let (_dir, path) = written(file);
        check_positions(&path, &AtomicBool::new(false))
    }

    fn edited_checked(file: &[u8], written_ids: &[Id]) -> Result<Checked, Error> {
        let (_dir, path) = written(file);
        check_edited_positions(&path, written_ids, &AtomicBool::new(false))
    }

    fn caught(checked: Result<Checked, Error>, reason: &str) -> bool {
        matches!(checked, Err(Error::Format(r)) if r.contains(reason))
    }

    #[test]
    fn each_wrong_position_is_caught() {
        let info_at = length(&seek_head(&[(id::INFO, 0)]));
        let cluster_at = info_at + length(&info());
        // the first block follows the cluster's Timestamp
        let video = length(&Element::uint(id::TIMESTAMP, 0));
        let audio = video + length(&simple_block(1, 0, b"video"));
        assert_eq!(
            checked(&file(info_at, cluster_at, video)).unwrap(),
            Checked { seeks: 1, cues: 1 }
        );

        let moved = checked(&file(info_at + 1, cluster_at, video));
        assert!(caught(moved, "the SeekHead puts"), "an entry a byte off");
        let early = checked(&file(info_at, info_at, video));
        assert!(caught(early, "puts a Cluster"), "a cue on Info");
        let other = checked(&file(info_at, cluster_at, audio));
        assert!(caught(other, "block of track 2"), "a cue on another track");
        let inside = checked(&file(info_at, cluster_at, 1));
        assert!(
            matches!(inside, Err(Error::Format(_))),
            "a cue inside the Timestamp"
        );

        let mut cut = file(info_at, cluster_at, video);
        cut.pop();
        assert!(
            caught(checked(&cut), "the Segment ends at byte"),
            "a cut file"
        );
    }

    #[test]
    fn elements_of_unknown_size_end_where_the_next_top_level_element_starts() {
        let first = cluster(0, vec![simple_block(1, 0, b"video")]);
        let last = Element::Unsized(
            id::CLUSTER,
            vec![
                Element::uint(id::TIMESTAMP, 10),
                simple_block(1, 0, b"later"),
            ],
        );
        let info_at = length(&seek_head(&[(id::INFO, 0)]));
        let last_at = info_at + length(&info()) + length(&first);
        let relative = length(&Element::uint(id::TIMESTAMP, 10));
        let cues = Element::Master(id::CUES, vec![cue_point(10, 1, last_at, Some(relative))]);
        // the Cues end the cluster of unknown size
        let segment = vec![seek_head(&[(id::INFO, info_at)]), info(), first, last, cues];

        let checked = checked(&unsized_file(segment));
        assert_eq!(checked.unwrap(), Checked { seeks: 1, cues: 1 });
    }

    #[test]
    fn a_crc_32_that_does_not_match_is_caught() {
        let checked_info = Element::Checked(id::INFO, vec![Element::uint(id::TIMESTAMP_SCALE, 1)]);
        let info_at = length(&seek_head(&[(id::INFO, 0)]));
        let mut bytes = matroska(vec![seek_head(&[(id::INFO, info_at)]), checked_info]);
        assert!(checked(&bytes).is_ok(), "the CRC-32 as written");
        let last = bytes.len() - 1;
        bytes[last] ^= 1;

        assert!(caught(checked(&bytes), "CRC-32 of element 0x1549a966"));
        let edited = edited_checked(&bytes, &[id::INFO]);
        assert!(caught(edited, "CRC-32"), "Info is one the edit wrote");
        let edited = edited_checked(&bytes, &[id::TRACKS]);
        assert!(edited.is_ok(), "an element the edit left keeps its CRC-32");
    }

    /// A file of Info, a cluster and Tags of 10 bytes. Its SeekHead lists
    /// Info at `info_at` and the Tags. `unknown_size` makes the Segment's
    /// size unknown
    fn edited_file(info_at: u64, unknown_size: bool) -> Vec<u8> {
        let tags = Element::Data(id::TAGS, vec![0; 5]);
        let info_at_listed = length(&seek_head(&[(id::INFO, 0), (id::TAGS, 0)]));
        let tags_at = info_at_listed + length(&info()) + length(&cluster(0, Vec::new()));
        let listed = [(id::INFO, info_at), (id::TAGS, tags_at)];
        let segment = vec![seek_head(&listed), info(), cluster(0, Vec::new()), tags];
        match unknown_size {
            true => unsized_file(segment),
            false => matroska(segment),
        }
    }

    #[test]
    fn an_edited_file_is_checked_ahead_of_its_clusters_and_where_its_seek_heads_point() {
        let info_at = length(&seek_head(&[(id::INFO, 0), (id::TAGS, 0)]));
        let ok = edited_checked(&edited_file(info_at, true), &[]);
        assert_eq!(ok.unwrap(), Checked { seeks: 2, cues: 0 });

        let moved = edited_checked(&edited_file(info_at + 1, true), &[]);
        assert!(caught(moved, "SeekHead puts"));
        let mut cut = edited_file(info_at, true);
        cut.truncate(cut.len() - 4);
        assert!(caught(edited_checked(&cut, &[]), "past the Segment"));
    }

    #[test]
    fn bytes_past_a_segment_of_known_size_fail_only_the_whole_check() {
        let info_at = length(&seek_head(&[(id::INFO, 0), (id::TAGS, 0)]));
        let mut bytes = edited_file(info_at, false);
        bytes.extend([0; 64]);

        assert!(caught(checked(&bytes), "the Segment ends at byte"));
        assert!(edited_checked(&bytes, &[id::SEEK_HEAD]).is_ok());
    }

    #[test]
    fn a_seek_position_past_any_file_is_a_misplaced_entry() {
        let bytes = matroska(vec![seek_head(&[(id::INFO, u64::MAX - 1)]), info()]);

        assert!(caught(edited_checked(&bytes, &[]), "where no element is"));
    }

    #[test]
    fn an_element_inside_the_span_of_a_cut_cluster_is_caught() {
        // the last cluster claims bytes the Tags the SeekHead lists take
        let tags = Element::Data(id::TAGS, vec![0; 5]);
        let seek_head_length = length(&seek_head(&[(id::INFO, 0), (id::TAGS, 0)]));
        let cluster_at = seek_head_length + length(&info());
        let claimed = cluster(0, vec![simple_block(1, 0, &[1; 40])]);
        let tags_at = cluster_at + length(&claimed) - 20;
        let listed = [(id::INFO, seek_head_length), (id::TAGS, tags_at)];
        let mut bytes = unsized_file(vec![seek_head(&listed), info(), claimed]);
        bytes.truncate(bytes.len() - 20);
        bytes.extend(tags.bytes());

        // the cluster runs past the file's end
        let cut = edited_checked(&bytes, &[]);
        assert!(caught(cut, "past the Segment's end"), "a cut cluster");
        // the cluster ends where the file does, around the Tags
        bytes.extend([0; 10]);
        let around = edited_checked(&bytes, &[]);
        let reason = format!("{around:?}");
        assert!(caught(around, "inside the element before it"), "{reason}");
    }

    #[test]
    fn a_set_stop_flag_interrupts_either_check() {
        let info_at = length(&seek_head(&[(id::INFO, 0), (id::TAGS, 0)]));
        let (_dir, path) = written(&edited_file(info_at, false));
        let stop = AtomicBool::new(true);

        let interrupted = |checked: Result<Checked, Error>| matches!(checked, Err(Error::Io(e)) if e.kind() == io::ErrorKind::Interrupted);
        assert!(
            interrupted(check_positions(&path, &stop)),
            "the whole check"
        );
        let edited = check_edited_positions(&path, &[], &stop);
        assert!(interrupted(edited), "the check of an edit");
    }
}
