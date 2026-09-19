use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::sync::{Notify, mpsc, oneshot};

use super::{Job, JobHandle, command, pump};
use crate::error::Error;
use crate::job::{JobError, JobEvent, JobOutcome};
use crate::spec::{AudioCodec, AudioEncode};
use crate::tools::Tools;

/// Ahead of a step's own arguments: no prompt and no banner, errors alone
/// on stderr, the progress blocks on stdout, and scratch an earlier run
/// left behind overwritten
const GLOBAL: [&str; 8] = [
    "-nostdin",
    "-hide_banner",
    "-v",
    "error",
    "-nostats",
    "-progress",
    "pipe:1",
    "-y",
];

/// The stderr lines a failure keeps, the last ones: a damaged source can
/// print one per frame before the line that ends the run
const KEPT_ERRORS: usize = 20;

/// The arguments that encode track `track` of `input` as `encode` asks,
/// into Matroska at `output`.
pub(crate) fn audio_args(
    input: &Path,
    track: u64,
    encode: &AudioEncode,
    output: &Path,
) -> Vec<OsString> {
    let mut args = vec!["-i".into(), file(input), "-map".into()];
    args.push(format!("0:{track}").into());
    args.extend(["-map_metadata", "-1", "-map_chapters", "-1"].map(OsString::from));
    args.extend(["-c:a".into(), encoder(encode.codec).into()]);
    if let Some(kbps) = encode.bitrate_kbps {
        args.extend(["-b:a".into(), format!("{kbps}k").into()]);
    }
    args.extend(["-f".into(), "matroska".into(), file(output)]);

    args
}

/// ffmpeg's encoder for `codec`
fn encoder(codec: AudioCodec) -> &'static str {
    match codec {
        AudioCodec::Flac => "flac",
        AudioCodec::Opus => "libopus",
        AudioCodec::Aac => "aac",
        AudioCodec::Eac3 => "eac3",
        AudioCodec::Ac3 => "ac3",
    }
}

/// `path` as a `file:` URL. Bare, ffmpeg would take a leading `-` for an
/// option, and `name:` for a protocol it lacks
fn file(path: &Path) -> OsString {
    let mut url = OsString::from("file:");
    url.push(path);
    url
}

/// Spawn ffmpeg with `args` after the global flags. The progress is the
/// share written of `duration`, the source's length in seconds.
///
/// Must be called from within a tokio runtime
pub(crate) fn spawn(tools: &Tools, args: &[OsString], duration: Option<f64>) -> Result<Job, Error> {
    let mut cmd = command(&tools.ffmpeg);
    cmd.args(GLOBAL).args(args);
    start(cmd, duration)
}

fn start(mut cmd: Command, duration: Option<f64>) -> Result<Job, Error> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|source| Error::JobSpawn {
        tool: "ffmpeg",
        source,
    })?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let total_us = duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| d * 1e6);

    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    let driver_cancel = Arc::clone(&cancel);
    tokio::spawn(drive(
        child,
        stdout,
        stderr,
        total_us,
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
/// through the handle: exit code 0 is success, and anything else fails
/// with the last of what stderr said
async fn drive(
    mut child: Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
    total_us: Option<f64>,
    events: mpsc::Sender<JobEvent>,
    cancel: Arc<Notify>,
    mut done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    // drained beside stdout, since a full stderr pipe would stall ffmpeg
    let errors = tokio::spawn(tail(stderr));
    let parse = |line: &str| Some(JobEvent::Progress(share(line, total_us?)?));
    let Some(ended) = pump(&mut child, stdout, parse, &events, &cancel, &mut done).await else {
        return;
    };

    let result = match ended {
        Ok((Some(0), _)) => Ok(JobOutcome::Success),
        Ok((code, _)) => Err(JobError::Failed {
            code,
            errors: errors.await.unwrap_or_default(),
        }),
        Err(e) => Err(e),
    };
    let _ = done.send(result);
}

/// The share of a `total_us` long source written, from the `out_time_us`
/// line of a progress block.
fn share(line: &str, total_us: f64) -> Option<f32> {
    let us: i64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    Some((us as f64 / total_us).clamp(0.0, 1.0) as f32)
}

/// The last non-blank lines of `stderr`, read as bytes so a message with
/// a path that is not UTF-8 cannot stop the draining
async fn tail(stderr: impl AsyncRead + Unpin) -> Vec<String> {
    let mut reader = BufReader::new(stderr);
    let mut kept = VecDeque::with_capacity(KEPT_ERRORS);
    let mut buf = Vec::new();
    while reader
        .read_until(b'\n', &mut buf)
        .await
        .is_ok_and(|n| n > 0)
    {
        let line = String::from_utf8_lossy(&buf).trim().to_owned();
        buf.clear();
        if line.is_empty() {
            continue;
        }
        if kept.len() == KEPT_ERRORS {
            kept.pop_front();
        }
        kept.push_back(line);
    }

    kept.into()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
    fn progress_is_the_share_of_the_source_written() {
        let shares: Vec<f32> = BLOCKS.lines().filter_map(|l| share(l, 6e6)).collect();
        assert_eq!(shares, [(2_507_755.0 / 6e6) as f32, 1.0]);
        assert_eq!(share("out_time_us=N/A", 6e6), None, "nothing written yet");
        assert_eq!(share("out_time_us=-23220", 6e6), Some(0.0));
        assert_eq!(share("out_time_us=7000000", 6e6), Some(1.0));
    }

    fn strs(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn an_audio_encode_takes_its_track_alone_into_matroska() {
        let opus = AudioEncode {
            codec: AudioCodec::Opus,
            bitrate_kbps: Some(256),
        };
        let args = audio_args(Path::new("in.mkv"), 1, &opus, Path::new("out.mka"));
        assert_eq!(
            strs(&args),
            [
                "-i",
                "file:in.mkv",
                "-map",
                "0:1",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-c:a",
                "libopus",
                "-b:a",
                "256k",
                "-f",
                "matroska",
                "file:out.mka",
            ]
        );

        // lossless takes no bitrate, and names like an option or a
        // protocol stay files
        let flac = AudioEncode {
            codec: AudioCodec::Flac,
            bitrate_kbps: None,
        };
        let args = audio_args(Path::new("-in.mkv"), 2, &flac, Path::new("a:out.mka"));
        let args = strs(&args);
        assert_eq!(args[..2], ["-i", "file:-in.mkv"]);
        assert_eq!(
            args[8..],
            ["-c:a", "flac", "-f", "matroska", "file:a:out.mka"]
        );
    }

    #[test]
    fn each_codec_has_its_encoder() {
        use AudioCodec::*;
        let encoders = [Flac, Opus, Aac, Eac3, Ac3].map(encoder);
        assert_eq!(encoders, ["flac", "libopus", "aac", "eac3", "ac3"]);
    }

    /// ffmpeg played by a shell one-liner, over a 1 s source
    fn fake(script: &str) -> Job {
        start(crate::backends::script(script), Some(1.0)).unwrap()
    }

    async fn drain(job: &mut Job) -> Vec<JobEvent> {
        let mut events = Vec::new();
        while let Some(event) = job.events.recv().await {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn a_failure_carries_its_code_and_the_last_stderr_lines() {
        #[cfg(windows)]
        let script = "echo out_time_us=500000 & (for /L %i in (1,1,25) do @echo line %i 1>&2) & echo. 1>&2 & exit 3";
        #[cfg(not(windows))]
        let script = "echo out_time_us=500000; i=1; while [ $i -le 25 ]; do echo \"line $i\" >&2; i=$((i+1)); done; echo >&2; exit 3";

        let mut job = fake(script);
        assert_eq!(drain(&mut job).await, [JobEvent::Progress(0.5)]);
        match job.handle.wait().await {
            Err(JobError::Failed {
                code: Some(3),
                errors,
            }) => {
                let last: Vec<String> = (6..=25).map(|i| format!("line {i}")).collect();
                assert_eq!(errors, last, "the last twenty, the blank line skipped");
            }
            other => panic!("expected the failure, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_clean_exit_succeeds_whatever_stderr_said() {
        #[cfg(windows)]
        let script = "echo out_time_us=1000000 & echo progress=end & echo recovered 1>&2 & exit 0";
        #[cfg(not(windows))]
        let script = "echo out_time_us=1000000; echo progress=end; echo recovered >&2; exit 0";

        let mut job = fake(script);
        assert_eq!(drain(&mut job).await, [JobEvent::Progress(1.0)]);
        assert!(matches!(job.handle.wait().await, Ok(JobOutcome::Success)));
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
            ffmpeg: "definitely-not-a-real-ffmpeg".into(),
            ..Default::default()
        };
        let spawned = spawn(&tools, &[], None);
        assert!(matches!(
            spawned,
            Err(Error::JobSpawn { tool: "ffmpeg", .. })
        ));
    }
}
