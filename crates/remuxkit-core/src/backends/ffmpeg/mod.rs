pub(crate) mod bake;
mod crop_detect;
mod encode_args;
mod extract_args;
pub(crate) mod fed_encode;
#[cfg(test)]
mod fed_encode_tests;
#[cfg(test)]
mod ffmpeg_tests;
mod first_frames;
mod hardware;
mod log;
mod parameter_trial;
mod pipe_args;
mod video_encoder_args;

use std::ffi::OsString;
use std::io::{BufRead as _, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

pub(crate) use crop_detect::detect_crop;
#[cfg(test)]
pub(crate) use encode_args::rewrap_args;
pub(crate) use encode_args::{
    EncodeInput, EncodeOutput, EncodedTrack, av1_siting_name, decodes_full_range, encode_args,
    encode_siting, h265_siting, is_known_siting, known_siting, measure_filters, seconds_text,
    stdout_rewrap_args, whole_mastering_display,
};
pub(crate) use extract_args::{CopiedStream, extraction_args};
pub(crate) use first_frames::first_audio_frames;
pub(crate) use hardware::{
    DecodedStream, GpuIdentity, HardwareDecoder, HardwareDecoding, Platform, SOFTWARE_DECODER,
    StepDecoder, StepEncoder, decoder_pick_codec, device_setup_failed, hardware_decoder,
    platform_decoder_name, platform_gpu_encoders, step_decoder, step_encoder, step_encoders,
    stream_decoder_args, survey_devices, unlisted_decode_gpu, unlisted_gpu, vulkan_decoder_name,
    wanted_gpu_name,
};
#[cfg(test)]
pub(crate) use hardware::{HardwareApi, av1_decoder_through};
pub(crate) use log::{
    DecoderFallback, KEPT_ERRORS, Log, concealed_errors_warning, error_message,
    names_only_null_context,
};
pub use parameter_trial::ParameterTrial;
pub(crate) use parameter_trial::{TriedEncode, TriedOutput, try_encode};
pub(crate) use pipe_args::{PipedInput, PipedStream, matroska_file_args, matroska_pipe_args};
pub(crate) use video_encoder_args::goes_through_hevc_metadata;

use super::{Job, JobHandle, pump, spawn_child};
use crate::dovi::StreamFormat;
use crate::error::Error;
use crate::job::{JobError, JobEvent, JobOutcome};
use crate::probe::{Rational, VideoTrack};
use crate::spec::{TrackRef, VideoCodec};
use crate::tools::{ToolProgram, Tools};

/// Ahead of a run's own arguments: no prompt and no banner, the log down
/// to its info lines with the level of each, and scratch an earlier run
/// left behind overwritten
const GLOBAL: [&str; 6] = [
    "-nostdin",
    "-hide_banner",
    "-v",
    "level+info",
    "-nostats",
    "-y",
];

/// After a picture's filters, its frames on stdout in YUV4MPEG2, 10-bit
/// 4:2:0. `-fps_mode passthrough` writes each frame once, none dropped or
/// repeated. `-strict -1` lets YUV4MPEG2 carry 10-bit samples
const FRAMES_ON_STDOUT: [&str; 9] = [
    "-fps_mode",
    "passthrough",
    "-strict",
    "-1",
    "-f",
    "yuv4mpegpipe",
    "-pix_fmt",
    "yuv420p10le",
    "pipe:1",
];

/// After a hardware decode, its frames on stdout raw in P010. A hardware
/// decoder gives P010, so ffmpeg converts nothing. `-avioflags direct`
/// writes each frame in one go
const P010_ON_STDOUT: [&str; 9] = [
    "-fps_mode",
    "passthrough",
    "-f",
    "rawvideo",
    "-pix_fmt",
    "p010le",
    "-avioflags",
    "direct",
    "pipe:1",
];

/// After [`GLOBAL`], the progress blocks on stdout. The ffmpeg of an
/// encode that the mux feeds runs without them, since its stdout carries
/// the encoded stream
const PROGRESS: [&str; 2] = ["-progress", "pipe:1"];

/// The most pictures a decoder holds back to put them in display order.
/// A stream that starts on an open GOP has at most as many leading
/// frames that no decoder can show
pub(crate) const MOST_REORDERED_FRAMES: u64 = 16;

/// How far a track's average frame rate may be from its frame rate, as a
/// share of it, while ffmpeg still encodes the track at its frame rate
const AVERAGE_FRAME_RATE_SLACK: f64 = 0.1;

/// Whether ffmpeg encodes `source` at the frame rate the probe reads for
/// it. ffmpeg does while the track's average frame rate is within
/// `AVERAGE_FRAME_RATE_SLACK` of that rate (`av_guess_frame_rate`). A track
/// of a variable frame rate is past it. ffprobe reads 1000 frames a second
/// for such a track in Matroska when it declares no frame duration. ffmpeg
/// then encodes at the average of the frames it reads first, or at the
/// rate the stream codes. The probe knows neither rate, so such a track
/// has no frame rate to check. A track without an average rate is encoded
/// at its frame rate
pub(crate) fn is_encoded_at_its_frame_rate(source: &VideoTrack) -> bool {
    let rates = (source.frame_rate.and_then(Rational::to_f64))
        .zip(source.average_frame_rate.and_then(Rational::to_f64));

    rates.is_none_or(|(own, average)| (average / own - 1.0).abs() <= AVERAGE_FRAME_RATE_SLACK)
}

/// The frame rate ffmpeg encodes `source` at, as near as the probe knows
/// it. That is the average rate of a track ffmpeg does not encode at its
/// frame rate. `None` for a track without a frame rate
pub(crate) fn encoded_frame_rate(source: &VideoTrack) -> Option<Rational> {
    match is_encoded_at_its_frame_rate(source) {
        true => source.frame_rate,
        false => source.average_frame_rate,
    }
}

/// `path` as a `file:` URL. Bare, ffmpeg would take a leading `-` for an
/// option, and `name:` for a protocol it lacks
fn file(path: &Path) -> OsString {
    let mut url = OsString::from("file:");
    url.push(path);
    url
}

/// Spawn ffmpeg with `args` after the global ones and `coder_args`.
/// `coder_args` pick the run's decoder and open the GPU it encodes on.
/// The progress is the share written of `duration`, the longest encoded
/// track's length in seconds. `counted` is the video track whose encoded
/// frames the progress counts, with the frames its source holds. A run
/// that leaves out leading frames of it ends with a warning. The run's
/// log is read into `log`.
///
/// Must be called from within a tokio runtime
pub(crate) fn spawn(
    tools: &Tools,
    coder_args: &[OsString],
    args: &[OsString],
    duration: Option<f64>,
    counted: Option<(TrackRef, u64)>,
    log: Log,
) -> Result<Job, Error> {
    let mut cmd = tools.ffmpeg.command();
    cmd.args(GLOBAL).args(PROGRESS).args(coder_args).args(args);
    start(cmd, duration, counted, log)
}

/// The warning of an encode that left out the first `frames` frames of a
/// track. `name` is the track as the message names it: `video #0`
pub(crate) fn leading_frames_warning(name: &str, frames: u64) -> String {
    let (frames, them) = match frames {
        1 => ("1 frame".to_owned(), "it"),
        n => (format!("{n} frames"), "them"),
    };

    format!(
        "{name}: {frames} before the first keyframe cannot be decoded, and the encode leaves {them} out"
    )
}

/// The warning of a measurement whose decode left out the first `frames`
/// frames of a track. `name` is the track as the message names it:
/// `video #0`
pub(crate) fn measured_leading_frames_warning(name: &str, frames: u64) -> String {
    let (frames, take) = match frames {
        1 => ("1 frame".to_owned(), "takes"),
        n => (format!("{n} frames"), "take"),
    };

    format!(
        "{name}: {frames} before the first keyframe cannot be decoded, and {take} the HDR10+ measured for the first scene"
    )
}

/// The warning of a run that encoded fewer frames than the source track
/// holds. `counted` is the track and its source's frame count. `encoded`
/// is the last frame count of the progress. More than
/// `MOST_REORDERED_FRAMES` missing frames are not leading frames. Verify
/// reports them
fn missing_leading_frames_warning(
    counted: Option<(TrackRef, u64)>,
    encoded: Option<u64>,
) -> Option<String> {
    let (track, source_frames) = counted?;
    let left_out = source_frames.checked_sub(encoded?)?;
    let leading = (1..=MOST_REORDERED_FRAMES).contains(&left_out);

    leading.then(|| leading_frames_warning(&format!("video #{track}"), left_out))
}

/// The arguments, after the global ones, of a decode into raw frames. The
/// stream comes on stdin. `format` says whether it is Matroska, a bare
/// HEVC stream or IVF. `codec` is the stream's. `filters` run on the
/// decoded picture. The frames go to stdout one per decoded frame, in
/// display order. `hardware` decodes the stream when it is set. An AV1
/// stream's decoder is named, as `stream_decoder_args` names it. ffmpeg
/// takes a Matroska track's crop off the picture, unless `uncropped` is
/// set.
///
/// The frames are YUV4MPEG2. Its header gives the frames' size. ffmpeg may
/// round a crop, so the size is unknown beforehand. With `p010_size` the
/// frames are raw P010 of that size instead. Set it only for a hardware
/// decode with no filters.
///
/// ffmpeg scales a frame of another size to `p010_size`. A probe takes the
/// size from the track's header. The stream's own pictures can have another
/// size
pub(crate) fn decode_args(
    format: StreamFormat,
    codec: VideoCodec,
    uncropped: bool,
    filters: &[String],
    hardware: Option<&HardwareDecoder>,
    p010_size: Option<(usize, usize)>,
) -> Vec<OsString> {
    // the feed sends an MP4 track as a Matroska stream of its own
    let demuxer = match format {
        StreamFormat::Matroska | StreamFormat::Mp4 => "matroska",
        StreamFormat::Raw => "hevc",
        StreamFormat::Ivf => "ivf",
    };
    // the fed stream holds the track alone
    let mut args = stream_decoder_args(hardware, &[DecodedStream { index: 0, codec }]);
    // the codec's own crop, its conformance window, still comes off
    if uncropped {
        args.extend(["-apply_cropping", "codec"].map(OsString::from));
    }

    args.extend(["-f", demuxer, "-i", "pipe:0", "-map", "0:v:0"].map(OsString::from));
    if !filters.is_empty() {
        args.extend(["-vf".into(), filters.join(",").into()]);
    }

    match p010_size {
        Some((width, height)) => {
            args.extend(["-s".into(), format!("{width}x{height}").into()]);
            args.extend(P010_ON_STDOUT.map(OsString::from));
        }
        None => args.extend(FRAMES_ON_STDOUT.map(OsString::from)),
    }

    args
}

/// ffmpeg with `args` after the global ones and `device_args`, and with
/// its stdin and stderr on pipes. `device_args` are the arguments that
/// open the GPU the run encodes on. The caller gives it its stdout. It is
/// a std command, since a decode or a bake spawns it from a blocking
/// thread
pub(crate) fn fed_command(
    ffmpeg: &ToolProgram,
    device_args: &[OsString],
    args: &[OsString],
) -> std::process::Command {
    let mut cmd = ffmpeg.blocking_command();
    cmd.args(GLOBAL).args(device_args).args(args);
    cmd.stdin(Stdio::piped()).stderr(Stdio::piped());

    cmd
}

/// ffmpeg with `args` after the global ones and `coder_args`, and with
/// its stdin, stdout and stderr on pipes. `coder_args` pick the run's
/// decoder and open the GPU it encodes on. It prints no progress. It is a
/// std command, since the mux spawns it from a blocking thread
pub(crate) fn piped_command(
    ffmpeg: &ToolProgram,
    coder_args: &[OsString],
    args: &[OsString],
) -> std::process::Command {
    let mut cmd = ffmpeg.blocking_command();
    cmd.args(GLOBAL).args(coder_args).args(args);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    cmd
}

fn start(
    mut cmd: Command,
    duration: Option<f64>,
    counted: Option<(TrackRef, u64)>,
    log: Log,
) -> Result<Job, Error> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = spawn_child(&mut cmd).map_err(|source| Error::JobSpawn {
        tool: "ffmpeg",
        source,
    })?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let total_us = duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| d * 1e6);

    let (events_tx, events) = mpsc::channel(256);
    // drained beside stdout, since a full stderr pipe would stall ffmpeg
    let log = tokio::spawn(read_log(stderr, log, events_tx.clone()));
    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    let driver_cancel = Arc::clone(&cancel);
    tokio::spawn(drive(
        child,
        stdout,
        log,
        total_us,
        counted,
        events_tx,
        driver_cancel,
        done_tx,
    ));

    Ok(Job {
        events,
        handle: JobHandle {
            cancel,
            outcome: done_rx,
        },
    })
}

/// Pumps the progress into the event channel and reports the outcome
/// through the handle. Exit code 0 is success, with a warning for each
/// thing `log` says went wrong on the way, and for leading frames of
/// `counted` that were left out. Anything else fails with the last error
/// lines of the log. So does a run whose hardware decode of AV1 stopped
#[expect(
    clippy::too_many_arguments,
    reason = "one caller hands over all a run has"
)]
async fn drive(
    mut child: Child,
    stdout: ChildStdout,
    log: JoinHandle<Log>,
    total_us: Option<f64>,
    counted: Option<(TrackRef, u64)>,
    events: mpsc::Sender<JobEvent>,
    cancel: Arc<Notify>,
    mut done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    let mut written = 0.0;
    let mut encoded_frames = None;
    let parse = |line: &str| {
        if let Some(frames) = line.strip_prefix("frame=") {
            encoded_frames = frames.trim().parse().ok();
            return None;
        }

        written = share(line, total_us?)?;
        Some(JobEvent::Progress(written))
    };
    let Some(ended) = pump(&mut child, stdout, parse, &events, &cancel, &mut done).await else {
        return;
    };

    let ended = match ended {
        Ok((code, _)) => Ok((code, log.await.unwrap_or_default())),
        Err(e) => Err(e),
    };
    let result = match ended {
        // ffmpeg's own AV1 decoder has no software to go on in, so frames
        // are missing
        Ok((Some(0), log)) if log.stopped_hardware_decode() => Err(JobError::Failed {
            code: Some(0),
            errors: log.failure_errors(),
        }),
        Ok((Some(0), log)) => {
            let mut warnings = log.warnings();
            warnings.extend(missing_leading_frames_warning(counted, encoded_frames));
            let outcome = if warnings.is_empty() {
                JobOutcome::Success
            } else {
                JobOutcome::SuccessWithWarnings
            };
            // ffmpeg's last progress block can end short of the length
            let full = (written < 1.0).then_some(JobEvent::Progress(1.0));
            let closing = full
                .into_iter()
                .chain(warnings.into_iter().map(JobEvent::Warning));
            match send_all(closing, &events, &cancel, &mut done).await {
                Some(true) => Ok(outcome),
                Some(false) => Err(JobError::Cancelled),
                None => return,
            }
        }
        Ok((code, log)) => Err(JobError::Failed {
            code,
            errors: log.failure_errors(),
        }),
        Err(e) => Err(e),
    };
    let _ = done.send(result);
}

/// Sends each of `closing`, the events of a run that has ended. `false`
/// when the job was cancelled first, and `None` when the handle was
/// dropped
async fn send_all(
    closing: impl Iterator<Item = JobEvent>,
    events: &mpsc::Sender<JobEvent>,
    cancel: &Notify,
    done: &mut oneshot::Sender<Result<JobOutcome, JobError>>,
) -> Option<bool> {
    for event in closing {
        tokio::select! {
            _ = events.send(event) => {}
            _ = cancel.notified() => return Some(false),
            _ = done.closed() => return None,
        }
    }

    Some(true)
}

/// The share of a `total_us` long track written, from the `out_time_us`
/// line of a progress block.
fn share(line: &str, total_us: f64) -> Option<f32> {
    let us: i64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    Some((us as f64 / total_us).clamp(0.0, 1.0) as f32)
}

/// `log` with the log on `stderr` read into it. The log is read as bytes
/// so a message with a path that is not UTF-8 cannot stop the draining.
/// `events` is sent the decoder's new name once the run's hardware decoder
/// failed to start
async fn read_log(
    stderr: impl AsyncRead + Unpin,
    mut log: Log,
    events: mpsc::Sender<JobEvent>,
) -> Log {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    while reader
        .read_until(b'\n', &mut buf)
        .await
        .is_ok_and(|n| n > 0)
    {
        let fell_back_before = log.software_fallback;
        log.read(&String::from_utf8_lossy(&buf));
        if !fell_back_before && let Some(name) = log.fallback_decoder_name() {
            let _ = events.send(JobEvent::Decoder(name.to_owned())).await;
        }
        buf.clear();
    }

    log
}

/// `read_log` for a blocking thread. It returns once `stderr` ends. ffmpeg
/// closes its stderr when it exits
pub(crate) fn read_log_blocking(stderr: impl Read, log: Log) -> Log {
    read_decode_log_blocking(stderr, log, || {})
}

/// `read_log_blocking` of a decode's log. `fell_back` is called once the
/// log says that the hardware decoder failed to start
pub(crate) fn read_decode_log_blocking(
    stderr: impl Read,
    mut log: Log,
    fell_back: impl Fn(),
) -> Log {
    let mut reader = std::io::BufReader::new(stderr);
    let mut buf = Vec::new();
    while reader.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
        let fell_back_before = log.software_fallback;
        log.read(&String::from_utf8_lossy(&buf));
        if log.software_fallback && !fell_back_before {
            fell_back();
        }
        buf.clear();
    }

    log
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::encode_args::tests::strs;
    use super::*;

    /// The first and last blocks of a 6 s FLAC encode, as ffmpeg 8.1
    /// printed them
    const BLOCKS: &str = "\
bitrate=   1.8kbits/s
total_size=553
out_time_us=2507755
out_time_ms=2507755
out_time=00:00:02.507755
dup_frames=0
drop_frames=0
speed=4.97x
progress=continue
bitrate=  97.5kbits/s
total_size=73118
out_time_us=6000000
out_time_ms=6000000
out_time=00:00:06.000000
dup_frames=0
drop_frames=0
speed=4.36x
progress=end
";

    #[test]
    fn a_decode_reads_its_feed_and_writes_10_bit_frames_with_their_size() {
        let args = |format, uncropped, filters: &[&str]| {
            let filters: Vec<String> = filters.iter().map(|f| f.to_string()).collect();
            let args = decode_args(format, VideoCodec::Hevc, uncropped, &filters, None, None);
            args.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };

        let output = "-fps_mode passthrough -strict -1 -f yuv4mpegpipe -pix_fmt yuv420p10le pipe:1";

        assert_eq!(
            args(StreamFormat::Matroska, false, &[]),
            format!("-f matroska -i pipe:0 -map 0:v:0 {output}")
        );
        let filters = ["crop=3840:1600:0:280", "zscale=1920:800"];
        assert_eq!(
            args(StreamFormat::Raw, false, &filters),
            format!(
                "-f hevc -i pipe:0 -map 0:v:0 -vf {} {output}",
                filters.join(",")
            )
        );
        assert_eq!(
            args(StreamFormat::Matroska, true, &[]),
            format!("-apply_cropping codec -f matroska -i pipe:0 -map 0:v:0 {output}")
        );

        let hevc = VideoCodec::Hevc;
        let p010 = decode_args(
            StreamFormat::Matroska,
            hevc,
            false,
            &[],
            None,
            Some((1920, 1080)),
        );
        assert_eq!(
            strs(&p010).join(" "),
            "-f matroska -i pipe:0 -map 0:v:0 -s 1920x1080 -fps_mode passthrough -f rawvideo \
             -pix_fmt p010le -avioflags direct pipe:1"
        );

        // dav1d decodes AV1 on the CPU, in IVF as in Matroska
        let av1 = decode_args(StreamFormat::Ivf, VideoCodec::Av1, false, &[], None, None);
        assert_eq!(
            strs(&av1).join(" "),
            format!("-c:0 libdav1d -f ivf -i pipe:0 -map 0:v:0 {output}")
        );
    }

    #[test]
    fn progress_is_the_share_of_the_source_written() {
        let shares: Vec<f32> = BLOCKS.lines().filter_map(|l| share(l, 6e6)).collect();
        assert_eq!(shares, [(2_507_755.0 / 6e6) as f32, 1.0]);
        assert_eq!(share("out_time_us=N/A", 6e6), None, "nothing written yet");
        assert_eq!(share("out_time_us=-23220", 6e6), Some(0.0));
        assert_eq!(share("out_time_us=7000000", 6e6), Some(1.0));
    }

    /// ffmpeg played by a shell one-liner, over a 1 s source. Its first
    /// output holds the encodes of the input's tracks 3 and 1
    fn fake(script: &str) -> Job {
        let tracks = vec![[3, 1].map(TrackRef::input).to_vec()];
        start(
            crate::backends::script(script),
            Some(1.0),
            None,
            Log::of(tracks, None),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn an_encode_that_leaves_out_leading_frames_warns_of_them() {
        #[cfg(windows)]
        let script = "echo frame=10 & echo out_time_us=500000 & echo frame=482 & echo out_time_us=1000000 & exit 0";
        #[cfg(not(windows))]
        let script = "echo frame=10; echo out_time_us=500000; echo frame=482; echo out_time_us=1000000; exit 0";
        let run_with = |source_frames| {
            let counted = Some((TrackRef::input(0), source_frames));
            start(
                crate::backends::script(script),
                Some(1.0),
                counted,
                Log::default(),
            )
            .unwrap()
        };

        let mut job = run_with(484);
        let warning = "video #0: 2 frames before the first keyframe cannot be decoded, and the encode leaves them out";
        assert_eq!(
            drain(&mut job).await,
            [
                JobEvent::Progress(0.5),
                JobEvent::Progress(1.0),
                JobEvent::Warning(warning.to_owned()),
            ]
        );
        let outcome = job.handle.wait().await;
        assert!(matches!(outcome, Ok(JobOutcome::SuccessWithWarnings)));

        // every frame encoded, more frames than the source holds, and
        // more missing than a decoder reorders
        for source_frames in [482, 480, 499] {
            let mut job = run_with(source_frames);
            assert_eq!(drain(&mut job).await.len(), 2, "{source_frames}");
            assert!(matches!(job.handle.wait().await, Ok(JobOutcome::Success)));
        }

        assert_eq!(
            leading_frames_warning("video #1", 1),
            "video #1: 1 frame before the first keyframe cannot be decoded, and the encode leaves it out"
        );
    }

    async fn drain(job: &mut Job) -> Vec<JobEvent> {
        let mut events = Vec::new();
        while let Some(event) = job.events.recv().await {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn a_failure_carries_its_code_and_the_last_error_lines() {
        #[cfg(windows)]
        let script = "echo out_time_us=500000 & (for /L %i in (1,1,25) do @echo [error] line %i 1>&2) & echo [info] Conversion failed! 1>&2 & exit 3";
        #[cfg(not(windows))]
        let script = "echo out_time_us=500000; i=1; while [ $i -le 25 ]; do echo \"[error] line $i\" >&2; i=$((i+1)); done; echo '[info] Conversion failed!' >&2; exit 3";

        let mut job = fake(script);
        assert_eq!(drain(&mut job).await, [JobEvent::Progress(0.5)]);
        match job.handle.wait().await {
            Err(JobError::Failed {
                code: Some(3),
                errors,
            }) => {
                let last: Vec<String> = (6..=25).map(|i| format!("line {i}")).collect();
                assert_eq!(errors, last, "the last twenty, the info line skipped");
            }
            other => panic!("expected the failure, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_clean_exit_ends_at_full_progress() {
        #[cfg(windows)]
        let script =
            "echo out_time_us=500000 & echo progress=end & echo [info] size= 397KiB 1>&2 & exit 0";
        #[cfg(not(windows))]
        let script =
            "echo out_time_us=500000; echo progress=end; echo '[info] size= 397KiB' >&2; exit 0";

        let mut job = fake(script);
        assert_eq!(
            drain(&mut job).await,
            [JobEvent::Progress(0.5), JobEvent::Progress(1.0)],
            "ffmpeg's last block can end short"
        );
        assert!(matches!(job.handle.wait().await, Ok(JobOutcome::Success)));
    }

    #[tokio::test]
    async fn a_clean_exit_warns_of_what_the_log_says_went_wrong() {
        #[cfg(windows)]
        let script = "echo out_time_us=1000000 & echo [ac3 @ 000002a19ed4b400] [error] exponent -2 is out-of-range 1>&2 & echo [af#0:1 @ 0000021746bd9e00] [info] Reconfiguring filter graph because audio parameters changed to 48000 Hz, 5.1(side), fltp 1>&2 & exit 0";
        #[cfg(not(windows))]
        let script = "echo out_time_us=1000000; echo '[ac3 @ 000002a19ed4b400] [error] exponent -2 is out-of-range' >&2; echo '[af#0:1 @ 0000021746bd9e00] [info] Reconfiguring filter graph because audio parameters changed to 48000 Hz, 5.1(side), fltp' >&2; exit 0";

        let mut job = fake(script);
        let warning = |text: &str| JobEvent::Warning(text.to_owned());
        assert_eq!(
            drain(&mut job).await,
            [
                JobEvent::Progress(1.0),
                warning("ffmpeg concealed 1 decode error"),
                warning(
                    "audio #1 changes to 48000 Hz, 5.1(side) mid-track, and is converted to what it started as"
                ),
            ]
        );
        let outcome = job.handle.wait().await;
        assert!(matches!(outcome, Ok(JobOutcome::SuccessWithWarnings)));
    }

    #[tokio::test]
    async fn cancel_kills_ffmpeg() {
        #[cfg(windows)]
        let script = "echo out_time_us=100000 & ping -n 30 127.0.0.1 > NUL";
        #[cfg(not(windows))]
        let script = "echo out_time_us=100000; sleep 30";

        let mut job = fake(script);
        assert!(job.events.recv().await.is_some(), "ffmpeg is running");
        job.handle.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(10), job.handle.wait())
            .await
            .expect("cancel must not hang");
        assert!(
            matches!(outcome, Err(JobError::Cancelled)),
            "got: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_launch_names_ffmpeg() {
        let tools = Tools {
            ffmpeg: ToolProgram::External("definitely-not-a-real-ffmpeg".into()),
            ..Default::default()
        };
        let spawned = spawn(&tools, &[], &[], None, None, Log::default());
        assert!(matches!(
            spawned,
            Err(Error::JobSpawn { tool: "ffmpeg", .. })
        ));
    }
}
