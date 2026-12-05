//! The times of an IVF file's frames, written by the muxer: a frame lies at
//! its steps of the header's rate, lasts until the next frame, and fails by
//! name where its time goes back or does not fit

use std::time::Duration;

use super::MuxError;
use super::ivf_source_tests::{
    FILM, FILM_FRAME_NANOS, PICTURE, SHOWN_KEY, SMALL, delimiter, entry, frame, ivf, ivf_job,
    sequence_header, timed, timed_failure, unit,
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

/// Without a frame rate from the probe, the track has no DefaultDuration,
/// whatever the step of its header. The probe reads none for frames at no
/// steady frame rate, which lie under a header that holds a time base. A
/// step of such a header is no frame. Each frame lies at its own time, the
/// steps counted exactly, and states no BlockDuration. A header that names
/// no rate fails, by the words of today's route
#[test]
fn without_a_frame_rate_the_track_has_no_default_duration() {
    let dir = tempfile::tempdir().unwrap();
    let key = unit(&[delimiter(), sequence_header(SMALL), frame(SHOWN_KEY)]);
    let lasting = |rate: (u32, u32)| {
        let path = dir.path().join("in.ivf");
        std::fs::write(&path, ivf(PICTURE, rate, &[(0, key.clone())])).unwrap();
        let job = ivf_job(path, None, &[]);
        run(&job).map(|_| entry(&job).default_duration())
    };

    for rate in [(25, 1), (1000, 1), (90000, 1), (1_000_000_000, 1)] {
        assert_eq!(lasting(rate).unwrap(), None, "{rate:?}");
    }
    let Err(MuxError::Failed(reason)) = lasting((0, 1)) else {
        panic!("a header of no rate");
    };
    assert_eq!(reason, "the IVF file's header names no frame rate");

    // 40 ms apart, then 33.4 ms, under a millisecond and under a nanosecond
    let own_times = [(0, None), (40, None), (80, None), (113, None), (147, None)];
    let in_millis = timed(dir.path(), (1000, 1), None, &[0, 40, 80, 113, 147]);
    assert_eq!(in_millis, own_times);
    let nanos = [0, 40_000_000, 80_000_000, 113_366_667, 146_733_333];
    let in_nanos = timed(dir.path(), (1_000_000_000, 1), None, &nanos);
    assert_eq!(in_nanos, own_times);
    // an hour of ticks of 1/90000 s. A step of 11111 whole nanoseconds would
    // put the hour 36 ms early
    let an_hour = timed(dir.path(), (90000, 1), None, &[0, 324_000_000]);
    assert_eq!(an_hour, [(0, None), (3_600_000, None)]);
}

/// Frames that lie two or more steps apart under a header that names the
/// probe's frame rate go on, each at its steps. The probe reads the rate
/// on whose steps every frame lies with the fewest left empty
/// (`probe::av1`). So frames left out, two steps apart, are frames of the
/// rate left out, and each frame ahead of a gap lasts until the next
#[test]
fn frames_steps_apart_under_a_header_that_names_the_probes_rate_go_on() {
    let dir = tempfile::tempdir().unwrap();
    let doubled = (48000, 1001);
    // a step of 47.952 fps lasts 20854166 ns, and two 41708332 ns
    let every_other = timed(dir.path(), doubled, Some(doubled), &[0, 2, 4, 6]);
    assert_eq!(
        every_other,
        [(0, Some(42)), (42, Some(42)), (83, Some(42)), (125, None)]
    );
    // 25 fps under a header of 75 steps a second
    let pal = timed(dir.path(), (75, 1), Some((75, 1)), &[0, 3, 6]);
    assert_eq!(pal, [(0, Some(40)), (40, Some(40)), (80, None)]);
}
