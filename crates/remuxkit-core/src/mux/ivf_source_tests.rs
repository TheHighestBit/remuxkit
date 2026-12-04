//! An IVF file of AV1, written by the muxer: each frame of the file a block
//! at the time its frame header states, the blocks as mkvmerge's AV1 parser
//! makes them, and the entry today's route writes. The OBUs follow the AV1
//! bitstream specification. The av1C is the one of AV1-ISOBMFF 2.3.3,
//! worked out by hand from the sequence header's fields

use std::path::{Path, PathBuf};
use std::time::Duration;

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use muxkit::ebml::{children, read_uint};
use muxkit::{BlockAdditionMapping, EntryEdits, TrackEntry, id};

use super::tests::{output, run};
use super::{IvfFile, Mux, MuxError, MuxedTrack, Source};
use crate::dovi::{IvfReader, ObuBuf, TemporalUnitBuf, ivf_file_header, write_leb128};
use crate::spec::Edit;
use crate::testing::av1::plain_av1_ivf;
use crate::testing::{self, AV1_PATTERN_FRAMES, run_tool};

// the OBU types (AV1 6.2.2)
const SEQUENCE_HEADER: u8 = 1;
const TEMPORAL_DELIMITER: u8 = 2;
const FRAME_HEADER: u8 = 3;
const TILE_GROUP: u8 = 4;
const METADATA: u8 = 5;
const FRAME: u8 = 6;
const REDUNDANT_FRAME_HEADER: u8 = 7;
const TILE_LIST: u8 = 8;
const PADDING: u8 = 15;

/// The first byte of a frame header that shows a key frame:
/// `show_existing_frame` 0, `frame_type` 0, `show_frame` 1 (AV1 5.9.2)
const SHOWN_KEY: u8 = 0b0001_0000;

/// A shown inter frame: `frame_type` 1
const SHOWN_INTER: u8 = 0b0011_0000;

/// A hidden key frame: `frame_type` 0, `show_frame` 0
const HIDDEN_KEY: u8 = 0b0000_0000;

/// A shown intra-only frame: `frame_type` 2
const SHOWN_INTRA_ONLY: u8 = 0b0101_0000;

/// `show_existing_frame` 1
const SHOW_EXISTING: u8 = 0b1000_0000;

/// 23.976 fps
const FILM: (u32, u32) = (24000, 1001);

/// One frame of 23.976 fps lasts 1001/24000 s, cut to a nanosecond
const FILM_FRAME_NANOS: u64 = 41_708_333;

/// The size of the IVF files' pictures
const PICTURE: (u16, u16) = (640, 360);

/// The fields of a sequence header a test sets (AV1 5.5)
#[derive(Debug, Clone, Copy)]
struct Fields {
    profile: u8,
    reduced_still_picture_header: bool,
    operating_point_idc: u16,
    level: u8,
    high_tier: bool,
    max_frame_size: (u32, u32),
    high_bitdepth: bool,
    twelve_bit: bool,
    mono_chrome: bool,
    colour: [u8; 3],
    full_range: bool,
    /// Stated by a 12-bit stream of profile 2 alone
    subsampling: (bool, bool),
    sample_position: u8,
}

/// A UHD stream of profile 0 at level 5.1 of the high tier, 10-bit 4:2:0 in
/// BT.2020 and PQ, with top-left chroma
const UHD_PQ: Fields = Fields {
    profile: 0,
    reduced_still_picture_header: false,
    operating_point_idc: 0,
    level: 13,
    high_tier: true,
    max_frame_size: (3840, 2160),
    high_bitdepth: true,
    twelve_bit: false,
    mono_chrome: false,
    colour: [9, 16, 9],
    full_range: false,
    subsampling: (true, true),
    sample_position: 2,
};

/// `UHD_PQ` at the picture of the IVF files
const SMALL: Fields = Fields {
    max_frame_size: (PICTURE.0 as u32, PICTURE.1 as u32),
    ..UHD_PQ
};

/// An OBU of `obu_type` with a size field and `payload` (AV1 5.3)
fn obu(obu_type: u8, payload: &[u8]) -> ObuBuf {
    let mut obu = vec![(obu_type << 3) | 0b010];
    write_leb128(payload.len() as u64, &mut obu);
    obu.extend_from_slice(payload);
    obu
}

/// An OBU of `obu_type` with an extension header of `temporal_id` and
/// `spatial_id`, a size field and `payload`
fn layered_obu(obu_type: u8, temporal_id: u8, spatial_id: u8, payload: &[u8]) -> ObuBuf {
    let mut obu = vec![(obu_type << 3) | 0b110, temporal_id << 5 | spatial_id << 3];
    write_leb128(payload.len() as u64, &mut obu);
    obu.extend_from_slice(payload);
    obu
}

fn delimiter() -> ObuBuf {
    obu(TEMPORAL_DELIMITER, &[])
}

/// A frame OBU whose header starts with `first`
fn frame(first: u8) -> ObuBuf {
    obu(FRAME, &[first, 0xAA, 0xBB])
}

/// The sequence header OBU of `fields`
fn sequence_header(fields: Fields) -> ObuBuf {
    let mut w = BitstreamIoWriter::with_capacity(32);
    let mut put = |bits: u32, value: u64| w.write_var(bits, value).unwrap();
    put(3, fields.profile.into());
    let reduced = fields.reduced_still_picture_header;
    // still_picture, reduced_still_picture_header
    put(1, reduced.into());
    put(1, reduced.into());
    if reduced {
        put(5, fields.level.into());
    } else {
        // no timing info, no initial display delay, one operating point
        put(1, 0);
        put(1, 0);
        put(5, 0);
        put(12, fields.operating_point_idc.into());
        put(5, fields.level.into());
        if fields.level > 7 {
            put(1, fields.high_tier.into());
        }
    }
    // each side of the largest frame in 16 bits, less 1
    put(4, 15);
    put(4, 15);
    put(16, u64::from(fields.max_frame_size.0 - 1));
    put(16, u64::from(fields.max_frame_size.1 - 1));
    if !reduced {
        // frame_id_numbers_present_flag
        put(1, 0);
    }
    // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    put(3, 0);
    if !reduced {
        // the four compound and warp flags, enable_order_hint 0,
        // seq_choose_screen_content_tools 1, seq_choose_integer_mv 1
        put(4, 0);
        put(1, 0);
        put(1, 1);
        put(1, 1);
    }
    // enable_superres, enable_cdef, enable_restoration
    put(3, 0);
    put(1, fields.high_bitdepth.into());
    if fields.profile == 2 && fields.high_bitdepth {
        put(1, fields.twelve_bit.into());
    }
    if fields.profile != 1 {
        put(1, fields.mono_chrome.into());
    }
    // color_description_present_flag, then the description
    put(1, 1);
    for code in fields.colour {
        put(8, code.into());
    }
    put(1, fields.full_range.into());
    if !fields.mono_chrome {
        if fields.profile == 2 && fields.twelve_bit {
            put(1, fields.subsampling.0.into());
            if fields.subsampling.0 {
                put(1, fields.subsampling.1.into());
            }
        }
        let (x, y) = match fields.profile {
            0 => (true, true),
            1 => (false, false),
            _ if fields.twelve_bit => fields.subsampling,
            _ => (true, false),
        };
        if x && y {
            put(2, fields.sample_position.into());
        }
        // separate_uv_delta_q
        put(1, 0);
    }
    // film_grain_params_present, then the trailing bits
    put(1, 0);
    put(1, 1);
    w.byte_align().unwrap();

    obu(SEQUENCE_HEADER, &w.into_inner())
}

/// A metadata OBU of a content light level of 1000 and 400 nits (AV1
/// 5.8.3)
fn light_level() -> ObuBuf {
    obu(METADATA, &[1, 0x03, 0xE8, 0x01, 0x90, 0x80])
}

/// A metadata OBU of an ITU-T T.35 payload that starts with `start`
fn t35(start: &[u8]) -> ObuBuf {
    obu(METADATA, &[&[4][..], start, &[0x01, 0x80]].concat())
}

/// The T.35 start of a Dolby Vision RPU: the country code of the United
/// States, Dolby's provider code and the start of its EMDF container
const RPU_START: [u8; 10] = [0xB5, 0x00, 0x3B, 0x00, 0x00, 0x08, 0x00, 0x37, 0xCD, 0x08];

/// The T.35 start of HDR10+ at application version 1: the country code of
/// the United States, Samsung's provider code and oriented code, the
/// application identifier 4 and its version
const HDR10PLUS_START: [u8; 7] = [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01];

fn unit(obus: &[ObuBuf]) -> TemporalUnitBuf {
    obus.concat()
}

/// The bytes of an IVF file of AV1 with a header of `rate` and `size`, and
/// each of `frames` at its time in steps of that rate
fn ivf(size: (u16, u16), rate: (u32, u32), frames: &[(u64, TemporalUnitBuf)]) -> Vec<u8> {
    let count = frames.len() as u32;
    let mut file = ivf_file_header(b"AV01", size, rate, count).to_vec();
    for (time, unit) in frames {
        file.extend_from_slice(&(unit.len() as u32).to_le_bytes());
        file.extend_from_slice(&time.to_le_bytes());
        file.extend_from_slice(unit);
    }

    file
}

/// The mux of the IVF file `path` into `out.mkv` beside it. The probe read
/// `frame_rate` of the track
fn ivf_job(
    path: PathBuf,
    frame_rate: Option<(u32, u32)>,
    mappings: &[BlockAdditionMapping],
) -> Mux {
    let output = path.with_file_name("out.mkv");

    Mux {
        sources: vec![Source::Ivf(IvfFile {
            path,
            frame_rate,
            mappings: mappings.to_vec(),
        })],
        output,
        webm: false,
        tracks: vec![MuxedTrack {
            source: 0,
            number: 0,
            label: "0".to_owned(),
            uid: 500,
            named: None,
            entry: EntryEdits::default(),
            sync: None,
            alone: false,
            tap: None,
            conversion: None,
        }],
        title: Edit::Keep,
        keep_chapters: true,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// The job of `bytes`, written as `in.ivf` in `dir`, at 23.976 fps
fn job_of(dir: &Path, bytes: &[u8]) -> Mux {
    let path = dir.join("in.ivf");
    std::fs::write(&path, bytes).unwrap();

    ivf_job(path, Some(FILM), &[])
}

/// One block of the output
#[derive(Debug, Clone, PartialEq, Eq)]
struct Written {
    time: Duration,
    bytes: Vec<u8>,
    keyframe: bool,
    /// The BlockDuration, where the block has one
    duration: Option<Duration>,
}

/// Each block of the output
fn blocks(job: &Mux) -> Vec<Written> {
    let mut file = output(job);
    let mut out = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        out.push(Written {
            time: packet.time,
            bytes: packet.frames.iter().collect::<Vec<_>>().concat(),
            keyframe: packet.keyframe,
            duration: packet.duration.filter(|_| packet.keep_duration),
        });
    }

    out
}

/// The output's one entry
fn entry(job: &Mux) -> TrackEntry {
    let file = output(job);
    let [entry] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };

    entry.clone()
}

/// The unsigned `field` of the entry's Video master
fn video_uint(entry: &TrackEntry, field: id::Id) -> Option<u64> {
    let video = children(entry.child(id::VIDEO).unwrap()).unwrap();
    let found = video.iter().find(|child| child.header.id == field)?;

    Some(read_uint(found.data).unwrap())
}

/// The bytes of each block of the output of `frames` at 23.976 fps, one a
/// step
fn blocks_of(dir: &Path, frames: &[TemporalUnitBuf]) -> Vec<Vec<u8>> {
    let timed: Vec<(u64, TemporalUnitBuf)> = (0u64..).zip(frames.iter().cloned()).collect();
    let job = job_of(dir, &ivf(PICTURE, FILM, &timed));
    run(&job).unwrap();

    blocks(&job).into_iter().map(|block| block.bytes).collect()
}

/// mkvmerge's AV1 parser leaves a unit's temporal delimiter, padding and
/// redundant frame headers out of its block, and keeps every other OBU in
/// its order: a sequence header, metadata, a frame header with its tile
/// group, a frame, a tile list (`src/common/av1.cpp:457-487`)
#[test]
fn a_unit_loses_its_temporal_delimiter_its_padding_and_its_redundant_frame_headers() {
    let dir = tempfile::tempdir().unwrap();
    let first = unit(&[
        delimiter(),
        sequence_header(SMALL),
        light_level(),
        obu(PADDING, &[0xAA, 0xBB]),
        frame(SHOWN_KEY),
        obu(REDUNDANT_FRAME_HEADER, &[SHOWN_KEY]),
        obu(TILE_LIST, &[0, 0]),
    ]);
    let second = unit(&[
        delimiter(),
        obu(FRAME_HEADER, &[SHOWN_INTER]),
        obu(PADDING, &[]),
        obu(TILE_GROUP, &[0xCC]),
        obu(REDUNDANT_FRAME_HEADER, &[SHOWN_INTER]),
    ]);

    assert_eq!(
        blocks_of(dir.path(), &[first, second]),
        [
            unit(&[
                sequence_header(SMALL),
                light_level(),
                frame(SHOWN_KEY),
                obu(TILE_LIST, &[0, 0]),
            ]),
            unit(&[obu(FRAME_HEADER, &[SHOWN_INTER]), obu(TILE_GROUP, &[0xCC])]),
        ]
    );
}

/// mkvmerge writes each OBU's size in the fewest bytes of a leb128 (AV1
/// 4.10.5), where the stream may pad it. The last OBU of a unit may have no
/// size field, and keeps none (`src/common/av1.cpp:728-803`)
#[test]
fn each_size_field_takes_the_fewest_bytes() {
    let dir = tempfile::tempdir().unwrap();
    // the frame's 3 bytes, in a leb128 of 3 bytes
    let padded = [
        &[(FRAME << 3) | 0b010, 0x83, 0x80, 0x00][..],
        &[SHOWN_INTER, 1, 2],
    ]
    .concat();
    // a tile group of 200 bytes, in a leb128 of 4 bytes
    let tiles = [0xCC; 200];
    let padded_tiles = [
        &[(TILE_GROUP << 3) | 0b010, 0xC8, 0x81, 0x80, 0x00][..],
        &tiles,
    ]
    .concat();
    let unsized_frame = [(FRAME << 3), SHOWN_INTER, 3, 4];
    let units = [
        unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]),
        unit(&[delimiter(), padded]),
        unit(&[delimiter(), obu(FRAME_HEADER, &[SHOWN_INTER]), padded_tiles]),
        unit(&[delimiter(), light_level(), unsized_frame.to_vec()]),
    ];

    let written = blocks_of(dir.path(), &units);
    // a frame OBU with a size field, then its size of 3 in a byte
    assert_eq!(written[1], [0x32, 0x03, SHOWN_INTER, 1, 2]);
    // a frame header OBU of 1 byte, then a tile group OBU. 200 is
    // 0b1_1001000: 0x48 with the bit of a byte to follow, then 0x01
    let frame_header = [0x1A, 0x01, SHOWN_INTER];
    let tiles_header = [0x22, 0xC8, 0x01];
    assert_eq!(
        written[2],
        [&frame_header[..], &tiles_header, &tiles].concat()
    );
    // a metadata OBU of 6 bytes, then the frame as the unit holds it
    let metadata = [0x2A, 0x06, 1, 0x03, 0xE8, 0x01, 0x90, 0x80];
    assert_eq!(written[3], [&metadata[..], &unsized_frame].concat());
}

/// A decoder drops an OBU with an extension whose temporal or spatial
/// layer the operating point it decodes, the first, leaves out. A sequence
/// header, a temporal delimiter and an OBU without an extension it never
/// drops (AV1 7.5). mkvmerge drops them so (`src/common/av1.cpp:461-473`)
#[test]
fn the_obus_outside_the_first_operating_point_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    // temporal layer 0 and spatial layer 0
    let first_layer = Fields {
        operating_point_idc: 0x101,
        ..SMALL
    };
    // 39 bytes of T.35 metadata, without an extension
    let long_metadata = t35(&[0xB5; 36]);
    let layered = |idc: Fields| {
        let units = [
            unit(&[
                delimiter(),
                sequence_header(idc),
                layered_obu(FRAME, 0, 0, &[SHOWN_KEY, 1]),
                layered_obu(FRAME, 1, 0, &[SHOWN_INTER, 2]),
            ]),
            unit(&[
                delimiter(),
                long_metadata.clone(),
                layered_obu(METADATA, 0, 1, &[1, 0, 0, 0, 0, 0x80]),
                layered_obu(FRAME, 0, 0, &[SHOWN_INTER, 3]),
            ]),
        ];
        blocks_of(dir.path(), &units)
    };

    assert_eq!(
        layered(first_layer),
        [
            unit(&[
                sequence_header(first_layer),
                layered_obu(FRAME, 0, 0, &[SHOWN_KEY, 1]),
            ]),
            unit(&[
                long_metadata.clone(),
                layered_obu(FRAME, 0, 0, &[SHOWN_INTER, 3]),
            ]),
        ]
    );
    // an operating_point_idc of 0 keeps every layer
    assert_eq!(
        layered(SMALL),
        [
            unit(&[
                sequence_header(SMALL),
                layered_obu(FRAME, 0, 0, &[SHOWN_KEY, 1]),
                layered_obu(FRAME, 1, 0, &[SHOWN_INTER, 2]),
            ]),
            unit(&[
                long_metadata,
                layered_obu(METADATA, 0, 1, &[1, 0, 0, 0, 0, 0x80]),
                layered_obu(FRAME, 0, 0, &[SHOWN_INTER, 3]),
            ]),
        ]
    );
}

/// The low 8 bits of `operating_point_idc` name the temporal layers that an
/// operating point takes, and the 4 bits above them its spatial layers. An
/// OBU of a spatial layer the first operating point leaves out is left out,
/// though that operating point takes the temporal layer of the same number
#[test]
fn an_obu_of_a_spatial_layer_outside_the_operating_point_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    // temporal layers 0 and 1, and spatial layer 0
    let two_temporal_layers = Fields {
        operating_point_idc: 0x103,
        ..SMALL
    };
    let first = unit(&[
        delimiter(),
        sequence_header(two_temporal_layers),
        layered_obu(FRAME, 0, 0, &[SHOWN_KEY, 1]),
        layered_obu(FRAME, 0, 1, &[SHOWN_INTER, 2]),
        layered_obu(FRAME, 1, 0, &[SHOWN_INTER, 3]),
    ]);

    assert_eq!(
        blocks_of(dir.path(), &[first]),
        [unit(&[
            sequence_header(two_temporal_layers),
            layered_obu(FRAME, 0, 0, &[SHOWN_KEY, 1]),
            layered_obu(FRAME, 1, 0, &[SHOWN_INTER, 3]),
        ])]
    );
}

/// A key frame's unit without a sequence header gets the one in force in
/// front, the stream's last, as mkvmerge writes it
/// (`src/common/av1.cpp:605-616`). Its size field then takes the fewest
/// bytes too. A unit of another frame gets none
#[test]
fn a_keyframe_without_a_sequence_header_gets_the_one_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let mut later = SMALL;
    later.colour = [1, 1, 1];
    // the later header's size in a leb128 of 2 bytes
    let later_header = sequence_header(later);
    let padded_later = [
        &[later_header[0], later_header[1] | 0x80, 0x00][..],
        &later_header[2..],
    ]
    .concat();
    let units = [
        unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]),
        unit(&[delimiter(), frame(SHOWN_INTER)]),
        unit(&[delimiter(), frame(SHOWN_KEY)]),
        unit(&[delimiter(), padded_later, frame(SHOWN_KEY)]),
        unit(&[delimiter(), frame(SHOWN_INTER)]),
        unit(&[delimiter(), frame(SHOWN_KEY)]),
    ];

    let written = blocks_of(dir.path(), &units);
    assert_eq!(written[1], frame(SHOWN_INTER));
    assert_eq!(
        written[2],
        unit(&[sequence_header(SMALL), frame(SHOWN_KEY)])
    );
    assert_eq!(written[3], unit(&[later_header.clone(), frame(SHOWN_KEY)]));
    assert_eq!(written[5], unit(&[later_header, frame(SHOWN_KEY)]));
}

/// A block is a keyframe where its unit's last frame header is of a key
/// frame, as mkvmerge counts it. A frame header that shows an existing
/// frame is none, and nor is an intra-only frame
/// (`src/common/av1.cpp:345-363`). Each frame of a reduced still picture
/// header is a key frame, and its header says no more (AV1 5.9.2)
#[test]
fn a_keyframe_is_a_unit_whose_last_frame_header_is_of_a_key_frame() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]),
        unit(&[delimiter(), frame(SHOWN_INTER)]),
        // a key frame hidden for later, then a shown inter frame
        unit(&[delimiter(), frame(HIDDEN_KEY), frame(SHOWN_INTER)]),
        // the hidden key frame shown
        unit(&[delimiter(), obu(FRAME_HEADER, &[SHOW_EXISTING | 0x01])]),
        unit(&[delimiter(), frame(SHOWN_INTRA_ONLY)]),
        unit(&[delimiter(), frame(SHOWN_INTER), frame(HIDDEN_KEY)]),
        unit(&[
            delimiter(),
            obu(FRAME_HEADER, &[SHOWN_KEY]),
            obu(TILE_GROUP, &[0]),
        ]),
    ];
    let timed: Vec<(u64, TemporalUnitBuf)> = (0u64..).zip(units).collect();
    let job = job_of(dir.path(), &ivf(PICTURE, FILM, &timed));
    run(&job).unwrap();

    let keyframes: Vec<bool> = blocks(&job).iter().map(|block| block.keyframe).collect();
    assert_eq!(keyframes, [true, false, false, false, false, true, true]);

    // a still picture's frame header begins with what follows
    // `show_frame`. 0x80 would show an existing frame elsewhere
    let still = Fields {
        reduced_still_picture_header: true,
        level: 8,
        ..SMALL
    };
    let units = [
        (0, unit(&[delimiter(), sequence_header(still), frame(0x80)])),
        (1, unit(&[delimiter(), frame(0x80)])),
    ];
    let job = job_of(dir.path(), &ivf(PICTURE, FILM, &units));
    run(&job).unwrap();
    let written = blocks(&job);
    assert!(written.iter().all(|block| block.keyframe));
    assert_eq!(
        written[1].bytes,
        unit(&[sequence_header(still), frame(0x80)])
    );
}

/// A file cut inside a frame, or inside a frame's header, ends the track at
/// the frame before, with a warning (the plan's question 9)
#[test]
fn a_frame_the_files_end_cuts_ends_the_track_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        (
            0,
            unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]),
        ),
        (1, unit(&[delimiter(), frame(SHOWN_INTER)])),
        (2, unit(&[delimiter(), frame(SHOWN_INTER)])),
    ];
    let whole = ivf(PICTURE, FILM, &units);
    // a frame header is 12 bytes, and the last unit 7
    for cut in [1, 7, 7 + 5] {
        let job = job_of(dir.path(), &whole[..whole.len() - cut]);
        let warnings = run(&job).unwrap();
        assert_eq!(
            warnings,
            ["the source ends inside a frame. Its track ends there"],
            "{cut}"
        );
        assert_eq!(blocks(&job).len(), 2, "{cut}");
    }

    let job = job_of(dir.path(), &whole);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(blocks(&job).len(), 3);
}

/// What does not read as an IVF file of AV1 fails by name. So does a file
/// whose first frame holds no sequence header: the track's entry is made
/// of it. A unit with a second temporal delimiter holds two temporal units,
/// where a block holds one (Matroska's AV1 codec mapping). A frame whose
/// time lies before the frame ahead of it fails, as mkvmerge refuses
/// timestamps out of order
#[test]
fn a_file_that_does_not_read_as_ivf_of_av1_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let key = unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]);
    let inter = unit(&[delimiter(), frame(SHOWN_INTER)]);
    let failure = |bytes: &[u8]| match run(&job_of(dir.path(), bytes)) {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    };

    let mut vp9 = ivf(PICTURE, FILM, &[(0, key.clone())]);
    vp9[8..12].copy_from_slice(b"VP90");
    assert_eq!(failure(&vp9), "the file is not AV1 in IVF");
    assert_eq!(
        failure(b"RIFF and more than 32 bytes, which is no IVF"),
        "the file is not IVF"
    );
    assert_eq!(
        failure(&ivf(PICTURE, FILM, &[])),
        "the IVF file holds no whole frame"
    );
    assert_eq!(
        failure(&ivf(PICTURE, FILM, &[(0, inter.clone())])),
        "the IVF file's first frame holds no sequence header"
    );
    let delimited_alone = [(0, key.clone()), (1, delimiter())];
    let message = failure(&ivf(PICTURE, FILM, &delimited_alone));
    assert_eq!(
        message,
        "frame 2 of the IVF file holds no OBU that a block keeps"
    );
    let two_units = [key.clone(), inter.clone()].concat();
    let message = failure(&ivf(PICTURE, FILM, &[(0, two_units)]));
    assert!(message.starts_with("frame 1 of the IVF file holds a temporal delimiter"));
    let back = [(5, key), (4, inter)];
    let message = failure(&ivf(PICTURE, FILM, &back));
    assert!(
        message.starts_with("frame 2 of the IVF file lies at or before"),
        "{message}"
    );
}

/// A frame at the time of the frame ahead of it fails by name, as a frame
/// before it does. The times are compared in nanoseconds, before each is
/// set to its millisecond. So frames 0.4 ms apart go on, though both lie
/// in the millisecond at 0
#[test]
fn a_frame_at_the_time_of_the_frame_ahead_of_it_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let message = timed_failure(dir.path(), FILM, Some(FILM), &[0, 1, 1, 2]);
    assert_eq!(
        message,
        "frame 3 of the IVF file lies at or before the time of the frame ahead of it, and \
         each frame of a track lies later than the frame ahead of it"
    );

    // steps of 0.1 ms
    let close = timed(dir.path(), (10000, 1), Some(FILM), &[0, 4, 423]);
    let millis: Vec<u64> = close.iter().map(|(time, _)| *time).collect();
    assert_eq!(millis, [0, 0, 42]);
}

/// A frame whose time does not fit 64 bits of nanoseconds fails, and the
/// message says so. A step of 2^32 - 1 s puts step 5 past 2^64 ns. Only a
/// header of rate 0 names no frame rate
#[test]
fn a_frame_whose_time_does_not_fit_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let message = timed_failure(dir.path(), (1, u32::MAX), None, &[0, 5]);
    assert_eq!(
        message,
        "the time of frame 2 of the IVF file does not fit 64 bits of nanoseconds"
    );
}

/// The job of key frames at `steps` of a header of `rate`, for a track
/// whose frame rate the probe read as `frame_rate`
fn timed_job(dir: &Path, rate: (u32, u32), frame_rate: Option<(u32, u32)>, steps: &[u64]) -> Mux {
    let key = unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]);
    let frames: Vec<(u64, TemporalUnitBuf)> = steps.iter().map(|&s| (s, key.clone())).collect();
    let path = dir.join("timed.ivf");
    std::fs::write(&path, ivf(PICTURE, rate, &frames)).unwrap();

    ivf_job(path, frame_rate, &[])
}

/// The failure of the job of `timed_job`
fn timed_failure(
    dir: &Path,
    rate: (u32, u32),
    frame_rate: Option<(u32, u32)>,
    steps: &[u64],
) -> String {
    match run(&timed_job(dir, rate, frame_rate, steps)) {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

/// The times of `steps` of a header of `rate`, for a track whose frame
/// rate the probe read as `frame_rate`: each block's time, and its
/// BlockDuration where it has one. Each frame is a key frame
fn timed(
    dir: &Path,
    rate: (u32, u32),
    frame_rate: Option<(u32, u32)>,
    steps: &[u64],
) -> Vec<(u64, Option<u64>)> {
    let job = timed_job(dir, rate, frame_rate, steps);
    run(&job).unwrap();
    let millis = |time: Duration| u64::try_from(time.as_millis()).unwrap();

    (blocks(&job).into_iter())
        .map(|block| (millis(block.time), block.duration.map(millis)))
        .collect()
}

/// A frame's time counts the steps of the header's rate, from 0 (IVF's
/// frame header). Where the header names the track's frame rate, a step
/// lasts whole nanoseconds, as mkvmerge numbers such a file's frames: frame
/// 12 of 23.976 fps lies at 500.499996 ms, and so in the 500th. The output
/// counts in milliseconds, each time at its nearest (mkvmerge writes a
/// track of pictures so). The track's DefaultDuration is one frame of its
/// rate, cut to a nanosecond
#[test]
fn a_frame_lies_at_its_steps_of_the_headers_rate() {
    let dir = tempfile::tempdir().unwrap();
    let film: Vec<u64> = (0..14).collect();
    let written = timed(dir.path(), FILM, Some(FILM), &film);
    let millis: Vec<u64> = written.iter().map(|(time, _)| *time).collect();
    assert_eq!(
        millis,
        [
            0, 42, 83, 125, 167, 209, 250, 292, 334, 375, 417, 459, 500, 542
        ]
    );
    assert!(written.iter().all(|(_, duration)| duration.is_none()));
    let job = ivf_job(dir.path().join("timed.ivf"), Some(FILM), &[]);
    let lasts = entry(&job).default_duration();
    assert_eq!(lasts, Some(Duration::from_nanos(FILM_FRAME_NANOS)));
    // the Segment ends with the last frame: 542 ms and a frame
    let ends = output(&job).info().duration.unwrap();
    assert_eq!(ends, Duration::from_millis(584));
    // the second frame of two lies at its millisecond, 42, and so ends
    // at 83.708 ms. mkvmerge counts so (`src/merge/cluster_helper.cpp:521`)
    timed(dir.path(), FILM, Some(FILM), &[0, 1]);
    let ends = output(&job).info().duration.unwrap();
    assert_eq!(ends, Duration::from_millis(84));

    // a header that counts milliseconds holds the frames' own milliseconds,
    // 41 and 42 apart, and each lasts one frame of 23.976 fps
    let in_millis = timed(dir.path(), (1000, 1), Some(FILM), &[0, 42, 83, 125, 167]);
    assert_eq!(
        in_millis,
        [(0, None), (42, None), (83, None), (125, None), (167, None)]
    );
    let lasts = entry(&job).default_duration();
    assert_eq!(lasts, Some(Duration::from_nanos(FILM_FRAME_NANOS)));

    // a time base of 1/24000 s, whose steps are counted exactly: frame 12
    // of 23.976 fps is tick 12012, at 500.5 ms
    let film_ticks: Vec<u64> = (0..13).map(|frame| frame * 1001).collect();
    let in_ticks = timed(dir.path(), (24000, 1), Some(FILM), &film_ticks);
    assert_eq!(in_ticks[12], (501, None));

    // a time base of 1/90000 s, whose steps are counted exactly: 3754 steps
    // are 41.711 ms, and 7507 are 83.411 ms
    let ticks = timed(dir.path(), (90000, 1), Some(FILM), &[0, 3754, 7507]);
    assert_eq!(ticks, [(0, None), (42, None), (83, None)]);
}

/// The first frame lies where the file has it, and is not moved to 0. A
/// step without a frame makes the frame before it last two frames, which
/// its BlockDuration states (83.4 ms in whole milliseconds). Frames on no
/// rate last until the next frame, where that lies a millisecond or more
/// from a whole number of frames
#[test]
fn a_frame_lasts_until_the_next_frame_where_that_is_no_one_frame_on() {
    let dir = tempfile::tempdir().unwrap();
    // step 5 lies at 208.541665 ms
    let late = timed(dir.path(), FILM, Some(FILM), &[5, 6, 7]);
    assert_eq!(late, [(209, None), (250, None), (292, None)]);

    let empty_step = timed(dir.path(), FILM, Some(FILM), &[0, 1, 3, 4]);
    assert_eq!(
        empty_step,
        [(0, None), (42, Some(83)), (125, None), (167, None)]
    );

    // 45, 36 and 42.5 ms apart. 42.5 ms lies 0.79 ms from a frame of
    // 41.708 ms
    let uneven = timed(dir.path(), (2000, 1), Some(FILM), &[0, 90, 162, 247]);
    assert_eq!(
        uneven,
        [(0, Some(45)), (45, Some(36)), (81, None), (124, None)]
    );
    // 0.6 ms apart, a millisecond in the output's ticks
    let close = timed(dir.path(), (10000, 1), Some(FILM), &[0, 6, 423]);
    assert_eq!(close[0], (0, Some(1)));
}

/// Without a frame rate from the probe, a frame lasts a step of the header,
/// where that lasts a millisecond or more, as mkvmerge reads an IVF file
/// (`src/input/r_ivf.cpp:81-83`). A header that names no rate fails, by
/// the words of today's route
#[test]
fn without_a_frame_rate_a_frame_lasts_a_step_of_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let key = unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]);
    let lasting = |rate: (u32, u32)| {
        let path = dir.path().join("in.ivf");
        std::fs::write(&path, ivf(PICTURE, rate, &[(0, key.clone())])).unwrap();
        let job = ivf_job(path, None, &[]);
        run(&job).map(|_| entry(&job).default_duration())
    };

    assert_eq!(lasting((25, 1)).unwrap(), Some(Duration::from_millis(40)));
    assert_eq!(lasting((1000, 1)).unwrap(), Some(Duration::from_millis(1)));
    assert_eq!(lasting((90000, 1)).unwrap(), None);
    let Err(MuxError::Failed(reason)) = lasting((0, 1)) else {
        panic!("a header of no rate");
    };
    assert_eq!(reason, "the IVF file's header names no frame rate");
}

/// A header that names the probe's frame rate puts the frames a step
/// apart, and such frames go on. The job fails by name where the first 16
/// frames, or every frame of a shorter file, lie the same count of steps
/// apart, 2 or more. Such a header names a multiple of the frames' rate. A
/// DefaultDuration of one step of it would last a fraction of a frame. A
/// file with a gap among its first frames goes on. So does a file whose
/// header names another rate than the probe's, one without a frame rate
/// from the probe, and a file of one frame
#[test]
fn a_header_that_names_a_multiple_of_the_frames_rate_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let doubled = (48000, 1001);
    let every_other: Vec<u64> = (0..20).map(|frame| frame * 2).collect();
    assert_eq!(
        timed_failure(dir.path(), doubled, Some(doubled), &every_other),
        "the IVF file's header names a frame rate of 48000/1001, and its frames lie 2 steps \
         of that rate apart"
    );
    // 16 frames 2 steps apart, then a frame a step on
    let sixteen_then_one = [&every_other[..16], &[31]].concat();
    let message = timed_failure(dir.path(), doubled, Some(doubled), &sixteen_then_one);
    assert!(
        message.ends_with("lie 2 steps of that rate apart"),
        "{message}"
    );
    // 25 fps under a header of 75 steps a second
    assert_eq!(
        timed_failure(dir.path(), (75, 1), Some((75, 1)), &[0, 3, 6]),
        "the IVF file's header names a frame rate of 75/1, and its frames lie 3 steps of \
         that rate apart"
    );

    let goes_on = |rate, frame_rate, steps: &[u64]| {
        let job = timed_job(dir.path(), rate, frame_rate, steps);
        run(&job).map(|_| ()).map_err(|error| format!("{error:?}"))
    };
    let film: Vec<u64> = (0..20).collect();
    assert_eq!(goes_on(FILM, Some(FILM), &film), Ok(()));
    // 15 frames 2 steps apart, then a frame a step on
    let fifteen_then_one = [&every_other[..15], &[29]].concat();
    assert_eq!(goes_on(doubled, Some(doubled), &fifteen_then_one), Ok(()));
    assert_eq!(goes_on(doubled, Some(doubled), &[0, 2, 4, 6, 7]), Ok(()));
    // 25 fps in milliseconds
    let pal_millis: Vec<u64> = (0..20).map(|frame| frame * 40).collect();
    assert_eq!(goes_on((1000, 1), Some((25, 1)), &pal_millis), Ok(()));
    assert_eq!(goes_on(doubled, None, &every_other), Ok(()));
    assert_eq!(goes_on(doubled, Some(doubled), &[4]), Ok(()));
}

/// The av1C of AV1-ISOBMFF 2.3.3: its marker and version, then the
/// sequence header's `seq_profile`, `seq_level_idx[0]`, `seq_tier[0]`,
/// `high_bitdepth`, `twelve_bit`, `mono_chrome`, `subsampling_x`,
/// `subsampling_y` and `chroma_sample_position`, then a byte of no
/// presentation delay. Its config OBUs are the sequence header and the
/// metadata ahead of the first frame, each as the stream holds them, as
/// mkvmerge makes the av1C (`src/common/av1.cpp:506-513, 553-597`). The
/// RPU and the HDR10+ among them go, as the pass of today's route takes
/// them out
#[test]
fn the_av1c_holds_the_sequence_headers_fields_and_the_metadata_ahead_of_the_first_frame() {
    let dir = tempfile::tempdir().unwrap();
    // the header's size in a leb128 of 2 bytes
    let header = sequence_header(UHD_PQ);
    let padded_header = [&[header[0], header[1] | 0x80, 0x00][..], &header[2..]].concat();
    let first = unit(&[
        delimiter(),
        padded_header.clone(),
        light_level(),
        t35(&HDR10PLUS_START),
        t35(&RPU_START),
        t35(&[0xB5, 0x00, 0x31]),
        frame(SHOWN_KEY),
        light_level(),
    ]);
    let job = job_of(dir.path(), &ivf(PICTURE, FILM, &[(0, first)]));
    run(&job).unwrap();

    // profile 0 and level 13: 000 01101. The high tier, 10 bits, 4:2:0 and
    // top-left chroma: 1 1 0 0 1 1 10
    let fields = [0x81, 0x0D, 0b1100_1110, 0x00];
    let config = [padded_header, light_level(), t35(&[0xB5, 0x00, 0x31])].concat();
    let expected = [&fields[..], &config].concat();
    assert_eq!(entry(&job).codec_private(), Some(&expected[..]));

    let av1c_fields = |fields: Fields| {
        let first = unit(&[delimiter(), sequence_header(fields), frame(SHOWN_KEY)]);
        let job = job_of(dir.path(), &ivf(PICTURE, FILM, &[(0, first)]));
        run(&job).unwrap();
        entry(&job).codec_private().unwrap()[..4].to_vec()
    };
    // profile 1 is 4:4:4, at level 4.0 of the main tier, 8 bits
    let high = Fields {
        profile: 1,
        level: 8,
        high_tier: false,
        high_bitdepth: false,
        ..UHD_PQ
    };
    assert_eq!(av1c_fields(high), [0x81, 0x28, 0x00, 0x00]);
    // profile 2 at 12 bits, 4:2:2: 0 1 1 0 1 0 00
    let professional = Fields {
        profile: 2,
        level: 5,
        twelve_bit: true,
        subsampling: (true, false),
        ..UHD_PQ
    };
    assert_eq!(av1c_fields(professional), [0x81, 0x45, 0x68, 0x00]);
    // a stream without chroma counts as 4:2:0 of an unknown siting
    let mono = Fields {
        level: 4,
        high_bitdepth: false,
        mono_chrome: true,
        ..UHD_PQ
    };
    assert_eq!(av1c_fields(mono), [0x81, 0x04, 0x1C, 0x00]);
}

/// The entry today's route writes of an IVF file: track 1 of type video,
/// `V_AV1`, the language `und` in both forms, the DefaultDuration of the
/// track's frame rate, and the header's picture
/// (`src/input/r_ivf.cpp:79-84`). The display is the picture's size, not
/// the sequence header's largest frame. A header of no size has the largest
/// frame for its picture and its display. The plan's mappings come last,
/// and the plan gives the UID
#[test]
fn the_entry_is_the_one_todays_route_writes() {
    let dir = tempfile::tempdir().unwrap();
    let first = unit(&[delimiter(), sequence_header(UHD_PQ), frame(SHOWN_KEY)]);
    let record = BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: u64::from(u32::from_be_bytes(*b"dvvC")),
        extra_data: [&[1, 0, 0x14, 0x35, 0x10][..], &[0; 19]].concat(),
    };
    let path = dir.path().join("in.ivf");
    std::fs::write(&path, ivf((1920, 1080), FILM, &[(0, first.clone())])).unwrap();
    let job = ivf_job(path.clone(), Some(FILM), std::slice::from_ref(&record));
    run(&job).unwrap();

    let written = entry(&job);
    assert_eq!(written.uid(), Some(500));
    assert_eq!(written.number(), Some(1));
    assert_eq!(written.child(id::TRACK_TYPE), Some(&[1][..]));
    assert_eq!(written.child(id::CODEC_ID), Some(&b"V_AV1"[..]));
    assert_eq!(written.child(id::LANGUAGE), Some(&b"und"[..]));
    assert_eq!(written.child(id::LANGUAGE_BCP47), Some(&b"und"[..]));
    let lasts = Duration::from_nanos(FILM_FRAME_NANOS);
    assert_eq!(written.default_duration(), Some(lasts));
    let picture = [
        id::PIXEL_WIDTH,
        id::PIXEL_HEIGHT,
        id::DISPLAY_WIDTH,
        id::DISPLAY_HEIGHT,
    ];
    let sides = picture.map(|field| video_uint(&written, field));
    assert_eq!(sides, [1920, 1080, 1920, 1080].map(Some));
    let mapping = children(written.child(id::BLOCK_ADDITION_MAPPING).unwrap()).unwrap();
    let field = |field: id::Id| mapping.iter().find(|child| child.header.id == field);
    let id_type = field(id::BLOCK_ADD_ID_TYPE).map(|f| read_uint(f.data).unwrap());
    assert_eq!(id_type, Some(record.id_type));
    let extra_data = field(id::BLOCK_ADD_ID_EXTRA_DATA).map(|f| f.data);
    assert_eq!(extra_data, Some(&record.extra_data[..]));

    std::fs::write(&path, ivf((0, 0), FILM, &[(0, first)])).unwrap();
    run(&job).unwrap();
    let sides = picture.map(|field| video_uint(&entry(&job), field));
    assert_eq!(sides, [3840, 2160, 3840, 2160].map(Some));
}

/// The frames of `file`, as the bundle's ffmpeg decodes them with
/// libdav1d: the MD5 of each picture, in the order shown
fn decoded_pictures(file: &Path) -> Vec<String> {
    let file = file.to_str().expect("a temporary path is UTF-8");
    let args = [
        "-v", "error", "-c:v", "libdav1d", "-i", file, "-f", "framemd5", "-",
    ];
    let (written, _) = run_tool(&testing::ffmpeg(), &args);

    (written.lines())
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.rsplit(',').next().unwrap().trim().to_owned())
        .collect()
}

/// A stream libsvtav1 encodes comes through whole: the output decodes to
/// the IVF file's pictures in the same order. Each block lies at its
/// frame's time to the millisecond, the 23.976 fps libsvtav1 counts. The
/// encode has a GOP of 24 frames (`-g 24`), so the blocks of frames 0 and
/// 24 are its keyframes
#[test]
fn a_libsvtav1_stream_comes_through_whole_at_its_frames_times() {
    let dir = tempfile::tempdir().unwrap();
    let ivf = plain_av1_ivf(&testing::ffmpeg(), dir.path());
    let job = ivf_job(ivf.clone(), Some(FILM), &[]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let pictures = decoded_pictures(&ivf);
    assert_eq!(pictures.len(), AV1_PATTERN_FRAMES);
    assert_eq!(decoded_pictures(&job.output), pictures);

    let mut reader = IvfReader::new(std::fs::File::open(&ivf).unwrap()).unwrap();
    let mut steps = Vec::new();
    while let Some(frame) = reader.next_frame().unwrap() {
        steps.push(frame.time);
    }
    let written = blocks(&job);
    assert_eq!(written.len(), steps.len());
    for (n, (block, step)) in written.iter().zip(&steps).enumerate() {
        let millis = (step * FILM_FRAME_NANOS + 500_000) / 1_000_000;
        assert_eq!(block.time, Duration::from_millis(millis), "frame {n}");
        assert_eq!(block.keyframe, n % 24 == 0, "frame {n}");
    }
}
