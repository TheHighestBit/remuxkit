use crate::dovi::{Nal, Unit};
use crate::matroska::ebml::{Header, vint_length, write_element, write_master, write_vint};
use crate::matroska::{FrameBuf, id};

/// A Matroska file with one HEVC video track, number 1: `parameter_sets`
/// in its configuration record, `blocks` as its SimpleBlocks, each block
/// the NAL units given behind four-byte lengths. The blocks' timecodes
/// count up from 0
pub fn matroska_hevc(parameter_sets: &[Nal], blocks: &[Unit]) -> Vec<u8> {
    let timed: Vec<(i16, Unit)> = blocks
        .iter()
        .enumerate()
        .map(|(n, block)| (n as i16, *block))
        .collect();

    matroska_hevc_timed(parameter_sets, &timed)
}

/// `matroska_hevc` with each block's timecode given. The cluster's
/// timestamp is 0, so a timecode is the block's timestamp. A tick lasts
/// a millisecond
pub fn matroska_hevc_timed(parameter_sets: &[Nal], blocks: &[(i16, Unit)]) -> Vec<u8> {
    matroska_hevc_with_timestamp_scale(parameter_sets, 1_000_000, blocks)
}

/// `matroska_hevc_timed` in a file whose ticks last `timestamp_scale`
/// nanoseconds
pub fn matroska_hevc_with_timestamp_scale(
    parameter_sets: &[Nal],
    timestamp_scale: u64,
    blocks: &[(i16, Unit)],
) -> Vec<u8> {
    fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        // an eight-byte size, whatever the length
        out.push(0x01);
        out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        out.extend_from_slice(body);
        out
    }
    fn uint(id: &[u8], value: u64) -> Vec<u8> {
        element(id, &value.to_be_bytes())
    }

    let header = [
        uint(&[0x42, 0x86], 1),
        uint(&[0x42, 0xF7], 1),
        element(&[0x42, 0x82], b"matroska"),
        uint(&[0x42, 0x87], 4),
        uint(&[0x42, 0x85], 2),
    ]
    .concat();
    let info = [
        uint(&[0x2A, 0xD7, 0xB1], timestamp_scale),
        element(&[0x4D, 0x80], b"test"),
        element(&[0x57, 0x41], b"test"),
    ]
    .concat();

    let entry = [
        uint(&[0xD7], 1),
        uint(&[0x73, 0xC5], 1),
        uint(&[0x83], 1),
        element(&[0x86], b"V_MPEGH/ISO/HEVC"),
        element(&[0x63, 0xA2], &hvcc(parameter_sets)),
    ]
    .concat();

    let mut cluster = uint(&[0xE7], 0);
    for (timecode, block) in blocks {
        // track 1, the timecode, the keyframe flag
        let mut data = vec![0x81];
        data.extend(timecode.to_be_bytes());
        data.push(0x80);
        data.extend(hevc_frame(block));
        cluster.extend(element(&[0xA3], &data));
    }

    let segment = [
        element(&[0x15, 0x49, 0xA9, 0x66], &info),
        element(&[0x16, 0x54, 0xAE, 0x6B], &element(&[0xAE], &entry)),
        element(&[0x1F, 0x43, 0xB6, 0x75], &cluster),
    ]
    .concat();
    [
        element(&[0x1A, 0x45, 0xDF, 0xA3], &header),
        element(&[0x18, 0x53, 0x80, 0x67], &segment),
    ]
    .concat()
}

/// An HEVC configuration record: 23 bytes of header naming four-byte
/// lengths, then one array per parameter set
pub fn hvcc(parameter_sets: &[Nal]) -> Vec<u8> {
    let mut hvcc = vec![1u8; 21];
    hvcc.push(0xFF);
    hvcc.push(parameter_sets.len() as u8);
    for set in parameter_sets {
        hvcc.push(set[0] >> 1);
        hvcc.extend(1u16.to_be_bytes());
        hvcc.extend((set.len() as u16).to_be_bytes());
        hvcc.extend_from_slice(set);
    }
    hvcc
}

/// Each NAL unit behind a four-byte length
pub fn hevc_frame(unit: Unit) -> FrameBuf {
    let mut frame = FrameBuf::new();
    for nal in unit {
        frame.extend((nal.len() as u32).to_be_bytes());
        frame.extend_from_slice(nal);
    }
    frame
}

/// An element of a Matroska file for the copy's tests. Sizes take as few
/// bytes as they can, but for `Wide`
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
