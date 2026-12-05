//! The av1C and the entry of an IVF file of AV1, written by the muxer: the
//! av1C of AV1-ISOBMFF 2.3.3 and the entry today's route writes

use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::{BlockAdditionMapping, id};

use super::ivf_source_tests::{
    FILM, FILM_FRAME_NANOS, Fields, HDR10PLUS_START, PICTURE, RPU_START, SHOWN_KEY, UHD_PQ,
    delimiter, entry, frame, ivf, ivf_job, job_of, light_level, sequence_header, t35, unit,
    video_uint,
};
use super::tests::run;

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
