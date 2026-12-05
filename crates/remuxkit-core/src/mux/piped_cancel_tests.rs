//! A cancel of a mux whose ffmpeg writes nothing for long, or reads nothing
//! for long: ffmpeg is killed, and the job ends at once

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::piped_joined_tests::cells;
use super::piped_tests::{ac3_frames, ac3_stream, piped_job};
use super::{Mux, MuxError, PipedClock, Source, mux};
use crate::testing::{self, TS_TICKS_PER_SECOND, mpeg_ts};

/// How long after the mux starts the test cancels it. ffmpeg has started
/// by then, and reads the file
const CANCELLED_AFTER: Duration = Duration::from_millis(300);

/// How long a cancelled mux may take to end. ffmpeg would write nothing for
/// 20 s yet
const ENDS_WITHIN: Duration = Duration::from_secs(5);

/// A transport stream of two tracks of AC-3, from 10 s into the stream's
/// clock. The first runs a second. The second has one frame then, and one
/// more at 30 s
pub(super) fn second_track_far_off(dir: &Path) -> PathBuf {
    let frames = ac3_frames(dir);
    let early = ac3_stream(0x100, 10 * TS_TICKS_PER_SECOND, &frames);
    let mut late = ac3_stream(0x101, 10 * TS_TICKS_PER_SECOND, &frames[..2]);
    late.units[1].pts = Some(30 * TS_TICKS_PER_SECOND);
    let path = dir.join("far.ts");
    std::fs::write(&path, mpeg_ts(&[early, late])).unwrap();

    path
}

/// `job`, whose ffmpeg reads its file no faster than the file plays. ffmpeg
/// holds each packet of a stream back until as long after the stream's
/// first packet as the file has it [measured]
pub(super) fn read_as_it_plays(mut job: Mux) -> Mux {
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        panic!("{:?}", job.sources[0]);
    };
    remuxing.input_options = ["-readrate", "1"].map(str::to_owned).to_vec();

    job
}

/// What the mux of `job` ends with when it is cancelled `CANCELLED_AFTER`
/// its start, and how long after the cancel it ends. It fails the test
/// where the mux does not end within `ENDS_WITHIN`
pub(super) fn cancelled_midway(job: Mux) -> (Result<Vec<String>, MuxError>, Duration) {
    let cancel = Arc::new(AtomicBool::new(false));
    let (sent, ended) = mpsc::channel();
    let heard = Arc::clone(&cancel);
    std::thread::spawn(move || {
        let ended = mux(&job, &testing::ffmpeg(), &mut |_| {}, &heard);
        let _ = sent.send(ended);
    });

    std::thread::sleep(CANCELLED_AFTER);
    let at = Instant::now();
    cancel.store(true, Relaxed);
    match ended.recv_timeout(ENDS_WITHIN) {
        Ok(ended) => (ended, at.elapsed()),
        Err(_) => panic!("the mux did not end within {ENDS_WITHIN:?} of the cancel"),
    }
}

/// ffmpeg writes nothing on its pipe while it reads a stretch of the file
/// that holds no kept track. A read of the pipe waits, and hears no cancel
/// until ffmpeg writes. The cancel kills ffmpeg, which ends the read
#[test]
fn a_cancel_while_ffmpeg_writes_nothing_ends_the_mux_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = second_track_far_off(dir.path());
    let job = read_as_it_plays(piped_job(path, -10_000_000_000, &[1]));

    let (ended, took) = cancelled_midway(job);

    assert!(matches!(ended, Err(MuxError::Cancelled)), "{ended:?}");
    assert!(took < ENDS_WITHIN, "{took:?}");
}

/// remuxkit writes a program stream to ffmpeg's stdin from a thread of its
/// own. An ffmpeg that reads its input no faster than it plays stops
/// reading 800 s of it, and the write waits. The cancel kills ffmpeg, the
/// write fails, and the mux ends at once
#[test]
fn a_cancel_while_ffmpeg_stops_reading_a_program_stream_ends_the_mux_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let parts: Vec<(u64, u64)> = (0..400).map(|nth| (2000 * nth, 2000 * nth)).collect();
    let path = cells(dir.path(), &parts);
    let mut job = piped_job(path, 0, &[0, 1, 2]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.input_options = ["-fflags", "+genpts", "-readrate", "1"]
        .map(str::to_owned)
        .to_vec();
    remuxing.clock = PipedClock::ProgramStream;

    let (ended, took) = cancelled_midway(job);

    assert!(matches!(ended, Err(MuxError::Cancelled)), "{ended:?}");
    assert!(took < ENDS_WITHIN, "{took:?}");
}
