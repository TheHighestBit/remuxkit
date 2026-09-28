use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use super::Error;
use super::copy::{block_head, read_data};
use super::ebml::{Header, children, read_uint, uint_child};
use super::id::{self, Id};
use super::index::seek_entries;

/// Small, since the check reads headers and skips what lies between them
const READ_BUFFER: usize = 4 << 10;

/// The longest block head: an eight-byte track number, the timecode and
/// the flags
const MAX_BLOCK_HEAD: u64 = 8 + 2 + 1;

/// How many positions a check confirmed
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Checked {
    /// SeekHead entries
    pub(crate) seeks: usize,
    /// CueTrackPositions, one per track of each CuePoint
    pub(crate) cues: usize,
}

/// Confirms the positions seeking depends on: every SeekPosition lands on
/// an element with its SeekID, every CueClusterPosition on a Cluster, and
/// every CueRelativePosition on a block of its CueTrack at its CueTime.
/// Every cue must have a CueTime, CueTrack and CueClusterPosition. The
/// top-level elements must end where the next one starts, and the last
/// where the file does
pub(crate) fn check(path: &Path) -> Result<Checked, Error> {
    let len = std::fs::metadata(path)?.len();
    let mut input = BufReader::with_capacity(READ_BUFFER, File::open(path)?);
    let ebml = expect(Header::read(&mut input)?, id::EBML)?;
    read_data(&mut input, ebml)?;
    let segment = expect(Header::read(&mut input)?, id::SEGMENT)?;
    let start = input.stream_position()?;
    let end = segment.size.map_or(len, |size| start + size);
    if end != len {
        return Err(Error::Format(format!(
            "the Segment ends at byte {end}, the file at {len}"
        )));
    }

    let mut elements: HashMap<u64, Id> = HashMap::new();
    let (mut seek_heads, mut cues) = (Vec::new(), Vec::new());
    let mut at = start;
    while at < end {
        let header = Header::read(&mut input)?
            .ok_or_else(|| Error::Format("the file ends inside its Segment".to_owned()))?;
        let size = header.size.ok_or_else(|| {
            Error::Format(format!("element {:#x} has an unknown size", header.id))
        })?;
        elements.insert(at - start, header.id);
        match header.id {
            id::SEEK_HEAD => seek_heads.push(read_data(&mut input, header)?),
            id::CUES => cues.push(read_data(&mut input, header)?),
            _ => {
                let size = i64::try_from(size)
                    .map_err(|_| Error::Format(format!("element {:#x} is too large", header.id)))?;
                input.seek_relative(size)?;
            }
        }
        at += header.len() as u64 + size;
    }
    if at != end {
        return Err(Error::Format(format!(
            "the last element ends at byte {at}, past the Segment's end at {end}"
        )));
    }

    let mut checked = Checked::default();
    for data in &seek_heads {
        for (target, position) in seek_entries(data)? {
            match elements.get(&position) {
                Some(&found) if found == target => checked.seeks += 1,
                found => {
                    return Err(Error::Format(format!(
                        "the SeekHead puts {target:#x} at {position}, where {found:x?} is"
                    )));
                }
            }
        }
    }

    let mut cluster = Cluster::default();
    for data in &cues {
        for point in children(data)? {
            if point.header.id != id::CUE_POINT {
                continue;
            }
            let fields = children(point.data)?;
            let time = uint_child(&fields, id::CUE_TIME)?;
            for positions in fields
                .iter()
                .filter(|f| f.header.id == id::CUE_TRACK_POSITIONS)
            {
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
                if elements.get(&at) != Some(&id::CLUSTER) {
                    return Err(Error::Format(format!(
                        "a cue puts a Cluster at {at}, where none is"
                    )));
                }
                if let Some(relative) = uint_child(&fields, id::CUE_RELATIVE_POSITION)? {
                    cluster.read(&mut input, start + at)?;
                    let block = cluster.block(&mut input, relative)?;
                    if block != (track, time) {
                        return Err(Error::Format(format!(
                            "a cue of track {track} at {time} names a block of track {} at {}",
                            block.0, block.1
                        )));
                    }
                }
                checked.cues += 1;
            }
        }
    }

    Ok(checked)
}

/// The cluster read last, since cues follow each other through the file.
/// Only its header and Timestamp are read
#[derive(Default)]
struct Cluster {
    at: Option<u64>,
    /// Where its data starts in the file
    data: u64,
    size: u64,
    timestamp: u64,
}

impl Cluster {
    fn read(&mut self, input: &mut BufReader<File>, at: u64) -> Result<(), Error> {
        if self.at == Some(at) {
            return Ok(());
        }

        input.seek(SeekFrom::Start(at))?;
        let header = expect(Header::read(input)?, id::CLUSTER)?;
        // the walk refused unknown sizes
        let size = header.size.unwrap_or_default();
        let timestamp = find(input, size, id::TIMESTAMP)?
            .ok_or_else(|| Error::Format("a cluster has no Timestamp".to_owned()))?;
        *self = Cluster {
            at: Some(at),
            data: at + header.len() as u64,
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
        input.seek(SeekFrom::Start(self.data + relative))?;
        let header = Header::read(input)?.ok_or_else(none)?;
        let size = header.size.ok_or_else(none)?;
        if relative + header.len() as u64 + size > self.size {
            return Err(none());
        }

        let size = match header.id {
            id::SIMPLE_BLOCK => size,
            id::BLOCK_GROUP => find(input, size, id::BLOCK)?
                .and_then(|block| block.size)
                .ok_or_else(|| Error::Format("a BlockGroup has no Block".to_owned()))?,
            _ => return Err(none()),
        };
        let mut head = Vec::new();
        input
            .take(size.min(MAX_BLOCK_HEAD))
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
fn find(input: &mut BufReader<File>, size: u64, id: Id) -> Result<Option<Header>, Error> {
    let mut at = 0;
    while at < size {
        let header = Header::read(input)?
            .ok_or_else(|| Error::Format("the file ends inside an element".to_owned()))?;
        let child_size = header.size.ok_or_else(|| {
            Error::Format(format!("element {:#x} has an unknown size", header.id))
        })?;
        at += header.len() as u64 + child_size;
        if at > size {
            return Err(Error::Format(format!(
                "element {:#x} runs past its parent",
                header.id
            )));
        }
        if header.id == id {
            return Ok(Some(header));
        }
        input.seek_relative(child_size as i64)?;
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
    use crate::testing::{Element, cluster, cue_point, matroska, seek_head, simple_block};

    fn info() -> Element {
        Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        )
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

    fn checked(file: &[u8]) -> Result<Checked, Error> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        fs::write(&path, file).unwrap();
        check(&path)
    }

    fn caught(file: &[u8], reason: &str) -> bool {
        matches!(checked(file), Err(Error::Format(r)) if r.contains(reason))
    }

    #[test]
    fn each_wrong_position_is_caught() {
        let length = |element: Element| element.bytes().len() as u64;
        let info_at = length(seek_head(&[(id::INFO, 0)]));
        let cluster_at = info_at + length(info());
        // the first block follows the cluster's Timestamp
        let video = length(Element::uint(id::TIMESTAMP, 0));
        let audio = video + length(simple_block(1, 0, b"video"));
        assert_eq!(
            checked(&file(info_at, cluster_at, video)).unwrap(),
            Checked { seeks: 1, cues: 1 }
        );

        assert!(caught(
            &file(info_at + 1, cluster_at, video),
            "the SeekHead puts"
        ));
        assert!(caught(&file(info_at, info_at, video), "puts a Cluster"));
        assert!(caught(
            &file(info_at, cluster_at, audio),
            "block of track 2"
        ));
        assert!(matches!(
            checked(&file(info_at, cluster_at, 1)),
            Err(Error::Format(_))
        ));

        let mut cut = file(info_at, cluster_at, video);
        cut.pop();
        assert!(caught(&cut, "the Segment ends at byte"));
    }

    /// Set `REMUXKIT_CHECK` to a Matroska file to run the checker on it
    #[test]
    fn a_file_named_by_the_environment_is_checked() {
        let Ok(file) = std::env::var("REMUXKIT_CHECK") else {
            return;
        };
        println!("{:?}", check(Path::new(&file)).unwrap());
    }
}
