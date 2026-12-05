//! The thread that writes a program stream to ffmpeg's stdin. Where the
//! read of the source stalls, as one of a network share that stopped
//! answering, the read of ffmpeg's stream ends at a failure or a cancel
//! within a short bound, and the thread ends once the read of the source
//! goes on

use std::io::{self, Read};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use super::piped_ffmpeg::{Feed, Ffmpeg};
use super::piped_steps_back::{WrittenAhead, feed_with_steps_written_ahead};
use crate::backends::ffmpeg::{PipedInput, PipedStream, matroska_pipe_args};
use crate::testing;
use crate::watched::Watch;

/// How long the read of ffmpeg's stream may take to end where the feed
/// stalls. The feed's own bound is a second
const ENDS_WITHIN: Duration = Duration::from_secs(5);

/// A source whose read waits until it is told to go on, and then ends
struct Stalled {
    go: Receiver<()>,
}

impl Read for Stalled {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        let _ = self.go.recv();
        Ok(0)
    }
}

/// A feed of a source that stalls. Gives the feed, what tells its source to
/// go on, and what hears that the feed's thread has ended
fn stalled_feed() -> (Feed, Sender<()>, Receiver<()>) {
    let (go, stalled) = mpsc::channel();
    let (ended, heard) = mpsc::channel();
    let feed: Feed = Box::new(move |stdin| {
        let written = Mutex::new(WrittenAhead::default());
        let fed = feed_with_steps_written_ahead(Stalled { go: stalled }, stdin, &written);
        let _ = ended.send(());
        fed
    });

    (feed, go, heard)
}

/// ffmpeg reading a program stream on its stdin, fed by `feed`
fn ffmpeg_fed(feed: Feed, watch: &Watch<'_>) -> Ffmpeg {
    let streams = [PipedStream {
        stream: 0,
        codec: None,
        filter: None,
        keeps_frames_ahead_of_a_keyframe: false,
    }];
    let args = matroska_pipe_args(PipedInput::ProgramStreamOnStdin, &[], &streams);
    let (ffmpeg, _stdout) =
        Ffmpeg::start(&testing::ffmpeg(), &args, Some(feed), Vec::new(), watch).unwrap();

    ffmpeg
}

/// Runs `end` on `ffmpeg` on a thread of its own. Gives whether it
/// returned within `ENDS_WITHIN`. The source is then told to go on, so a
/// thread that waits on it ends
fn ends_in_time(ffmpeg: Ffmpeg, end: fn(Ffmpeg), go: &Sender<()>) -> bool {
    let (done, returned) = mpsc::channel();
    std::thread::spawn(move || {
        end(ffmpeg);
        let _ = done.send(());
    });
    let in_time = returned.recv_timeout(ENDS_WITHIN).is_ok();
    go.send(()).unwrap();

    in_time
}

/// A failure of the read of ffmpeg's stream kills ffmpeg
#[test]
fn a_failure_of_the_read_does_not_wait_on_a_source_that_stalls() {
    let cancel = AtomicBool::new(false);
    let mut progress = |_: f32| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let (feed, go, ended) = stalled_feed();
    let ffmpeg = ffmpeg_fed(feed, &watch);

    let stop = |mut ffmpeg: Ffmpeg| {
        ffmpeg.stopped(muxkit::Error::Format("the stream ends early".to_owned()));
    };

    assert!(ends_in_time(ffmpeg, stop, &go));
    assert!(ended.recv_timeout(ENDS_WITHIN).is_ok());
}

/// A cancel drops the read, and with it ffmpeg
#[test]
fn a_cancel_does_not_wait_on_a_source_that_stalls() {
    let cancel = AtomicBool::new(false);
    let mut progress = |_: f32| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let (feed, go, ended) = stalled_feed();
    let ffmpeg = ffmpeg_fed(feed, &watch);

    assert!(ends_in_time(ffmpeg, drop, &go));
    assert!(ended.recv_timeout(ENDS_WITHIN).is_ok());
}
