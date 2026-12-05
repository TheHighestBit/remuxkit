//! How a run of ffmpeg that writes a file on a pipe ended, by its log and
//! the read of its stream: held against the lines ffmpeg n8.1 writes

use std::sync::atomic::AtomicBool;

use super::piped::PipedFile;
use super::piped_ffmpeg::{PipeLog, ReadOfStream};
use super::piped_tests::{AC3_FRAME_TICKS, ac3_frames};
use super::remuxing::AskedOfPipe;
use super::{MuxError, PipedClock, Remuxing};
use crate::testing::{self, TS_AC3, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TsStream, TsUnit};
use crate::watched::Watch;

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

/// A failure of the run is known from its line alone, before the run's end
/// and its exit code: a changed time of sound or picture, a read that failed
/// midway, and the times moved after a step of the clock. So the job fails
/// once ffmpeg says it, and not at its end. A log without such a line has
/// none
#[test]
fn a_failure_of_the_run_is_heard_at_its_line() {
    let changed = format!("[vost#0:0/copy @ 000001DBC63F9040] {CHANGED}");
    let read = ReadOfStream::default();
    for line in [changed.as_str(), READ_FAILED, MOVED_AT_A_STEP] {
        let heard = log_of(&[line]).failure_heard(read);
        assert!(matches!(heard, Some(MuxError::Failed(_))), "{line}");
    }

    let undecodable = "[h264 @ 000001C20D51B340] [error] non-existing PPS 0 referenced";
    assert!(log_of(&[undecodable]).failure_heard(read).is_none());
}

/// What ffmpeg n8.1 writes at `level+info` where it raises the time of a
/// packet of a Blu-ray's LPCM that it encodes as PCM [measured, on LPCM
/// whose packets from the 100th on lie 12 ms early]
const CHANGED_PCM: &str = "[aost#0:0/pcm_s16le @ 00000277C1569300] [warning] Non-monotonic DTS; \
                           previous: 10495, current: 10488; changing to 10495. This may result \
                           in incorrect timestamps in the output file.";

/// ffmpeg raises the time of a packet of PCM that lies before the packet
/// ahead of it. The read times PCM by its count of samples, and leaves out
/// the PCM that lies over the PCM before it. So a changed time of PCM that
/// ffmpeg encodes fails no run. A changed time of PCM that ffmpeg copies
/// does
#[test]
fn a_changed_time_of_pcm_that_ffmpeg_encodes_fails_no_run() {
    let outcome = log_of(&[CHANGED_PCM]).outcome(Some(0), AT_THE_END);
    assert!(matches!(outcome, Ok(false)), "{outcome:?}");

    let copied = format!("[aost#0:0/copy @ 00000277C1569300] {CHANGED}");
    let outcome = log_of(&[&copied]).outcome(Some(0), AT_THE_END);
    assert!(matches!(outcome, Err(MuxError::Failed(_))), "{outcome:?}");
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

/// The frames of AC-3 of a stream whose times step back, and the frame from
/// which they lie a second earlier
const STEPPED_FRAMES: usize = 3000;
const FIRST_STEPPED: usize = 1500;

/// A read whose ffmpeg says it changed a time fails at a packet soon after
/// it, and not at the stream's end. So the job fails once ffmpeg says it.
///
/// Here a transport stream holds 3,000 frames of AC-3, 32 ms apart, from
/// 10 s. From the 1,500th on they lie a second earlier. ffmpeg raises the
/// times that step back, and says it changed them. ffmpeg reads ahead of
/// the read by what its buffers and the pipe hold, about 80 frames
/// [measured: the read fails after 1,417 to 1,422 frames]. How soon the
/// read hears ffmpeg's line is a matter of the threads' turns, so the test
/// holds only that the read never comes to the stream's end
#[test]
fn the_read_fails_once_ffmpeg_says_it_changed_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path());
    let start = 10 * TS_TICKS_PER_SECOND;
    let units = (frames.iter().cycle().take(STEPPED_FRAMES).enumerate()).map(|(n, frame)| {
        let back = if n >= FIRST_STEPPED {
            TS_TICKS_PER_SECOND
        } else {
            0
        };
        TsUnit::at(start + n as u64 * AC3_FRAME_TICKS - back, frame.clone())
    });
    let stream = TsStream {
        pid: 0x1100,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: units.collect(),
    };
    let path = dir.path().join("in.ts");
    std::fs::write(&path, testing::mpeg_ts(&[stream])).unwrap();
    let remuxing = Remuxing {
        path,
        input_options: Vec::new(),
        codecs: Vec::new(),
        filters: Vec::new(),
        moved_nanos: -10_000_000_000,
        moved_from: Vec::new(),
        starts_nanos: 0,
        ends_nanos: None,
        sound: Vec::new(),
        subtitles: None,
        scratch: None,
        dolby_vision: Vec::new(),
        clock: PipedClock::TransportStream,
        avi_pictures: Vec::new(),
        text_copy: None,
        bare_mpeg_video: false,
        ogg_packets: None,
    };
    let asked = [AskedOfPipe {
        stream: 0,
        label: "0",
    }];
    let cancel = AtomicBool::new(false);
    let mut progress = |_: f32| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let mut file = PipedFile::open(&testing::ffmpeg(), &remuxing, &asked, 0, &watch).unwrap();

    let mut given = 0;
    let failure = loop {
        match file.next_track() {
            Ok(Some(_)) => {}
            Ok(None) => break None,
            Err(failure) => break Some(failure),
        }
        match file.next_packet() {
            Ok(Some(_)) => given += 1,
            Ok(None) => break None,
            Err(failure) => break Some(failure),
        }
    };

    match failure {
        Some(MuxError::Failed(reason)) => assert!(reason.contains("changed a time"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert!(given < STEPPED_FRAMES, "{given} frames given");
}
