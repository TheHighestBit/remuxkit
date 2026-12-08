//! An IVF file of AV1, written by the muxer: each frame of the file a
//! block, as mkvmerge's AV1 parser makes it, and a file that does not read
//! whole. The OBUs follow the AV1 bitstream specification. The fixtures
//! here serve the other tests of IVF files too

use std::path::{Path, PathBuf};
use std::time::Duration;

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use muxkit::ebml::{children, read_uint};
use muxkit::{BlockAdditionMapping, EntryEdits, TrackEntry, id};

use super::tests::{output, run};
use super::{IvfFile, Mux, MuxError, MuxedChapters, MuxedTrack, Source};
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
pub(super) const SHOWN_KEY: u8 = 0b0001_0000;

/// A shown inter frame: `frame_type` 1
const SHOWN_INTER: u8 = 0b0011_0000;

/// A hidden key frame: `frame_type` 0, `show_frame` 0
const HIDDEN_KEY: u8 = 0b0000_0000;

/// A shown intra-only frame: `frame_type` 2
const SHOWN_INTRA_ONLY: u8 = 0b0101_0000;

/// `show_existing_frame` 1
const SHOW_EXISTING: u8 = 0b1000_0000;

/// 23.976 fps
pub(super) const FILM: (u32, u32) = (24000, 1001);

/// One frame of 23.976 fps lasts 1001/24000 s, cut to a nanosecond
pub(super) const FILM_FRAME_NANOS: u64 = 41_708_333;

/// The size of the IVF files' pictures
pub(super) const PICTURE: (u16, u16) = (640, 360);

/// The fields of a sequence header a test sets (AV1 5.5)
#[derive(Debug, Clone, Copy)]
pub(super) struct Fields {
    pub(super) profile: u8,
    pub(super) reduced_still_picture_header: bool,
    pub(super) operating_point_idc: u16,
    pub(super) level: u8,
    pub(super) high_tier: bool,
    pub(super) max_frame_size: (u32, u32),
    pub(super) high_bitdepth: bool,
    pub(super) twelve_bit: bool,
    pub(super) mono_chrome: bool,
    pub(super) colour: [u8; 3],
    pub(super) full_range: bool,
    /// Stated by a 12-bit stream of profile 2 alone
    pub(super) subsampling: (bool, bool),
    pub(super) sample_position: u8,
}

/// A UHD stream of profile 0 at level 5.1 of the high tier, 10-bit 4:2:0 in
/// BT.2020 and PQ, with top-left chroma
pub(super) const UHD_PQ: Fields = Fields {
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
pub(super) const SMALL: Fields = Fields {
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

pub(super) fn delimiter() -> ObuBuf {
    obu(TEMPORAL_DELIMITER, &[])
}

/// A frame OBU whose header starts with `first`
pub(super) fn frame(first: u8) -> ObuBuf {
    obu(FRAME, &[first, 0xAA, 0xBB])
}

/// The sequence header OBU of `fields`
pub(super) fn sequence_header(fields: Fields) -> ObuBuf {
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
pub(super) fn light_level() -> ObuBuf {
    obu(METADATA, &[1, 0x03, 0xE8, 0x01, 0x90, 0x80])
}

/// A metadata OBU of an ITU-T T.35 payload that starts with `start`
pub(super) fn t35(start: &[u8]) -> ObuBuf {
    obu(METADATA, &[&[4][..], start, &[0x01, 0x80]].concat())
}

/// The T.35 start of a Dolby Vision RPU: the country code of the United
/// States, Dolby's provider code and the start of its EMDF container
pub(super) const RPU_START: [u8; 10] = [0xB5, 0x00, 0x3B, 0x00, 0x00, 0x08, 0x00, 0x37, 0xCD, 0x08];

/// The T.35 start of HDR10+ at application version 1: the country code of
/// the United States, Samsung's provider code and oriented code, the
/// application identifier 4 and its version
pub(super) const HDR10PLUS_START: [u8; 7] = [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01];

pub(super) fn unit(obus: &[ObuBuf]) -> TemporalUnitBuf {
    obus.concat()
}

/// The bytes of an IVF file of AV1 with a header of `rate` and `size`, and
/// each of `frames` at its time in steps of that rate
pub(super) fn ivf(
    size: (u16, u16),
    rate: (u32, u32),
    frames: &[(u64, TemporalUnitBuf)],
) -> Vec<u8> {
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
pub(super) fn ivf_job(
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
            times: None,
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
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// The job of `bytes`, written as `in.ivf` in `dir`, at 23.976 fps
pub(super) fn job_of(dir: &Path, bytes: &[u8]) -> Mux {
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
pub(super) fn entry(job: &Mux) -> TrackEntry {
    let file = output(job);
    let [entry] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };

    entry.clone()
}

/// The unsigned `field` of the entry's Video master
pub(super) fn video_uint(entry: &TrackEntry, field: id::Id) -> Option<u64> {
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

/// The job of key frames at `steps` of a header of `rate`, for a track
/// whose frame rate the probe read as `frame_rate`
pub(super) fn timed_job(
    dir: &Path,
    rate: (u32, u32),
    frame_rate: Option<(u32, u32)>,
    steps: &[u64],
) -> Mux {
    let key = unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]);
    let frames: Vec<(u64, TemporalUnitBuf)> = steps.iter().map(|&s| (s, key.clone())).collect();
    let path = dir.join("timed.ivf");
    std::fs::write(&path, ivf(PICTURE, rate, &frames)).unwrap();

    ivf_job(path, frame_rate, &[])
}

/// The failure of the job of `timed_job`
pub(super) fn timed_failure(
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
pub(super) fn timed(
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
