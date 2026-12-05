use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::MuxError;
use crate::backends::blocking_spawn_child;
use crate::backends::ffmpeg::{Log, error_message, piped_command};
use crate::tools::ToolProgram;
use crate::watched::Watch;

/// What ffmpeg's log says of a stream whose times it changed. ffmpeg
/// writes such a stream and exits with 0
const CHANGED_TIMES: &str = "Non-monotonic DTS";

/// How a line of ffmpeg's log starts that is of a subtitle stream it
/// writes. The segments of a PGS picture each have a decode time, earlier
/// than the picture is shown, and ffmpeg says of each that it changed it.
/// ffmpeg raises the time a picture is shown at only where that time is
/// earlier than the decode time of the packet before it
const OF_A_SUBTITLE_STREAM: &str = "[sost#";

/// What ffmpeg's log says where a read of the source fails midway. ffmpeg
/// ends the stream there and exits with 0 (`fftools/ffmpeg_demux.c`)
const DEMUX_ERROR: &str = "Error during demuxing";

/// What ffmpeg's log says of a stream at a step of the file's clock. With
/// `-copyts` ffmpeg says it only where it moved every later time of the
/// stream by an offset of its own
const MOVED_AT_A_STEP: &str = "timestamp discontinuity";

/// What ffmpeg's Matroska muxer says of a packet without a time. ffmpeg
/// ends its run there
const UNTIMED_PACKET: &str = "Can't write packet with unknown timestamp";

/// How the line of ffmpeg's log starts and ends that names a mapped stream
/// that ffmpeg did not find in the input. Between the two stand the input's
/// number and the stream's index. ffmpeg finds no stream that starts past
/// what it reads of a program stream on its stdin to find the streams
/// [measured, ffmpeg n8.1]
const UNFOUND_MAP: [&str; 2] = ["Failed to set value '0:", "' for option 'map'"];

/// What ffmpeg's stream is read from
pub(super) enum FfmpegOutput {
    Pipe(ChildStdout),
    /// A scratch file that ffmpeg has written
    Scratch(File),
}

impl Read for FfmpegOutput {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            FfmpegOutput::Pipe(pipe) => pipe.read(bytes),
            FfmpegOutput::Scratch(file) => file.read(bytes),
        }
    }
}

/// ffmpeg's stream. Each read of it hears the cancel
pub(super) struct Heard<'w, 'a> {
    pub(super) pipe: FfmpegOutput,
    pub(super) watch: &'w Watch<'a>,
}

impl Read for Heard<'_, '_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.watch.hear()?;
        let read = self.pipe.read(bytes);
        // a cancel kills ffmpeg, which ends a read of its pipe that waits
        self.watch.hear()?;

        read
    }
}

/// What ffmpeg's log says of a run that writes a file on a pipe
#[derive(Default)]
pub(super) struct PipeLog {
    log: Log,
    /// The first line that says ffmpeg changed a time of sound or picture
    changed_times: Option<String>,
    /// The first line that says ffmpeg changed a time of subtitles
    changed_subtitle_time: Option<String>,
    /// The first line that says a read of the source failed
    demux_error: Option<String>,
    /// The first line that says ffmpeg moved the times after a step of the
    /// file's clock
    moved_at_a_step: Option<String>,
    /// The index of a stream that ffmpeg was asked to map and did not find
    unfound_stream: Option<u64>,
}

/// What the read of ffmpeg's stream met, which its log does not say
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct ReadOfStream {
    /// Whether the stream stopped near enough to the file's end that a
    /// packet without a time there is the file's last frame
    pub(super) at_the_end: bool,
    /// Whether a packet of a subtitle track lay at or before the packet
    /// before it on that track
    pub(super) subtitle_did_not_rise: bool,
}

impl PipeLog {
    /// Takes one line of the log
    pub(super) fn read(&mut self, line: &str) {
        match line.trim_start().starts_with(OF_A_SUBTITLE_STREAM) {
            true => keep_first(&mut self.changed_subtitle_time, line, CHANGED_TIMES),
            false => keep_first(&mut self.changed_times, line, CHANGED_TIMES),
        }
        keep_first(&mut self.demux_error, line, DEMUX_ERROR);
        keep_first(&mut self.moved_at_a_step, line, MOVED_AT_A_STEP);
        let [ahead, behind] = UNFOUND_MAP;
        let unfound = line
            .split_once(ahead)
            .and_then(|(_, rest)| rest.split_once(behind));
        if let Some((stream, _)) = unfound.filter(|_| self.unfound_stream.is_none()) {
            self.unfound_stream = stream.parse().ok();
        }

        self.log.read(line);
    }

    /// How the run ended that exited with `code`, whose stream read as
    /// `read` says.
    ///
    /// It fails for a run that failed, for one whose read of the source
    /// failed midway, and for one that moved the times after a step of the
    /// file's clock. It fails for a run that changed a time of sound or
    /// picture. It fails for a run that changed a time of subtitles, where
    /// a subtitle's time did not rise.
    ///
    /// A run that stopped near the file's end at a packet without a time
    /// read all the file gives: `true`, and the job warns of it
    pub(super) fn outcome(&self, code: Option<i32>, read: ReadOfStream) -> Result<bool, MuxError> {
        let untimed = |error: &String| error.contains(UNTIMED_PACKET);
        let ends_untimed = read.at_the_end && self.log.errors.iter().any(untimed);
        if code != Some(0) && !ends_untimed {
            return Err(failed(&self.log));
        }

        if let Some(line) = &self.demux_error {
            let reason = format!("ffmpeg could not read all of the source: {line}");
            return Err(MuxError::Failed(reason));
        }

        if let Some(line) = &self.moved_at_a_step {
            let reason = format!("the source's times step, and ffmpeg moved what follows: {line}");
            return Err(MuxError::Failed(reason));
        }

        let subtitle_time =
            (self.changed_subtitle_time.as_ref()).filter(|_| read.subtitle_did_not_rise);
        match self.changed_times.as_ref().or(subtitle_time) {
            Some(line) => Err(MuxError::Failed(format!(
                "ffmpeg changed a time of the source as it read it: {line}"
            ))),
            None => Ok(code != Some(0)),
        }
    }
}

/// Keeps `line` of ffmpeg's log in `kept`, where it says `says` and `kept`
/// holds no line yet. The line is kept without the addresses of its
/// contexts
fn keep_first(kept: &mut Option<String>, line: &str, says: &str) {
    if kept.is_none() && line.contains(says) {
        *kept = Some(error_message(line));
    }
}

fn read_log(stderr: ChildStderr) -> PipeLog {
    let mut read = PipeLog::default();
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        read.read(&String::from_utf8_lossy(&line));
        line.clear();
    }

    read
}

/// What writes the source to ffmpeg's stdin, on a thread of its own. It
/// closes the stdin at the source's end. It fails with a worded reason
/// where the source cannot be read. It ends without a failure where ffmpeg
/// stops reading
pub(super) type Feed = Box<dyn FnOnce(ChildStdin) -> Result<(), String> + Send>;

/// How long the end of a read waits for the thread that writes ffmpeg's
/// stdin. ffmpeg has ended by then, and the thread ends at its next write.
/// A read of the source that stalls, as one of a network share that
/// stopped answering, holds the thread longer. The read goes on without it
const FEED_ENDS_WITHIN: Duration = Duration::from_secs(1);

/// The thread that writes ffmpeg's stdin. It tells how it ended on `ended`
struct FeedThread {
    thread: JoinHandle<()>,
    ended: Receiver<Result<(), String>>,
}

/// The ffmpeg of a pipe, with the thread that reads its log, and the thread
/// that writes its stdin where it reads the source there. A message of it
/// does not name the file: the mux names an extra in each message of its
/// read
pub(super) struct Ffmpeg {
    /// A cancel kills it from another thread
    child: Arc<Mutex<Child>>,
    log: Option<JoinHandle<PipeLog>>,
    feed: Option<FeedThread>,
    /// Each stream of the input that ffmpeg maps, by its index, as the job's
    /// messages name its track
    labels: Vec<(u64, String)>,
}

impl Ffmpeg {
    /// Starts `ffmpeg` with `args`, which map the input's streams that
    /// `labels` name. Gives the ffmpeg started and its stdout. Where `feed`
    /// is given, it writes ffmpeg's stdin. A cancel kills the ffmpeg
    /// started, and a write to its stdin then fails
    pub(super) fn start(
        ffmpeg: &ToolProgram,
        args: &[OsString],
        feed: Option<Feed>,
        labels: Vec<(u64, String)>,
        watch: &Watch<'_>,
    ) -> Result<(Ffmpeg, ChildStdout), MuxError> {
        let mut command = piped_command(ffmpeg, &[], args);
        if feed.is_none() {
            command.stdin(Stdio::null());
        }

        let mut child = blocking_spawn_child(&mut command).map_err(|error| {
            MuxError::Failed(format!("ffmpeg did not start to read the source: {error}"))
        })?;
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let stdin = child.stdin.take();
        let log = thread::spawn(move || read_log(stderr));
        let feed = feed.zip(stdin).map(|(feed, stdin)| {
            let (tell, ended) = mpsc::channel();
            let thread = thread::spawn(move || {
                let _ = tell.send(feed(stdin));
            });
            FeedThread { thread, ended }
        });
        let child = Arc::new(Mutex::new(child));
        watch.kill_at_cancel(&child);
        let ffmpeg = Ffmpeg {
            child,
            log: Some(log),
            feed,
            labels,
        };
        // a cancel ahead of the kill's watch kills no ffmpeg. The drop of
        // `ffmpeg` kills this one
        watch.hear()?;

        Ok((ffmpeg, stdout))
    }

    /// The child, also after a thread panicked with the lock held
    fn child(&self) -> MutexGuard<'_, Child> {
        self.child.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for ffmpeg, which has closed its stdout, and gives how its run
    /// ended (`PipeLog::outcome`). `stream` is what the read of its stream
    /// met. A source that could not be read fails the run first: ffmpeg's
    /// stdin ended there
    pub(super) fn finish(&mut self, stream: ReadOfStream) -> Result<bool, MuxError> {
        let read = self.log.take().and_then(|log| log.join().ok());
        let code = self.child().wait().ok().and_then(|status| status.code());
        self.end_the_feed()?;

        read.map_or(Ok(false), |read| read.outcome(code, stream))
    }

    /// Waits up to `FEED_ENDS_WITHIN` for the thread that writes ffmpeg's
    /// stdin. ffmpeg has ended, so a write fails. Fails with the thread's
    /// reason. A thread that has not ended by then is left to end alone
    fn end_the_feed(&mut self) -> Result<(), MuxError> {
        let Some(feed) = self.feed.take() else {
            return Ok(());
        };

        match feed.ended.recv_timeout(FEED_ENDS_WITHIN) {
            Ok(fed) => {
                let _ = feed.thread.join();
                fed.map_err(MuxError::Failed)
            }
            Err(RecvTimeoutError::Timeout) => Ok(()),
            Err(RecvTimeoutError::Disconnected) => Err(MuxError::Failed(
                "the write of the source to ffmpeg stopped".to_owned(),
            )),
        }
    }

    /// The failure of a read of the pipe that `error` stopped. A source
    /// that could not be read says more than ffmpeg's errors do. ffmpeg's
    /// own errors say more than a stream that ends early does. A track whose
    /// stream ffmpeg did not find is named
    pub(super) fn stopped(&mut self, error: muxkit::Error) -> MuxError {
        let error = MuxError::from(error);
        if matches!(error, MuxError::Cancelled) {
            return error;
        }

        // ffmpeg may wait on a pipe that nothing reads any more
        let _ = self.child().kill();
        let read = self.log.take().and_then(|log| log.join().ok());
        let _ = self.child().wait();
        if let Err(unread) = self.end_the_feed() {
            return unread;
        }

        let unfound = read.as_ref().and_then(|read| read.unfound_stream);
        let mut labels = self.labels.iter();
        let unfound = unfound.and_then(|stream| labels.find(|(of, _)| *of == stream));
        if let Some((_, label)) = unfound {
            return MuxError::Failed(format!(
                "ffmpeg did not read the source: it found no track {label} in the part of the \
                 source it reads to find the tracks. The track starts later in the source"
            ));
        }

        match read {
            Some(read) if read.log.error_count > 0 => failed(&read.log),
            _ => match error {
                MuxError::Failed(reason) => {
                    MuxError::Failed(format!("ffmpeg's stream of the source: {reason}"))
                }
                other => other,
            },
        }
    }
}

/// The failure of an ffmpeg whose log is `log`
fn failed(log: &Log) -> MuxError {
    let errors = log.failure_errors();
    let reason = match errors.is_empty() {
        true => "it gave no reason".to_owned(),
        false => errors.join("; "),
    };

    MuxError::Failed(format!("ffmpeg did not read the source: {reason}"))
}

impl Drop for Ffmpeg {
    fn drop(&mut self) {
        let mut child = self.child();
        let _ = child.kill();
        let _ = child.wait();
        drop(child);
        // a write to the stdin of the ffmpeg killed fails
        let _ = self.end_the_feed();
    }
}
