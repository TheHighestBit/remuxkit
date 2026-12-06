//! The reads of one track of a Matroska file by remuxkit's reader, as the
//! passes, the carry, the bake, the measure and the probe make them. A
//! value marked as measured is what matroska-demuxer 0.8.1 gives of the
//! same file. That crate read these tracks before remuxkit's reader did

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use muxkit::id;
use muxkit::testing::{Element, block, block_group, cluster, matroska, simple_block, track_entry};

use super::ivf::IvfReader;
use super::obu_tests::{av1c, delimiter, sequence_header, shown, unit};
use super::{Failure, Nal, NalBuf, Source, StreamFormat, TemporalUnitBuf, convert_with_warnings};
use crate::extract::compressed;
use crate::testing::av1::{IVF_HEADER, matroska_av1};
use crate::testing::{hevc_frame, hvcc, nals, reading_pass};

const IDR: Nal = &[0x26, 0x01, 0xAF];
const VPS: Nal = &[0x40, 0x01, 0x0C];

/// A slice of a trailing picture whose last byte is `tag`, so that the
/// blocks of a test can be told apart
pub(crate) fn trail(tag: u8) -> NalBuf {
    vec![0x02, 0x01, tag]
}

/// The entry of the HEVC video track `number`, with `rest` after its
/// CodecPrivate. The configuration record holds no parameter set
pub(crate) fn hevc_entry(number: u64, rest: Vec<Element>) -> Element {
    let mut fields = vec![
        Element::uint(id::TRACK_TYPE, 1),
        Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
        Element::Data(id::CODEC_PRIVATE, hvcc(&[])),
    ];
    fields.extend(rest);

    track_entry(number, 100 + number, fields)
}

/// The entry of the AC-3 track `number`
fn audio_entry(number: u64) -> Element {
    let fields = vec![
        Element::uint(id::TRACK_TYPE, 2),
        Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
    ];

    track_entry(number, 100 + number, fields)
}

/// A Matroska file of the tracks of `entries`, with `rest` after its
/// Tracks. A tick lasts a millisecond
pub(crate) fn file_of(entries: Vec<Element>, rest: Vec<Element>) -> Vec<u8> {
    let info = Element::Master(
        id::INFO,
        vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::MUXING_APP, b"test".to_vec()),
            Element::Data(id::WRITING_APP, b"test".to_vec()),
        ],
    );
    let mut segment = vec![info, Element::Master(id::TRACKS, entries)];
    segment.extend(rest);

    matroska(segment)
}

/// A SimpleBlock of track `number` at `timecode` that holds `trail(tag)`
fn trail_block(number: u64, timecode: i16, tag: u8) -> Element {
    simple_block(number, timecode, &hevc_frame(&[&trail(tag)]))
}

/// `bytes` written as `in.mkv` into `dir`
fn written(dir: &Path, bytes: &[u8]) -> PathBuf {
    let path = dir.join("in.mkv");
    std::fs::write(&path, bytes).unwrap();

    path
}

/// Each block of the HEVC track `track` of the Matroska file `bytes`: its
/// time in the file's ticks and its NAL units. Then the warnings of the
/// read
fn blocks_of(bytes: &[u8], track: Option<u64>) -> (Vec<(u64, Vec<NalBuf>)>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let mut source = Source::open(&written(dir.path(), bytes), track).unwrap();
    let mut blocks = Vec::new();
    while let Some(block) = source.next().unwrap() {
        let nals = block.nals.iter().map(|nal| nal.to_vec()).collect();
        blocks.push((block.timestamp, nals));
    }

    (blocks, source.take_warnings())
}

/// The time of each block of `bytes`'s first HEVC track, in ticks
fn times_of(bytes: &[u8]) -> Vec<u64> {
    let (blocks, _) = blocks_of(bytes, None);

    blocks.into_iter().map(|(time, _)| time).collect()
}

/// The pass reads the track it names, else the first HEVC video track. A
/// track that is not there, or that is not HEVC, fails
#[test]
fn the_track_is_the_one_named_and_must_be_hevc() {
    let file = file_of(
        vec![audio_entry(1), hevc_entry(2, vec![]), hevc_entry(3, vec![])],
        vec![cluster(
            0,
            vec![
                simple_block(1, 0, b"sound"),
                trail_block(2, 0, 2),
                trail_block(3, 0, 3),
            ],
        )],
    );
    let first_block = |track| blocks_of(&file, track).0[0].1.clone();
    assert_eq!(first_block(None), [trail(2)]);
    assert_eq!(first_block(Some(2)), [trail(2)]);
    assert_eq!(first_block(Some(3)), [trail(3)]);

    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), &file);
    let failure = |track| match Source::open(&path, Some(track)) {
        Err(Failure::Stream(reason)) => reason,
        Err(other) => panic!("a stream failure, not {other:?}"),
        Ok(_) => panic!("track {track} is no HEVC track of the file"),
    };
    assert!(failure(4).contains("no track 4"), "{}", failure(4));
    assert!(failure(1).contains("not HEVC"), "{}", failure(1));
}

/// The pass reads each block at its time as the file stores it, in the
/// file's ticks. A block that lies before 0 is read at 0, and a block of
/// another track that lies before 0 moves no time [measured]
#[test]
fn a_block_before_0_is_read_at_0_and_one_of_another_track_moves_nothing() {
    let file = file_of(
        vec![hevc_entry(1, vec![]), audio_entry(2)],
        vec![
            cluster(
                0,
                vec![
                    simple_block(2, -30, b"sound"),
                    trail_block(1, -40, 0),
                    trail_block(1, 0, 1),
                    trail_block(1, 40, 2),
                ],
            ),
            cluster(
                40_000,
                vec![trail_block(1, -32_767, 3), trail_block(1, 0, 4)],
            ),
        ],
    );

    assert_eq!(times_of(&file), [0, 0, 40, 7233, 40_000]);
}

/// A block's own time is a signed number of 16 bits, so a block lies up to
/// 32,768 ticks before its cluster's Timestamp. matroska-demuxer panics on
/// such a block in a debug build [measured]
#[test]
fn a_block_32768_ticks_before_its_cluster_is_read_at_its_time() {
    let file = file_of(
        vec![hevc_entry(1, vec![])],
        vec![cluster(40_000, vec![trail_block(1, -32_768, 1)])],
    );

    assert_eq!(times_of(&file), [7232]);
}

/// A track's TrackTimestampScale multiplies the time of each of its blocks
/// in its cluster (RFC 9559, 11.2). matroska-demuxer leaves it out
/// [measured]. The pass reads the times in the file's ticks
#[test]
fn a_tracks_timestamp_scale_multiplies_the_time_of_its_blocks_in_their_cluster() {
    let doubled = Element::Data(id::TRACK_TIMESTAMP_SCALE, 2.0f64.to_be_bytes().to_vec());
    let file = file_of(
        vec![hevc_entry(1, vec![doubled])],
        vec![cluster(
            1000,
            vec![trail_block(1, 0, 0), trail_block(1, 40, 1)],
        )],
    );

    assert_eq!(times_of(&file), [1000, 1080]);
}

/// Each frame of a laced block is read as a block of its own, at the laced
/// block's time [measured]. Xiph, EBML and fixed-size lacing alike
#[test]
fn each_frame_of_a_lace_is_read_as_a_block_at_the_time_of_the_lace() {
    let [one, two, three] = [1, 2, 3].map(|tag| hevc_frame(&[&trail(tag)]));
    // the frames less one, then each size but the last's. Each is 7 bytes
    let xiph = [vec![2, 7, 7], one.clone(), two.clone(), three.clone()].concat();
    // the first size as a vint
    let ebml = [vec![1, 0x87], one, two.clone()].concat();
    let fixed = [vec![1], two, three].concat();
    let laced = |timecode, lacing: u8, data: &[u8]| {
        Element::Data(id::SIMPLE_BLOCK, block(1, timecode, 0x80 | lacing, data))
    };
    let file = file_of(
        vec![hevc_entry(1, vec![])],
        vec![cluster(
            0,
            vec![
                laced(0, 0x02, &xiph),
                laced(40, 0x06, &ebml),
                laced(80, 0x04, &fixed),
            ],
        )],
    );

    let (blocks, _) = blocks_of(&file, None);
    let expected = [(0, 1), (0, 2), (0, 3), (40, 1), (40, 2), (80, 2), (80, 3)]
        .map(|(time, tag)| (time, vec![trail(tag)]));
    assert_eq!(blocks, expected);
}

/// The reader undoes header stripping and zlib (RFC 9559, 5.1.4.1.31). The
/// pass reads the units of each frame whole, and the configuration record
/// that zlib compressed. matroska-demuxer gives both as the file stores
/// them [measured]
#[test]
fn the_frames_of_a_track_with_header_stripping_or_zlib_are_read_decoded() {
    let frames = [hevc_frame(&[IDR]), hevc_frame(&[&trail(1)])];
    let expected = vec![(0, vec![IDR.to_vec()]), (40, vec![trail(1)])];
    // every frame starts with the length's two zero bytes, which go
    let stripping = compressed(1, 3, &[0, 0]);
    let stripped = (frames.iter().zip([0, 40]))
        .map(|(frame, timecode)| simple_block(1, timecode, &frame[2..]))
        .collect();
    let file = file_of(
        vec![hevc_entry(1, vec![stripping])],
        vec![cluster(0, stripped)],
    );
    assert_eq!(blocks_of(&file, None).0, expected);

    let zlib = muxkit::testing::zlib;
    let entry = track_entry(
        1,
        101,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, zlib(&hvcc(&[VPS]))),
            // the frames and the CodecPrivate
            compressed(3, 0, &[]),
        ],
    );
    let deflated = (frames.iter().zip([0, 40]))
        .map(|(frame, timecode)| simple_block(1, timecode, &zlib(frame)))
        .collect();
    let file = file_of(vec![entry], vec![cluster(0, deflated)]);
    assert_eq!(blocks_of(&file, None).0, expected);
    let dir = tempfile::tempdir().unwrap();
    let source = Source::open(&written(dir.path(), &file), None).unwrap();
    assert_eq!(source.parameter_sets(), [VPS.to_vec()]);
}

/// The reader does not undo bzlib. A track it compresses is read as the
/// file stores it, as matroska-demuxer reads it [measured], so the pass
/// does not fail on it
#[test]
fn a_track_whose_compression_the_reader_does_not_undo_is_read_as_stored() {
    let file = file_of(
        vec![hevc_entry(1, vec![compressed(1, 1, &[])])],
        vec![cluster(
            0,
            vec![trail_block(1, 0, 1), trail_block(1, 40, 2)],
        )],
    );

    let (blocks, _) = blocks_of(&file, None);
    assert_eq!(blocks, [(0, vec![trail(1)]), (40, vec![trail(2)])]);
}

/// A BlockGroup's Block is read whatever stands ahead of it in the group.
/// matroska-demuxer fails on a BlockDuration ahead of a Block once a group
/// before it had one behind its Block [measured]
#[test]
fn the_block_of_a_block_group_is_read_whatever_comes_ahead_of_it() {
    let duration = || Element::uint(id::BLOCK_DURATION, 40);
    let addition = Element::Master(
        id::BLOCK_ADDITIONS,
        vec![Element::Master(
            id::BLOCK_MORE,
            vec![
                Element::uint(id::BLOCK_ADD_ID, 4),
                Element::Data(id::BLOCK_ADDITIONAL, b"added".to_vec()),
            ],
        )],
    );
    let ahead = Element::Master(
        id::BLOCK_GROUP,
        vec![
            duration(),
            addition,
            Element::Data(id::BLOCK, block(1, 40, 0, &hevc_frame(&[&trail(2)]))),
        ],
    );
    let file = file_of(
        vec![hevc_entry(1, vec![])],
        vec![cluster(
            0,
            vec![
                block_group(1, 0, &hevc_frame(&[&trail(1)]), vec![duration()]),
                ahead,
                trail_block(1, 80, 3),
            ],
        )],
    );

    let (blocks, _) = blocks_of(&file, None);
    let expected = [(0, 1), (40, 2), (80, 3)].map(|(time, tag)| (time, vec![trail(tag)]));
    assert_eq!(blocks, expected);
}

/// A Cluster has to hold a Timestamp (RFC 9559, 5.1.3.1). The blocks of one
/// without it count from 0. matroska-demuxer counts them from the
/// Timestamp of the cluster ahead of it [measured]
#[test]
fn the_blocks_of_a_cluster_without_a_timestamp_count_from_0() {
    let untimed = Element::Master(id::CLUSTER, vec![trail_block(1, 40, 2)]);
    let file = file_of(
        vec![hevc_entry(1, vec![])],
        vec![
            cluster(1000, vec![trail_block(1, 0, 1)]),
            untimed,
            cluster(2000, vec![trail_block(1, 0, 3)]),
        ],
    );

    assert_eq!(times_of(&file), [1000, 40, 2000]);
}

/// The read ends with the Segment. The blocks of a second Segment of
/// unknown size behind it are not read, where matroska-demuxer reads them
/// [measured]
#[test]
fn the_read_ends_with_the_segment() {
    let mut file = file_of(
        vec![hevc_entry(1, vec![])],
        vec![cluster(0, vec![trail_block(1, 0, 1)])],
    );
    let second = Element::Unsized(
        id::SEGMENT,
        vec![
            Element::Master(id::TRACKS, vec![hevc_entry(1, vec![])]),
            cluster(5000, vec![trail_block(1, 0, 2)]),
        ],
    );
    file.extend(second.bytes());

    let (blocks, _) = blocks_of(&file, None);
    assert_eq!(blocks, [(0, vec![trail(1)])]);
}

/// Bytes between two clusters that are no element are passed over to the
/// next cluster, with a warning. matroska-demuxer ends the track at these
/// bytes, without a warning [measured]. It passes over a byte of 0x00 to
/// 0x0F one at a time, so a stretch of such bytes alone does not end it
#[test]
fn damage_between_two_clusters_is_passed_over_with_a_warning() {
    let head = file_of(vec![hevc_entry(1, vec![])], Vec::new());
    let segment_at = (head.windows(4))
        .position(|bytes| bytes == [0x18, 0x53, 0x80, 0x67])
        .unwrap();
    // the Segment's ID, then its size in eight bytes
    let mut children = head[segment_at + 12..].to_vec();
    children.extend(cluster(0, vec![trail_block(1, 0, 1)]).bytes());
    // no ID starts with 0x0D. Behind it, an element of 2^40 bytes
    children.extend([0x0D, 0x4D, 0xFF, 0x05, 0, 0, 0, 0, 0]);
    children.extend(cluster(40, vec![trail_block(1, 0, 2)]).bytes());
    let mut damaged = head[..segment_at + 4].to_vec();
    damaged.push(0x01);
    damaged.extend(&(children.len() as u64).to_be_bytes()[1..]);
    damaged.extend(children);

    let (blocks, warnings) = blocks_of(&damaged, None);
    assert_eq!(blocks, [(0, vec![trail(1)]), (40, vec![trail(2)])]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// A file whose Info lacks a WritingApp, whose Cues hold a CuePoint without
/// a CueTime, and whose entry's Name is no UTF-8 is read. matroska-demuxer
/// fails on each [measured]
#[test]
fn a_file_whose_head_breaks_the_rules_of_elements_the_pass_does_not_read_is_read() {
    let info = Element::Master(
        id::INFO,
        vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::MUXING_APP, b"test".to_vec()),
        ],
    );
    let name = Element::Data(id::NAME, vec![0xC3, 0x28]);
    let positions = Element::Master(
        id::CUE_TRACK_POSITIONS,
        vec![
            Element::uint(id::CUE_TRACK, 1),
            Element::uint(id::CUE_CLUSTER_POSITION, 0),
        ],
    );
    let cues = Element::Master(
        id::CUES,
        vec![Element::Master(id::CUE_POINT, vec![positions])],
    );
    let file = matroska(vec![
        info,
        Element::Master(id::TRACKS, vec![hevc_entry(1, vec![name])]),
        cluster(0, vec![trail_block(1, 0, 1)]),
        cues,
    ]);

    let (blocks, _) = blocks_of(&file, None);
    assert_eq!(blocks, [(0, vec![trail(1)])]);
}

/// A file that ends inside a block is read up to that block. The pass
/// writes the frames ahead of it, and warns that the file ends there.
/// matroska-demuxer fails the pass [measured]
#[test]
fn a_pass_over_a_file_cut_inside_a_block_writes_the_frames_ahead_of_it_and_warns() {
    let dir = tempfile::tempdir().unwrap();
    let whole = file_of(
        vec![hevc_entry(1, vec![])],
        vec![cluster(
            0,
            vec![
                simple_block(1, 0, &hevc_frame(&[IDR])),
                trail_block(1, 40, 1),
                trail_block(1, 80, 2),
            ],
        )],
    );
    let input = written(dir.path(), &whole[..whole.len() - 2]);
    let output = dir.path().join("out.hevc");
    let conversion = super::Conversion {
        output: Some(output.clone()),
        ..reading_pass(input, StreamFormat::Matroska, None)
    };
    let mut told = Vec::new();

    let warnings =
        convert_with_warnings(&conversion, &mut |p| told.push(p), &AtomicBool::new(false)).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let stream = std::fs::read(&output).unwrap();
    assert_eq!(nals(&stream), [IDR, &trail(1)]);
    assert_eq!(told.last(), Some(&1.0));
}

/// An AV1 track of the units `units`, each at a millisecond of its own from
/// 0, in a Matroska file written into `dir`. The av1C and the first unit
/// hold the sequence header
fn av1_file(dir: &Path, units: usize) -> PathBuf {
    let units: Vec<TemporalUnitBuf> = (0..units)
        .map(|n| match n {
            0 => unit(&[delimiter(), sequence_header(), shown()]),
            _ => unit(&[delimiter(), shown()]),
        })
        .collect();
    let file = matroska_av1(&av1c(0, &[sequence_header()]), &units);

    written(dir, &file)
}

/// A pass over an AV1 track that ends inside a block writes the units
/// ahead of it into IVF, and warns that the file ends there.
/// matroska-demuxer fails the pass [measured]
#[test]
fn a_pass_over_an_av1_file_cut_inside_a_block_writes_the_units_ahead_of_it_and_warns() {
    let dir = tempfile::tempdir().unwrap();
    let input = av1_file(dir.path(), 3);
    let whole = std::fs::read(&input).unwrap();
    std::fs::write(&input, &whole[..whole.len() - 2]).unwrap();
    let output = dir.path().join("out.ivf");
    let conversion = super::Conversion {
        output: Some(output.clone()),
        output_format: StreamFormat::Ivf,
        picture: Some((IVF_HEADER.width.into(), IVF_HEADER.height.into())),
        ..reading_pass(input, StreamFormat::Matroska, Some(1))
    };

    let warnings =
        convert_with_warnings(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let mut ivf = IvfReader::new(std::fs::File::open(&output).unwrap()).unwrap();
    let mut frames = 0;
    while ivf.next_frame().unwrap().is_some() {
        frames += 1;
    }
    assert_eq!(frames, 2);
}

/// A time that lies between two ticks of the file is read at the tick
/// before it. A TrackTimestampScale of 1.5 puts a block's own time of 1
/// tick at 1.5 ticks (RFC 9559, 11.2)
#[test]
fn a_time_between_two_ticks_is_read_at_the_tick_before_it() {
    let scale = Element::Data(id::TRACK_TIMESTAMP_SCALE, 1.5f64.to_be_bytes().to_vec());
    let file = file_of(
        vec![hevc_entry(1, vec![scale])],
        vec![cluster(
            1000,
            vec![
                trail_block(1, 0, 0),
                trail_block(1, 1, 1),
                trail_block(1, 3, 2),
            ],
        )],
    );

    assert_eq!(times_of(&file), [1000, 1001, 1004]);
}

/// The frames of an AV1 track `entry` names, in a file of `blocks`
fn av1_frames(entry: Element, blocks: Vec<Element>) -> (Vec<bool>, Option<(u64, u64)>) {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), &file_of(vec![entry], vec![cluster(0, blocks)]));
    let mut source = super::Av1Source::open(&path, None).unwrap();
    let picture_size = source.picture_size();
    let mut keyframes = Vec::new();
    while let Some(block) = source.next().unwrap() {
        keyframes.push(block.keyframe);
    }

    (keyframes, picture_size)
}

/// The entry of the AV1 video track 1, with `rest` after its CodecPrivate
fn av1_entry(rest: Vec<Element>) -> Element {
    let mut fields = vec![
        Element::uint(id::TRACK_TYPE, 1),
        Element::Data(id::CODEC_ID, b"V_AV1".to_vec()),
        Element::Data(id::CODEC_PRIVATE, av1c(0, &[sequence_header()])),
    ];
    fields.extend(rest);

    track_entry(1, 101, fields)
}

/// Each frame of a laced SimpleBlock is a keyframe where the block's flag
/// says so, and none where it does not (RFC 9559, 10.2)
#[test]
fn each_frame_of_a_laced_block_takes_the_blocks_keyframe_flag() {
    let frame = unit(&[delimiter(), shown()]);
    // Xiph lacing of two frames: one less than their count, then the first
    // one's size
    let lace = [vec![1, frame.len() as u8], frame.clone(), frame].concat();
    let laced = |timecode, keyframe: u8| {
        Element::Data(id::SIMPLE_BLOCK, block(1, timecode, keyframe | 0x02, &lace))
    };

    let (keyframes, _) = av1_frames(av1_entry(Vec::new()), vec![laced(0, 0x80), laced(40, 0)]);
    assert_eq!(keyframes, [true, true, false, false]);
}

/// The picture of an AV1 track is PixelWidth wide and PixelHeight high
/// (RFC 9559, 5.1.4.1.28.6 and 5.1.4.1.28.7)
#[test]
fn the_picture_of_an_av1_track_is_its_pixel_width_by_its_pixel_height() {
    let video = Element::Master(
        id::VIDEO,
        vec![
            Element::uint(id::PIXEL_WIDTH, 64),
            Element::uint(id::PIXEL_HEIGHT, 48),
        ],
    );
    let frame = unit(&[delimiter(), shown()]);

    let (_, picture_size) = av1_frames(av1_entry(vec![video]), vec![simple_block(1, 0, &frame)]);
    assert_eq!(picture_size, Some((64, 48)));
}

/// A track is the pass's video track by its TrackType as well as its
/// CodecID. An audio entry that names HEVC's CodecID is passed over for
/// the first HEVC video track, and is no HEVC track by its number
#[test]
fn an_entry_that_is_no_video_track_is_not_picked_whatever_its_codec() {
    let audio_of_hevc = track_entry(
        1,
        101,
        vec![
            Element::uint(id::TRACK_TYPE, 2),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, hvcc(&[])),
        ],
    );
    let file = file_of(
        vec![audio_of_hevc, hevc_entry(2, vec![])],
        vec![cluster(0, vec![trail_block(1, 0, 1), trail_block(2, 0, 2)])],
    );

    assert_eq!(blocks_of(&file, None).0, [(0, vec![trail(2)])]);
    let dir = tempfile::tempdir().unwrap();
    let opened = Source::open(&written(dir.path(), &file), Some(1));
    assert!(matches!(opened, Err(Failure::Stream(_))));
}
