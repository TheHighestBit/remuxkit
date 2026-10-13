use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::Step;
use super::tests::TestCtx;
use crate::dovi::write_real_source;
use crate::error::Error;
use crate::job::{self, JobError, JobEvent, JobOutcome, Verification};
use crate::probe::{self, TrackKind};
use crate::spec::{
    Intents, RemuxSpec, TrackRef, TrackSync, TrackTransform, VideoCodec, VideoEncode, VideoEncoder,
    VideoIntents,
};
use crate::testing::{dev_tools, gpu_encoders, gpu_lock, nvenc_encode, run_tool};
use crate::tools::Tools;

const VIDEO: TrackRef = TrackRef::input(0);

const AUDIO: TrackRef = TrackRef::input(1);

/// An NVENC encode of one blank frame into `output`
fn nvenc_step(output: &Path) -> Step {
    let input = ["-f", "lavfi", "-i", "nullsrc", "-frames:v", "1"];
    let encode = ["-c:v", "hevc_nvenc", "-f", "hevc"];
    let args = input.iter().chain(&encode).map(OsString::from);
    Step::Encode {
        args: args.chain([output.as_os_str().to_owned()]).collect(),
        duration: None,
        tracks: Vec::new(),
        counted: None,
        encoder: Some(nvenc_encode().codec_encoder()),
    }
}

#[tokio::test]
async fn a_gpu_encoder_that_cannot_start_fails_the_step_before_ffmpeg_runs() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("out.hevc");
    let (mut ctx, mut rx) = TestCtx::new();
    ctx.tools.ffmpeg = dir.path().join("no-ffmpeg");

    let outcome = nvenc_step(&output).run(&ctx.borrow()).await;
    match outcome {
        Err(Error::Job(JobError::EncodeGpu { .. })) => {}
        other => panic!("expected EncodeGpu, got: {other:?}"),
    }

    assert!(!output.exists());
    drop(ctx);
    assert_eq!(rx.recv().await, None, "the step names no encoder");
}

/// The file the stand-in of `hanging_ffmpeg` writes beside itself once it
/// runs
const STARTED: &str = "started";

/// A stand-in for ffmpeg in `dir` that outlasts the test's timeout. It
/// writes the file `STARTED` beside itself, then waits
fn hanging_ffmpeg(dir: &Path) -> PathBuf {
    #[cfg(windows)]
    let (name, script) = (
        "ffmpeg.cmd",
        format!("@echo off\r\ntype nul > \"%~dp0{STARTED}\"\r\n:spin\r\ngoto spin\r\n"),
    );
    #[cfg(not(windows))]
    let (name, script) = (
        "ffmpeg",
        format!("#!/bin/sh\ntouch \"$(dirname \"$0\")/{STARTED}\"\nexec sleep 30\n"),
    );

    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let executable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&path, executable).unwrap();
    }

    path
}

#[tokio::test]
async fn cancel_stops_the_resolve_of_a_gpu_encoder() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, _rx) = TestCtx::new();
    ctx.tools.ffmpeg = hanging_ffmpeg(dir.path());
    let step = nvenc_step(&dir.path().join("out.hevc"));
    let started = dir.path().join(STARTED);

    let step_ctx = ctx.borrow();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(step.run(&step_ctx), async {
            // cancel once the stand-in proves the listing is running
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            ctx.cancel.notify_one();
        })
    })
    .await
    .expect("cancel must not hang");

    assert!(
        matches!(result, Err(Error::Job(JobError::Cancelled))),
        "got: {result:?}"
    );
}

/// Writes `source.mkv` into `dir` and returns its path. Its video is the
/// 48 frames of `write_real_source`, each with an RPU and an HDR10+
/// message. The picture is scaled to 640 by 384, the trial's size. Some
/// GPU encoders refuse a picture of 128 by 72. A FLAC track of two seconds
/// is beside the video
fn dolby_vision_source(tools: &Tools, dir: &Path) -> PathBuf {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let video = dir.join("video");
    std::fs::create_dir(&video).unwrap();
    write_real_source(&tools.ffmpeg, &tools.mkvmerge, &video, &["scale=640:384"]);
    let audio = text(&dir.join("audio.flac"));
    let tone = "sine=frequency=440:duration=2";
    let args = [
        "-v", "error", "-f", "lavfi", "-i", tone, "-c:a", "flac", &audio,
    ];
    run_tool(&tools.ffmpeg, &args);
    let source = dir.join("source.mkv");
    let video_source = text(&video.join("source.mkv"));
    run_tool(
        &tools.mkvmerge,
        &["-q", "-o", &text(&source), &video_source, &audio],
    );

    source
}

/// The encode of the video into HEVC on `encoder`, at its start and its
/// default preset
fn hevc_encode_on(encoder: VideoEncoder) -> TrackTransform {
    let codec = VideoCodec::Hevc;
    let encode = VideoEncode {
        codec,
        encoder,
        quality: encoder.quality_scale(codec).start,
        preset: encoder.default_preset(codec),
        crop: None,
        scale: None,
        fel: None,
    };

    TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(encode),
            ..VideoIntents::default()
        }),
    }
}

/// Runs on a GPU. `REMUXKIT_GPU_ENCODERS` names the encoders this
/// machine has, such as `nvenc,vulkan,amf`. The synthetic Dolby Vision
/// source is encoded on each, through the copy and through mkvmerge's
/// route. A synced audio track takes the job to mkvmerge's route. The job
/// names the GPU encoder, and the output passes its verify with its RPUs
/// and HDR10+ carried
#[test]
#[ignore = "needs a GPU"]
fn gpu_a_dolby_vision_source_is_encoded_on_each_gpu_encoder_through_both_routes() {
    let encoders = gpu_encoders();
    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let source = dolby_vision_source(&tools, dir.path());
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();

    for encoder in encoders {
        for (route, synced) in [("copy", false), ("mkvmerge", true)] {
            let case = format!("{encoder:?} through {route}");
            let output = dir.path().join(format!("{encoder:?}-{route}.mkv"));
            let mut spec = RemuxSpec::keeping_all(&probe, &source, &output);
            spec.transforms = vec![hevc_encode_on(encoder)];
            if synced {
                let shift = Some(TrackSync {
                    shift_ms: 40,
                    stretch: None,
                });
                spec.transforms.push(TrackTransform {
                    track: AUDIO,
                    intents: Intents::of(TrackKind::Audio).with_sync(shift),
                });
            }

            let (events, report) = runtime.block_on(async {
                let mut running = job::run(&tools, &spec);
                let mut events = Vec::new();
                while let Some(event) = running.events.recv().await {
                    events.push(event);
                }
                (events, running.wait().await)
            });
            let report = report.unwrap_or_else(|error| panic!("{case}: {error}"));

            assert_eq!(report.outcome, JobOutcome::Success, "{case}: {events:?}");
            assert!(
                matches!(report.verification, Verification::Clean),
                "{case}: {:?}",
                report.verification
            );
            let label = format!("({})", encoder.label());
            let named = (events.iter())
                .any(|event| matches!(event, JobEvent::Encoder(name) if name.ends_with(&label)));
            assert!(named, "{case}: the job names the encoder: {events:?}");
        }
    }
}
