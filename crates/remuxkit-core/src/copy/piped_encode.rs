use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use super::{Encoding, Failure};
use crate::backends::blocking_spawn_child;
use crate::backends::ffmpeg::{
    DecoderFallback, Log, MOST_REORDERED_FRAMES, leading_frames_warning, piped_command,
    read_decode_log_blocking, read_log_blocking,
};
use crate::dovi::{self, SplicedCarry, SplicedGpuStreamPatch};
use crate::matroska::{self, Copier, Encoded, EncodedBlock, EncodedStream, FeedPart};
use crate::probe::TrackKind;
use crate::spec::CodecEncoder;
use crate::tools::ToolProgram;

/// What the reader thread sends. It is the next entry or block of the
/// encoded stream, or the error that stopped the reading
type Returned = Result<Encoded, matroska::Error>;

/// The running ffmpeg of one `Encoding`, with its stdin, stdout and stderr
/// on pipes. Where the encoding has a `rewrap`, a second ffmpeg reads the
/// first one's stdout, and the encoded stream is on the second's.
///
/// A thread reads the encoded stream as it arrives on stdout, and sends
/// what it finds over a channel without a bound. A bound could stall the
/// copy for good. The copy would wait on ffmpeg's stdin, ffmpeg on its
/// stdout, and the reader on the channel. Only the copy empties the
/// channel. Another thread reads the log on stderr
pub(super) struct PipedEncode {
    fed: u64,
    /// How a message names the fed track: `video #0`
    name: String,
    is_video: bool,
    /// What rewrites each returned block before the block is spliced.
    /// `None` splices the blocks as ffmpeg returned them
    rewrite: Option<FrameRewrite>,
    fed_block_count: u64,
    returned_block_count: u64,
    /// The ffmpeg fed the track
    encode: LoggedChild,
    /// The ffmpeg that rewraps the encode's NUT into Matroska. `None` when
    /// the encode writes Matroska itself
    rewrap: Option<LoggedChild>,
    /// `None` once the feed has ended
    stdin: Option<ChildStdin>,
    returned: Receiver<Returned>,
    /// The encoded stream has ended, and the copier has been told
    stream_ended: bool,
    stdout_reader: Option<JoinHandle<()>>,
}

/// What writes into the frames an encode returns
enum FrameRewrite {
    /// The carry of the fed track's metadata
    Carry(Box<SplicedCarry<EncodedBlock>>),
    /// The patch of a GPU encode that carries nothing dynamic
    GpuStreamPatch(SplicedGpuStreamPatch),
}

/// An ffmpeg of an encode, with the thread that reads its log on stderr
struct LoggedChild {
    child: Arc<Mutex<Child>>,
    stderr_reader: Option<JoinHandle<Log>>,
}

impl LoggedChild {
    fn new(child: Child, stderr_reader: JoinHandle<Log>) -> LoggedChild {
        LoggedChild {
            child: Arc::new(Mutex::new(child)),
            stderr_reader: Some(stderr_reader),
        }
    }

    /// Waits for the ffmpeg to exit. Returns its exit code and its log.
    /// The log is empty once the ffmpeg has been waited for.
    ///
    /// ffmpeg holds its stderr open until it exits, and the thread that
    /// reads it ends then. That thread is waited for first. The lock on the
    /// child is only taken once it has ended, so a `Killer` can still kill
    /// an ffmpeg that does not exit
    fn wait(&mut self) -> Exit {
        let log = self.stderr_reader.take().and_then(|log| log.join().ok());
        let exited = lock_child(&self.child).wait();

        Exit {
            code: exited.ok().and_then(|status| status.code()),
            log: log.unwrap_or_default(),
        }
    }
}

/// How an ffmpeg of an encode exited
struct Exit {
    code: Option<i32>,
    log: Log,
}

impl Exit {
    fn failed(&self) -> bool {
        self.code != Some(0)
    }
}

/// Starts the ffmpeg of `args` that rewraps `encoded`, the NUT on the
/// stdout of an encode's ffmpeg, into Matroska. Returns it with its stdout.
/// On Windows, std copies `encoded` to the ffmpeg's stdin on a thread of
/// its own, which ends once `encoded` does
fn spawn_rewrap(
    ffmpeg: &ToolProgram,
    args: &[OsString],
    encoded: ChildStdout,
) -> io::Result<(LoggedChild, ChildStdout)> {
    let mut command = piped_command(ffmpeg, &[], args);
    command.stdin(encoded);
    let mut child = blocking_spawn_child(&mut command)?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let stderr_reader = thread::spawn(move || read_log_blocking(stderr, Log::default()));

    Ok((LoggedChild::new(child, stderr_reader), stdout))
}

/// Kills the ffmpegs of one `PipedEncode` from another thread
pub(super) struct Killer(Vec<Arc<Mutex<Child>>>);

impl Killer {
    pub(super) fn kill(&self) {
        for child in &self.0 {
            let _ = lock_child(child).kill();
        }
    }
}

impl PipedEncode {
    /// Starts the ffmpeg of `encoding`, and the ffmpeg that rewraps its
    /// stream where the encoding has a `rewrap`. `coder_args` pick a video
    /// encode's decoder and open the GPU a GPU encode runs on. `carry` is
    /// the carry of the fed track, when it has one. `fallback` is what the
    /// run says once its hardware decoder failed to start. ffmpeg's log
    /// then sets `left_hardware`
    pub(super) fn spawn(
        ffmpeg: &ToolProgram,
        coder_args: &[OsString],
        encoding: &Encoding,
        carry: Option<SplicedCarry<EncodedBlock>>,
        fallback: Option<DecoderFallback>,
        left_hardware: &Arc<AtomicBool>,
    ) -> Result<PipedEncode, Failure> {
        let mut command = piped_command(ffmpeg, coder_args, &encoding.args);
        let mut child = blocking_spawn_child(&mut command).map_err(|error| {
            dovi::Failure::Stream(format!("ffmpeg could not be started: {error}"))
        })?;
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let (stdout, rewrap) = match &encoding.rewrap {
            None => (stdout, None),
            Some(args) => match spawn_rewrap(ffmpeg, args, stdout) {
                Ok((rewrap, rewrapped)) => (rewrapped, Some(rewrap)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let failed = format!(
                        "the ffmpeg that turns the encode of {} into Matroska could not be \
                         started: {error}",
                        encoding.name()
                    );
                    return Err(dovi::Failure::Stream(failed).into());
                }
            },
        };

        let (found, returned) = mpsc::channel();
        let stdout_reader = thread::spawn(move || read_stream(stdout, &found));
        let gpu_encoder = (encoding.encoder).and_then(CodecEncoder::gpu_ffmpeg_encoder);
        let log = Log::of(encoding.tracks.clone(), gpu_encoder).with_decoder_fallback(fallback);
        let left_hardware = Arc::clone(left_hardware);
        let stderr_reader = thread::spawn(move || {
            read_decode_log_blocking(stderr, log, || left_hardware.store(true, Relaxed))
        });

        Ok(PipedEncode {
            fed: encoding.fed,
            name: encoding.name(),
            is_video: encoding.kind == TrackKind::Video,
            rewrite: carry
                .map(|carry| FrameRewrite::Carry(Box::new(carry)))
                .or_else(|| {
                    let patch = encoding.gpu_stream_patch.map(SplicedGpuStreamPatch::new);
                    patch.map(FrameRewrite::GpuStreamPatch)
                }),
            fed_block_count: 0,
            returned_block_count: 0,
            encode: LoggedChild::new(child, stderr_reader),
            rewrap,
            stdin: Some(stdin),
            returned,
            stream_ended: false,
            stdout_reader: Some(stdout_reader),
        })
    }

    /// The input number of the track ffmpeg is fed
    pub(super) fn fed(&self) -> u64 {
        self.fed
    }

    pub(super) fn killer(&self) -> Killer {
        let children = std::iter::once(&self.encode).chain(&self.rewrap);

        Killer(children.map(|logged| Arc::clone(&logged.child)).collect())
    }

    /// Writes `part`, the next part of the feed, to ffmpeg's stdin. Blocks
    /// while ffmpeg is busy. A write fails when ffmpeg has stopped reading,
    /// and that fails the copy. The carry takes the part's frames first,
    /// so it knows each frame before ffmpeg can return it. `copier` is
    /// the copy the part came from
    pub(super) fn feed(&mut self, part: &FeedPart, copier: &Copier) -> Result<(), Failure> {
        self.fed_block_count += part.block_count;
        if let Some(FrameRewrite::Carry(carry)) = &mut self.rewrite {
            if !carry.has_source_codec_private() && !part.frames.is_empty() {
                let Some(hvcc) = copier.fed_codec_private(self.fed)? else {
                    let missing = format!("{} has no codec private data", self.name);
                    return Err(dovi::Failure::Stream(missing).into());
                };
                carry.source_codec_private(hvcc)?;
            }

            let tick = copier.timestamp_scale();
            for (time, frame) in &part.frames {
                carry.source_frame(time.saturating_mul(tick), frame)?;
            }
        }

        let Some(stdin) = &mut self.stdin else {
            let ended = format!("track {} has a block after its feed ended", self.fed);
            return Err(dovi::Failure::Stream(ended).into());
        };

        if stdin.write_all(&part.bytes).is_err() {
            return Err(self.stopped_early());
        }

        Ok(())
    }

    /// Ends the feed. ffmpeg then writes the blocks it kept back, ends its
    /// stream and exits. The carry learns that the source has ended
    pub(super) fn end_feed(&mut self) -> Result<(), Failure> {
        self.close_stdin();
        if let Some(FrameRewrite::Carry(carry)) = &mut self.rewrite {
            carry.end_source()?;
        }

        Ok(())
    }

    /// Closes ffmpeg's stdin. ffmpeg reads that as the end of its feed
    fn close_stdin(&mut self) {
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

        // a frame fed since the last call may have brought the metadata a
        // returned block waited for
        self.splice_carried(copier)
    }

    /// Ends the feed, gives `copier` the rest of the encoded stream and
    /// waits for ffmpeg to exit, and for the ffmpeg that rewraps its
    /// stream. Returns the warnings of the run. An exit code other than 0
    /// fails
    pub(super) fn finish(mut self, copier: &mut Copier) -> Result<Vec<String>, Failure> {
        self.end_feed()?;
        while !self.stream_ended {
            match self.returned.recv() {
                Ok(returned) => self.splice(returned, copier)?,
                Err(_) => self.end_stream(copier)?,
            }
        }

        let (encode, rewrap) = self.wait();
        if let Some(failure) = self.exit_failure(&encode, rewrap.as_ref()) {
            return Err(failure);
        }

        // several ffmpegs run in one copy, so the warnings name their track
        let log = encode.log;
        let mut warnings: Vec<String> = (log.trackless_warnings())
            .map(|warning| format!("{}: {warning}", self.name))
            .collect();
        warnings.extend(log.change_warnings());
        warnings.extend_from_slice(log.decoder_fallback_warnings());

        // a carry gives the leading-frames warning itself, from the
        // frames' times
        match self.rewrite.take() {
            Some(FrameRewrite::Carry(carry)) => warnings.extend(carry.finish()?),
            _ => warnings.extend(self.missing_blocks_warning()),
        }

        Ok(warnings)
    }

    /// The warning of a video encode that returned fewer blocks than it
    /// was fed. A stream that starts on an open GOP has leading frames no
    /// decoder can show, and the encode leaves them out. More missing
    /// blocks than a decoder reorders are not leading frames. Verify
    /// reports them
    fn missing_blocks_warning(&self) -> Option<String> {
        let missing = (self.fed_block_count).checked_sub(self.returned_block_count)?;
        let leading = self.is_video
            && self.returned_block_count > 0
            && (1..=MOST_REORDERED_FRAMES).contains(&missing);

        leading.then(|| leading_frames_warning(&self.name, missing))
    }

    fn splice(&mut self, returned: Returned, copier: &mut Copier) -> Result<(), Failure> {
        match returned {
            Ok(Encoded::Entry { number, mut data }) => {
                if let Some(rewrite) = &mut self.rewrite {
                    let Some(hvcc) = matroska::codec_private(&data)? else {
                        let name = &self.name;
                        let missing = format!("the encode of {name} has no codec private data");
                        return Err(dovi::Failure::Stream(missing).into());
                    };
                    let patched = match rewrite {
                        FrameRewrite::Carry(carry) => carry.encoded_codec_private(hvcc)?,
                        FrameRewrite::GpuStreamPatch(patch) => patch.encoded_codec_private(hvcc)?,
                    };
                    // the SPS of the CodecPrivate takes the patch's colour too
                    if let Some(hvcc) = patched {
                        data = matroska::with_codec_private(&data, &hvcc)?;
                    }
                }

                copier.take_encoded_entry(self.fed, number, &data)?;
            }
            Ok(Encoded::Block(block)) => {
                self.returned_block_count += 1;
                match &mut self.rewrite {
                    Some(FrameRewrite::Carry(carry)) => {
                        let time = block.ticks.saturating_mul(block.timestamp_scale);
                        let frame = block.frame()?.to_vec();
                        carry.returned_frame(time, frame, block);
                        self.splice_carried(copier)?;
                    }
                    Some(FrameRewrite::GpuStreamPatch(patch)) => {
                        let frame = patch.rewrite(block.frame()?)?;
                        copier.splice(self.fed, block.with_frame(&frame, None)?)?;
                    }
                    None => copier.splice(self.fed, block)?,
                }
            }
            Err(error) => return Err(self.stream_failed(error)),
        }

        Ok(())
    }

    /// Gives `copier` each returned block the carry has written its
    /// metadata into. The block takes its source frame's time, in the
    /// input's ticks
    fn splice_carried(&mut self, copier: &mut Copier) -> Result<(), Failure> {
        let Some(FrameRewrite::Carry(carry)) = &mut self.rewrite else {
            return Ok(());
        };
        let tick = copier.timestamp_scale().max(1);
        for carried in carry.take_carried()? {
            let time = carried.source_time / tick;
            let block = carried.block.with_frame(&carried.frame, Some(time))?;
            copier.splice(self.fed, block)?;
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
        self.splice_carried(copier)?;
        copier.note_encode_ended(self.fed)?;

        Ok(())
    }

    /// The failure of an ffmpeg that stopped before its feed ended. Waits
    /// for ffmpeg to exit, and for the rewrap's. The failure is
    /// `exit_failure`'s, or says that ffmpeg exited early when each exited
    /// with 0
    fn stopped_early(&mut self) -> Failure {
        self.close_stdin();
        let (encode, rewrap) = self.wait();

        self.exit_failure(&encode, rewrap.as_ref())
            .unwrap_or_else(|| {
                // an exit code of 0 and no error line would say nothing
                let mut errors: Vec<String> = encode.log.errors.into();
                errors.push("ffmpeg exited before its feed ended".to_owned());
                self.failure(encode.code, errors)
            })
    }

    /// The failure of this encode's ffmpeg, with its exit code and the
    /// last error lines of its log. Several ffmpegs run in one copy, so
    /// the first line names the encode's track
    fn failure(&self, code: Option<i32>, log_errors: Vec<String>) -> Failure {
        let mut errors = vec![format!("the encode of {} failed", self.name)];
        errors.extend(log_errors);

        Failure::Encode { code, errors }
    }

    /// The failure of an encoded stream that cannot be read further
    /// because of `error`. Waits for ffmpeg to exit, and for the rewrap's.
    /// When one failed, the failure is `exit_failure`'s. Otherwise it is
    /// `error`
    fn stream_failed(&mut self, error: matroska::Error) -> Failure {
        self.close_stdin();
        let (encode, rewrap) = self.wait();

        self.exit_failure(&encode, rewrap.as_ref())
            .unwrap_or_else(|| error.into())
    }

    /// The failure of the encode's ffmpeg, which exited as `encode`, and
    /// of the rewrap's, which exited as `rewrap`. It holds the last error
    /// lines of each that failed, the encode's first, and the encode's exit
    /// code where it failed, else the rewrap's. Either may stop the other:
    /// a rewrap that fails leaves the encode no pipe to write to. `None`
    /// when each exited with 0
    fn exit_failure(&self, encode: &Exit, rewrap: Option<&Exit>) -> Option<Failure> {
        let rewrap_failed = rewrap.filter(|rewrap| rewrap.failed());
        if !encode.failed() && rewrap_failed.is_none() {
            return None;
        }

        let mut errors = Vec::new();
        if encode.failed() {
            errors.extend(encode.log.errors.iter().cloned());
        }
        if let Some(rewrap) = rewrap_failed {
            let name = &self.name;
            errors.push(format!(
                "the ffmpeg that turns the encode of {name} into Matroska failed"
            ));
            errors.extend(rewrap.log.errors.iter().cloned());
        }
        let code = match (encode.failed(), rewrap_failed) {
            (false, Some(rewrap)) => rewrap.code,
            _ => encode.code,
        };

        Some(self.failure(code, errors))
    }

    /// Waits for ffmpeg to exit, and for the rewrap's. Returns how each
    /// exited.
    ///
    /// ffmpeg holds its stdout open until it exits, and the thread that
    /// reads it ends then. That thread is waited for first. The stdout of an
    /// encode that is rewrapped is the rewrap's, which ends once the
    /// encode's has
    fn wait(&mut self) -> (Exit, Option<Exit>) {
        if let Some(reader) = self.stdout_reader.take() {
            let _ = reader.join();
        }

        (
            self.encode.wait(),
            self.rewrap.as_mut().map(LoggedChild::wait),
        )
    }
}

impl Drop for PipedEncode {
    /// Kills the ffmpegs that still run and waits for them to exit. The
    /// files they wrote are closed by then
    fn drop(&mut self) {
        self.close_stdin();
        self.killer().kill();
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
