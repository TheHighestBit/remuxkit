//! What a converted block keeps of its source's block: everything but its
//! frame's bytes. The test writes the source, and each value it expects is
//! one it wrote there. A pass that gives each frame back as it takes it and
//! a pass that holds frames keep the same

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use muxkit::{MatroskaFile, id};

use super::Mux;
use super::conversion_tests::{
    AUD, EL, IDR, PPS, SPS, TRAIL, VPS, converted_at, removing_dolby_vision, run_converting,
    writing_rpus,
};
use super::tests::{job, kept};
use crate::dovi::{Conversion, Nal, NalBuf, StreamFormat};
use crate::testing::{
    Element, block, block_group, cluster, hevc_frame, hvcc, matroska, rpu_file_of, rpu_nal,
    track_entry,
};

/// The flags of a SimpleBlock that mark a keyframe and a discardable frame
/// (RFC 9559, 10.2)
const KEYFRAME: u8 = 0x80;
const DISCARDABLE: u8 = 0x01;

/// An element ID that no Matroska element has
const UNKNOWN_ID: u32 = 0x4A4B;

/// The CodecState of the second block of each group
const CODEC_STATE: &[u8] = b"state";

/// The DiscardPadding of the third block of each group, in nanoseconds
const DISCARD_PADDING: i64 = 2_000_000;

/// How many groups of four frames the film has
const GROUPS: usize = 2;

/// The child of a BlockGroup of `UNKNOWN_ID`
fn unknown_child() -> Element {
    Element::Data(UNKNOWN_ID, b"kept".to_vec())
}

/// A ReferenceBlock `ticks` from its block
fn reference(ticks: i8) -> Element {
    Element::Data(id::REFERENCE_BLOCK, vec![ticks as u8])
}

/// What a file holds of a block, but its frame
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    time: Duration,
    keyframe: bool,
    discardable: bool,
    discard_padding: Option<i64>,
    codec_state: Option<Vec<u8>>,
    /// In nanoseconds from the block's time
    references: Vec<i64>,
    unnamed_children: Vec<u8>,
}

impl Kept {
    /// A block at `time` with no flag and no child but its Block
    fn plain(time: Duration) -> Kept {
        Kept {
            time,
            keyframe: false,
            discardable: false,
            discard_padding: None,
            codec_state: None,
            references: Vec::new(),
            unnamed_children: Vec::new(),
        }
    }
}

/// A film of an HEVC track 1 of profile 7 at ticks of a millisecond. It has
/// `GROUPS` groups of four frames, each shown as 0, 3, 1, 2: 0, 120, 40 and
/// 80 ms, then 160 ms on. Each frame holds a delimiter, a slice, the RPU of
/// profile 7 and a unit of the enhancement layer. The first frame of a
/// group is an IDR in a SimpleBlock, a keyframe. The second is a BlockGroup
/// that names the first. It has a CodecState and a child of `UNKNOWN_ID`.
/// The third is a BlockGroup that names the first and the second. It has a
/// DiscardPadding. The block before it is the second. The fourth is a
/// discardable SimpleBlock. Returns the film, and what the film holds of
/// each block but its frame
fn film() -> (Vec<u8>, Vec<Kept>) {
    let rpu = rpu_nal("transformers");
    let entry = track_entry(
        1,
        201,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, hvcc(&[VPS, SPS, PPS])),
        ],
    );
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let mut segment = vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![entry]),
    ];
    let frame = |slice: Nal| hevc_frame(&[AUD, slice, &rpu, EL]);
    let nanos = |ms: i64| ms * 1_000_000;
    let mut wrote = Vec::new();

    for group in 0..GROUPS {
        let blocks = vec![
            Element::Data(id::SIMPLE_BLOCK, block(1, 0, KEYFRAME, &frame(IDR))),
            block_group(
                1,
                120,
                &frame(TRAIL),
                vec![
                    reference(-120),
                    Element::Data(id::CODEC_STATE, CODEC_STATE.to_vec()),
                    unknown_child(),
                ],
            ),
            block_group(
                1,
                40,
                &frame(TRAIL),
                vec![
                    reference(-40),
                    reference(80),
                    Element::uint(id::DISCARD_PADDING, DISCARD_PADDING as u64),
                ],
            ),
            Element::Data(id::SIMPLE_BLOCK, block(1, 80, DISCARDABLE, &frame(TRAIL))),
        ];
        segment.push(cluster(group as u64 * 160, blocks));

        let at = |ms: u64| Duration::from_millis(group as u64 * 160 + ms);
        wrote.extend([
            Kept {
                keyframe: true,
                ..Kept::plain(at(0))
            },
            Kept {
                codec_state: Some(CODEC_STATE.to_vec()),
                references: vec![nanos(-120)],
                unnamed_children: unknown_child().bytes(),
                ..Kept::plain(at(120))
            },
            Kept {
                discard_padding: Some(DISCARD_PADDING),
                references: vec![nanos(-40), nanos(80)],
                ..Kept::plain(at(40))
            },
            Kept {
                discardable: true,
                ..Kept::plain(at(80))
            },
        ]);
    }

    (matroska(segment), wrote)
}

/// What the file at `path` holds of each of its blocks but its frame, in
/// the file's order
fn kept_of(path: &Path) -> Vec<Kept> {
    let mut file = MatroskaFile::open(File::open(path).unwrap()).unwrap();
    let mut out = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        out.push(Kept {
            time: packet.time,
            keyframe: packet.keyframe,
            discardable: packet.discardable,
            discard_padding: packet.discard_padding,
            codec_state: packet.codec_state.map(<[u8]>::to_vec),
            references: packet.references.to_vec(),
            unnamed_children: packet.unnamed_children.to_vec(),
        });
    }

    out
}

/// Runs the job that keeps the track of `film`, converted by what
/// `converting` makes of the job and of the job's folder. Asserts that each
/// block of the output holds what the test wrote into its source's block
fn assert_each_block_keeps_its_own(converting: &dyn Fn(&Mux, &Path) -> Conversion) {
    let dir = tempfile::tempdir().unwrap();
    let (film, wrote) = film();
    let mut job = job(dir.path(), &film);
    job.tracks = vec![kept(1, 201)];
    let conversion = converting(&job, dir.path());
    run_converting(&job, &converted_at(0, conversion)).unwrap();

    assert_eq!(kept_of(&job.output), wrote);
}

/// A pass that removes the track's Dolby Vision gives each frame back as it
/// takes it. Each converted block keeps the discardable flag, the
/// DiscardPadding, the CodecState, the unknown child and the references of
/// its source's block
#[test]
fn a_block_converted_as_its_pass_takes_it_keeps_all_but_its_frame() {
    assert_each_block_keeps_its_own(&|job, _| {
        removing_dolby_vision(job.input(), StreamFormat::Matroska, Some(1))
    });
}

/// A pass that writes an RPU file into the frames holds each frame until it
/// knows where the frame is shown. Each converted block keeps the
/// discardable flag, the DiscardPadding, the CodecState, the unknown child
/// and the references of its source's block
#[test]
fn a_block_whose_frame_a_pass_holds_keeps_all_but_its_frame() {
    assert_each_block_keeps_its_own(&|job, dir| {
        let rpus: Vec<NalBuf> = vec![rpu_nal("transformers"); 4 * GROUPS];
        let rpu_file = dir.join("in.bin");
        std::fs::write(&rpu_file, rpu_file_of(&rpus)).unwrap();

        writing_rpus(job.input(), &rpu_file)
    });
}
