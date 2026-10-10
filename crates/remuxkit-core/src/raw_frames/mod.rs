mod picture_count;

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::process::{Child, ChildStdin, Command};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

pub(crate) use picture_count::FirstLeading;
use picture_count::{NalScanner, PictureCount};

use crate::backends::ffmpeg::{
    HardwareDecoder, SOFTWARE_DECODER, decode_args, device_setup_failed, fed_command,
    hardware_decoder, read_log_blocking,
};
use crate::dovi::{self, Failure, Progress, Source, StreamBuf, StreamFormat, is_irap};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::matroska::{self, read_track_entry, write_feed_frame, write_feed_start};

/// The most frames that are read and not yet handed back
const FRAMES_IN_FLIGHT: usize = 3;

/// How long the watcher waits between two reads of the cancel flag
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// Bytes per read of a bare stream and of ffmpeg's frames
const CHUNK: usize = 1 << 20;

/// The most bytes a YUV4MPEG2 header line may take, the stream's or a
/// frame's
const LONGEST_HEADER_LINE: u64 = 1024;

/// What receives each decoded frame, with the frame's width and height
pub(crate) type ReceiveFrame<'a> = dyn FnMut((usize, usize), &[u8]) -> Result<(), Failure> + 'a;

/// The track a decode reads
pub(crate) struct DecodedTrack<'a> {
    pub(crate) input: &'a Path,
    pub(crate) format: StreamFormat,
    /// The Matroska track number. `None` is the first HEVC video track of
    /// a Matroska file. A bare stream ignores it
    pub(crate) track: Option<u64>,
    /// How a message names the track: `video #0`
    pub(crate) name: &'a str,
    /// Whether ffmpeg leaves the container's crop on the picture. It takes
    /// it off otherwise
    pub(crate) uncropped: bool,
}

/// What a decode that ran to its end counted
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decoded {
    /// How many frames the source holds
    pub(crate) frames: u64,
    /// How many frames ffmpeg left out at the start. They are the RASL
    /// pictures of the CRA or BLA picture that starts the stream. They come
    /// first in display order
    pub(crate) leading: u64,
    /// The warning of the decode errors ffmpeg concealed. It names the
    /// track. `None` when ffmpeg concealed none
    pub(crate) concealed: Option<String>,
    /// Whether ffmpeg left the hardware decoder for its own software one
    pub(crate) software_fallback: bool,
}

/// Why a decode stopped short
#[derive(Debug)]
pub(crate) enum DecodeFailure {
    /// The feed, the frames or the receiver of the frames stopped
    Pass(Failure),
    /// ffmpeg failed
    Ffmpeg {
        code: Option<i32>,
        /// The last error lines of ffmpeg's log
        errors: Vec<String>,
    },
}

impl From<Failure> for DecodeFailure {
    fn from(failure: Failure) -> DecodeFailure {
        DecodeFailure::Pass(failure)
    }
}

impl From<io::Error> for DecodeFailure {
    fn from(error: io::Error) -> DecodeFailure {
        DecodeFailure::Pass(error.into())
    }
}

/// Why the feed stopped short
enum FeedFailure {
    /// The source could not be read, or it holds what the decode cannot
    /// handle
    Source(Failure),
    /// ffmpeg stopped taking the feed
    Write,
}

impl From<Failure> for FeedFailure {
    fn from(failure: Failure) -> FeedFailure {
        FeedFailure::Source(failure)
    }
}

impl From<io::Error> for FeedFailure {
    fn from(error: io::Error) -> FeedFailure {
        FeedFailure::Source(error.into())
    }
}

impl From<matroska::Error> for FeedFailure {
    fn from(error: matroska::Error) -> FeedFailure {
        FeedFailure::Source(error.into())
    }
}

/// Why the frames stopped short
enum FramesFailure {
    /// ffmpeg's output broke off or broke the format, or the decode was
    /// cancelled
    Stream(Failure),
    /// The receiver of the frames failed
    Receiver(Failure),
}

/// One frame read off ffmpeg's stdout
struct RawFrame {
    width: usize,
    height: usize,
    bytes: Vec<u8>,
}

/// Decodes `track` with ffmpeg into raw frames. ffmpeg reads the track on
/// its stdin and runs `filters` on the decoded picture. `hardware` decodes
/// the track when it is set. `frame` receives each frame in display order
/// with its width and height. The frame is yuv420p10le. It holds the Y'
/// plane, then the Cb plane, then the Cr plane.
///
/// `progress` receives the share of the source read. Once `cancel` is
/// set, ffmpeg is killed. Fails unless every frame of the source but
/// `Decoded::leading` comes back
pub(crate) fn decode(
    ffmpeg: &Path,
    track: &DecodedTrack,
    filters: &[String],
    hardware: Option<&HardwareDecoder>,
    cancel: &AtomicBool,
    progress: &(dyn Fn(f32) + Sync),
    frame: &mut ReceiveFrame,
) -> Result<Decoded, DecodeFailure> {
    let feed_stdin = |stdin| feed(track, stdin, progress);
    let source = FedSource {
        name: track.name,
        format: track.format,
        uncropped: track.uncropped,
    };

    decode_fed(ffmpeg, source, filters, hardware, cancel, feed_stdin, frame)
}

/// `decode` of a bare HEVC stream that another thread sends in `chunks`.
/// The stream ends when the sender of `chunks` is dropped. `name` is how a
/// message names the stream
pub(crate) fn decode_sent_stream(
    ffmpeg: &Path,
    name: &str,
    chunks: Receiver<StreamBuf>,
    hardware: Option<&HardwareDecoder>,
    cancel: &AtomicBool,
    frame: &mut ReceiveFrame,
) -> Result<Decoded, DecodeFailure> {
    let feed_stdin = |stdin| feed_sent_stream(name, chunks, stdin);
    let source = FedSource {
        name,
        format: StreamFormat::Raw,
        uncropped: false,
    };

    decode_fed(ffmpeg, source, &[], hardware, cancel, feed_stdin, frame)
}

/// The stream a decode is fed, and how ffmpeg reads it
struct FedSource<'a> {
    /// How a message names the stream
    name: &'a str,
    format: StreamFormat,
    /// Whether ffmpeg leaves the container's crop on the picture
    uncropped: bool,
}

/// `decode` of the stream `source`. `feed_stdin` writes the stream to
/// ffmpeg's stdin and counts its pictures
fn decode_fed(
    ffmpeg: &Path,
    source: FedSource<'_>,
    filters: &[String],
    hardware: Option<&HardwareDecoder>,
    cancel: &AtomicBool,
    feed_stdin: impl FnOnce(ChildStdin) -> Result<PictureCount, FeedFailure> + Send,
    frame: &mut ReceiveFrame,
) -> Result<Decoded, DecodeFailure> {
    let args = decode_args(source.format, source.uncropped, filters, hardware);
    let mut command = fed_command(ffmpeg, &args);
    let pipe_read_end = set_frame_stdout(&mut command)?;
    let mut child = command
        .spawn()
        .map_err(|e| Failure::Stream(format!("ffmpeg could not be started: {e}")))?;
    // on Windows `command` holds the named pipe's write end. Once it is
    // dropped, ffmpeg holds the only one, and the frames end when ffmpeg
    // exits
    drop(command);
    let stdin = child.stdin.take().expect("stdin was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let stdout: Box<dyn Read + Send> = match pipe_read_end {
        Some(read_end) => Box::new(read_end),
        None => Box::new(child.stdout.take().expect("stdout was piped")),
    };
    let child = Mutex::new(child);

    let (decoding, decode_ended) = mpsc::channel::<()>();
    let (read, received) = mpsc::sync_channel(FRAMES_IN_FLIGHT);
    let (handed_back, empty) = mpsc::channel();
    let (fed, log, decoded, killed) = thread::scope(|scope| {
        let child = &child;
        scope.spawn(move || kill_at_cancel(child, cancel, &decode_ended));
        let feeder = scope.spawn(move || {
            let fed = feed_stdin(stdin);
            // a source that cannot be fed whole is not decoded to its end
            if let Err(FeedFailure::Source(_)) = fed {
                kill_child(child);
            }
            fed
        });
        let log = scope.spawn(move || read_log_blocking(stderr, Vec::new()));
        scope.spawn(move || read_frames(stdout, &read, &empty));
        // dropped when the decode ends, also by a panic. That ends the
        // watcher
        let _decoding = decoding;

        let decoded = receive_frames(received, handed_back, cancel, frame);
        let killed = decoded.is_err() && kill_running(child);

        let fed = feeder.join().expect("the feeder does not panic");
        let log = log.join().expect("the log reader does not panic");
        (fed, log, decoded, killed)
    });

    let code = lock_child(&child).wait()?.code();
    if cancel.load(Relaxed) {
        return Err(Failure::Cancelled.into());
    }

    if let Err(FramesFailure::Receiver(failure)) = decoded {
        return Err(failure.into());
    }
    if let Err(FeedFailure::Source(failure)) = fed {
        return Err(failure.into());
    }
    // ffmpeg's exit code is then the kill's
    if killed && let Err(FramesFailure::Stream(failure)) = decoded {
        return Err(failure.into());
    }
    if code != Some(0) {
        let mut errors = vec![format!("the decode of {} failed", source.name)];
        errors.extend(log.errors);
        return Err(DecodeFailure::Ffmpeg { code, errors });
    }

    let Ok(count) = fed else {
        let early = format!("ffmpeg exited before the feed of {} ended", source.name);
        return Err(Failure::Stream(early).into());
    };
    let decoded = match decoded {
        Ok(decoded) => decoded,
        Err(FramesFailure::Stream(failure) | FramesFailure::Receiver(failure)) => {
            return Err(failure.into());
        }
    };
    let expected = count.pictures - count.leading;
    if decoded != expected {
        let name = source.name;
        let short = format!("the decode of {name} returned {decoded} frames of {expected}");
        return Err(Failure::Stream(short).into());
    }

    let concealed = log.concealed_warning();
    Ok(Decoded {
        frames: count.pictures,
        leading: count.leading,
        concealed: concealed.map(|warning| format!("{}: {warning}", source.name)),
        software_fallback: log.software_fallback,
    })
}

/// What a step's work on a track's decodes reports once it ran to its end
pub(crate) struct DecodedWork {
    pub(crate) warnings: Vec<String>,
    /// Whether a decode left the hardware decoder for ffmpeg's software one
    pub(crate) software_fallback: bool,
}

/// How a step whose work decodes a track names the work and its errors
#[derive(Clone, Copy)]
pub(crate) struct DecodingStep {
    /// How a message names the work: `measurement`
    pub(crate) work: &'static str,
    /// The step's error that carries messages
    pub(crate) failed: fn(Vec<String>) -> JobError,
    /// The step's error for a file it could not read or write
    pub(crate) io: fn(io::Error) -> JobError,
}

/// `attempt` as a job's work, the work of `step` on the track `name`.
/// ffmpeg runs from the path `ffmpeg`. The decodes run on the GPU named
/// `gpu`, else on the first GPU whose name holds it. Without `gpu` they
/// run on the platform's default. The job names the decoder. It names it
/// again when ffmpeg falls back to software.
///
/// When the decoder's device fails to open, `attempt` runs once more in
/// software, and the job names that too. The probe here has opened the
/// device already. A driver reset, or the GPUs listed in another order,
/// can make it fail to open again
pub(crate) fn run_on_decoder(
    ffmpeg: &Path,
    gpu: Option<&str>,
    step: DecodingStep,
    name: &str,
    sink: &Sink,
    attempt: impl Fn(Option<&HardwareDecoder>) -> Result<DecodedWork, DecodeFailure>,
) -> Result<JobOutcome, JobError> {
    let hardware = hardware_decoder(ffmpeg, gpu, sink.cancel())
        .map_err(|reason| (step.failed)(vec![format!("the decode of {name}: {reason}")]))?;
    let decoder = hardware
        .as_ref()
        .map_or(SOFTWARE_DECODER, |hardware| &hardware.name);
    sink.decoder(decoder.to_owned());

    let caught = |hardware| panic::catch_unwind(AssertUnwindSafe(|| attempt(hardware)));
    let mut attempted = caught(hardware.as_ref());
    if let (Some(hardware), Ok(Err(DecodeFailure::Ffmpeg { errors, .. }))) = (&hardware, &attempted)
        && device_setup_failed(errors)
    {
        sink.decoder(hardware.fallback_name());
        attempted = caught(None);
    }

    // the job would report a panic as a failed conversion
    let Ok(attempted) = attempted else {
        return Err((step.failed)(vec![format!(
            "the {} of {name} panicked",
            step.work
        )]));
    };
    match attempted {
        Ok(done) => {
            if done.software_fallback
                && let Some(hardware) = &hardware
            {
                sink.decoder(hardware.fallback_name());
            }

            Ok(dovi::job_outcome(done.warnings, sink))
        }
        Err(DecodeFailure::Pass(failure)) => Err(match dovi::job_error(failure, sink) {
            JobError::Conversion { errors } => (step.failed)(errors),
            JobError::ConversionIo(error) => (step.io)(error),
            error => error,
        }),
        Err(DecodeFailure::Ffmpeg { code, errors }) => Err(JobError::Failed { code, errors }),
    }
}

/// Sets the stdout of `command`, where ffmpeg writes its frames. On
/// Windows it is a named pipe of 1 MB, and its read end is returned. std's
/// pipe holds 4 KB there, and that slows a 4K decode to 76 frames a
/// second. Elsewhere it is std's pipe, and `None` is returned
#[cfg(windows)]
fn set_frame_stdout(command: &mut Command) -> io::Result<Option<File>> {
    let (read_end, write_end) = named_pipe::create()?;
    command.stdout(write_end);

    Ok(Some(read_end))
}

#[cfg(not(windows))]
fn set_frame_stdout(command: &mut Command) -> io::Result<Option<File>> {
    command.stdout(std::process::Stdio::piped());

    Ok(None)
}

#[cfg(windows)]
mod named_pipe {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::ptr;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_INBOUND,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    /// The bytes the pipe holds
    const BUFFER: u32 = 1 << 20;

    /// Tells the pipes of one process apart
    static NEXT_PIPE_NUMBER: AtomicU64 = AtomicU64::new(0);

    /// Creates a named pipe of `BUFFER` bytes. Returns its read end, then
    /// its write end. The write end is opened here, so nothing waits for a
    /// client
    pub(super) fn create() -> io::Result<(File, File)> {
        let number = NEXT_PIPE_NUMBER.fetch_add(1, Relaxed);
        let name = format!(r"\\.\pipe\remuxkit-frames-{}-{number}", std::process::id());
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();

        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives
        // the call. A null security-attributes pointer is allowed
        let read_end = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                BUFFER,
                BUFFER,
                0,
                ptr::null(),
            )
        };
        if read_end == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `read_end` is not INVALID_HANDLE_VALUE, so it is an open
        // handle. It was created above, and nothing else owns it
        let read_end = unsafe { OwnedHandle::from_raw_handle(read_end) };

        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives
        // the call. The security attributes and the template file may be
        // null
        let write_end = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if write_end == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `write_end` is not INVALID_HANDLE_VALUE, so it is an open
        // handle. It was opened above, and nothing else owns it
        let write_end = unsafe { OwnedHandle::from_raw_handle(write_end) };

        Ok((File::from(read_end), File::from(write_end)))
    }
}

/// Kills ffmpeg once `cancel` is set. A feeder that waits on a write to
/// ffmpeg's stdin never reads the flag itself. Returns once the sender of
/// `ended` is dropped
pub(crate) fn kill_at_cancel(child: &Mutex<Child>, cancel: &AtomicBool, ended: &Receiver<()>) {
    while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(CANCEL_POLL) {
        if cancel.load(Relaxed) {
            kill_child(child);
            return;
        }
    }
}

/// Kills ffmpeg. An ffmpeg that has exited already is left as it is
fn kill_child(child: &Mutex<Child>) {
    let _ = lock_child(child).kill();
}

/// Kills ffmpeg while it runs. Returns whether it was killed
pub(crate) fn kill_running(child: &Mutex<Child>) -> bool {
    let mut child = lock_child(child);

    matches!(child.try_wait(), Ok(None)) && child.kill().is_ok()
}

/// The child, also after a thread panicked with the lock held
pub(crate) fn lock_child(child: &Mutex<Child>) -> MutexGuard<'_, Child> {
    child.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Feeds `track` to ffmpeg's `stdin` and counts its pictures. A Matroska
/// track goes as a Matroska stream of its own, a bare stream as it is.
/// stdin is closed at the end
fn feed(
    track: &DecodedTrack,
    stdin: ChildStdin,
    progress: &(dyn Fn(f32) + Sync),
) -> Result<PictureCount, FeedFailure> {
    let mut report = |share| progress(share);
    let mut count = PictureCount::default();
    match track.format {
        StreamFormat::Matroska => feed_matroska(track, stdin, &mut count, &mut report)?,
        StreamFormat::Raw => feed_stream(track, stdin, &mut count, &mut report)?,
    }

    Ok(count)
}

/// Feeds the Matroska `track` one frame a cluster, after the track's own
/// entry
fn feed_matroska(
    track: &DecodedTrack,
    mut stdin: ChildStdin,
    count: &mut PictureCount,
    report: &mut dyn FnMut(f32),
) -> Result<(), FeedFailure> {
    let mut source = Source::open(track.input, track.track)?;
    let entry = read_track_entry(track.input, source.track_number())?;
    let mut bytes = Vec::new();
    write_feed_start(&mut bytes, source.timestamp_scale(), &entry)?;
    let mut progress = Progress::new(source.len(), report);

    while let Some(block) = source.next()? {
        for nal in &block.nals {
            count.nal(nal, track.name)?;
        }

        let keyframe = is_irap(&block.nals);
        write_feed_frame(&mut bytes, block.timestamp, block.frame, keyframe);
        stdin.write_all(&bytes).map_err(|_| FeedFailure::Write)?;
        bytes.clear();
        progress.at(source.bytes_read());
    }

    Ok(())
}

/// Feeds the bare stream `track` as it is, a chunk at a time
fn feed_stream(
    track: &DecodedTrack,
    mut stdin: ChildStdin,
    count: &mut PictureCount,
    report: &mut dyn FnMut(f32),
) -> Result<(), FeedFailure> {
    let mut input = File::open(track.input)?;
    let len = input.metadata()?.len();
    let mut progress = Progress::new(len, report);
    let mut scanner = NalScanner::default();
    let mut chunk = vec![0; CHUNK];
    let mut read = 0;

    loop {
        let n = input.read(&mut chunk)?;
        if n == 0 {
            break;
        }

        count_pictures(&mut scanner, count, &chunk[..n], track.name)?;
        stdin
            .write_all(&chunk[..n])
            .map_err(|_| FeedFailure::Write)?;
        read += n as u64;
        progress.at(read);
    }

    Ok(())
}

/// Feeds the bare stream sent in `chunks` and counts its pictures. The
/// stream ends when the sender of `chunks` is dropped. `name` is how a
/// message names the stream
fn feed_sent_stream(
    name: &str,
    chunks: Receiver<StreamBuf>,
    mut stdin: ChildStdin,
) -> Result<PictureCount, FeedFailure> {
    let mut count = PictureCount::default();
    let mut scanner = NalScanner::default();
    for chunk in chunks {
        count_pictures(&mut scanner, &mut count, &chunk, name)?;
        stdin.write_all(&chunk).map_err(|_| FeedFailure::Write)?;
    }

    Ok(count)
}

/// Counts the pictures of `chunk`, the next bytes of a bare stream that
/// `scanner` reads. `name` is how a message names the stream
fn count_pictures(
    scanner: &mut NalScanner,
    count: &mut PictureCount,
    chunk: &[u8],
    name: &str,
) -> Result<(), Failure> {
    let mut counted = Ok(());
    scanner.scan(chunk, |nal| {
        if counted.is_ok() {
            counted = count.nal(nal, name);
        }
    });

    counted
}

/// Hands each frame of `received` to `frame`, then hands its buffer back
/// on `handed_back`. Returns how many frames came.
///
/// Both channels close when this returns. The thread that reads the
/// frames then stops, also while it waits for a buffer to come back
fn receive_frames(
    received: Receiver<Result<RawFrame, Failure>>,
    handed_back: Sender<Vec<u8>>,
    cancel: &AtomicBool,
    frame: &mut ReceiveFrame,
) -> Result<u64, FramesFailure> {
    let mut count = 0;
    for raw in received {
        if cancel.load(Relaxed) {
            return Err(FramesFailure::Stream(Failure::Cancelled));
        }

        let raw = raw.map_err(FramesFailure::Stream)?;
        frame((raw.width, raw.height), &raw.bytes).map_err(FramesFailure::Receiver)?;
        count += 1;
        let _ = handed_back.send(raw.bytes);
    }

    Ok(count)
}

/// Reads the frames in YUV4MPEG2 off `stdout` into `read`. At most
/// `FRAMES_IN_FLIGHT` frames are read and not yet handed back. A frame's
/// buffer is one handed back on `empty`, or a new one while fewer than
/// `FRAMES_IN_FLIGHT` exist. Ends at the end of `stdout`, at the first
/// failure, or once the receiver stops taking frames
fn read_frames(
    stdout: Box<dyn Read + Send>,
    read: &SyncSender<Result<RawFrame, Failure>>,
    empty: &Receiver<Vec<u8>>,
) {
    let mut stdout = BufReader::with_capacity(CHUNK, stdout);
    let (width, height) = match read_header(&mut stdout) {
        Ok(Some(size)) => size,
        // ffmpeg wrote nothing, and its log says why
        Ok(None) => return,
        Err(failure) => {
            let _ = read.send(Err(failure));
            return;
        }
    };
    let mut buffers = 0;

    loop {
        let mut bytes = match empty.try_recv() {
            Ok(bytes) => bytes,
            Err(_) if buffers < FRAMES_IN_FLIGHT => {
                buffers += 1;
                vec![0; frame_len(width, height)]
            }
            Err(_) => match empty.recv() {
                Ok(bytes) => bytes,
                Err(_) => return,
            },
        };

        let frame = match read_frame(&mut stdout, &mut bytes) {
            Ok(true) => RawFrame {
                width,
                height,
                bytes,
            },
            Ok(false) => return,
            Err(failure) => {
                let _ = read.send(Err(failure));
                return;
            }
        };
        if read.send(Ok(frame)).is_err() {
            return;
        }
    }
}

/// How many bytes a yuv420p10le frame of `width` by `height` takes
pub(crate) fn frame_len(width: usize, height: usize) -> usize {
    let chroma_plane = width.div_ceil(2) * height.div_ceil(2);

    2 * (width * height + 2 * chroma_plane)
}

/// Reads the header of the frames ffmpeg writes. Returns their width and
/// height. `None` when ffmpeg wrote nothing
fn read_header(stdout: &mut impl BufRead) -> Result<Option<(usize, usize)>, Failure> {
    let Some(line) = read_line(stdout)? else {
        return Ok(None);
    };
    let mut words = line.split(' ');
    let not_y4m = || Failure::Stream(format!("ffmpeg's frames start with {line:?}"));
    if words.next() != Some("YUV4MPEG2") {
        return Err(not_y4m());
    }

    let (mut width, mut height, mut colour_space) = (None, None, None);
    for word in words {
        match word.split_at_checked(1) {
            Some(("W", value)) => width = value.parse().ok(),
            Some(("H", value)) => height = value.parse().ok(),
            Some(("C", value)) => colour_space = Some(value),
            _ => {}
        }
    }

    match (width, height, colour_space) {
        (Some(width), Some(height), Some("420p10")) => Ok(Some((width, height))),
        _ => Err(not_y4m()),
    }
}

/// Reads one frame into `bytes`, which is as long as a frame. Returns
/// false at the end of the frames
fn read_frame(stdout: &mut impl BufRead, bytes: &mut [u8]) -> Result<bool, Failure> {
    let Some(line) = read_line(stdout)? else {
        return Ok(false);
    };
    if line.split(' ').next() != Some("FRAME") {
        return Err(Failure::Stream(format!(
            "a frame of ffmpeg's starts with {line:?}"
        )));
    }

    stdout.read_exact(bytes).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => {
            Failure::Stream("ffmpeg's last frame is cut short".to_owned())
        }
        _ => Failure::Io(e),
    })?;

    Ok(true)
}

/// The next line of `stdout`, without its line feed. `None` at the end
fn read_line(stdout: &mut impl BufRead) -> Result<Option<String>, Failure> {
    let mut line = Vec::new();
    stdout
        .take(LONGEST_HEADER_LINE)
        .read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(None);
    }

    if line.pop() != Some(b'\n') {
        let line = String::from_utf8_lossy(&line);
        return Err(Failure::Stream(format!(
            "ffmpeg's frames hold a line {line:?} with no end"
        )));
    }

    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::backends::ffmpeg::hardware_decoder;
    use crate::testing::{dev_tool, hevc_source, lossless_hevc, open_gop_cut_at_cra, run_tool};

    const NAME: &str = "video #0";

    /// The width and height of the test frames
    const SIZE: (usize, usize) = (64, 48);

    #[test]
    fn the_frames_header_gives_their_size() {
        let header = |text: &str| read_header(&mut text.as_bytes());

        let size = header("YUV4MPEG2 W64 H48 F24:1 Ip A1:1 C420p10 XYSCSS=420P10\n");
        assert_eq!(size.unwrap(), Some(SIZE));
        assert_eq!(header("").unwrap(), None);
        assert!(
            header("YUV4MPEG2 W64 H48 C420jpeg\n").is_err(),
            "8-bit frames"
        );
        assert!(header("RIFF W64 H48 C420p10\n").is_err());
    }

    #[test]
    fn a_frame_cut_short_fails() {
        let mut bytes = [0; 4];
        let mut whole: &[u8] = b"FRAME\n0123";
        let mut cut: &[u8] = b"FRAME\n012";

        assert!(read_frame(&mut whole, &mut bytes).unwrap());
        assert_eq!(&bytes, b"0123");
        assert!(!read_frame(&mut whole, &mut bytes).unwrap());
        let failed = read_frame(&mut cut, &mut bytes).unwrap_err();
        assert!(
            matches!(failed, Failure::Stream(ref m) if m.contains("cut short")),
            "{failed:?}"
        );
    }

    /// Four frames of `SIZE`, yuv420p10le. Every sample differs from its
    /// neighbours
    fn distinct_sample_frames() -> Vec<Vec<u8>> {
        let (width, height) = SIZE;
        let samples = frame_len(width, height) / 2;
        (0..4_usize)
            .map(|frame| {
                (0..samples)
                    .map(|i| 64 + ((i * 7 + frame * 131) % 876) as u16)
                    .flat_map(u16::to_le_bytes)
                    .collect()
            })
            .collect()
    }

    /// Decodes `track` and returns its frames and what it counted
    fn decode_all(
        ffmpeg: &Path,
        track: &DecodedTrack,
        cancel: &AtomicBool,
    ) -> Result<(Vec<Vec<u8>>, Decoded), DecodeFailure> {
        let mut frames = Vec::new();
        let decoded = decode(
            ffmpeg,
            track,
            &[],
            None,
            cancel,
            &|_| {},
            &mut |size, frame| {
                assert_eq!(size, SIZE);
                frames.push(frame.to_vec());
                Ok(())
            },
        )?;

        Ok((frames, decoded))
    }

    #[test]
    fn a_lossless_source_decodes_to_its_codes() {
        let Some(ffmpeg) = dev_tool("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let frames = distinct_sample_frames();
        let not_cancelled = AtomicBool::new(false);

        for (format, muxer, file) in [
            (StreamFormat::Matroska, "matroska", "in.mkv"),
            (StreamFormat::Raw, "hevc", "in.hevc"),
        ] {
            let input = dir.path().join(file);
            lossless_hevc(&ffmpeg, &frames, SIZE, muxer, &input);
            let track = DecodedTrack {
                input: &input,
                format,
                track: None,
                name: NAME,
                uncropped: false,
            };

            let (decoded, counted) = decode_all(&ffmpeg, &track, &not_cancelled).unwrap();
            assert_eq!(decoded, frames, "{muxer}");
            let all = Decoded {
                frames: 4,
                leading: 0,
                concealed: None,
                software_fallback: false,
            };
            assert_eq!(counted, all);
        }
    }

    #[test]
    fn a_hardware_decode_gives_the_same_frames_as_software() {
        let Some(ffmpeg) = dev_tool("ffmpeg") else {
            return;
        };
        let not_cancelled = AtomicBool::new(false);
        let Some(hardware) = hardware_decoder(&ffmpeg, None, &not_cancelled).unwrap() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.hevc");
        // an open GOP, larger than the smallest picture a hardware decoder
        // takes
        let x265 = "keyint=24:min-keyint=24:open-gop=1:bframes=4:log-level=error";
        let options = ["-x265-params", x265, "-f", "hevc"];
        hevc_source(&ffmpeg, &["scale=384:216"], &options, &input);
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Raw,
            track: None,
            name: NAME,
            uncropped: false,
        };
        let decode_by = |hardware: Option<&HardwareDecoder>| {
            let mut frames = Vec::new();
            let mut keep = |_, frame: &[u8]| {
                frames.push(frame.to_vec());
                Ok(())
            };
            let decoded = decode(
                &ffmpeg,
                &track,
                &[],
                hardware,
                &not_cancelled,
                &|_| {},
                &mut keep,
            );
            (frames, decoded.unwrap())
        };

        let (software, _) = decode_by(None);
        let (frames, decoded) = decode_by(Some(&hardware));
        // a GPU that cannot take the stream proves nothing here
        if decoded.software_fallback {
            return;
        }
        assert_eq!(frames.len(), software.len());
        assert!(frames == software, "{} decodes other frames", hardware.name);
    }

    #[test]
    fn a_stream_cut_at_a_cra_leaves_out_its_rasl_pictures_alone() {
        let (Some(ffmpeg), Some(mkvmerge)) = (dev_tool("ffmpeg"), dev_tool("mkvmerge")) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let stream = dir.path().join("cut.hevc");
        open_gop_cut_at_cra(&ffmpeg, &stream);
        let matroska = dir.path().join("cut.mkv");
        let (to, from) = (matroska.to_str().unwrap(), stream.to_str().unwrap());
        run_tool(&mkvmerge, &["--quiet", "-o", to, from]);
        let not_cancelled = AtomicBool::new(false);

        for (input, format) in [
            (&stream, StreamFormat::Raw),
            (&matroska, StreamFormat::Matroska),
        ] {
            let track = DecodedTrack {
                input,
                format,
                track: None,
                name: NAME,
                uncropped: false,
            };
            let mut decoded = 0;
            let counted = decode(
                &ffmpeg,
                &track,
                &[],
                None,
                &not_cancelled,
                &|_| {},
                &mut |_, _| {
                    decoded += 1;
                    Ok(())
                },
            )
            .unwrap();
            assert!(counted.leading > 0, "{format:?}: {counted:?}");
            assert_eq!(decoded, counted.frames - counted.leading, "{format:?}");
        }
    }

    #[test]
    fn a_receiver_that_fails_ends_the_decode_with_its_failure() {
        let Some(ffmpeg) = dev_tool("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        lossless_hevc(&ffmpeg, &distinct_sample_frames(), SIZE, "matroska", &input);
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Matroska,
            track: None,
            name: NAME,
            uncropped: false,
        };
        let mut frames = 0;

        let failed = decode(
            &ffmpeg,
            &track,
            &[],
            None,
            &AtomicBool::new(false),
            &|_| {},
            &mut |_, _| {
                frames += 1;
                match frames {
                    2 => Err(Failure::Stream("the second frame".to_owned())),
                    _ => Ok(()),
                }
            },
        )
        .unwrap_err();
        assert!(
            matches!(failed, DecodeFailure::Pass(Failure::Stream(ref m)) if m == "the second frame"),
            "{failed:?}"
        );
        assert_eq!(frames, 2);
    }

    #[test]
    fn an_ffmpeg_that_fails_on_its_input_returns_its_error() {
        let Some(ffmpeg) = dev_tool("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.hevc");
        fs::write(&input, vec![0x55; 4096]).unwrap();
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Raw,
            track: None,
            name: NAME,
            uncropped: false,
        };

        let failed = decode_all(&ffmpeg, &track, &AtomicBool::new(false)).unwrap_err();
        let DecodeFailure::Ffmpeg { code, errors } = failed else {
            panic!("{failed:?}");
        };
        assert_ne!(code, Some(0));
        assert_eq!(errors[0], "the decode of video #0 failed");
        assert!(errors.len() > 1, "{errors:?}");
    }

    #[test]
    fn a_cancel_before_the_first_frame_or_after_one_ends_the_decode() {
        let Some(ffmpeg) = dev_tool("ffmpeg") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        lossless_hevc(&ffmpeg, &distinct_sample_frames(), SIZE, "matroska", &input);
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Matroska,
            track: None,
            name: NAME,
            uncropped: false,
        };

        let cancelled = AtomicBool::new(true);
        let failed = decode_all(&ffmpeg, &track, &cancelled).unwrap_err();
        let is_cancelled =
            |failed: &DecodeFailure| matches!(failed, DecodeFailure::Pass(Failure::Cancelled));
        assert!(is_cancelled(&failed), "{failed:?}");

        let cancel = AtomicBool::new(false);
        let mut frames = 0;
        let failed = decode(&ffmpeg, &track, &[], None, &cancel, &|_| {}, &mut |_, _| {
            frames += 1;
            cancel.store(true, Relaxed);
            Ok(())
        })
        .unwrap_err();
        assert!(is_cancelled(&failed), "{failed:?}");
        assert_eq!(frames, 1);
    }
}
