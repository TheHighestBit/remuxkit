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
    read_decode_log_blocking,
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
/// on pipes.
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
    child: Arc<Mutex<Child>>,
    /// `None` once the feed has ended
    stdin: Option<ChildStdin>,
    returned: Receiver<Returned>,
    /// The encoded stream has ended, and the copier has been told
    stream_ended: bool,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<Log>>,
}

/// What writes into the frames an encode returns
enum FrameRewrite {
    /// The carry of the fed track's metadata
    Carry(Box<SplicedCarry<EncodedBlock>>),
    /// The patch of a GPU encode that carries nothing dynamic
    GpuStreamPatch(SplicedGpuStreamPatch),
}

/// Kills the ffmpeg of one `PipedEncode` from another thread
pub(super) struct Killer(Arc<Mutex<Child>>);

impl Killer {
    pub(super) fn kill(&self) {
        let _ = lock_child(&self.0).kill();
    }
}

impl PipedEncode {
    /// Starts the ffmpeg of `encoding`. `coder_args` pick a video encode's
    /// decoder and open the GPU a GPU encode runs on. `carry` is the carry
    /// of the fed track, when it has one. `fallback` is what the run says
    /// once its hardware decoder failed to start. ffmpeg's log then sets
    /// `left_hardware`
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
    /// waits for ffmpeg to exit. Returns the warnings of the run. An exit
    /// code other than 0 fails
    pub(super) fn finish(mut self, copier: &mut Copier) -> Result<Vec<String>, Failure> {
        self.end_feed()?;
        while !self.stream_ended {
            match self.returned.recv() {
                Ok(returned) => self.splice(returned, copier)?,
                Err(_) => self.end_stream(copier)?,
            }
        }

        let (code, log) = self.wait();
        if code != Some(0) {
            return Err(self.failure(code, log.errors.into()));
        }

        // several ffmpegs run in one copy, so the warnings name their track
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
    /// for ffmpeg to exit. The failure holds ffmpeg's exit code and the
    /// last error lines of its log
    fn stopped_early(&mut self) -> Failure {
        self.close_stdin();
        let (code, log) = self.wait();
        let mut errors: Vec<String> = log.errors.into();
        // an exit code of 0 and no error line would say nothing
        if code == Some(0) {
            errors.push("ffmpeg exited before its feed ended".to_owned());
        }

        self.failure(code, errors)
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
    /// because of `error`. Waits for ffmpeg to exit. When ffmpeg failed,
    /// the failure is ffmpeg's exit code and error lines. Otherwise the
    /// failure is `error`
    fn stream_failed(&mut self, error: matroska::Error) -> Failure {
        self.close_stdin();
        match self.wait() {
            (Some(0), _) => error.into(),
            (code, log) => self.failure(code, log.errors.into()),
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
        self.close_stdin();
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
