use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::Step;
use super::bake_tests::{assert_rpus_at_8_1, rewritten_for_mkvmerge};
use super::tests::TestCtx;
use crate::dovi::write_real_source;
use crate::error::Error;
use crate::fel::compose_track_tests::DualLayerSource;
use crate::job::{self, JobError, JobEvent, JobOutcome, JobReport, Verification};
use crate::probe::{self, TrackKind};
use crate::spec::{
    DolbyVision, DvTarget, FelUse, Hdr10Plus, Intents, RemuxSpec, TrackRef, TrackSync,
    TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
};
use crate::testing::{dev_tools, gpu_encoders, gpu_lock, nvenc_encode, run_mkvmerge, run_tool};
use crate::tools::{ToolProgram, Tools};

const VIDEO: TrackRef = TrackRef::input(0);

const AUDIO: TrackRef = TrackRef::input(1);

/// The width and height of the GPU tests' pictures, the trial's. Some GPU
/// encoders refuse the synthetic sources' own sizes
const TRIAL_SIZE: (usize, usize) = (640, 384);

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
        encoders: vec![nvenc_encode().codec_encoder()],
        videos: Vec::new(),
    }
}

#[tokio::test]
async fn a_gpu_encoder_that_cannot_start_fails_the_step_before_ffmpeg_runs() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("out.hevc");
    let (mut ctx, mut rx) = TestCtx::new();
    ctx.tools.ffmpeg = ToolProgram::External(dir.path().join("no-ffmpeg"));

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
    ctx.tools.ffmpeg = ToolProgram::External(hanging_ffmpeg(dir.path()));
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
/// message. The picture is scaled to `TRIAL_SIZE`. A FLAC track of two
/// seconds is beside the video
fn dolby_vision_source(tools: &Tools, dir: &Path) -> PathBuf {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let video = dir.join("video");
    std::fs::create_dir(&video).unwrap();
    let scale = format!("scale={}:{}", TRIAL_SIZE.0, TRIAL_SIZE.1);
    write_real_source(&tools.ffmpeg, &tools.mkvmerge, &video, &[&scale]);
    let audio = text(&dir.join("audio.flac"));
    let tone = "sine=frequency=440:duration=2";
    let args = [
        "-v", "error", "-f", "lavfi", "-i", tone, "-c:a", "flac", &audio,
    ];
    run_tool(&tools.ffmpeg, &args);
    let source = dir.join("source.mkv");
    let video_source = text(&video.join("source.mkv"));
    run_mkvmerge(
        &tools.mkvmerge,
        &["-q", "-o", &text(&source), &video_source, &audio],
    );

    source
}

/// An encode into HEVC on `encoder`, at the start of its quality scale and
/// its default preset
fn hevc_encode_on(encoder: VideoEncoder) -> VideoEncode {
    let codec = VideoCodec::Hevc;
    VideoEncode {
        codec,
        encoder,
        quality: encoder.quality_scale(codec).start,
        preset: encoder.default_preset(codec),
        crop: None,
        scale: None,
        fel: None,
    }
}

/// A runtime the GPU test drives itself. The test holds `gpu_lock` across
/// the job
fn gpu_test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Runs the job of `spec` on `runtime` and returns its events and its
/// report. `case` names the run in a failure
fn run_job(
    runtime: &tokio::runtime::Runtime,
    tools: &Tools,
    spec: &RemuxSpec,
    case: &str,
) -> (Vec<JobEvent>, JobReport) {
    let (events, report) = runtime.block_on(async {
        let mut running = job::run(tools, spec);
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }
        (events, running.wait().await)
    });

    (
        events,
        report.unwrap_or_else(|error| panic!("{case}: {error}")),
    )
}

/// Asserts that a job succeeded on `encoder`, named it and a decoder, and
/// verified clean
fn assert_ran_clean_on(encoder: VideoEncoder, events: &[JobEvent], report: &JobReport, case: &str) {
    assert_eq!(report.outcome, JobOutcome::Success, "{case}: {events:?}");
    assert!(
        matches!(report.verification, Verification::Clean),
        "{case}: {:?}",
        report.verification
    );
    // VideoToolbox picks its own GPU, so its label alone names it
    let label = encoder.label();
    let label_suffix = format!("({label})");
    let names_encoder = |name: &str| name == label || name.ends_with(&label_suffix);
    let named = (events.iter())
        .any(|event| matches!(event, JobEvent::Encoder(name) if names_encoder(name)));
    assert!(named, "{case}: the job names the encoder: {events:?}");
    let decoder_named = (events.iter()).any(|event| matches!(event, JobEvent::Decoder(_)));
    assert!(
        decoder_named,
        "{case}: the job names the decoder: {events:?}"
    );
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
    let runtime = gpu_test_runtime();
    let source = dolby_vision_source(&tools, dir.path());
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();

    for encoder in encoders {
        for (route, synced) in [("copy", false), ("mkvmerge", true)] {
            let case = format!("{encoder:?} through {route}");
            let output = dir.path().join(format!("{encoder:?}-{route}.mkv"));
            let mut spec = RemuxSpec::keeping_all(&probe, &source, &output);
            spec.transforms = vec![TrackTransform {
                track: VIDEO,
                intents: Intents::Video(VideoIntents {
                    encode: Some(hevc_encode_on(encoder)),
                    ..VideoIntents::default()
                }),
            }];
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

            let (events, report) = run_job(&runtime, &tools, &spec, &case);
            assert_ran_clean_on(encoder, &events, &report, &case);
        }
    }
}

/// Runs on a GPU, with the encoders `REMUXKIT_GPU_ENCODERS` names. The
/// synthetic profile 7 source is baked on each, at `TRIAL_SIZE`. The bake
/// writes its RPUs at 8.1. Each encoder bakes it once without and once
/// with the HDR10+ measurement. The job names the GPU encoder. The output
/// passes its verify with the bake's static values in its stream. Its
/// RPUs are profile 8, with one layer and an identity mapping
#[test]
#[ignore = "needs a GPU"]
fn gpu_a_profile_7_source_is_baked_on_each_gpu_encoder() {
    let encoders = gpu_encoders();
    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let written = DualLayerSource::write_sized(&tools.ffmpeg, dir.path(), TRIAL_SIZE);
    let source = rewritten_for_mkvmerge(&tools.ffmpeg, &written);
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();

    for encoder in encoders {
        for (run, hdr10plus) in [("plain", None), ("measured", Some(Hdr10Plus::Measured))] {
            let case = format!("a {run} bake on {encoder:?}");
            let output = dir.path().join(format!("{encoder:?}-{run}.mkv"));
            let mut spec = RemuxSpec::keeping_all(&probe, &source, &output);
            spec.transforms = vec![TrackTransform {
                track: VIDEO,
                intents: Intents::Video(VideoIntents {
                    encode: Some(VideoEncode {
                        fel: Some(FelUse::Composed),
                        ..hevc_encode_on(encoder)
                    }),
                    dolby_vision: Some(DolbyVision {
                        target: DvTarget::Profile81,
                        ..DolbyVision::default()
                    }),
                    hdr10plus,
                }),
            }];

            let (events, report) = run_job(&runtime, &tools, &spec, &case);
            assert_ran_clean_on(encoder, &events, &report, &case);
            let baked = runtime
                .block_on(probe::probe_with(&tools, &output))
                .unwrap();
            assert_rpus_at_8_1(&baked, &case);
        }
    }
}
