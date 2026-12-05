//! The carry of a source's metadata into a bake's frames: its failures name
//! the bake and the track, and it leaves the warning of the frames before
//! the first keyframe to the bake

use super::carry_tests::{
    AUD, CRA, IDR, RASL, TRAIL, failure, plain_carry, rpu, run, write_files, written_offsets,
};
use super::{Carry, Unit};

/// A frame of a bake at a time the source has no frame at fails the carry,
/// and so does a source frame the bake left out. Each message names the
/// bake of the track
#[test]
fn a_bakes_frame_of_no_source_frame_or_one_it_leaves_out_fails_by_the_bake() {
    let dir = tempfile::tempdir().unwrap();
    let carry = Carry {
        baked: true,
        ..plain_carry(&dir)
    };
    let rpu = rpu(0, 0);
    let source: [(i16, Unit); 3] = [
        (0, &[AUD, IDR, &rpu]),
        (40, &[AUD, TRAIL, &rpu]),
        (80, &[AUD, TRAIL, &rpu]),
    ];

    write_files(&carry, &source, &[(0, &[AUD, IDR]), (999, &[AUD, TRAIL])]);
    assert_eq!(
        failure(&carry),
        "the bake of video #0 holds a frame at 0:00:00.999 that the source does not have"
    );
    write_files(&carry, &source, &[(0, &[AUD, IDR]), (80, &[AUD, TRAIL])]);
    assert_eq!(failure(&carry), "the bake of video #0 leaves out 1 frame");
    write_files(&carry, &source, &[]);
    assert_eq!(failure(&carry), "the bake of video #0 holds no frame");
}

/// A bake leaves out the frames before its first keyframe, and warns of
/// them. Its carry leaves them out too, and does not warn again. The frames
/// after them take their own RPUs
#[test]
fn a_bakes_carry_does_not_warn_again_of_the_frames_before_the_first_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let carry = Carry {
        baked: true,
        ..plain_carry(&dir)
    };
    let rpus = [0, 42, 83].map(|time| rpu(time, 0));
    write_files(
        &carry,
        &[
            (42, &[AUD, CRA, &rpus[1]]),
            (0, &[AUD, RASL, &rpus[0]]),
            (83, &[AUD, TRAIL, &rpus[2]]),
        ],
        &[(42, &[AUD, IDR]), (83, &[AUD, TRAIL])],
    );

    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    assert_eq!(written_offsets(&carry), [(42, 0), (83, 0)]);
}
