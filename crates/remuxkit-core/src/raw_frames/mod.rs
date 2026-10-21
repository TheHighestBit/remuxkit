mod frame_stdout;
mod picture_count;

use std::fs::File;
use std::io::{self, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::process::{Child, ChildStdin};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use frame_stdout::ReceivedFrames;
#[cfg(test)]
pub(crate) use frame_stdout::frame_len;
pub(crate) use frame_stdout::{
    FrameFormat, FramesFailure, frame_reader, receive_frames_off_stdout, set_frame_stdout,
};
use picture_count::NalScanner;
pub(crate) use picture_count::{FirstLeading, PictureCount};

use crate::backends::blocking_spawn_child;
use crate::backends::ffmpeg::{
    HardwareDecoding, Log, SOFTWARE_DECODER, decode_args, device_setup_failed, fed_command,
    hardware_decoder, read_decode_log_blocking,
};
use crate::dovi::{self, Failure, Progress, Source, StreamBuf, StreamFormat, is_irap};
use crate::hdr10plus_measure::{
    CPU_AFTER_GPU_FAILED, GpuMeasuring, measuring_device_name, measuring_gpu,
};
use crate::job::{JobError, JobOutcome};
use crate::local::Sink;
use crate::matroska::{self, read_track_entry, write_feed_frame, write_feed_start};
use crate::tools::{DecodeOn, ToolProgram};

/// How long the watcher waits between two reads of the cancel flag
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// Bytes per read of a bare stream and of ffmpeg's frames
const CHUNK: usize = 1 << 20;

/// What receives each frame of ffmpeg's stdout, with the frame's width and
/// height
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
    /// The width and height of the picture ffmpeg decodes, when the caller
    /// knows them. A hardware decode with no filters then hands its frames
    /// over raw in P010. ffmpeg scales a frame of another size to them
    pub(crate) size: Option<(usize, usize)>,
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
pub(crate) enum FeedFailure {
    /// The source could not be read, or it holds what the decode cannot
    /// handle
    Source(Failure),
    /// The decoder stopped taking the feed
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
    ffmpeg: &ToolProgram,
    track: &DecodedTrack,
    filters: &[String],
    hardware: Option<HardwareDecoding<'_>>,
    cancel: &AtomicBool,
    progress: &(dyn Fn(f32) + Sync),
    frame: &mut ReceiveFrame,
) -> Result<Decoded, DecodeFailure> {
    let feed_stdin = |stdin| feed(track, stdin, progress);
    let source = FedSource {
        name: track.name,
        format: track.format,
        uncropped: track.uncropped,
        size: track.size,
    };

    decode_fed(ffmpeg, source, filters, hardware, cancel, feed_stdin, frame)
}

/// `decode` of a bare HEVC stream that another thread sends in `chunks`.
/// The stream ends when the sender of `chunks` is dropped. `name` is how a
/// message names the stream
pub(crate) fn decode_sent_stream(
    ffmpeg: &ToolProgram,
    name: &str,
    chunks: Receiver<StreamBuf>,
    hardware: Option<HardwareDecoding<'_>>,
    cancel: &AtomicBool,
    frame: &mut ReceiveFrame,
) -> Result<Decoded, DecodeFailure> {
    let feed_stdin = |stdin| feed_sent_stream(name, chunks, stdin);
    let source = FedSource {
        name,
        format: StreamFormat::Raw,
        uncropped: false,
        size: None,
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
    /// The width and height of the picture ffmpeg decodes, when known
    size: Option<(usize, usize)>,
}

/// `decode` of the stream `source`. `feed_stdin` writes the stream to
/// ffmpeg's stdin and counts its pictures
fn decode_fed(
    ffmpeg: &ToolProgram,
    source: FedSource<'_>,
    filters: &[String],
    hardware: Option<HardwareDecoding<'_>>,
    cancel: &AtomicBool,
    feed_stdin: impl FnOnce(ChildStdin) -> Result<PictureCount, FeedFailure> + Send,
    frame: &mut ReceiveFrame,
) -> Result<Decoded, DecodeFailure> {
    // a hardware decoder gives P010, so ffmpeg sends it unconverted. Raw
    // P010 has no header, so the frames' size must be known. Filters
    // change the size. `read_p010_frame` reads an even width and height
    // only
    let p010_size = (source.size).filter(|&(width, height)| {
        let even = width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0;
        hardware.is_some() && filters.is_empty() && even
    });
    let frame_format = match p010_size {
        Some((width, height)) => FrameFormat::P010 { width, height },
        None => FrameFormat::Y4m,
    };
    let args = decode_args(
        source.format,
        source.uncropped,
        filters,
        hardware.map(|hardware| hardware.decoder),
        p010_size,
    );
    let mut command = fed_command(ffmpeg, &[], &args);
    let pipe_read_end = set_frame_stdout(&mut command)?;
    let mut child = blocking_spawn_child(&mut command)
        .map_err(|e| Failure::Stream(format!("ffmpeg could not be started: {e}")))?;
    // on Windows `command` holds the named pipe's write end. Once it is
    // dropped, ffmpeg holds the only one, and the frames end when ffmpeg
    // exits
    drop(command);
    let stdin = child.stdin.take().expect("stdin was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let stdout = frame_reader(&mut child, pipe_read_end);
    let child = Mutex::new(child);

    let (decoding, decode_ended) = mpsc::channel::<()>();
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
        let fell_back = hardware.map(|hardware| hardware.fell_back);
        let log = scope.spawn(move || {
            read_decode_log_blocking(stderr, Log::default(), || {
                if let Some(fell_back) = fell_back {
                    fell_back();
                }
            })
        });
        // dropped when the decode ends, also by a panic. That ends the
        // watcher
        let _decoding = decoding;

        let ReceivedFrames {
            frames: decoded,
            killed,
        } = receive_frames_off_stdout(child, stdout, frame_format, cancel, frame);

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

    let decoded = decoded.map_err(Failure::from)?;
    let count = check_decoded_frames(source.name, fed, decoded)?;

    let concealed = log.concealed_warning();
    Ok(Decoded {
        frames: count.pictures,
        leading: count.leading,
        concealed: concealed.map(|warning| format!("{}: {warning}", source.name)),
        software_fallback: log.software_fallback,
    })
}

/// The pictures the feed of the track `name` counted, once the decode gave
/// `decoded` frames. Fails unless the feed ran to its end and every picture
/// but the leading ones came back
pub(crate) fn check_decoded_frames(
    name: &str,
    fed: Result<PictureCount, FeedFailure>,
    decoded: u64,
) -> Result<PictureCount, Failure> {
    let Ok(count) = fed else {
        let early = format!("the decode of {name} ended before its feed did");
        return Err(Failure::Stream(early));
    };
    let expected = count.pictures - count.leading;
    if decoded != expected {
        let short = format!("the decode of {name} returned {decoded} frames of {expected}");
        return Err(Failure::Stream(short));
    }

    Ok(count)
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
    /// Whether the work measures the decoded frames' HDR10+. The job then
    /// names the device that measures
    pub(crate) measures: bool,
}

/// `attempt` as a job's work, the work of `step` on the track `name`. The
/// decodes run on the decoder that `hardware_decoder` picks by `decode_on`.
/// A step that measures does so on the GPU that `measuring_gpu` picks, or on
/// the CPU when it picks none. The job names the decoder, and the device
/// that measures. It names the decoder again as soon as ffmpeg falls back
/// to software. It names the device again once the CPU kernel takes over
/// from the GPU kernel.
///
/// When the decoder's device fails to open, `attempt` runs once more in
/// software, and the job names that too. The probe here has opened the
/// device already. A driver reset, or the GPUs listed in another order,
/// can make it fail to open again.
///
/// A job that decoded on the CPU in place of the hardware decoder ends with
/// a warning
pub(crate) fn run_on_decoder(
    ffmpeg: &ToolProgram,
    decode_on: &DecodeOn,
    step: DecodingStep,
    name: &str,
    sink: &Sink,
    attempt: impl Fn(
        Option<HardwareDecoding<'_>>,
        Option<GpuMeasuring<'_>>,
    ) -> Result<DecodedWork, DecodeFailure>,
) -> Result<JobOutcome, JobError> {
    let hardware = hardware_decoder(ffmpeg, decode_on, sink.cancel())
        .map_err(|reason| (step.failed)(vec![format!("the decode of {name}: {reason}")]))?;
    let gpu = if step.measures {
        measuring_gpu(hardware.as_ref(), decode_on)
    } else {
        None
    };
    let decoder = (hardware.as_ref()).map_or(SOFTWARE_DECODER, |hardware| &hardware.name);
    sink.decoder(decoder.to_owned());
    if step.measures {
        sink.measuring_device(measuring_device_name(gpu.as_ref()));
    }

    // each of the work's decodes can fall back. The job hears of it once
    let fallback_named = AtomicBool::new(false);
    let fell_back = || {
        if let Some(hardware) = &hardware
            && !fallback_named.swap(true, Relaxed)
        {
            sink.decoder(hardware.fallback_name());
        }
    };
    let decoding = (hardware.as_ref()).map(|decoder| HardwareDecoding {
        decoder,
        fell_back: &fell_back,
    });
    let gpu_fallback_named = AtomicBool::new(false);
    let gpu_fell_back = || {
        if !gpu_fallback_named.swap(true, Relaxed) {
            sink.measuring_device(CPU_AFTER_GPU_FAILED.to_owned());
        }
    };
    let measuring = (gpu.as_ref()).map(|gpu| GpuMeasuring {
        gpu,
        fell_back: &gpu_fell_back,
    });

    let caught = |hardware| panic::catch_unwind(AssertUnwindSafe(|| attempt(hardware, measuring)));
    let mut attempted = caught(decoding);
    let mut reran_in_software = false;
    if let (Some(_), Ok(Err(DecodeFailure::Ffmpeg { errors, .. }))) = (&hardware, &attempted)
        && device_setup_failed(errors)
    {
        fell_back();
        attempted = caught(None);
        reran_in_software = true;
    }

    // the job would report a panic as a failed conversion
    let Ok(attempted) = attempted else {
        return Err((step.failed)(vec![format!(
            "the {} of {name} panicked",
            step.work
        )]));
    };
    match attempted {
        Ok(mut done) => {
            if (done.software_fallback || reran_in_software)
                && let Some(hardware) = &hardware
            {
                done.warnings.push(hardware.fallback_warning(name));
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

/// Kills `child` once `cancel` is set. A feeder that waits on a write to
/// the child's stdin never reads the flag itself. Returns once the sender
/// of `ended` is dropped
pub(crate) fn kill_at_cancel(child: &Mutex<Child>, cancel: &AtomicBool, ended: &Receiver<()>) {
    while let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(CANCEL_POLL) {
        if cancel.load(Relaxed) {
            kill_child(child);
            return;
        }
    }
}

/// Kills `child`. A child that has exited already is left as it is
pub(crate) fn kill_child(child: &Mutex<Child>) {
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

/// Feeds `track` to `stdin`, and counts its pictures. A Matroska track goes
/// as a Matroska stream of its own, a bare stream as it is. `stdin` is
/// dropped at the end, which closes a child's stdin
pub(crate) fn feed(
    track: &DecodedTrack,
    stdin: impl Write,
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
    mut stdin: impl Write,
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
    mut stdin: impl Write,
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

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::backends::ffmpeg::{HardwareDecoder, hardware_decoder};
    use crate::job::JobEvent;
    use crate::testing::{
        self, dev_tool, hevc_source, lossless_hevc, open_gop_cut_at_cra, run_mkvmerge,
    };

    const NAME: &str = "video #0";

    /// The width and height of the test frames
    const SIZE: (usize, usize) = (64, 48);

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
        ffmpeg: &ToolProgram,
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
        let ffmpeg = testing::ffmpeg();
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
                size: None,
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

    #[tokio::test]
    async fn a_decode_on_the_cpu_runs_in_software_and_is_named_so() {
        let step = DecodingStep {
            work: "measurement",
            failed: |errors| JobError::Measure { errors },
            io: JobError::MeasureIo,
            measures: true,
        };
        let ffmpeg = ToolProgram::External("no-such-ffmpeg".into());
        let mut job = crate::local::spawn(move |sink| {
            run_on_decoder(
                &ffmpeg,
                &DecodeOn::Cpu,
                step,
                NAME,
                sink,
                |hardware, gpu| {
                    assert!(hardware.is_none(), "the software decoder");
                    assert!(gpu.is_none(), "the CPU kernel");
                    Ok(DecodedWork {
                        warnings: Vec::new(),
                        software_fallback: false,
                    })
                },
            )
        });

        let mut decoders = Vec::new();
        while let Some(event) = job.events.recv().await {
            if let JobEvent::Decoder(decoder) = event {
                decoders.push(decoder);
            }
        }

        assert_eq!(decoders, ["CPU"]);
        assert!(job.handle.wait().await.is_ok());
    }

    #[test]
    fn a_hardware_decode_gives_the_same_frames_as_software() {
        let ffmpeg = testing::ffmpeg();
        let not_cancelled = AtomicBool::new(false);
        let default = DecodeOn::Default;
        let Some(hardware) = hardware_decoder(&ffmpeg, &default, &not_cancelled).unwrap() else {
            return;
        };
        assert_eq!(
            hardware_decoder(&ffmpeg, &DecodeOn::Cpu, &not_cancelled),
            Ok(None),
            "a decode on the CPU leaves {} out",
            hardware.name
        );
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.hevc");
        // an open GOP, larger than the smallest picture a hardware decoder
        // takes
        let x265 = "keyint=24:min-keyint=24:open-gop=1:bframes=4:log-level=error";
        let options = ["-x265-params", x265, "-f", "hevc"];
        let (width, height) = (384, 216);
        hevc_source(
            &ffmpeg,
            &[&format!("scale={width}:{height}")],
            &options,
            &input,
        );
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Raw,
            track: None,
            name: NAME,
            uncropped: false,
            size: None,
        };
        let decode_by = |hardware: Option<&HardwareDecoder>, size| {
            let track = DecodedTrack { size, ..track };
            let hardware = hardware.map(|decoder| HardwareDecoding {
                decoder,
                fell_back: &|| {},
            });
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

        let (software, _) = decode_by(None, None);
        let (frames, decoded) = decode_by(Some(&hardware), None);
        // a GPU that cannot take the stream proves nothing here
        if decoded.software_fallback {
            return;
        }
        assert_eq!(frames.len(), software.len());
        assert!(frames == software, "{} decodes other frames", hardware.name);

        // with the size known, the frames come over as P010
        let (p010_frames, _) = decode_by(Some(&hardware), Some((width, height)));
        assert!(
            p010_frames == software,
            "{}'s P010 frames differ",
            hardware.name
        );
    }

    #[test]
    fn a_stream_cut_at_a_cra_leaves_out_its_rasl_pictures_alone() {
        let ffmpeg = testing::ffmpeg();
        let Some(mkvmerge) = dev_tool("mkvmerge") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let stream = dir.path().join("cut.hevc");
        open_gop_cut_at_cra(&ffmpeg, &stream);
        let matroska = dir.path().join("cut.mkv");
        let (to, from) = (matroska.to_str().unwrap(), stream.to_str().unwrap());
        run_mkvmerge(&mkvmerge, &["--quiet", "-o", to, from]);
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
                size: None,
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
        let ffmpeg = testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        lossless_hevc(&ffmpeg, &distinct_sample_frames(), SIZE, "matroska", &input);
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Matroska,
            track: None,
            name: NAME,
            uncropped: false,
            size: None,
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
        let ffmpeg = testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.hevc");
        fs::write(&input, vec![0x55; 4096]).unwrap();
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Raw,
            track: None,
            name: NAME,
            uncropped: false,
            size: None,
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
        let ffmpeg = testing::ffmpeg();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.mkv");
        lossless_hevc(&ffmpeg, &distinct_sample_frames(), SIZE, "matroska", &input);
        let track = DecodedTrack {
            input: &input,
            format: StreamFormat::Matroska,
            track: None,
            name: NAME,
            uncropped: false,
            size: None,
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
