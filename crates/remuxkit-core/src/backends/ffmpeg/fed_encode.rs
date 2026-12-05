use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use muxkit::{MatroskaStream, PacketBuf, TrackEntry};

use super::{
    DecodedStream, DecoderFallback, HardwareDecoder, Log, MOST_REORDERED_FRAMES, StepDecoder,
    StepEncoder, leading_frames_warning, piped_command, read_decode_log_blocking,
    read_log_blocking, step_decoder, step_encoders, stream_decoder_args,
};
use crate::backends::blocking_spawn_child;
use crate::job::JobError;
use crate::local::Sink;
use crate::probe::TrackKind;
use crate::spec::{CodecEncoder, TrackRef, VideoCodec};
use crate::tools::{ToolProgram, Tools};

/// One ffmpeg fed a track on its stdin. It writes the track's kept encodes
/// on its stdout as one stream: Matroska, or NUT that the ffmpeg of
/// `rewrap` turns into Matroska. It writes each encoded extraction of the
/// track to a file
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EncodeRun {
    /// How a message names the fed track: `video #0`
    pub(crate) label: String,
    pub(crate) kind: TrackKind,
    /// ffmpeg's arguments after the global ones
    pub(crate) args: Vec<OsString>,
    /// The track of each output stream, by output then by stream. A
    /// warning names a stream by its track
    pub(crate) log_tracks: Vec<Vec<TrackRef>>,
    /// The arguments of a second ffmpeg that rewraps the first one's stdout
    /// into Matroska, after the global ones. `None` when the first ffmpeg
    /// writes Matroska itself
    pub(crate) rewrap: Option<Vec<OsString>>,
    /// What encodes the fed track's picture. `None` for an audio track
    pub(crate) encoder: Option<CodecEncoder>,
    /// The fed track's stream, which a video encode decodes. `None` for an
    /// audio track
    pub(crate) decoded: Option<DecodedStream>,
}

/// What the thread that reads an encoded stream sends, in the stream's
/// order
#[derive(Debug)]
pub(crate) enum Returned {
    /// The stream's entries, ahead of its first packet
    Entries(Vec<TrackEntry>),
    /// A packet, with the TrackNumber its track has in the stream
    Packet(u64, PacketBuf),
    /// What stopped the read of the stream. Nothing follows it
    Failed(muxkit::Error),
}

/// How the ffmpegs of an encode failed
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EncodeFailure {
    /// The exit code. `None` where an ffmpeg did not start, or ended
    /// without one
    pub(crate) code: Option<i32>,
    /// The first line names the encode's track. The last error lines of
    /// the ffmpegs' logs follow it. An ffmpeg that did not start gives one
    /// line, which says so
    pub(crate) errors: Vec<String>,
}

/// The running ffmpeg of one `EncodeRun`, with its stdout and stderr on
/// pipes. Its caller holds its stdin. ffmpeg reads its feed to its end, so
/// the caller closes the stdin ahead of each call that waits for ffmpeg to
/// exit. Where the run has a `rewrap`, a second ffmpeg reads the first
/// one's stdout, and the encoded stream is on the second's.
///
/// A thread reads the encoded stream as it arrives on stdout, and sends
/// what it finds over a channel without a bound. A bound could stall the
/// caller for good. The caller would wait on ffmpeg's stdin, ffmpeg on its
/// stdout, and the reader on the channel. Only the caller empties the
/// channel. Another thread reads the log on stderr
pub(crate) struct FedEncode {
    /// How a message names the fed track: `video #0`
    label: String,
    is_video: bool,
    /// The ffmpeg fed the track
    encode: LoggedChild,
    /// The ffmpeg that rewraps the encode's NUT into Matroska. `None` when
    /// the encode writes Matroska itself
    rewrap: Option<LoggedChild>,
    stdout_reader: Option<JoinHandle<()>>,
}

/// An ffmpeg of an encode, with the thread that reads its log on stderr.
/// The thread gives the log, and the time its stderr closed, which is
/// when the ffmpeg exited
struct LoggedChild {
    child: Arc<Mutex<Child>>,
    stderr_reader: Option<JoinHandle<(Log, Instant)>>,
}

impl LoggedChild {
    fn new(child: Child, stderr_reader: JoinHandle<(Log, Instant)>) -> LoggedChild {
        LoggedChild {
            child: Arc::new(Mutex::new(child)),
            stderr_reader: Some(stderr_reader),
        }
    }

    /// Waits for the ffmpeg to exit. Returns its exit code, its log and
    /// when it exited. The log is empty once the ffmpeg has been waited
    /// for.
    ///
    /// ffmpeg holds its stderr open until it exits, and the thread that
    /// reads it ends then. That thread is waited for first. The lock on the
    /// child is only taken once it has ended, so a thread that kills the
    /// child can still kill an ffmpeg that does not exit
    fn wait(&mut self) -> Exit {
        let read = self
            .stderr_reader
            .take()
            .and_then(|reader| reader.join().ok());
        let exited = lock_child(&self.child).wait();
        let (log, ended) = read.unzip();

        Exit {
            code: exited.ok().and_then(|status| status.code()),
            log: log.unwrap_or_default(),
            ended,
        }
    }
}

/// How an ffmpeg of an encode exited
struct Exit {
    code: Option<i32>,
    log: Log,
    /// When it exited. `None` when the thread that read its log panicked
    ended: Option<Instant>,
}

impl Exit {
    /// Whether the ffmpeg failed. A hardware decode of AV1 that stopped
    /// fails it also with exit code 0, since frames are missing
    fn failed(&self) -> bool {
        self.code != Some(0) || self.log.stopped_hardware_decode()
    }

    /// Whether this ffmpeg exited before `other`. `false` when either time
    /// is unknown
    fn ended_before(&self, other: &Exit) -> bool {
        (self.ended.zip(other.ended)).is_some_and(|(this, that)| this < that)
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
    let stderr_reader =
        thread::spawn(move || (read_log_blocking(stderr, Log::default()), Instant::now()));

    Ok((LoggedChild::new(child, stderr_reader), stdout))
}

impl FedEncode {
    /// Starts the ffmpeg of `run`, and the ffmpeg that rewraps its stream
    /// where the run has a `rewrap`. Returns it with its stdin, and with
    /// the entries and the packets of the encoded stream as a thread reads
    /// them. `coder_args` pick a video encode's decoder and open the GPU a
    /// GPU encode runs on. `fallback` is what the run says once its
    /// hardware decoder failed to start. ffmpeg's log then sets
    /// `left_hardware`.
    ///
    /// An ffmpeg that only writes extractions writes nothing to its
    /// stdout, and the thread sends nothing
    pub(crate) fn spawn(
        ffmpeg: &ToolProgram,
        coder_args: &[OsString],
        run: &EncodeRun,
        fallback: Option<DecoderFallback>,
        left_hardware: &Arc<AtomicBool>,
    ) -> Result<(FedEncode, ChildStdin, Receiver<Returned>), EncodeFailure> {
        FedEncode::spawn_reading_stdout(
            ffmpeg,
            coder_args,
            run,
            fallback,
            left_hardware,
            read_packets,
        )
    }

    /// `spawn`, with the stream on stdout read by `read_stdout` on a thread
    /// of its own. `read_stdout` sends what it reads to the receiver this
    /// returns. It has to read stdout to its end, so that ffmpeg never
    /// waits on a full pipe.
    ///
    /// Fails with one line when an ffmpeg cannot be started
    pub(crate) fn spawn_reading_stdout<T: Send + 'static>(
        ffmpeg: &ToolProgram,
        coder_args: &[OsString],
        run: &EncodeRun,
        fallback: Option<DecoderFallback>,
        left_hardware: &Arc<AtomicBool>,
        read_stdout: fn(ChildStdout, &Sender<T>),
    ) -> Result<(FedEncode, ChildStdin, Receiver<T>), EncodeFailure> {
        let not_started = |line: String| EncodeFailure {
            code: None,
            errors: vec![line],
        };
        let mut command = piped_command(ffmpeg, coder_args, &run.args);
        let mut child = blocking_spawn_child(&mut command)
            .map_err(|error| not_started(format!("ffmpeg could not be started: {error}")))?;
        let stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let (stdout, rewrap) = match &run.rewrap {
            None => (stdout, None),
            Some(args) => match spawn_rewrap(ffmpeg, args, stdout) {
                Ok((rewrap, rewrapped)) => (rewrapped, Some(rewrap)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(not_started(format!(
                        "the ffmpeg that turns the encode of {} into Matroska could not be \
                         started: {error}",
                        run.label
                    )));
                }
            },
        };

        let (found, returned) = mpsc::channel();
        let stdout_reader = thread::spawn(move || read_stdout(stdout, &found));
        let gpu_encoder = (run.encoder).and_then(CodecEncoder::gpu_ffmpeg_encoder);
        let log = Log::of(run.log_tracks.clone(), gpu_encoder).with_decoder_fallback(fallback);
        let left_hardware = Arc::clone(left_hardware);
        let stderr_reader = thread::spawn(move || {
            let log = read_decode_log_blocking(stderr, log, || left_hardware.store(true, Relaxed));
            (log, Instant::now())
        });

        let encode = FedEncode {
            label: run.label.clone(),
            is_video: run.kind == TrackKind::Video,
            encode: LoggedChild::new(child, stderr_reader),
            rewrap,
            stdout_reader: Some(stdout_reader),
        };

        Ok((encode, stdin, returned))
    }

    /// The ffmpegs, for a thread that kills them at a cancel
    pub(crate) fn children(&self) -> Vec<Arc<Mutex<Child>>> {
        let children = std::iter::once(&self.encode).chain(&self.rewrap);

        children.map(|logged| Arc::clone(&logged.child)).collect()
    }

    /// The warning of a video encode that returned fewer blocks than it
    /// was fed. `fed` and `returned` count them. A stream that starts on an
    /// open GOP has leading frames no decoder can show, and the encode
    /// leaves them out. More missing blocks than a decoder reorders are not
    /// leading frames. Verify reports them
    pub(crate) fn missing_blocks_warning(&self, fed: u64, returned: u64) -> Option<String> {
        let missing = fed.checked_sub(returned)?;
        let leading =
            self.is_video && returned > 0 && (1..=MOST_REORDERED_FRAMES).contains(&missing);

        leading.then(|| leading_frames_warning(&self.label, missing))
    }

    /// The failure of an ffmpeg that stopped before its feed ended. Waits
    /// for ffmpeg to exit, and for the rewrap's. The failure is
    /// `exit_failure`'s, or says that ffmpeg exited early when each exited
    /// with 0
    pub(crate) fn stopped_early(&mut self) -> EncodeFailure {
        let (encode, rewrap) = self.wait();

        self.exit_failure(&encode, rewrap.as_ref())
            .unwrap_or_else(|| {
                // an exit code of 0 and no error line would say nothing
                let mut errors: Vec<String> = encode.log.errors.into();
                errors.push("ffmpeg exited before its feed ended".to_owned());
                self.failure(encode.code, errors)
            })
    }

    /// The failure of the ffmpegs once their encoded stream cannot be read
    /// further. Waits for ffmpeg to exit, and for the rewrap's. `None` when
    /// each exited with 0: the stream's own error is then the failure
    pub(crate) fn stream_failed(&mut self) -> Option<EncodeFailure> {
        let (encode, rewrap) = self.wait();

        self.exit_failure(&encode, rewrap.as_ref())
    }

    /// Waits for ffmpeg to exit, and for the ffmpeg that rewraps its
    /// stream. Returns the warnings of the run. An exit code other than 0
    /// fails
    pub(crate) fn finish(mut self) -> Result<Vec<String>, EncodeFailure> {
        let (encode, rewrap) = self.wait();
        if let Some(failure) = self.exit_failure(&encode, rewrap.as_ref()) {
            return Err(failure);
        }

        // several ffmpegs run in one step, so the warnings name their track
        let log = encode.log;
        let mut warnings: Vec<String> = (log.trackless_warnings())
            .map(|warning| format!("{}: {warning}", self.label))
            .collect();
        warnings.extend(log.change_warnings());
        warnings.extend_from_slice(log.decoder_fallback_warnings());

        Ok(warnings)
    }

    /// The failure of this encode's ffmpeg, with its exit code and the
    /// last error lines of its log. Several ffmpegs run in one step, so
    /// the first line names the encode's track
    fn failure(&self, code: Option<i32>, log_errors: Vec<String>) -> EncodeFailure {
        let mut errors = vec![format!("the encode of {} failed", self.label)];
        errors.extend(log_errors);

        EncodeFailure { code, errors }
    }

    /// The failure of the encode's ffmpeg, which exited as `encode`, and
    /// of the rewrap's, which exited as `rewrap`, as `exit_errors` gives
    /// it. `None` when each exited with 0
    fn exit_failure(&self, encode: &Exit, rewrap: Option<&Exit>) -> Option<EncodeFailure> {
        let (code, errors) = exit_errors(&self.label, encode, rewrap)?;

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

impl Drop for FedEncode {
    /// Kills the ffmpegs that still run and waits for them to exit. The
    /// files they wrote are closed by then
    fn drop(&mut self) {
        for child in self.children() {
            let _ = lock_child(&child).kill();
        }

        self.wait();
    }
}

/// The exit code and the last error lines of the encode's ffmpeg, which
/// exited as `encode`, and of the rewrap's, which exited as `rewrap`, for
/// the encode of the track `name`. Each that failed gives its lines. Either
/// may stop the other: a rewrap that fails leaves the encode no pipe to
/// write to, and an encode that fails leaves the rewrap no stream. So the
/// rewrap's lines come first, and its exit code is given, when it failed
/// alone or ended first. Otherwise the encode's do. `None` when each
/// exited with 0
fn exit_errors(
    name: &str,
    encode: &Exit,
    rewrap: Option<&Exit>,
) -> Option<(Option<i32>, Vec<String>)> {
    let rewrap = rewrap.filter(|rewrap| rewrap.failed());
    if !encode.failed() && rewrap.is_none() {
        return None;
    }

    let encode_lines: Vec<String> = match encode.failed() {
        true => encode.log.failure_errors(),
        false => Vec::new(),
    };
    let Some(rewrap) = rewrap else {
        return Some((encode.code, encode_lines));
    };

    let failed = format!("the ffmpeg that turns the encode of {name} into Matroska failed");
    let rewrap_lines = std::iter::once(failed).chain(rewrap.log.errors.iter().cloned());
    let rewrap_first = !encode.failed() || rewrap.ended_before(encode);
    if rewrap_first {
        Some((rewrap.code, rewrap_lines.chain(encode_lines).collect()))
    } else {
        let lines = encode_lines.into_iter().chain(rewrap_lines).collect();
        Some((encode.code, lines))
    }
}

/// The child, also after a thread panicked with the lock held
fn lock_child(child: &Mutex<Child>) -> MutexGuard<'_, Child> {
    child.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads the encoded stream on `stdout` to its end and sends what it holds
/// to `found`: its entries, then each packet. A stream that cannot be read
/// further is sent as its error. The rest of `stdout` is then read and
/// dropped, so ffmpeg never waits on a full pipe
fn read_packets(mut stdout: ChildStdout, found: &Sender<Returned>) {
    if let Err(error) = send_packets(&mut stdout, found) {
        let _ = found.send(Returned::Failed(error));
    }

    let _ = io::copy(&mut stdout, &mut io::sink());
}

/// Sends the entries and each packet of the encoded stream on `stdout` to
/// `found`
fn send_packets(stdout: &mut ChildStdout, found: &Sender<Returned>) -> Result<(), muxkit::Error> {
    let mut stdout = BufReader::new(stdout);
    // an ffmpeg that only writes extractions writes nothing to its stdout
    if stdout.fill_buf()?.is_empty() {
        return Ok(());
    }

    let mut stream = MatroskaStream::open(stdout)?;
    // the caller has failed, and no longer takes the stream
    if found
        .send(Returned::Entries(stream.tracks().to_vec()))
        .is_err()
    {
        return Ok(());
    }

    while let Some((track, packet)) = stream.next_packet()? {
        if found
            .send(Returned::Packet(track, packet.to_buf()))
            .is_err()
        {
            break;
        }
    }

    Ok(())
}

/// The decoder and the encoder a step's fed encodes run on
#[derive(Debug, Default)]
pub(crate) struct StepCoders {
    /// What decodes the fed video tracks. `None` for a step that encodes no
    /// video
    pub(crate) decoder: Option<StepDecoder>,
    /// The encoder resolved for the step. `None` for a step that encodes no
    /// video
    pub(crate) encoder: Option<StepEncoder>,
}

/// The decoder and the encoder of a step whose fed encodes encode with
/// `encoders`. A step that encodes video resolves both before its encodes
/// start. The decoder is the one `Tools::decode_on` picks for `codecs`,
/// the codecs of the fed video tracks. A GPU encoder runs on the GPU
/// `Tools::encode_gpus` names for it. The job is sent the decoder's name
/// and every encoder's. Validate allows one GPU encoder per file. Every GPU
/// encode of the step runs on the encoder's GPU. A step that encodes no
/// video has neither
pub(crate) fn resolve_coders(
    tools: &Tools,
    encoders: &[CodecEncoder],
    codecs: &[VideoCodec],
    sink: &Sink,
) -> Result<StepCoders, JobError> {
    let Some(opened) = CodecEncoder::of_step(encoders.iter().copied()) else {
        return Ok(StepCoders::default());
    };

    let ffmpeg = &tools.ffmpeg;
    let decoder = step_decoder(ffmpeg, &tools.decode_on, codecs, sink.cancel())?;
    let gpus = &tools.encode_gpus;
    let resolved = step_encoders(ffmpeg, gpus, opened, encoders, sink.cancel())?;
    sink.decoder(decoder.name.clone());
    sink.encoder(resolved.name.clone());

    Ok(StepCoders {
        decoder: Some(decoder),
        encoder: Some(resolved),
    })
}

/// How the ffmpeg of an `EncodeRun` starts on its step's coders
#[derive(Debug, Clone)]
pub(crate) struct RunOnCoders {
    /// The run, its arguments at the quality level of the GPU it encodes
    /// on
    pub(crate) run: EncodeRun,
    /// The arguments ahead of the run's input that pick its decoder and
    /// open the GPU it encodes on
    pub(crate) coder_args: Vec<OsString>,
    /// What the run says once its hardware decoder failed to start
    pub(crate) fallback: Option<DecoderFallback>,
}

/// `run` as it starts on its step's coders. A video encode's decode runs
/// on `hardware`, or on the CPU without it. A GPU encode runs on `encoder`,
/// the GPU encoder resolved for the step
pub(crate) fn run_on_coders(
    run: EncodeRun,
    hardware: Option<&HardwareDecoder>,
    encoder: Option<&StepEncoder>,
) -> RunOnCoders {
    let decoder_args = match run.decoded {
        Some(stream) => stream_decoder_args(hardware, &[stream]),
        None => Vec::new(),
    };
    let named_video = (run.decoded).map(|stream| (run.label.clone(), stream));
    let fallback = hardware.and_then(|hardware| hardware.fallback(named_video));
    let on_gpu = (run.encoder).is_some_and(CodecEncoder::on_gpu);
    let Some(encoder) = encoder.filter(|_| on_gpu) else {
        return RunOnCoders {
            run,
            coder_args: decoder_args,
            fallback,
        };
    };

    RunOnCoders {
        run: EncodeRun {
            args: encoder.with_vulkan_quality_level(&run.args),
            ..run
        },
        coder_args: [decoder_args, encoder.device_args.clone()].concat(),
        fallback,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// How an ffmpeg exited with `code` at `ended`, having logged `errors`
    fn exit(code: i32, ended: Instant, errors: &[&str]) -> Exit {
        let mut log = Log::default();
        log.errors.extend(errors.iter().map(ToString::to_string));

        Exit {
            code: Some(code),
            log,
            ended: Some(ended),
        }
    }

    #[test]
    fn the_ffmpeg_that_ended_first_comes_first_in_a_failed_rewrap() {
        let start = Instant::now();
        let later = start + Duration::from_millis(5);
        let lines = |encode: &Exit, rewrap: Option<&Exit>| exit_errors("video #0", encode, rewrap);
        let rewrap_failed = "the ffmpeg that turns the encode of video #0 into Matroska failed";
        let pipe_closed =
            "[vost#0:0/av1_qsv] Error submitting a packet to the muxer: Invalid argument";
        let no_muxer = "[out#0] Requested output format is not known";

        // a rewrap that refused its output closed the encode's pipe
        let encode = exit(1, later, &[pipe_closed]);
        let rewrap = exit(2, start, &[no_muxer]);
        assert_eq!(
            lines(&encode, Some(&rewrap)),
            Some((
                Some(2),
                vec![rewrap_failed.into(), no_muxer.into(), pipe_closed.into()]
            ))
        );

        // an encoder that refused its settings left the rewrap no stream
        let refused = "[av1_qsv] Error initializing the encoder";
        let no_stream = "[in#0] Error opening input: End of file";
        let encode = exit(1, start, &[refused]);
        let rewrap = exit(1, later, &[no_stream]);
        assert_eq!(
            lines(&encode, Some(&rewrap)),
            Some((
                Some(1),
                vec![refused.into(), rewrap_failed.into(), no_stream.into()]
            ))
        );

        // the encode's come first when either time is unknown
        let untimed = Exit {
            ended: None,
            ..exit(2, start, &[no_muxer])
        };
        assert_eq!(
            lines(&encode, Some(&untimed)),
            Some((
                Some(1),
                vec![refused.into(), rewrap_failed.into(), no_muxer.into()]
            ))
        );

        // each alone, and neither
        let clean = exit(0, later, &[]);
        assert_eq!(
            lines(&clean, Some(&rewrap)),
            Some((Some(1), vec![rewrap_failed.into(), no_stream.into()]))
        );
        assert_eq!(
            lines(&encode, Some(&clean)),
            Some((Some(1), vec![refused.into()]))
        );
        assert_eq!(lines(&clean, Some(&clean)), None);
    }

    #[test]
    fn an_encode_whose_hardware_decode_of_av1_stopped_failed_though_it_exited_with_0() {
        let mut log = Log::default();
        log.read(
            "[av1 @ 0000024293EC0C80] [error] Your platform doesn't support hardware \
             accelerated AV1 decoding.",
        );
        let stopped = Exit {
            code: Some(0),
            log,
            ended: None,
        };

        let stop = "[av1] Your platform doesn't support hardware accelerated AV1 decoding.";
        assert_eq!(
            exit_errors("video #0", &stopped, None),
            Some((Some(0), vec![stop.into()]))
        );
    }
}
