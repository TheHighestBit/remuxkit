#[cfg(test)]
mod external_ffmpeg_tests;
mod log;

use std::ffi::OsString;
use std::io::{BufRead as _, Read};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

pub(crate) use log::Log;

use super::{Job, JobHandle, blocking_command, command, pump};
use crate::error::Error;
use crate::job::{JobError, JobEvent, JobOutcome};
use crate::probe::{AudioTrack, ExtendedSurround};
use crate::spec::{AudioCodec, AudioEncode, Downmix, Takes, TrackRef};
use crate::tools::Tools;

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

/// After [`GLOBAL`], the progress blocks on stdout. The copy's ffmpeg
/// runs without them, since its stdout carries the encoded stream
const PROGRESS: [&str; 2] = ["-progress", "pipe:1"];

/// What an encode run reads
pub(crate) enum EncodeInput<'a> {
    File(&'a Path),
    /// One track as a Matroska stream on stdin, which the copy feeds
    Feed,
}

/// One output of an encode run
pub(crate) enum EncodeOutput<'a> {
    Scratch {
        path: &'a Path,
        start_secs: Option<f64>,
        tracks: Vec<EncodedTrack<'a>>,
    },
    /// The encoded tracks the copy keeps, as one Matroska stream on stdout
    Stdout { tracks: Vec<EncodedTrack<'a>> },
    /// One encoded track in a file of its codec's own format
    Extraction {
        path: &'a Path,
        track: EncodedTrack<'a>,
    },
}

/// One encode of a source track
#[derive(Clone, Copy)]
pub(crate) struct EncodedTrack<'a> {
    /// ffmpeg's index of the source track in the input
    pub(crate) stream: u64,
    pub(crate) encode: AudioEncode,
    /// The source track as probed
    pub(crate) source: &'a AudioTrack,
}

/// The arguments of one run that reads `input` once and writes each of
/// `outputs`
pub(crate) fn encode_args(input: &EncodeInput, outputs: &[EncodeOutput]) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    // the AC-3 and E-AC-3 decoders compress the dynamic range unless told
    // not to
    let decoder = ["-drc_scale", "0"];
    match input {
        EncodeInput::File(path) => {
            args.extend(decoder.map(OsString::from));
            args.extend(["-i".into(), file(path)]);
        }
        // the feed carries the input's own times, which the copy places
        // the encoded blocks by
        EncodeInput::Feed => {
            args.push("-copyts".into());
            args.extend(decoder.map(OsString::from));
            args.extend(["-f", "matroska", "-i", "pipe:0"].map(OsString::from));
        }
    }

    for output in outputs {
        let tracks = match output {
            EncodeOutput::Scratch { tracks, .. } | EncodeOutput::Stdout { tracks } => &tracks[..],
            EncodeOutput::Extraction { track, .. } => std::slice::from_ref(track),
        };
        for (n, track) in tracks.iter().enumerate() {
            args.extend(track_args(track, n).into_iter().map(OsString::from));
        }

        // the two apply to the next output only. Without them the source's
        // tags and chapters land in it
        args.extend(["-map_metadata", "-1", "-map_chapters", "-1"].map(OsString::from));
        match output {
            EncodeOutput::Scratch {
                path, start_secs, ..
            } => {
                // ffmpeg moves a file's times to start at 0. The offset
                // moves them back, so the muxer finds the source's times
                if let Some(start) = start_secs.filter(|start| *start != 0.0) {
                    args.extend(["-output_ts_offset".into(), start.to_string().into()]);
                }
                args.extend(["-f".into(), "matroska".into(), file(path)]);
            }
            EncodeOutput::Stdout { .. } => {
                args.extend(["-f", "matroska", "pipe:1"].map(OsString::from));
            }
            EncodeOutput::Extraction { path, track } => {
                // the feed keeps the input's times. A file of its own starts
                // at 0
                let start = track.source.common.start_secs.filter(|start| *start != 0.0);
                if let (EncodeInput::Feed, Some(start)) = (input, start) {
                    args.extend(["-output_ts_offset".into(), (-start).to_string().into()]);
                }
                args.extend(["-f".into(), muxer(track.encode.codec).into(), file(path)]);
            }
        }
    }

    args
}

/// The arguments of the `n`th encode of an output
fn track_args(track: &EncodedTrack, n: usize) -> Vec<String> {
    let EncodedTrack {
        stream,
        encode,
        source,
    } = *track;
    let codec = encode.codec;
    let mut args = vec!["-map".to_owned(), format!("0:{stream}")];
    args.extend([format!("-c:a:{n}"), codec.encoder().to_owned()]);
    if let Some(kbps) = encode.bitrate_kbps {
        args.extend([format!("-b:a:{n}"), format!("{kbps}k")]);
    }

    // a downmix comes out in a layout every encoder takes as it is
    let downmix = encode.downmix_for(source.channels);
    let layout = source.channel_layout.as_deref();
    let filter = match (downmix, layout.map(|layout| codec.takes(layout))) {
        // the matrix scaled so no sum of channels passes full scale
        (Some(mix), _) => Some(format!("aresample=ochl={}:rematrix_maxval=1", mix.layout())),
        // swresample moves side channels to the back ones as they are. A
        // channelmap would do the same, but fails when the layout changes
        // mid-track
        (None, Some(Takes::Relabel(to))) => Some(format!("aresample=ochl={to}")),
        (None, _) => None,
    };
    if let Some(filter) = filter {
        args.extend([format!("-filter:a:{n}"), filter]);
    }

    let channels = downmix.map(Downmix::channels).or(source.channels);
    match codec {
        // libopus's own choice of mapping moves the channels of 5.0 and
        // 6.1. Mono and stereo have one mapping
        AudioCodec::Opus if channels.is_none_or(|channels| channels > 2) => {
            args.extend([format!("-mapping_family:a:{n}"), "1".to_owned()]);
        }
        AudioCodec::Eac3 | AudioCodec::Ac3 => {
            // the encoder writes -31 otherwise, which plays the track
            // louder than its source
            if let Some(dialnorm) = source.dialnorm.filter(|level| (-31..=-1).contains(level)) {
                args.extend([format!("-dialnorm:a:{n}"), dialnorm.to_string()]);
            }
            let surround_ex = source.extended_surround == Some(ExtendedSurround::SurroundEx);
            if surround_ex && downmix != Some(Downmix::Stereo) {
                args.extend([format!("-dsurex_mode:a:{n}"), "on".to_owned()]);
            }
        }
        // a 96 kHz AAC plays on too little
        AudioCodec::Aac if source.sample_rate.is_some_and(|rate| rate > 48_000) => {
            args.extend([format!("-ar:a:{n}"), "48000".to_owned()]);
        }
        AudioCodec::Flac | AudioCodec::Opus | AudioCodec::Aac => {}
    }

    args
}

/// The muxer of the file format an extraction of `codec` is written in
fn muxer(codec: AudioCodec) -> &'static str {
    match codec {
        AudioCodec::Flac => "flac",
        AudioCodec::Opus => "opus",
        AudioCodec::Aac => "adts",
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

/// Spawn ffmpeg with `args` after the global ones. The progress is the
/// share written of `duration`, the longest encoded track's length in
/// seconds. `tracks` holds the source track of each output stream, by
/// output then by stream. A warning names a stream by its track.
///
/// Must be called from within a tokio runtime
pub(crate) fn spawn(
    tools: &Tools,
    args: &[OsString],
    duration: Option<f64>,
    tracks: Vec<Vec<TrackRef>>,
) -> Result<Job, Error> {
    let mut cmd = command(&tools.ffmpeg);
    cmd.args(GLOBAL).args(PROGRESS).args(args);
    start(cmd, duration, tracks)
}

/// ffmpeg with `args` after the global ones, and with its stdin, stdout
/// and stderr on pipes. It prints no progress. It is a std command, since
/// the copy spawns it from a blocking thread
pub(crate) fn piped_command(ffmpeg: &Path, args: &[OsString]) -> std::process::Command {
    let mut cmd = blocking_command(ffmpeg);
    cmd.args(GLOBAL).args(args);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    cmd
}

fn start(
    mut cmd: Command,
    duration: Option<f64>,
    tracks: Vec<Vec<TrackRef>>,
) -> Result<Job, Error> {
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

    // drained beside stdout, since a full stderr pipe would stall ffmpeg
    let log = tokio::spawn(read_log(stderr, tracks));
    let (events_tx, events) = mpsc::channel(256);
    let cancel = Arc::new(Notify::new());
    let (done_tx, done_rx) = oneshot::channel();
    let driver_cancel = Arc::clone(&cancel);
    tokio::spawn(drive(
        child,
        stdout,
        log,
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
/// through the handle. Exit code 0 is success, with a warning for each
/// thing `log` says went wrong on the way. Anything else fails with the
/// last error lines of the log
async fn drive(
    mut child: Child,
    stdout: ChildStdout,
    log: JoinHandle<Log>,
    total_us: Option<f64>,
    events: mpsc::Sender<JobEvent>,
    cancel: Arc<Notify>,
    mut done: oneshot::Sender<Result<JobOutcome, JobError>>,
) {
    let mut written = 0.0;
    let parse = |line: &str| {
        written = share(line, total_us?)?;
        Some(JobEvent::Progress(written))
    };
    let Some(ended) = pump(&mut child, stdout, parse, &events, &cancel, &mut done).await else {
        return;
    };

    let result = match ended {
        Ok((Some(0), _)) => {
            let warnings = log.await.unwrap_or_default().warnings();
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
        Ok((code, _)) => Err(JobError::Failed {
            code,
            errors: log.await.unwrap_or_default().errors.into(),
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

/// The log on `stderr` of a run whose output streams are made from
/// `tracks`. It is read as bytes so a message with a path that is not
/// UTF-8 cannot stop the draining
async fn read_log(stderr: impl AsyncRead + Unpin, tracks: Vec<Vec<TrackRef>>) -> Log {
    let mut reader = BufReader::new(stderr);
    let mut log = Log::of(tracks);
    let mut buf = Vec::new();
    while reader
        .read_until(b'\n', &mut buf)
        .await
        .is_ok_and(|n| n > 0)
    {
        log.read(&String::from_utf8_lossy(&buf));
        buf.clear();
    }

    log
}

/// `read_log` for a blocking thread. It returns once `stderr` ends. ffmpeg
/// closes its stderr when it exits
pub(crate) fn read_log_blocking(stderr: impl Read, tracks: Vec<Vec<TrackRef>>) -> Log {
    let mut reader = std::io::BufReader::new(stderr);
    let mut log = Log::of(tracks);
    let mut buf = Vec::new();
    while reader.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
        log.read(&String::from_utf8_lossy(&buf));
        buf.clear();
    }

    log
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::probe::Track;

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

    /// A probed audio track of `codec`
    pub(super) fn source(codec: &str, channels: u32, layout: &str, sample_rate: u32) -> AudioTrack {
        let Track::Audio(mut audio) = crate::testing::audio(1) else {
            unreachable!()
        };
        audio.common.codec = codec.to_owned();
        audio.channels = Some(channels);
        audio.channel_layout = Some(layout.to_owned());
        audio.sample_rate = Some(sample_rate);
        audio
    }

    pub(super) fn encoding(codec: AudioCodec, bitrate_kbps: Option<u32>) -> AudioEncode {
        AudioEncode {
            codec,
            bitrate_kbps,
            downmix: None,
        }
    }

    /// The encode of `source` as stream `stream`
    pub(super) fn encoded(
        stream: u64,
        encode: AudioEncode,
        source: &AudioTrack,
    ) -> EncodedTrack<'_> {
        EncodedTrack {
            stream,
            encode,
            source,
        }
    }

    #[test]
    fn an_encode_run_reads_its_file_once_for_every_output() {
        let truehd = source("truehd", 6, "5.1(side)", 48_000);
        let mut eac3 = source("eac3", 6, "5.1(side)", 48_000);
        eac3.extended_surround = Some(ExtendedSurround::SurroundEx);
        eac3.dialnorm = Some(-22);
        let opus = encoded(1, encoding(AudioCodec::Opus, Some(256)), &truehd);
        let ac3 = encoded(2, encoding(AudioCodec::Ac3, Some(640)), &eac3);
        let flac = encoded(1, encoding(AudioCodec::Flac, None), &truehd);

        let outputs = [
            EncodeOutput::Scratch {
                path: Path::new("scratch.mka"),
                start_secs: Some(0.5),
                tracks: vec![opus, ac3],
            },
            EncodeOutput::Extraction {
                path: Path::new("-out.flac"),
                track: flac,
            },
        ];
        let args = encode_args(&EncodeInput::File(Path::new("a:in.mkv")), &outputs);
        #[rustfmt::skip]
        assert_eq!(
            strs(&args),
            [
                "-drc_scale", "0", "-i", "file:a:in.mkv",
                // relabelled for libopus, and its channels kept in place
                "-map", "0:1", "-c:a:0", "libopus", "-b:a:0", "256k",
                "-filter:a:0", "aresample=ochl=5.1", "-mapping_family:a:0", "1",
                // what the source says of its level and its surrounds
                "-map", "0:2", "-c:a:1", "ac3", "-b:a:1", "640k",
                "-dialnorm:a:1", "-22", "-dsurex_mode:a:1", "on",
                "-map_metadata", "-1", "-map_chapters", "-1",
                "-output_ts_offset", "0.5", "-f", "matroska", "file:scratch.mka",
                // the extraction, numbered from 0 again, without an offset
                "-map", "0:1", "-c:a:0", "flac",
                "-map_metadata", "-1", "-map_chapters", "-1",
                "-f", "flac", "file:-out.flac",
            ]
        );

        // a file that starts at 0, or at no known time, takes no offset
        for start_secs in [Some(0.0), None] {
            let outputs = [EncodeOutput::Scratch {
                path: Path::new("scratch.mka"),
                start_secs,
                tracks: vec![flac],
            }];
            let args = encode_args(&EncodeInput::File(Path::new("in.mkv")), &outputs);
            assert!(!strs(&args).contains(&"-output_ts_offset"));
        }
    }

    #[test]
    fn the_copys_run_reads_its_feed_and_writes_matroska_on_stdout() {
        let ac3 = source("ac3", 2, "stereo", 48_000);
        let opus = encoded(0, encoding(AudioCodec::Opus, Some(128)), &ac3);
        let outputs = [
            EncodeOutput::Stdout { tracks: vec![opus] },
            EncodeOutput::Extraction {
                path: Path::new("out.opus"),
                track: opus,
            },
        ];
        #[rustfmt::skip]
        assert_eq!(
            strs(&encode_args(&EncodeInput::Feed, &outputs)),
            [
                "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
                "-map", "0:0", "-c:a:0", "libopus", "-b:a:0", "128k",
                "-map_metadata", "-1", "-map_chapters", "-1", "-f", "matroska", "pipe:1",
                "-map", "0:0", "-c:a:0", "libopus", "-b:a:0", "128k",
                "-map_metadata", "-1", "-map_chapters", "-1", "-f", "opus", "file:out.opus",
            ]
        );
    }

    #[test]
    fn each_encode_takes_what_its_encoder_and_its_source_need() {
        // the options of an encode after its codec and its rate
        let rules = |encode: AudioEncode, source: &AudioTrack| {
            let track = encoded(1, encode, source);
            let skipped = if encode.bitrate_kbps.is_some() { 6 } else { 4 };
            track_args(&track, 0).split_off(skipped)
        };
        let downmixed = |codec, kbps, downmix| AudioEncode {
            downmix: Some(downmix),
            ..encoding(codec, kbps)
        };
        let truehd = source("truehd", 8, "7.1", 48_000);
        let matrix = |layout: &str| format!("aresample=ochl={layout}:rematrix_maxval=1");

        // a downmix that was asked for, and Opus's stereo with its one mapping
        let stereo = downmixed(AudioCodec::Opus, Some(128), Downmix::Stereo);
        assert_eq!(rules(stereo, &truehd), ["-filter:a:0", &matrix("stereo")]);
        let surround = downmixed(AudioCodec::Flac, None, Downmix::Surround51);
        assert_eq!(rules(surround, &truehd), ["-filter:a:0", &matrix("5.1")]);

        // the encoder's own, through the matrix too
        for codec in [AudioCodec::Eac3, AudioCodec::Ac3, AudioCodec::Aac] {
            let own = rules(encoding(codec, Some(640)), &truehd);
            assert_eq!(own, ["-filter:a:0", &matrix("5.1")], "{codec}");
        }

        // all eight channels as they are
        let opus = rules(encoding(AudioCodec::Opus, Some(512)), &truehd);
        assert_eq!(opus, ["-mapping_family:a:0", "1"]);
        assert!(rules(encoding(AudioCodec::Flac, None), &truehd).is_empty());

        // a 5.1 E-AC-3 marked Surround EX at -27
        let mut eac3 = source("eac3", 6, "5.1(side)", 48_000);
        eac3.extended_surround = Some(ExtendedSurround::SurroundEx);
        eac3.dialnorm = Some(-27);
        let ac3 = encoding(AudioCodec::Ac3, Some(640));
        assert_eq!(
            rules(ac3, &eac3),
            ["-dialnorm:a:0", "-27", "-dsurex_mode:a:0", "on"]
        );
        let stereo = downmixed(AudioCodec::Ac3, Some(192), Downmix::Stereo);
        assert_eq!(
            rules(stereo, &eac3),
            ["-filter:a:0", &matrix("stereo"), "-dialnorm:a:0", "-27"],
            "stereo has no surrounds to mark"
        );
        assert!(
            rules(encoding(AudioCodec::Flac, None), &eac3).is_empty(),
            "only AC-3 and E-AC-3 carry a dialnorm"
        );
        eac3.extended_surround = None;
        eac3.dialnorm = Some(0);
        assert!(rules(ac3, &eac3).is_empty(), "0 is no dialnorm");

        // AAC written at 48 kHz at most
        let high = source("flac", 2, "stereo", 96_000);
        let aac = encoding(AudioCodec::Aac, Some(256));
        assert_eq!(rules(aac, &high), ["-ar:a:0", "48000"]);
        assert!(rules(aac, &source("flac", 2, "stereo", 44_100)).is_empty());

        // a track of unknown channels may have more than two
        let Track::Audio(unknown) = crate::testing::audio(1) else {
            unreachable!()
        };
        let opus = rules(encoding(AudioCodec::Opus, Some(128)), &unknown);
        assert_eq!(opus, ["-mapping_family:a:0", "1"]);
    }

    /// ffmpeg played by a shell one-liner, over a 1 s source. Its first
    /// output holds the encodes of the input's tracks 3 and 1
    fn fake(script: &str) -> Job {
        let tracks = vec![[3, 1].map(TrackRef::input).to_vec()];
        start(crate::backends::script(script), Some(1.0), tracks).unwrap()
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
            ffmpeg: "definitely-not-a-real-ffmpeg".into(),
            ..Default::default()
        };
        let spawned = spawn(&tools, &[], None, Vec::new());
        assert!(matches!(
            spawned,
            Err(Error::JobSpawn { tool: "ffmpeg", .. })
        ));
    }
}
