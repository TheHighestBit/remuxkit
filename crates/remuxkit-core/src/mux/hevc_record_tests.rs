//! The entry of a bare HEVC stream's track, written by the muxer: its
//! HEVCDecoderConfigurationRecord (ISO/IEC 14496-15, 8.3.3.1.2), worked out
//! by hand field by field from the SPS it was read from, its picture's size
//! and display size, its DefaultDuration, and the Dolby Vision mappings
//! that mkvmerge writes beside a record of profile 7

use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::{BlockAdditionMapping, TrackEntry, id};

use super::hevc_access_units_tests::{bare_hevc_job, sets, sps_at_25};
use super::hevc_syntax_tests::{
    Bits, I_SLICE, IDR_N_LP, P_SLICE, PPS_NUT, PREFIX_SEI_NUT, Sps, TRAIL_R, header, pps, sei,
    slice, vps,
};
use super::tests::{annex_b, blocks, output, run, video_field};
use super::{Mux, MuxError, Source};
use crate::dovi::{HVCE, NalBuf};
use crate::testing::rpu_nal;

/// The SPS of the tests of the record: tier 1, profile 2 of compatibility
/// flags 1 and 2, progressive and frame-only, level 153, three sub-layers
/// without nesting, 4:2:0 of 10 bits of luma and 9 of chroma, 1920 by 1080
/// coded as 1920 by 1088, a sample aspect ratio of 4:3, and 24000/1001
/// frames a second
fn picked_sps() -> Sps {
    Sps {
        tier: true,
        compatibility: 0x6000_0000,
        level: 153,
        max_sub_layers_minus1: 2,
        nesting: false,
        bit_depth_luma_minus8: 2,
        bit_depth_chroma_minus8: 1,
        aspect_ratio: Some((14, (0, 0))),
        ..Sps::default()
    }
}

/// The mux of `units` written in a temporary directory, whose Dolby Vision
/// records are `records`, and what its run gives. The directory goes with
/// the returned guard
fn mux_of(
    units: &[NalBuf],
    records: &[(u8, &BlockAdditionMapping)],
) -> (tempfile::TempDir, Mux, Result<Vec<String>, MuxError>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.hevc");
    std::fs::write(&path, annex_b(units)).unwrap();
    let mut job = bare_hevc_job(path, 1 << 30);
    if let Source::BareHevc(stream) = &mut job.sources[0] {
        let records = records
            .iter()
            .map(|(profile, record)| (*profile, (*record).clone()));
        stream.dolby_vision_records = records.collect();
    }
    let ran = run(&job);

    (dir, job, ran)
}

/// The mux of `units` written in a temporary directory, without Dolby
/// Vision records, run. The directory goes with the returned guard
fn muxed(units: &[NalBuf]) -> (tempfile::TempDir, Mux) {
    let (dir, job, ran) = mux_of(units, &[]);
    ran.unwrap();

    (dir, job)
}

/// The output's one entry
fn entry(job: &Mux) -> TrackEntry {
    let file = output(job);
    let [entry] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };

    entry.clone()
}

/// The arrays of a record from its 23rd byte on: each array's first byte,
/// and its units
fn arrays(record: &[u8]) -> Vec<(u8, Vec<Vec<u8>>)> {
    let mut at = 23;
    let mut out = Vec::new();
    for _ in 0..record[22] {
        let kind = record[at];
        let count = u16::from_be_bytes([record[at + 1], record[at + 2]]);
        at += 3;
        let mut units = Vec::new();
        for _ in 0..count {
            let length = usize::from(u16::from_be_bytes([record[at], record[at + 1]]));
            units.push(record[at + 2..at + 2 + length].to_vec());
            at += 2 + length;
        }
        out.push((kind, units));
    }
    assert_eq!(at, record.len(), "the record ends with its arrays");

    out
}

/// A stream of an IDR picture and a P picture, ahead of which go `ahead`
fn two_pictures(ahead: Vec<NalBuf>) -> Vec<NalBuf> {
    let pictures = vec![
        slice(IDR_N_LP, I_SLICE, 0, 0),
        slice(TRAIL_R, P_SLICE, 1, 1),
    ];

    [ahead, pictures].concat()
}

/// The record's fields ahead of its arrays: its version, the SPS's general
/// profile as it lies in the profile_tier_level, then reserved bits of 1
/// around min_spatial_segmentation_idc and parallelismType of 0, the
/// chroma format, the bit depths less 8, an avgFrameRate of 0, a
/// constantFrameRate of 0, the SPS's sub-layers and nesting flag, and
/// lengths of four bytes. The arrays hold the VPS, the SPS and the PPS as
/// the stream has them, each array complete
#[test]
fn the_record_takes_its_fields_from_the_sps_and_its_sets_as_the_stream_has_them() {
    let sps = picked_sps().nal();
    let (vps, pps) = (vps(), pps(0, 0, false, 0));

    let (_dir, job) = muxed(&two_pictures(vec![vps.clone(), sps.clone(), pps.clone()]));

    let entry = entry(&job);
    let record = entry.codec_private().unwrap();
    let head = [
        1,
        // profile space 0, tier 1, profile 2
        0b0010_0010,
        0x60,
        0,
        0,
        0,
        // the progressive and the frame-only flags, of four ahead of 44
        // bits of 0
        0b1001_0000,
        0,
        0,
        0,
        0,
        0,
        153,
        0xF0,
        0x00,
        0xFC,
        0xFC | 1,
        0xF8 | 2,
        0xF8 | 1,
        0,
        0,
        // a constantFrameRate of 0, three sub-layers, no nesting, and 4 - 1:
        // 00, 011, 0, 11
        0b0001_1011,
        3,
    ];
    assert_eq!(record[..23], head);
    assert_eq!(
        arrays(record),
        [
            (0x80 | 32, vec![vps]),
            (0x80 | 33, vec![sps]),
            (0x80 | 34, vec![pps]),
        ]
    );
}

/// Each id's latest VPS, SPS and PPS of the first run go into the record,
/// in the order the ids came in. The messages of user data unregistered of
/// the units ahead of the second keyframe's first slice go into one prefix
/// SEI after them: the first of each UUID, in the order of the UUIDs, each
/// of type 5 and its size, then the bit that ends the SEI. A message of a
/// later run does not
#[test]
fn the_record_holds_the_first_runs_sets_and_its_user_data_by_uuid() {
    let written = sets();
    let [vps, sps, _] = &written[..] else {
        unreachable!()
    };
    let second_pps = pps(3, 0, true, 0);
    // PPS 0 again, with fields after those of the slices' heads changed
    let mut newer = Bits::new();
    newer
        .ue(0)
        .ue(0)
        .bit(false)
        .bit(false)
        .bits(3, 0)
        .bit(false)
        .bit(true);
    let newer_first_pps = newer.unit(header(PPS_NUT, 0));
    let user_data = |uuid: u8, data: &[u8]| [&[uuid; 16][..], data].concat();
    let later = user_data(0xBB, &[9, 9]);
    let units = [
        sets(),
        vec![
            second_pps.clone(),
            sei(PREFIX_SEI_NUT, &[(5, &user_data(0xBB, &[1, 2, 3]))]),
            sei(PREFIX_SEI_NUT, &[(4, &[0xB5, 0x00, 0x3C]), (5, &later)]),
        ],
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![newer_first_pps.clone()],
        vec![slice(TRAIL_R, P_SLICE, 1, 1)],
        vec![sei(PREFIX_SEI_NUT, &[(5, &user_data(0xAA, &[4, 5]))])],
        vec![slice(IDR_N_LP, I_SLICE, 0, 2)],
        vec![sei(PREFIX_SEI_NUT, &[(5, &user_data(0x11, &[6]))])],
        vec![slice(TRAIL_R, P_SLICE, 1, 3)],
    ];

    let (_dir, job) = muxed(&units.concat());

    let entry = entry(&job);
    let record = entry.codec_private().unwrap();
    let messages = [
        &header(PREFIX_SEI_NUT, 0)[..],
        &[5, 18],
        &user_data(0xAA, &[4, 5]),
        &[5, 19],
        &user_data(0xBB, &[1, 2, 3]),
        &[0x80],
    ]
    .concat();
    assert_eq!(
        arrays(record),
        [
            (0x80 | 32, vec![vps.clone()]),
            (0x80 | 33, vec![sps.clone()]),
            (0x80 | 34, vec![newer_first_pps, second_pps]),
            (0x80 | 39, vec![messages]),
        ]
    );
}

/// The entry of a stream: its CodecID, the language "und" in both forms,
/// lacing off, a frame of a tick of the SPS's timing, the picture inside
/// the conformance window, and its display size by the sample aspect
/// ratio: a ratio of 1 or more widens the picture, one below makes it
/// taller, each to the nearest pixel
#[test]
fn the_entry_takes_its_size_display_size_and_frame_from_the_sps() {
    let entry_of = |sps: Sps| {
        let units = two_pictures(vec![vps(), sps.nal(), pps(0, 0, false, 0)]);
        let (_dir, job) = muxed(&units);
        entry(&job)
    };

    let entry = entry_of(picked_sps());
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_MPEGH/ISO/HEVC"[..]));
    assert_eq!(entry.child(id::LANGUAGE), Some(&b"und"[..]));
    assert_eq!(entry.child(id::LANGUAGE_BCP47), Some(&b"und"[..]));
    let number = |field| entry.child(field).map(|data| read_uint(data).unwrap());
    assert_eq!(number(id::FLAG_LACING), Some(0));
    assert_eq!(number(id::TRACK_TYPE), Some(1));
    assert_eq!(entry.uid(), Some(700));
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(41_708_333))
    );
    let sizes = |entry: &TrackEntry| {
        [
            id::PIXEL_WIDTH,
            id::PIXEL_HEIGHT,
            id::DISPLAY_WIDTH,
            id::DISPLAY_HEIGHT,
        ]
        .map(|field| video_field(entry, field))
    };
    // 1920 × 4/3
    assert_eq!(
        sizes(&entry),
        [Some(1920), Some(1080), Some(2560), Some(1080)]
    );
    // 1080 × 11/10 is 1188, and 1080 × 33/40 is 891
    let ten_to_eleven = Sps {
        aspect_ratio: Some((3, (0, 0))),
        ..picked_sps()
    };
    assert_eq!(
        sizes(&entry_of(ten_to_eleven)),
        [Some(1920), Some(1080), Some(1920), Some(1188)]
    );
    let extended = Sps {
        aspect_ratio: Some((255, (33, 40))),
        ..picked_sps()
    };
    assert_eq!(
        sizes(&entry_of(extended))[3],
        Some(1309),
        "1080 × 40/33, 1309.09 to the nearest"
    );
    // 1920 × 12/11 is 2094.55
    let twelve_to_eleven = Sps {
        aspect_ratio: Some((2, (0, 0))),
        ..picked_sps()
    };
    assert_eq!(sizes(&entry_of(twelve_to_eleven))[2], Some(2095));
    let unstated = Sps {
        aspect_ratio: None,
        ..picked_sps()
    };
    assert_eq!(
        sizes(&entry_of(unstated)),
        [Some(1920), Some(1080), Some(1920), Some(1080)]
    );
}

/// An SPS without timing gives frames of 40 ms, as mkvmerge times them
#[test]
fn a_stream_whose_sps_states_no_timing_has_frames_of_40_ms() {
    let untimed = Sps {
        timing: None,
        ..Sps::default()
    };
    let units = two_pictures(vec![vps(), untimed.nal(), pps(0, 0, false, 0)]);

    let (_dir, job) = muxed(&units);

    let entry = entry(&job);
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
    let mut file = output(&job);
    let mut times = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        times.push(packet.time);
    }
    assert_eq!(times, [Duration::ZERO, Duration::from_millis(40)]);
}

/// The unit of a Dolby Vision enhancement layer's `nal`, behind a header of
/// type 63
fn in_layer(nal: &[u8]) -> NalBuf {
    [&header(63, 0)[..], nal].concat()
}

/// Each BlockAdditionMapping of `entry`: its BlockAddIDType, its
/// BlockAddIDName and its BlockAddIDExtraData
fn mappings(entry: &TrackEntry) -> Vec<(u64, Option<String>, Vec<u8>)> {
    let fields = children(entry.data()).unwrap();
    let of_mappings = fields
        .iter()
        .filter(|child| child.header.id == id::BLOCK_ADDITION_MAPPING);

    of_mappings
        .map(|mapping| {
            let fields = children(mapping.data).unwrap();
            let field = |of| fields.iter().find(|f| f.header.id == of).map(|f| f.data);
            (
                read_uint(field(id::BLOCK_ADD_ID_TYPE).unwrap()).unwrap(),
                field(id::BLOCK_ADD_ID_NAME).map(|name| String::from_utf8(name.to_vec()).unwrap()),
                field(id::BLOCK_ADD_ID_EXTRA_DATA)
                    .unwrap_or_default()
                    .to_vec(),
            )
        })
        .collect()
}

/// `mapping` as `mappings` reads it back
fn read_back(mapping: &BlockAdditionMapping) -> (u64, Option<String>, Vec<u8>) {
    (
        mapping.id_type,
        mapping.name.clone(),
        mapping.extra_data.clone(),
    )
}

/// A made-up Dolby Vision record of `profile`, which its third byte holds
fn record_of(profile: u8) -> BlockAdditionMapping {
    BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: u32::from_be_bytes(*b"dvcC").into(),
        extra_data: [&[1, 0, profile << 1][..], &[0; 21]].concat(),
    }
}

/// A unit of type 62 that is no RPU
fn not_an_rpu() -> NalBuf {
    [&header(62, 0)[..], &[0x01, 0x02, 0x80]].concat()
}

/// The track takes the Dolby Vision record of the profile of the stream's
/// first RPU, where units of type 62 hold one. Where units of type 63 hold
/// the enhancement layer's parameter sets, mkvmerge writes the layer's own
/// configuration record beside it, under the BlockAddIDType hvcE. Its
/// fields come from the layer's SPS
#[test]
fn the_record_of_an_enhancement_layer_goes_beside_the_dolby_vision_record() {
    let (of_5, of_7, of_8) = (record_of(5), record_of(7), record_of(8));
    let given = [(5, &of_5), (7, &of_7), (8, &of_8)];
    let layer_sps = Sps {
        level: 150,
        width: 960,
        height: 544,
        window: None,
        ..sps_at_25()
    };
    let (layer_vps, layer_pps) = (vps(), pps(0, 0, false, 0));
    let layer = vec![
        in_layer(&layer_vps),
        in_layer(&layer_sps.nal()),
        in_layer(&layer_pps),
        in_layer(&[0x26, 0x01, 0xAF, 0x80]),
    ];
    let with_rpu = |rpu: Vec<NalBuf>| {
        [
            sets(),
            vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
            layer.clone(),
            rpu,
            vec![slice(TRAIL_R, P_SLICE, 1, 1)],
        ]
        .concat()
    };

    let (_dir, job, ran) = mux_of(&with_rpu(vec![rpu_nal("transformers")]), &given);
    ran.unwrap();

    let mappings = mappings(&entry(&job));
    assert_eq!(mappings.len(), 2);
    assert_eq!(mappings[0], read_back(&of_7));
    let (kind, name, layer_record) = &mappings[1];
    assert_eq!(*kind, HVCE);
    assert_eq!(
        name.as_deref(),
        Some("Dolby Vision enhancement-layer HEVC configuration")
    );
    // the layer's level, and the arrays of its own sets
    assert_eq!(layer_record[12], 150);
    assert_eq!(
        arrays(layer_record),
        [
            (0x80 | 32, vec![layer_vps]),
            (0x80 | 33, vec![layer_sps.nal()]),
            (0x80 | 34, vec![layer_pps]),
        ]
    );

    // without an RPU the layer's record goes too
    let (_dir, plain, ran) = mux_of(&with_rpu(Vec::new()), &given);
    ran.unwrap();
    assert!(mappings_of(&plain).is_empty());
}

/// The mappings of the entry of `job`'s output
fn mappings_of(job: &Mux) -> Vec<(u64, Option<String>, Vec<u8>)> {
    mappings(&entry(job))
}

/// The first RPU that reads may lie past the stream's first access unit. A
/// unit of type 62 that is no RPU is passed over, and stays in its block
#[test]
fn the_dolby_vision_record_is_the_one_of_the_first_rpu_that_reads() {
    let (of_5, of_7, of_8) = (record_of(5), record_of(7), record_of(8));
    let given = [(5, &of_5), (7, &of_7), (8, &of_8)];
    let first = vec![slice(IDR_N_LP, I_SLICE, 0, 0), not_an_rpu()];
    let units = [
        sets(),
        first.clone(),
        vec![slice(TRAIL_R, P_SLICE, 1, 1), rpu_nal("pianist")],
        vec![slice(TRAIL_R, P_SLICE, 2, 2), rpu_nal("transformers")],
    ];

    let (_dir, job, ran) = mux_of(&units.concat(), &given);
    ran.unwrap();

    assert_eq!(mappings_of(&job), [read_back(&of_8)]);
    assert_eq!(blocks(&job)[0].units, [sets(), first].concat());
}

/// An RPU that the stream's end cuts is left out, with a warning, and its
/// frame stays. An RPU ends with a checksum, so one that is cut does not
/// read
#[test]
fn an_rpu_that_the_streams_end_cuts_is_left_out_and_its_frame_stays() {
    let of_8 = record_of(8);
    let rpu = rpu_nal("pianist");
    let first = vec![slice(IDR_N_LP, I_SLICE, 0, 0), rpu.clone()];
    let second = slice(TRAIL_R, P_SLICE, 1, 1);
    // what the run met, and the units of the output's last block
    let ended_by = |last: &[u8]| {
        let frames = [first.clone(), vec![second.clone(), last.to_vec()]];
        let (_dir, job, ran) = mux_of(&[sets(), frames.concat()].concat(), &[(8, &of_8)]);
        let met = ran.unwrap();

        (met, blocks(&job).pop().map(|block| block.units))
    };
    let cut = "the stream ends inside a unit. The unit is left out".to_owned();

    let whole = vec![second.clone(), rpu.clone()];
    assert_eq!(ended_by(&rpu), (Vec::new(), Some(whole)));
    // an RPU without its last bytes, and one of its header and a byte alone
    for length in [rpu.len() - 5, 3] {
        let without_it = (vec![cut.clone()], Some(vec![second.clone()]));
        assert_eq!(ended_by(&rpu[..length]), without_it);
    }
}

/// A first RPU of a profile that the job has no record of fails the job by
/// name
#[test]
fn a_first_rpu_of_a_profile_without_a_record_fails_the_job() {
    let (of_5, of_7) = (record_of(5), record_of(7));
    let given = [(5, &of_5), (7, &of_7)];
    let units = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0), rpu_nal("pianist")],
        vec![slice(TRAIL_R, P_SLICE, 1, 1)],
    ]
    .concat();

    let (_dir, _, ran) = mux_of(&units, &given);

    let Err(MuxError::Failed(reason)) = ran else {
        panic!("{ran:?}");
    };
    assert_eq!(
        reason,
        "the stream's first RPU names Dolby Vision profile 8, of which remuxkit writes no record"
    );
}

/// Once the entry is made without a Dolby Vision record, an RPU that reads
/// fails the job by name, since the output would lose the stream's Dolby
/// Vision. The entry is made at the first slice of the stream's second
/// keyframe. A unit of type 62 that is no RPU is passed over
#[test]
fn an_rpu_after_an_entry_made_without_a_record_fails_the_job() {
    let (of_5, of_7, of_8) = (record_of(5), record_of(7), record_of(8));
    let given = [(5, &of_5), (7, &of_7), (8, &of_8)];
    let ahead = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![slice(TRAIL_R, P_SLICE, 1, 1), not_an_rpu()],
        vec![slice(IDR_N_LP, I_SLICE, 0, 2)],
    ]
    .concat();
    let ending_with = |last: NalBuf| {
        let units = [ahead.clone(), vec![last, slice(TRAIL_R, P_SLICE, 1, 3)]].concat();
        mux_of(&units, &given)
    };

    let (_dir, job, ran) = ending_with(not_an_rpu());
    ran.unwrap();
    assert!(mappings_of(&job).is_empty());

    let (_dir, _, ran) = ending_with(rpu_nal("pianist"));
    let Err(MuxError::Failed(reason)) = ran else {
        panic!("{ran:?}");
    };
    let at = annex_b(&ahead).len() + 4;
    assert_eq!(
        reason,
        format!(
            "the unit at byte {at} of the stream is a Dolby Vision RPU, and the stream's frames \
             up to its second keyframe hold no RPU that reads. The output would lose its Dolby \
             Vision"
        )
    );
}

/// The SPS that the first keyframe's first slice names through its PPS
/// describes the stream: the entry's size, display size and frame, and the
/// record's fields. The frames lie a frame of its timing apart. A second
/// keyframe's SPS of the same id, of another size, level, bit depth and
/// sub-layers, describes nothing. The record holds it in place of the
/// first, as the latest SPS of its id
#[test]
fn the_first_keyframes_sps_describes_the_stream_and_the_records_fields() {
    let first = Sps {
        timing: Some((1, 25)),
        ..picked_sps()
    };
    let second = Sps {
        width: 1280,
        height: 720,
        window: None,
        level: 93,
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 0,
        timing: Some((1, 25)),
        aspect_ratio: None,
        ..Sps::default()
    };
    let units = [
        vec![vps(), first.nal(), pps(0, 0, false, 0)],
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![slice(TRAIL_R, P_SLICE, 1, 1)],
        vec![second.nal()],
        vec![slice(IDR_N_LP, I_SLICE, 0, 2)],
        vec![slice(TRAIL_R, P_SLICE, 1, 3)],
    ];

    let (_dir, job) = muxed(&units.concat());

    let entry = entry(&job);
    let sizes = [
        id::PIXEL_WIDTH,
        id::PIXEL_HEIGHT,
        id::DISPLAY_WIDTH,
        id::DISPLAY_HEIGHT,
    ]
    .map(|field| video_field(&entry, field));
    // 1920 × 4/3
    assert_eq!(sizes, [Some(1920), Some(1080), Some(2560), Some(1080)]);
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
    let record = entry.codec_private().unwrap();
    // tier 1, profile 2, level 153, 4:2:0, 10 and 9 bits, three sub-layers
    assert_eq!(record[1], 0b0010_0010);
    assert_eq!(record[12], 153);
    assert_eq!(record[16..19], [0xFC | 1, 0xF8 | 2, 0xF8 | 1]);
    assert_eq!(record[21], 0b0001_1011);
    assert_eq!(
        arrays(record),
        [
            (0x80 | 32, vec![vps()]),
            (0x80 | 33, vec![second.nal()]),
            (0x80 | 34, vec![pps(0, 0, false, 0)]),
        ]
    );
    let times: Vec<Duration> = blocks(&job).iter().map(|block| block.time).collect();
    let millis = [0, 40, 80, 120].map(Duration::from_millis);
    assert_eq!(times, millis);
}

/// An SPS that no picture names, given ahead of the one the first keyframe
/// names, does not describe the stream, nor give the record's fields. The
/// record holds both, in the order they came
#[test]
fn an_sps_that_no_picture_names_does_not_describe_the_stream() {
    let unused = Sps {
        id: 1,
        width: 1280,
        height: 720,
        window: None,
        level: 93,
        timing: Some((1, 25)),
        ..Sps::default()
    };
    let units = two_pictures(vec![
        vps(),
        unused.nal(),
        Sps::default().nal(),
        pps(0, 0, false, 0),
    ]);

    let (_dir, job) = muxed(&units);

    let entry = entry(&job);
    assert_eq!(video_field(&entry, id::PIXEL_WIDTH), Some(1920));
    assert_eq!(video_field(&entry, id::PIXEL_HEIGHT), Some(1080));
    assert_eq!(
        entry.default_duration(),
        Some(Duration::from_nanos(41_708_333))
    );
    let record = entry.codec_private().unwrap();
    assert_eq!(record[12], 120, "the level of the SPS the keyframe names");
    assert_eq!(
        arrays(record)[1],
        (0x80 | 33, vec![unused.nal(), Sps::default().nal()])
    );
}

/// A parameter set of a layer above 0 is no set of the base layer's, and
/// stays out of the record
#[test]
fn a_parameter_set_of_a_layer_above_0_stays_out_of_the_record() {
    let mut of_layer_1 = pps(1, 0, false, 0);
    of_layer_1[1] |= 1 << 3;
    let units = two_pictures([sets(), vec![of_layer_1]].concat());

    let (_dir, job) = muxed(&units);

    let entry = entry(&job);
    let record = entry.codec_private().unwrap();
    assert_eq!(arrays(record)[2], (0x80 | 34, vec![pps(0, 0, false, 0)]));
}

/// A prefix SEI of one message of user data unregistered of `payload`,
/// whose type and size take a byte of 0xFF for each whole 255 and then a
/// byte of the rest (H.265 7.3.5). The payload holds no zero byte, so the
/// SEI has no emulation prevention byte
fn user_data_sei(payload: &[u8]) -> NalBuf {
    let size = [
        vec![0xFF; payload.len() / 255],
        vec![(payload.len() % 255) as u8],
    ]
    .concat();

    [
        &header(PREFIX_SEI_NUT, 0)[..],
        &[5],
        &size,
        payload,
        &[0x80],
    ]
    .concat()
}

/// The record's SEI of user data unregistered holds a unit's length in 16
/// bits. A message with which the SEI would pass 65,535 bytes is left out
/// of it, and the messages of other UUIDs that fit stay. The stream's block
/// still holds the message
#[test]
fn a_message_of_user_data_that_the_records_sei_has_no_room_for_is_left_out() {
    let with_uuid = |uuid: u8, data: &[u8]| [&[uuid; 16][..], data].concat();
    let small = with_uuid(0x11, &[0x5A; 84]);
    // with the first: a header of 2 bytes, a type and a size of 1 and 1,
    // 100 bytes, then a type, 257 bytes of size and 65,416 bytes
    let large = with_uuid(0x22, &vec![0x5A; 65_400]);
    let later = with_uuid(0x33, &[0x5A; 184]);
    let large_sei = user_data_sei(&large);
    let units = two_pictures(
        [
            sets(),
            vec![
                user_data_sei(&later),
                large_sei.clone(),
                user_data_sei(&small),
            ],
        ]
        .concat(),
    );

    let (_dir, job) = muxed(&units);

    let entry = entry(&job);
    let record = entry.codec_private().unwrap();
    let messages = [
        &header(PREFIX_SEI_NUT, 0)[..],
        &[5, 100],
        &small,
        &[5, 200],
        &later,
        &[0x80],
    ]
    .concat();
    assert_eq!(arrays(record)[3], (0x80 | 39, vec![messages]));
    assert!(blocks(&job)[0].units.contains(&large_sei));
}
