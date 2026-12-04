//! How a run of ffmpeg that writes a file on a pipe ended, by its log and
//! the read of its stream: held against the lines ffmpeg n8.1 writes

use super::MuxError;
use super::piped_ffmpeg::{PipeLog, ReadOfStream};

/// The log of a run whose lines are `lines`
fn log_of(lines: &[&str]) -> PipeLog {
    let mut log = PipeLog::default();
    for line in lines {
        log.read(line);
    }

    log
}

/// What ffmpeg n8.1 writes of a packet without a time, at `level+info`
const UNTIMED: [&str; 2] = [
    "[matroska @ 0000023412] [error] Can't write packet with unknown timestamp",
    "[out#0/matroska @ 0000023413] [error] Error muxing a packet",
];

/// A read that came near the file's end, and whose subtitles' times rose
const AT_THE_END: ReadOfStream = ReadOfStream {
    at_the_end: true,
    subtitle_did_not_rise: false,
};

#[test]
fn a_run_that_stops_at_a_packet_without_a_time_ends_the_file_only_at_its_end() {
    let log = log_of(&UNTIMED);

    // near the file's end the file is cut inside a frame
    assert!(matches!(log.outcome(Some(1), AT_THE_END), Ok(true)));
    // earlier, frames with times follow the one without
    let earlier = ReadOfStream::default();
    assert!(matches!(
        log.outcome(Some(1), earlier),
        Err(MuxError::Failed(_))
    ));
}

#[test]
fn a_run_that_fails_for_another_reason_fails_the_job_at_the_files_end_too() {
    let log = log_of(&["[in#0 @ 0000023412] [error] Error opening input: Invalid data found"]);

    assert!(matches!(
        log.outcome(Some(1), AT_THE_END),
        Err(MuxError::Failed(_))
    ));
    assert!(matches!(
        log_of(&[]).outcome(Some(0), AT_THE_END),
        Ok(false)
    ));
}

/// What ffmpeg n8.1 writes at `level+info` where a read of the source fails
/// midway. It exits with 0 [measured, on a file of which another process
/// locked a range of bytes]
const READ_FAILED: &str =
    "[in#0/mpegts @ 000002A3703F08C0] [error] Error during demuxing: Permission denied";

#[test]
fn a_read_of_the_source_that_fails_midway_fails_a_run_that_exited_with_0() {
    match log_of(&[READ_FAILED]).outcome(Some(0), AT_THE_END) {
        Err(MuxError::Failed(reason)) => assert!(reason.ends_with("Permission denied"), "{reason}"),
        other => panic!("{other:?}"),
    }

    // a stream that starts amid a group of pictures has frames no decoder
    // takes, and ffmpeg logs an error of each
    let undecodable = "[h264 @ 000001C20D51B340] [error] non-existing PPS 0 referenced";
    let outcome = log_of(&[undecodable]).outcome(Some(0), AT_THE_END);
    assert!(matches!(outcome, Ok(false)), "{outcome:?}");
}

/// What ffmpeg n8.1 writes at `level+info` of a transport stream whose
/// clock steps 2 h back. It moves every later time of the stream by the
/// offset it names [measured]
const MOVED_AT_A_STEP: &str = "[vist#0:0/h264 @ 000001C20D51B340] [warning] timestamp \
                               discontinuity (stream id=256): -88243717689, new offset= \
                               88243717689";

#[test]
fn a_run_that_moved_the_times_after_a_step_of_the_clock_fails() {
    let outcome = log_of(&[MOVED_AT_A_STEP]).outcome(Some(0), AT_THE_END);

    assert!(matches!(outcome, Err(MuxError::Failed(_))), "{outcome:?}");
}

/// What ffmpeg n8.1 writes after a stream's name where it changed a time
const CHANGED: &str = "[warning] Non-monotonic DTS; previous: 67, current: 0; changing to 68. \
                       This may result in incorrect timestamps in the output file.";

#[test]
fn a_changed_time_of_sound_or_picture_fails_a_run_that_exited_with_0() {
    for stream in ["vost#0:0/copy", "aost#0:1/copy"] {
        let line = format!("[{stream} @ 000001DBC63F9040] {CHANGED}");
        let outcome = log_of(&[&line]).outcome(Some(0), AT_THE_END);
        assert!(matches!(outcome, Err(MuxError::Failed(_))), "{stream}");
    }
}

/// ffmpeg says of each segment of a PGS picture that it changed its decode
/// time. It raises the time the picture is shown at only where that time
/// is earlier than the decode time of the packet before it. Such a
/// picture's time does not rise in ffmpeg's stream
#[test]
fn a_changed_time_of_subtitles_fails_a_run_only_where_a_subtitles_time_did_not_rise() {
    let line = format!("[sost#0:0/copy @ 000001DBC63F9040] {CHANGED}");
    let did_not_rise = ReadOfStream {
        subtitle_did_not_rise: true,
        ..AT_THE_END
    };

    let outcome = log_of(&[&line]).outcome(Some(0), AT_THE_END);
    assert!(matches!(outcome, Ok(false)), "{outcome:?}");
    let outcome = log_of(&[]).outcome(Some(0), did_not_rise);
    assert!(matches!(outcome, Ok(false)), "{outcome:?}");
    let outcome = log_of(&[&line]).outcome(Some(0), did_not_rise);
    assert!(matches!(outcome, Err(MuxError::Failed(_))), "{outcome:?}");
}
