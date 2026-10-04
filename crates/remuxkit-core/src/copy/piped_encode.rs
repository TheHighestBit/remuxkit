use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use super::{Encoding, Failure};
use crate::backends::ffmpeg::{Log, piped_command, read_log_blocking};
use crate::dovi;
use crate::matroska::{self, Copier, Encoded, EncodedStream};
use crate::spec::TrackRef;

/// What the reader thread sends. It is the next entry or block of the
/// encoded stream, or the error that stopped the reading
type Returned = Result<Encoded, matroska::Error>;

/// The running ffmpeg of one `Encoding`, with its stdin, stdout and stderr
/// on pipes.
///
/// A thread reads the encoded stream as it arrives on stdout, and sends
/// what it finds over a channel without a bound. A bound could stall the
/// copy for good. The copy would wait on ffmpeg's stdin, ffmpeg on its
/// stdout, and the reader on the channel. Only the copy empties the
/// channel. Another thread reads the log on stderr
pub(super) struct PipedEncode {
    fed: u64,
    track: TrackRef,
    child: Arc<Mutex<Child>>,
    /// `None` once the feed has ended
    stdin: Option<ChildStdin>,
    returned: Receiver<Returned>,
    /// The encoded stream has ended, and the copier has been told
    stream_ended: bool,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<Log>>,
}

/// Kills the ffmpeg of one `PipedEncode` from another thread
pub(super) struct Killer(Arc<Mutex<Child>>);

impl Killer {
    pub(super) fn kill(&self) {
        let _ = lock_child(&self.0).kill();
    }
}

impl PipedEncode {
    /// Starts the ffmpeg of `encoding`, run from the path `ffmpeg`
    pub(super) fn spawn(ffmpeg: &Path, encoding: &Encoding) -> Result<PipedEncode, Failure> {
        let mut child = piped_command(ffmpeg, &encoding.args)
            .spawn()
            .map_err(|error| {
                dovi::Failure::Stream(format!("ffmpeg could not be started: {error}"))
            })?;
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");

        let (found, returned) = mpsc::channel();
        let stdout_reader = thread::spawn(move || read_stream(stdout, &found));
        let tracks = encoding.tracks.clone();
        let stderr_reader = thread::spawn(move || read_log_blocking(stderr, tracks));

        Ok(PipedEncode {
            fed: encoding.fed,
            track: encoding.track,
            child: Arc::new(Mutex::new(child)),
            stdin: Some(stdin),
            returned,
            stream_ended: false,
            stdout_reader: Some(stdout_reader),
            stderr_reader: Some(stderr_reader),
        })
    }

    /// The input number of the track ffmpeg is fed
    pub(super) fn fed(&self) -> u64 {
        self.fed
    }

    pub(super) fn killer(&self) -> Killer {
        Killer(Arc::clone(&self.child))
    }

    /// Writes `bytes`, the next part of the feed, to ffmpeg's stdin. Blocks
    /// while ffmpeg is busy. A write fails when ffmpeg has stopped reading,
    /// and that fails the copy
    pub(super) fn feed(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        let Some(stdin) = &mut self.stdin else {
            let ended = format!("track {} has a block after its feed ended", self.fed);
            return Err(dovi::Failure::Stream(ended).into());
        };

        if stdin.write_all(bytes).is_err() {
            return Err(self.stopped_early());
        }

        Ok(())
    }

    /// Ends the feed. ffmpeg then writes the blocks it kept back, ends its
    /// stream and exits
    pub(super) fn close_feed(&mut self) {
        self.stdin = None;
    }

    /// Gives `copier` the entries and the blocks ffmpeg has returned so
    /// far. Does not wait for more
    pub(super) fn splice_returned(&mut self, copier: &mut Copier) -> Result<(), Failure> {
        while !self.stream_ended {
            match self.returned.try_recv() {
                Ok(returned) => self.splice(returned, copier)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.end_stream(copier)?,
            }
        }

        Ok(())
    }

    /// Ends the feed, gives `copier` the rest of the encoded stream and
    /// waits for ffmpeg to exit. Returns the warnings of the run. An exit
    /// code other than 0 fails
    pub(super) fn finish(mut self, copier: &mut Copier) -> Result<Vec<String>, Failure> {
        self.close_feed();
        while !self.stream_ended {
            match self.returned.recv() {
                Ok(returned) => self.splice(returned, copier)?,
                Err(_) => self.end_stream(copier)?,
            }
        }

        let (code, log) = self.wait();
        if code != Some(0) {
            let errors = log.errors.into();
            return Err(Failure::Encode { code, errors });
        }

        // several ffmpegs run in one copy, so the warning names its track
        let concealed = log.concealed_warning();
        let concealed = concealed.map(|warning| format!("audio #{}: {warning}", self.track));

        Ok(concealed.into_iter().chain(log.change_warnings()).collect())
    }

    fn splice(&mut self, returned: Returned, copier: &mut Copier) -> Result<(), Failure> {
        match returned {
            Ok(Encoded::Entry { number, data }) => {
                copier.take_encoded_entry(self.fed, number, &data)?;
            }
            Ok(Encoded::Block(block)) => copier.splice(self.fed, block)?,
            Err(error) => return Err(self.stream_failed(error)),
        }

        Ok(())
    }

    /// Tells `copier` that the encoded stream has ended. A stream that
    /// ends before its feed does means ffmpeg stopped early. That fails
    /// the copy
    fn end_stream(&mut self, copier: &mut Copier) -> Result<(), Failure> {
        if self.stdin.is_some() {
            return Err(self.stopped_early());
        }

        self.stream_ended = true;
        copier.note_encode_ended(self.fed)?;

        Ok(())
    }

    /// The failure of an ffmpeg that stopped before its feed ended. Waits
    /// for ffmpeg to exit. The failure holds ffmpeg's exit code and the
    /// last error lines of its log
    fn stopped_early(&mut self) -> Failure {
        self.close_feed();
        let (code, log) = self.wait();
        let mut errors: Vec<String> = log.errors.into();
        // an exit code of 0 and no error line would say nothing
        if code == Some(0) {
            let track = self.track;
            errors.push(format!(
                "ffmpeg exited before the feed of audio #{track} ended"
            ));
        }

        Failure::Encode { code, errors }
    }

    /// The failure of an encoded stream that cannot be read further
    /// because of `error`. Waits for ffmpeg to exit. When ffmpeg failed,
    /// the failure is ffmpeg's exit code and error lines. Otherwise the
    /// failure is `error`
    fn stream_failed(&mut self, error: matroska::Error) -> Failure {
        self.close_feed();
        match self.wait() {
            (Some(0), _) => error.into(),
            (code, log) => Failure::Encode {
                code,
                errors: log.errors.into(),
            },
        }
    }

    /// Waits for ffmpeg to exit. Returns its exit code and its log.
    ///
    /// ffmpeg holds its stdout and its stderr open until it exits, and the
    /// threads that read them end then. Those threads are waited for
    /// first. The lock on the child is only taken once they have ended, so
    /// a `Killer` can still kill an ffmpeg that does not exit
    fn wait(&mut self) -> (Option<i32>, Log) {
        if let Some(reader) = self.stdout_reader.take() {
            let _ = reader.join();
        }

        let log = self.stderr_reader.take().and_then(|log| log.join().ok());
        let exited = lock_child(&self.child).wait();

        (
            exited.ok().and_then(|status| status.code()),
            log.unwrap_or_default(),
        )
    }
}

impl Drop for PipedEncode {
    /// Kills an ffmpeg that still runs and waits for it to exit. The files
    /// it wrote are closed by then
    fn drop(&mut self) {
        self.close_feed();
        let _ = lock_child(&self.child).kill();
        self.wait();
    }
}

/// The child, also after a thread panicked with the lock held
fn lock_child(child: &Mutex<Child>) -> MutexGuard<'_, Child> {
    child.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads the encoded stream on `stdout` to its end and sends what it holds
/// to `found`. A stream that cannot be read further is sent as its error.
/// The rest of `stdout` is then read and dropped, so ffmpeg never waits on
/// a full pipe
fn read_stream(mut stdout: ChildStdout, found: &Sender<Returned>) {
    if let Err(error) = send_stream(&mut stdout, found) {
        let _ = found.send(Err(error));
    }

    let _ = io::copy(&mut stdout, &mut io::sink());
}

/// Sends each entry and block of the encoded stream on `stdout` to `found`
fn send_stream(stdout: &mut ChildStdout, found: &Sender<Returned>) -> Result<(), matroska::Error> {
    let mut stdout = BufReader::new(stdout);
    // an ffmpeg that only writes extractions writes nothing to its stdout
    if stdout.fill_buf()?.is_empty() {
        return Ok(());
    }

    let mut stream = EncodedStream::open(stdout)?;
    while let Some(next) = stream.next()? {
        // the copy has failed, and no longer takes the stream
        if found.send(Ok(next)).is_err() {
            break;
        }
    }

    Ok(())
}
