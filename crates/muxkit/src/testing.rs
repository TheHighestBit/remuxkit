//! Builders of Matroska files for tests: this crate's, and those of the
//! code that calls it

use std::io::Write;

use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::ebml::{
    Header, children, read_uint, vint_length, write_element, write_master, write_vint,
};
use crate::id;

/// An element of a Matroska file. Sizes take as few bytes as they can, but
/// for `Wide`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Element {
    Data(u32, Vec<u8>),
    Master(u32, Vec<Element>),
    /// A master of unknown size
    Unsized(u32, Vec<Element>),
    /// A master whose first child is a CRC-32 of the rest
    Checked(u32, Vec<Element>),
    /// A master with an eight-byte size, as the copy writes the Segment
    Wide(u32, Vec<Element>),
}

impl Element {
    pub fn id(&self) -> u32 {
        match self {
            Element::Data(id, _)
            | Element::Master(id, _)
            | Element::Unsized(id, _)
            | Element::Checked(id, _)
            | Element::Wide(id, _) => *id,
        }
    }

    pub fn uint(id: u32, value: u64) -> Element {
        let zeros = (value.leading_zeros() / 8).min(7) as usize;
        Element::Data(id, value.to_be_bytes()[zeros..].to_vec())
    }

    /// The element's data, without its header
    pub fn data(&self) -> Vec<u8> {
        let bytes = self.bytes();
        let header = Header::parse(&bytes).expect("the element's own header");
        bytes[header.len()..].to_vec()
    }

    pub fn bytes(&self) -> Vec<u8> {
        let all = |children: &[Element]| -> Vec<u8> {
            children.iter().flat_map(Element::bytes).collect()
        };

        let mut out = Vec::new();
        match self {
            Element::Data(id, data) => write_element(&mut out, *id, data),
            Element::Master(id, children) => {
                write_master(&mut out, Header::new(*id, 0), false, &all(children));
            }
            Element::Checked(id, children) => {
                write_master(&mut out, Header::new(*id, 0), true, &all(children));
            }
            Element::Wide(id, children) => {
                write_master(&mut out, Header::sized_later(*id), false, &all(children));
            }
            Element::Unsized(id, children) => {
                let header = Header {
                    id: *id,
                    size: None,
                    size_length: 1,
                };
                header.write(&mut out);
                out.extend(all(children));
            }
        }
        out
    }
}

/// The EBML header of a `doc_type` file of `version`, with sizes of up to
/// `max_size_length` bytes
pub fn ebml_header(doc_type: &str, version: u64, max_size_length: u64) -> Element {
    Element::Master(
        id::EBML,
        vec![
            Element::uint(id::EBML_VERSION, 1),
            Element::uint(id::EBML_READ_VERSION, 1),
            Element::uint(id::EBML_MAX_ID_LENGTH, 4),
            Element::uint(id::EBML_MAX_SIZE_LENGTH, max_size_length),
            Element::Data(id::DOC_TYPE, doc_type.as_bytes().to_vec()),
            Element::uint(id::DOC_TYPE_VERSION, version),
            Element::uint(id::DOC_TYPE_READ_VERSION, 2),
        ],
    )
}

/// A Matroska file holding `segment`, its header as the copy writes it
pub fn matroska(segment: Vec<Element>) -> Vec<u8> {
    [
        ebml_header("matroska", 4, 8),
        Element::Wide(id::SEGMENT, segment),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

/// A TrackEntry of track `number` with `uid`, then `rest`
pub fn track_entry(number: u64, uid: u64, rest: Vec<Element>) -> Element {
    let mut children = vec![
        Element::uint(id::TRACK_NUMBER, number),
        Element::uint(id::TRACK_UID, uid),
    ];
    children.extend(rest);
    Element::Master(id::TRACK_ENTRY, children)
}

/// A Tag with Targets holding `targets`, then a SimpleTag for each name
/// and value
pub fn tag(targets: Vec<Element>, simple: &[(&str, &str)]) -> Element {
    let mut children = vec![Element::Master(id::TARGETS, targets)];
    children.extend(simple.iter().map(|(name, value)| simple_tag(name, value)));
    Element::Master(id::TAG, children)
}

pub fn simple_tag(name: &str, value: &str) -> Element {
    Element::Master(
        id::SIMPLE_TAG,
        vec![
            Element::Data(id::TAG_NAME, name.as_bytes().to_vec()),
            Element::Data(id::TAG_STRING, value.as_bytes().to_vec()),
        ],
    )
}

/// A cluster at `timestamp`, `blocks` after its Timestamp
pub fn cluster(timestamp: u64, blocks: Vec<Element>) -> Element {
    let mut children = vec![Element::uint(id::TIMESTAMP, timestamp)];
    children.extend(blocks);
    Element::Master(id::CLUSTER, children)
}

/// A keyframe of `track`, `timecode` after its cluster's Timestamp
pub fn simple_block(track: u64, timecode: i16, frame: &[u8]) -> Element {
    Element::Data(id::SIMPLE_BLOCK, block(track, timecode, 0x80, frame))
}

/// A BlockGroup: a Block of `track` holding `frame`, then `rest`
pub fn block_group(track: u64, timecode: i16, frame: &[u8], rest: Vec<Element>) -> Element {
    let mut children = vec![Element::Data(id::BLOCK, block(track, timecode, 0, frame))];
    children.extend(rest);
    Element::Master(id::BLOCK_GROUP, children)
}

/// A block's data: its track, timecode and flags, then `frame`
pub fn block(track: u64, timecode: i16, flags: u8, frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_vint(&mut out, track, vint_length(track));
    out.extend(timecode.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(frame);
    out
}

/// A SeekHead listing `entries`, each position in eight bytes
pub fn seek_head(entries: &[(u32, u64)]) -> Element {
    let seeks = entries.iter().map(|(target, position)| {
        Element::Master(
            id::SEEK,
            vec![
                Element::Data(id::SEEK_ID, target.to_be_bytes().to_vec()),
                Element::Data(id::SEEK_POSITION, position.to_be_bytes().to_vec()),
            ],
        )
    });
    Element::Master(id::SEEK_HEAD, seeks.collect())
}

/// `file` with the first cue point of `track` a byte off its block, as a
/// stale cue point is. For a file whose Segment states its size
pub fn with_a_cue_point_astray(file: &[u8], track: u64) -> Vec<u8> {
    let place_in_file = |part: &[u8]| part.as_ptr() as usize - file.as_ptr() as usize;
    let top = children(file).unwrap();
    let segment = top.iter().find(|e| e.header.id == id::SEGMENT).unwrap();
    let parts = children(segment.data).unwrap();
    let cues = parts.iter().find(|e| e.header.id == id::CUES).unwrap();
    for point in children(cues.data).unwrap() {
        for field in children(point.data).unwrap() {
            if field.header.id != id::CUE_TRACK_POSITIONS {
                continue;
            }

            let named = children(field.data).unwrap();
            let of = |id| named.iter().find(|child| child.header.id == id);
            if of(id::CUE_TRACK).map(|t| read_uint(t.data).unwrap()) != Some(track) {
                continue;
            }

            let relative = of(id::CUE_RELATIVE_POSITION).unwrap();
            let mut astray = file.to_vec();
            astray[place_in_file(relative.data) + relative.data.len() - 1] ^= 1;
            return astray;
        }
    }

    panic!("the file has no cue point of track {track}");
}

/// A CuePoint at `time` naming a block of `track` in the cluster at
/// `cluster`, `relative` into its data when given. Positions take eight
/// bytes
pub fn cue_point(time: u64, track: u64, cluster: u64, relative: Option<u64>) -> Element {
    let mut positions = vec![
        Element::uint(id::CUE_TRACK, track),
        Element::Data(id::CUE_CLUSTER_POSITION, cluster.to_be_bytes().to_vec()),
    ];
    if let Some(relative) = relative {
        positions.push(Element::Data(
            id::CUE_RELATIVE_POSITION,
            relative.to_be_bytes().to_vec(),
        ));
    }
    Element::Master(
        id::CUE_POINT,
        vec![
            Element::uint(id::CUE_TIME, time),
            Element::Master(id::CUE_TRACK_POSITIONS, positions),
        ],
    )
}

/// `data` compressed with zlib, as a track with a ContentCompression of
/// zlib stores a frame
pub fn zlib(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}
