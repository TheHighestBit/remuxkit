//! The times of an IVF file's frames, written by the muxer: a frame lies at
//! its steps of the header's rate, lasts until the next frame, and fails by
//! name where its time goes back or does not fit

use std::time::Duration;

use super::MuxError;
use super::ivf_source_tests::{
    FILM, FILM_FRAME_NANOS, PICTURE, SHOWN_KEY, SMALL, delimiter, entry, frame, ivf, ivf_job,
    sequence_header, timed, timed_failure, timed_job, unit,
};
use super::tests::{output, run};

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
