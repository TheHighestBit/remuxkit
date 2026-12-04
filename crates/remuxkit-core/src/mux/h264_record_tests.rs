//! The TrackEntry of a bare H.264 stream that remuxkit's framer reads, and
//! its AVCDecoderConfigurationRecord (ISO/IEC 14496-15, 5.3.3), worked out
//! field by field from the sets the tests write. mkvmerge's entry is the
//! model where the tests say so

use std::io::Write as _;
use std::time::Duration;

use h264_reader::rbsp::{BitWrite, BitWriter, ByteWriter};
use muxkit::{TrackEntry, id};

use super::Mux;
use super::MuxError;
use super::h264_access_units_tests::{idr, job_of, p, sets, sps_at_25};
use super::tests::{blocks, output, run, video_field};
use crate::dovi::NalBuf;
use crate::testing::{H264_PPS, H264Sps, h264_pps};

/// The output's one entry
fn entry(job: &Mux) -> TrackEntry {
    let file = output(job);
    let [entry] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };

    entry.clone()
}

/// The entry of the stream of `sps`, a PPS that names it, and two pictures
fn entry_of(dir: &std::path::Path, sps: &H264Sps) -> TrackEntry {
    let units = [sps.nal(), h264_pps(0, sps.id, false), idr(0, 0), p(1, 2, 1)];
    let job = job_of(dir, &units);
    run(&job).unwrap();

    entry(&job)
}

/// Each set behind a length of two bytes, as the record holds them
fn with_lengths(sets: &[&NalBuf]) -> Vec<u8> {
    let mut out = Vec::new();
    for set in sets {
        out.extend((set.len() as u16).to_be_bytes());
        out.extend_from_slice(set);
    }

    out
}

/// The record is configurationVersion 1, the SPS's profile_idc, its byte of
/// constraint flags and level_idc, lengths of four bytes, then the count of
/// SPS behind three bits of 1 with each SPS, then the count of PPS with
/// each PPS. It holds none of the fields that the High profile adds after
/// the sets, as mkvmerge writes none [measured]. The CodecID is H.264's
#[test]
fn the_record_holds_the_sets_behind_the_sps_profile_and_level() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        constraint_flags: 0b0000_1100,
        level_idc: 41,
        ..sps_at_25()
    };
    let pps = h264_pps(0, 0, false);

    let entry = entry_of(dir.path(), &sps);

    let expected = [
        &[1, 100, 0b0000_1100, 41, 0xFF, 0xE1][..],
        &with_lengths(&[&sps.nal()]),
        &[1],
        &with_lengths(&[&pps]),
    ]
    .concat();
    assert_eq!(entry.codec_private(), Some(&expected[..]));
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_MPEG4/ISO/AVC"[..]));
}

/// The record holds the sets the first keyframe was coded with. Of each id
/// it holds the set the stream gave last ahead of the first keyframe's
/// first slice.
/// A set of an id the record holds is not replaced once the first keyframe
/// is read. Each SPS goes first, then each PPS, in the order their ids
/// first came in. The record's profile and level are those of the SPS that
/// the first keyframe names through its PPS, which need not be the last SPS
#[test]
fn the_record_holds_the_sets_the_first_keyframe_was_coded_with() {
    let dir = tempfile::tempdir().unwrap();
    let named = H264Sps {
        level_idc: 41,
        ..sps_at_25()
    }
    .nal();
    let unused = H264Sps {
        id: 1,
        profile_idc: 77,
        ..sps_at_25()
    }
    .nal();
    let later = H264Sps {
        level_idc: 42,
        ..sps_at_25()
    }
    .nal();
    let pps_1 = h264_pps(1, 1, false);
    let units = [
        vec![
            named.clone(),
            unused.clone(),
            h264_pps(0, 0, true),
            pps_1.clone(),
            h264_pps(0, 0, false),
        ],
        vec![idr(0, 0), p(1, 2, 1)],
        vec![h264_pps(0, 0, true), later, idr(1, 2), p(1, 2, 3)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    let record = entry(&job).codec_private().unwrap().to_vec();
    let expected = [
        &[1, 100, 0, 41, 0xFF, 0xE2][..],
        &with_lengths(&[&named, &unused]),
        &[2],
        &with_lengths(&[&h264_pps(0, 0, false), &pps_1]),
    ]
    .concat();
    assert_eq!(record, expected);
}

/// Of an id that the stream first gives after the first keyframe's first
/// slice, the record holds the first set, where it comes ahead of the
/// second keyframe's first slice. A set of a new id after that is not in
/// the record
#[test]
fn the_record_holds_the_first_set_of_a_new_id_ahead_of_the_second_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![idr(0, 0), h264_pps(1, 0, false), p(1, 2, 1)],
        vec![h264_pps(1, 0, true), idr(1, 2)],
        vec![h264_pps(2, 0, false), p(1, 2, 3)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    let record = entry(&job).codec_private().unwrap().to_vec();
    let sps = sps_at_25().nal();
    let expected = [
        &[1, 100, 0, 40, 0xFF, 0xE1][..],
        &with_lengths(&[&sps]),
        &[2],
        &with_lengths(&[&h264_pps(0, 0, false), &h264_pps(1, 0, false)]),
    ]
    .concat();
    assert_eq!(record, expected);
}

/// The reason of the failed run of `units`
fn failed(dir: &std::path::Path, units: &[NalBuf]) -> String {
    let job = job_of(dir, units);
    let failed = run(&job);
    let Err(MuxError::Failed(reason)) = failed else {
        panic!("{failed:?}");
    };

    reason
}

/// More SPS than the record counts in its 5 bits, 31, fail the job by name
#[test]
fn more_sps_than_the_record_counts_fail_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let mut units: Vec<NalBuf> = (0..32)
        .map(|id| H264Sps { id, ..sps_at_25() }.nal())
        .collect();
    units.extend([h264_pps(0, 0, false), idr(0, 0)]);

    let reason = failed(dir.path(), &units);

    assert!(
        reason.ends_with("the stream's parameter sets do not fit a configuration record"),
        "{reason}"
    );
}

/// More PPS than the record counts in its byte, 255, fail the job by name
#[test]
fn more_pps_than_the_record_counts_fail_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let mut units = vec![sps_at_25().nal()];
    units.extend((0..256).map(|id| h264_pps(id, 0, false)));
    units.push(idr(0, 0));

    let reason = failed(dir.path(), &units);

    assert!(
        reason.ends_with("the stream's parameter sets do not fit a configuration record"),
        "{reason}"
    );
}

/// A PPS of more bytes than the record's length of 16 bits counts fails
/// the job by name. The PPS states 8 slice groups and the group of each of
/// the 512 by 272 macroblocks of its SPS in 3 bits, each 0. They take 52,224
/// bytes. The emulation prevention bytes among them make the PPS longer
/// than 65,535 bytes
#[test]
fn a_set_longer_than_the_record_counts_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        level_idc: 62,
        width_in_mbs: 512,
        height_in_map_units: 272,
        cropping: None,
        ..sps_at_25()
    };
    let mut w = BitWriter::new(Vec::new());
    // the ids, CAVLC, no bottom's count, num_slice_groups_minus1 7 and
    // slice_group_map_type 6, then pic_size_in_map_units_minus1
    for field in [0, 0] {
        w.write_ue(field).unwrap();
    }
    w.write_bit(false).unwrap();
    w.write_bit(false).unwrap();
    for field in [7, 6, 512 * 272 - 1] {
        w.write_ue(field).unwrap();
    }
    for _ in 0..512 * 272 {
        w.write::<3, u8>(0).unwrap();
    }
    // the fields after the slice groups, as `h264_pps` writes them
    w.write_ue(0).unwrap();
    w.write_ue(0).unwrap();
    w.write_bit(false).unwrap();
    w.write::<2, u8>(0).unwrap();
    for _ in 0..3 {
        w.write_se(0).unwrap();
    }
    for _ in 0..3 {
        w.write_bit(false).unwrap();
    }
    w.write_rbsp_trailing_bits().unwrap();
    let mut pps = vec![H264_PPS | 0x60];
    ByteWriter::new(&mut pps)
        .write_all(&w.into_writer())
        .unwrap();
    assert!(pps.len() > usize::from(u16::MAX), "{}", pps.len());

    let reason = failed(dir.path(), &[sps.nal(), pps, idr(0, 0)]);

    assert!(
        reason.ends_with("the stream's parameter sets do not fit a configuration record"),
        "{reason}"
    );
}

/// The entry states the frame's size, and the size its sample aspect ratio
/// shows it at, as mkvmerge shows it: a ratio of 1 or more widens the
/// frame, and one of less makes it taller, each to the nearest pixel
/// [measured, 16:11]. 1920 by 12/11 is 2094.5, which shows as 2095 wide.
/// 1080 by 11/10 is 1188
#[test]
fn the_entry_states_the_size_and_the_size_shown_by_the_sample_aspect_ratio() {
    let dir = tempfile::tempdir().unwrap();
    let sizes = |aspect_ratio| {
        let sps = H264Sps {
            aspect_ratio,
            ..sps_at_25()
        };
        let entry = entry_of(dir.path(), &sps);
        [
            id::PIXEL_WIDTH,
            id::PIXEL_HEIGHT,
            id::DISPLAY_WIDTH,
            id::DISPLAY_HEIGHT,
        ]
        .map(|field| video_field(&entry, field).unwrap())
    };

    assert_eq!(sizes(None), [1920, 1080, 1920, 1080]);
    assert_eq!(sizes(Some((1, (0, 0)))), [1920, 1080, 1920, 1080]);
    assert_eq!(sizes(Some((2, (0, 0)))), [1920, 1080, 2095, 1080]);
    assert_eq!(sizes(Some((14, (0, 0)))), [1920, 1080, 2560, 1080]);
    assert_eq!(sizes(Some((3, (0, 0)))), [1920, 1080, 1920, 1188]);
}

/// A frame lasts two fields, each a tick of the SPS's timing cut to a whole
/// nanosecond, and 20 ms where the SPS states no timing or a tick shorter
/// than 5 µs. The DefaultDuration is that frame, or the whole nanoseconds
/// of a frame at 50, 25, 60 or 30 a second, or at 1000/1001 of 48, 24, 60
/// or 30, where one lies less than 20 µs from it, as mkvmerge states it
/// [measured]
#[test]
fn the_default_duration_is_two_fields_or_a_common_frame_near_them() {
    let dir = tempfile::tempdir().unwrap();
    let lasts = |timing, vui| {
        let sps = H264Sps {
            timing,
            vui,
            ..H264Sps::default()
        };
        entry_of(dir.path(), &sps).default_duration()
    };
    let nanos = |nanos| Some(Duration::from_nanos(nanos));

    // 1/50, two fields of 1/50, 1/48, two of 20,833,333
    assert_eq!(lasts(Some((1, 50)), true), nanos(40_000_000));
    assert_eq!(lasts(Some((1, 48)), true), nanos(41_666_666));
    // two of 20,854,166 near 41,708,333, and two of 16,666,666 near
    // 33,333,333
    assert_eq!(lasts(Some((1001, 48000)), true), nanos(41_708_333));
    assert_eq!(lasts(Some((1, 60)), true), nanos(33_333_333));
    // two of 8,341,666 near 16,683,333
    assert_eq!(lasts(Some((1001, 120000)), true), nanos(16_683_333));
    // two of 20,010,000, 20 µs from 40 ms, and two of 20,009,999
    assert_eq!(
        lasts(Some((2_001_000, 100_000_000)), true),
        nanos(40_020_000)
    );
    assert_eq!(
        lasts(Some((80_039_998, 4_000_000_000)), true),
        nanos(40_000_000)
    );
    // no timing, no VUI, and a tick of 4,999 ns
    assert_eq!(lasts(None, true), nanos(40_000_000));
    assert_eq!(lasts(Some((1, 50)), false), nanos(40_000_000));
    assert_eq!(lasts(Some((4_999, 1_000_000_000)), true), nanos(40_000_000));
    assert_eq!(lasts(Some((5_000, 1_000_000_000)), true), nanos(10_000));
}

/// The frames lie two fields apart, whatever the DefaultDuration, as
/// mkvmerge spaces them [measured: 43,157 frames of libx264 at 24000/1001,
/// 41,708,332 ns apart]. Fields of 20,009,999 ns put frame 26 at
/// 1,040,519,948 ns, 1041 ms, where the DefaultDuration of 40 ms puts it at
/// 1040
#[test]
fn the_frames_lie_two_fields_apart() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        timing: Some((80_039_998, 4_000_000_000)),
        ..H264Sps::default()
    };
    let mut units = vec![sps.nal(), h264_pps(0, 0, false), idr(0, 0)];
    units.extend((1..30).map(|frame| p(frame % 16, 2 * frame % 256, frame as u8)));
    let job = job_of(dir.path(), &units);

    run(&job).unwrap();

    let blocks = blocks(&job);
    assert_eq!(blocks.len(), 30);
    assert_eq!(blocks[26].time, Duration::from_millis(1041));
    for (k, block) in blocks.iter().enumerate() {
        let millis = (k as u64 * 40_019_998 + 500_000) / 1_000_000;
        assert_eq!(block.time, Duration::from_millis(millis), "frame {k}");
    }
}

/// The entry describes the stream by the SPS that its first keyframe
/// names, and not by an SPS of another id ahead of it, nor by an SPS that
/// comes after the keyframe under the same id
#[test]
fn the_entry_describes_the_sps_of_the_first_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let unused = H264Sps {
        id: 1,
        width_in_mbs: 80,
        height_in_map_units: 45,
        cropping: None,
        timing: Some((1, 60)),
        ..H264Sps::default()
    };
    let later = H264Sps {
        width_in_mbs: 80,
        height_in_map_units: 45,
        cropping: None,
        aspect_ratio: Some((14, (0, 0))),
        ..sps_at_25()
    };
    let units = [
        vec![unused.nal()],
        sets(),
        vec![idr(0, 0), p(1, 2, 1), later.nal(), idr(1, 2)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    let entry = entry(&job);
    let sizes = [id::PIXEL_WIDTH, id::PIXEL_HEIGHT, id::DISPLAY_WIDTH]
        .map(|field| video_field(&entry, field));
    assert_eq!(sizes, [Some(1920), Some(1080), Some(1920)]);
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
}
