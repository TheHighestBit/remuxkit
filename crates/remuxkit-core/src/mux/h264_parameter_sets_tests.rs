//! The parameter sets of a bare H.264 stream in the blocks: the sets that
//! come ahead of a keyframe after pictures that are left out, a PPS that
//! comes ahead of its SPS, and the sets that each keyframe gets ahead of it
//! once a set changes, as mkvmerge puts them there [measured]. Streams
//! written by hand, unit by unit.
//!
//! The SPS states fields of 1/50 of a second, so each frame lies on a whole
//! millisecond, 40 apart

use super::h264_access_units_tests::{
    blocks_of, failure, idr, job_of, p, sets, slice, sps_at_25, times_in_frames, unit,
};
use super::tests::{annex_b, blocks, run};
use crate::dovi::NalBuf;
use crate::testing::{
    H264_RECOVERY_POINT, H264_RECOVERY_POINT_PAYLOAD, H264Slice, H264Sps, h264_pps, h264_sei,
};

/// The slice of a P picture of PPS 5, which the tests never give, of
/// `frame_num` and pic_order_cnt_lsb `lsb`, which holds `tag`
fn of_pps_5(frame_num: u32, lsb: u32, tag: u8) -> NalBuf {
    slice(H264Slice {
        pps_id: 5,
        frame_num,
        order_count_lsb: lsb,
        tag,
        ..H264Slice::default()
    })
}

/// What the job of a stream writes
struct Written {
    warnings: Vec<String>,
    /// The units of each block
    blocks: Vec<Vec<NalBuf>>,
    /// Each block's time in frames, and its keyframe flag
    times: Vec<(u32, bool)>,
}

/// What the job of `units` writes
fn written(dir: &std::path::Path, units: &[NalBuf]) -> Written {
    let job = job_of(dir, units);
    let warnings = run(&job).unwrap();
    let blocks = blocks(&job).into_iter().map(|block| block.units).collect();

    Written {
        warnings,
        blocks,
        times: times_in_frames(&job),
    }
}

/// The warning of `frames`, such as "2 frames", left out at the stream's
/// start
fn left_out(frames: &str) -> String {
    format!("{frames} at the start left out (missing reference frames)")
}

/// Pictures of a PPS that the stream never gives are left out, and keep
/// their places. The sets, the SEI and the other units after them start
/// the first keyframe's access unit, as they start one after any picture,
/// and stay in its block. An SEI ahead of such a picture is of its access
/// unit, and is left out with it
#[test]
fn the_units_after_pictures_of_an_unknown_pps_stay_with_the_first_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let sei = h264_sei(&[(5, &[3; 17])]);
    let after = [sets(), vec![sei.clone(), unit(13, 13)]].concat();
    let units = [
        vec![of_pps_5(3, 6, 0), of_pps_5(4, 8, 1)],
        after.clone(),
        vec![idr(0, 2), p(1, 2, 3)],
    ];

    let Written {
        warnings,
        blocks,
        times,
    } = written(dir.path(), &units.concat());

    assert_eq!(warnings, [left_out("2 frames")]);
    assert_eq!(
        blocks,
        [[after, vec![idr(0, 2)]].concat(), vec![p(1, 2, 3)]]
    );
    assert_eq!(times, [(2, true), (3, false)]);

    let units = [
        vec![sei, of_pps_5(3, 6, 0)],
        sets(),
        vec![idr(0, 2), p(1, 2, 3)],
    ];
    let Written {
        warnings,
        blocks,
        times,
    } = written(dir.path(), &units.concat());
    assert_eq!(warnings, [left_out("1 frame")]);
    assert_eq!(
        blocks,
        [[sets(), vec![idr(0, 2)]].concat(), vec![p(1, 2, 3)]]
    );
    assert_eq!(times, [(1, true), (2, false)]);
}

/// A picture of a PPS that the stream has not given ends a recovery point
/// ahead of it. The picture after it is no keyframe, and is left out
#[test]
fn a_picture_of_an_unknown_pps_ends_the_recovery_point_ahead_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let recovery_point = h264_sei(&[(H264_RECOVERY_POINT, &H264_RECOVERY_POINT_PAYLOAD)]);
    let units = [
        vec![recovery_point, of_pps_5(3, 6, 0)],
        sets(),
        vec![p(4, 8, 1), idr(0, 2), p(1, 2, 3)],
    ];

    let Written {
        warnings,
        blocks,
        times,
    } = written(dir.path(), &units.concat());

    assert_eq!(warnings, [left_out("2 frames")]);
    assert_eq!(blocks, [vec![idr(0, 2)], vec![p(1, 2, 3)]]);
    assert_eq!(times, [(2, true), (3, false)]);
}

/// Ahead of the first keyframe, a PPS that names an SPS the stream has not
/// given is left out, where the stream has given no PPS of its id. The
/// pictures that name it are pictures of a PPS the stream has not given,
/// and are left out
#[test]
fn a_pps_ahead_of_its_sps_ahead_of_the_first_keyframe_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let pps = h264_pps(0, 0, false);
    let units = [
        vec![pps.clone(), p(3, 6, 0), pps.clone(), p(4, 8, 1)],
        sets(),
        vec![idr(0, 2), pps.clone(), p(1, 2, 3)],
    ];

    let Written {
        warnings,
        blocks,
        times,
    } = written(dir.path(), &units.concat());

    assert_eq!(warnings, [left_out("2 frames")]);
    assert_eq!(
        blocks,
        [[sets(), vec![idr(0, 2)]].concat(), vec![pps, p(1, 2, 3)]]
    );
    assert_eq!(times, [(2, true), (3, false)]);
}

/// A PPS that names an SPS the stream has not given fails the job by name
/// where the stream has given a PPS of its id. Slices would be read by a
/// set that is no longer the stream's. Such a PPS fails the job after the
/// first keyframe too
#[test]
fn a_pps_of_an_unknown_sps_fails_the_job_once_its_id_or_a_keyframe_came() {
    let dir = tempfile::tempdir().unwrap();
    let of_sps_3 = |id: u32| h264_pps(id, 3, false);
    let cases = [
        [sets(), vec![p(3, 6, 0), of_sps_3(0)]].concat(),
        [sets(), vec![idr(0, 0), of_sps_3(1)]].concat(),
    ];

    for units in cases {
        let at = annex_b(&units[..units.len() - 1]).len() + 4;
        let stream = [units, vec![idr(1, 1)]].concat();
        assert_eq!(
            failure(&job_of(dir.path(), &stream)),
            format!("the unit at byte {at} of the stream cannot be read")
        );
    }
}

/// An SEI, or a unit of another type, that comes once an SPS and a PPS
/// came holds the configuration record ready. A set of a new id after it
/// changes the sets, so that each keyframe gets every set ahead of it, as
/// mkvmerge writes it [measured: an SEI, and a unit of type 16]. mkvmerge
/// takes a unit of type 19 as one of type 16 (`src/common/avc/es_parser.cpp`).
/// An SEI that no set follows changes nothing
#[test]
fn an_sei_or_a_unit_of_another_type_holds_the_record_ready() {
    let dir = tempfile::tempdir().unwrap();
    let pps_1 = h264_pps(1, 0, false);
    let every_set = [sets(), vec![pps_1.clone()]].concat();
    let run_of = |id: u32| vec![idr(id, 4 * id as u8), p(1, 2, 4 * id as u8 + 1)];

    let sei = h264_sei(&[(5, &[3; 17])]);
    for ready in [sei.clone(), unit(16, 16), unit(19, 19)] {
        let units = [
            sets(),
            vec![ready.clone(), pps_1.clone()],
            run_of(0),
            run_of(1),
        ];
        let blocks = blocks_of(dir.path(), &units.concat());
        assert_eq!(
            blocks,
            [
                [every_set.clone(), vec![ready, idr(0, 0)]].concat(),
                vec![p(1, 2, 1)],
                [every_set.clone(), vec![idr(1, 4)]].concat(),
                vec![p(1, 2, 5)],
            ]
        );
    }

    let units = [sets(), vec![sei.clone()], run_of(0), run_of(1)];
    let blocks = blocks_of(dir.path(), &units.concat());
    assert_eq!(
        blocks,
        [
            [sets(), vec![sei, idr(0, 0)]].concat(),
            vec![p(1, 2, 1)],
            vec![idr(1, 4)],
            vec![p(1, 2, 5)],
        ]
    );
}

/// An SPS of a new id, and an SPS of new bytes under an old id, change the
/// sets once the record is ready. Each keyframe after it gets every set
/// ahead of it, the latest of each id, and an SPS in the keyframe's own
/// access unit gives way to them, as mkvmerge writes it [measured]
#[test]
fn a_new_sps_or_new_bytes_under_an_id_change_the_sets() {
    let dir = tempfile::tempdir().unwrap();
    let run_of = |id: u32| vec![idr(id, 4 * id as u8), p(1, 2, 4 * id as u8 + 1)];
    let first_sets = sets();
    let [sps_0, pps_0] = &first_sets[..] else {
        unreachable!()
    };
    let sps_1 = H264Sps {
        id: 1,
        ..sps_at_25()
    }
    .nal();
    let other_sps_0 = H264Sps {
        aspect_ratio: Some((2, (0, 0))),
        ..sps_at_25()
    }
    .nal();
    let cases = [
        (sps_1.clone(), vec![sps_0.clone(), sps_1, pps_0.clone()]),
        (other_sps_0.clone(), vec![other_sps_0, pps_0.clone()]),
    ];

    for (changed, every_set) in cases {
        let units = [sets(), run_of(0), vec![changed], run_of(1), run_of(2)];
        let blocks = blocks_of(dir.path(), &units.concat());
        assert_eq!(
            blocks,
            [
                [sets(), vec![idr(0, 0)]].concat(),
                vec![p(1, 2, 1)],
                [every_set.clone(), vec![idr(1, 4)]].concat(),
                vec![p(1, 2, 5)],
                [every_set, vec![idr(2, 8)]].concat(),
                vec![p(1, 2, 9)],
            ]
        );
    }
}
