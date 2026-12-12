use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::Step;
use super::av1_carry_tests::{extracted_metadata, fast_encode};
use super::bake::baked_hdr10;
use super::bake_job_tests::{assert_rpus_at_8_1, rewritten_by_ffmpeg, with_static_hdr10};
use super::tests::{TestCtx, av1_source_with_tone, beside_a_tone, dolby_vision_source_with_tone};
use super::video_encode_tests::{
    assert_carried_synthetic_metadata, assert_record_8_1, assert_record_10_1, with_the_audio_synced,
};
use crate::backends::ffmpeg::{DecodedStream, step_decoder};
use crate::dovi::{assert_static_hdr10_in_key_units, static_hdr10_obus};
use crate::error::Error;
use crate::fel::compose_track_tests::DualLayerSource;
use crate::job::{self, JobError, JobEvent, JobOutcome, JobReport, Verification};
use crate::probe::{self, MediaInfo};
use crate::spec::{
    Destination, DolbyVision, DvTarget, EncoderSettings, Extraction, FelUse, Hdr10Plus, Intents,
    RemuxSpec, TrackRef, TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
};
use crate::static_hdr10::StaticHdr10;
use crate::static_hdr10::tests::P3_1000;
use crate::testing::av1::{DecodedStaticHdr10, av1_units, dav1d_static_hdr10};
use crate::testing::{
    PQ_COLOUR, dev_tools, expert_encode, gpu_av1_decoders, gpu_av1_encoders, gpu_encoders,
    gpu_lock, hevc_source, key_frame_count, nvenc_encode, pq_source, pq_static_values,
    set_track_entry_fields,
};
use crate::tools::{ToolProgram, Tools};

const VIDEO: TrackRef = TrackRef::input(0);

/// The width and height of the GPU tests' pictures, the trial's. Some GPU
/// encoders refuse the synthetic sources' own sizes
pub(super) const TRIAL_SIZE: (usize, usize) = (640, 384);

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
        videos: vec![(
            VIDEO,
            DecodedStream {
                index: 0,
                codec: VideoCodec::Hevc,
            },
        )],
        ivfs: Vec::new(),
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

/// `dolby_vision_source_with_tone` with the picture scaled to `TRIAL_SIZE`,
/// and `picture_filters` after the scale
fn dolby_vision_source(tools: &Tools, dir: &Path, picture_filters: &[&str]) -> PathBuf {
    let scale = format!("scale={}:{}", TRIAL_SIZE.0, TRIAL_SIZE.1);
    let filters = [&[scale.as_str()][..], picture_filters].concat();

    dolby_vision_source_with_tone(tools, dir, &filters)
}

/// Writes `source.mkv` into `dir` and returns its path. Its video is
/// `pq_source`'s picture at `TRIAL_SIZE`, top-left chroma in its VUI. Its
/// static values are in the SEI of the frames, or, when `in_header`, in
/// the Matroska header alone. A FLAC track of two seconds is beside the
/// video
fn hdr10_source(tools: &Tools, dir: &Path, in_header: bool) -> PathBuf {
    let video = dir.join("video.mkv");
    let scale = format!("scale={}:{}", TRIAL_SIZE.0, TRIAL_SIZE.1);
    if in_header {
        let chroma = ["-x265-params", "chromaloc=2"];
        hevc_source(&tools.ffmpeg, &[&scale, PQ_COLOUR], &chroma, &video);
    } else {
        pq_source(&tools.ffmpeg, &[&scale], &video);
    }
    let source = dir.join("source.mkv");
    beside_a_tone(tools, dir, &video, &source);
    if in_header {
        set_track_entry_fields(&source, 1, &pq_static_values());
    }

    source
}

/// An encode into `codec` on `encoder`, at the start of its quality scale
/// and its default preset
pub(super) fn encode_on(encoder: VideoEncoder, codec: VideoCodec) -> VideoEncode {
    VideoEncode {
        codec,
        encoder,
        settings: EncoderSettings::simple(
            encoder.quality_scale(codec).start,
            encoder.default_preset(codec),
        ),
        crop: None,
        scale: None,
        fel: None,
    }
}

/// The job that keeps `source` whole in `output`, its video encoded with
/// `encode`
fn encoding(probe: &MediaInfo, source: &Path, output: &Path, encode: &VideoEncode) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, source, output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(encode.clone()),
            ..VideoIntents::default()
        }),
    }];

    spec
}

/// A runtime the GPU test drives itself. The test holds `gpu_lock` across
/// the job
pub(super) fn gpu_test_runtime() -> tokio::runtime::Runtime {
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

/// Runs on a GPU. `REMUXKIT_GPU_ENCODERS` names the encoders this machine
/// has, such as `nvenc,vulkan,amf`. The synthetic Dolby Vision source is
/// encoded on each, beside its sound as it is and synced, which the mux
/// writes alike. The job names the GPU encoder, and the output passes its
/// verify with its RPUs and HDR10+ carried
#[test]
#[ignore = "needs a GPU"]
fn gpu_a_dolby_vision_source_is_encoded_on_each_gpu_encoder_beside_its_sound_synced_or_not() {
    let encoders = gpu_encoders();
    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let source = dolby_vision_source(&tools, dir.path(), &[]);
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();

    for encoder in encoders {
        for (route, synced) in [("plain", false), ("synced", true)] {
            let case = format!("{encoder:?} {route}");
            let output = dir.path().join(format!("{encoder:?}-{route}.mkv"));
            let encode = encode_on(encoder, VideoCodec::Hevc);
            let spec = encoding(&probe, &source, &output, &encode);
            let spec = if synced {
                with_the_audio_synced(spec)
            } else {
                spec
            };

            let (events, report) = run_job(&runtime, &tools, &spec, &case);
            assert_ran_clean_on(encoder, &events, &report, &case);
        }
    }
}

/// Runs on a GPU. `REMUXKIT_GPU_ENCODERS` names the encoders this machine
/// has. An AV1 source is encoded to HEVC on each, beside its sound as it is
/// and synced, which the mux writes alike. It decodes on what the pick
/// gives AV1, a GPU where `REMUXKIT_GPU_AV1_DECODERS` names an API. The job
/// names that decoder and the GPU encoder, and verifies clean
#[test]
#[ignore = "needs a GPU"]
fn gpu_an_av1_source_is_decoded_on_the_gpu_and_encoded_on_each_gpu_encoder() {
    let encoders = gpu_encoders();
    let decodes_av1 = !gpu_av1_decoders().is_empty();
    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let source = av1_source_with_tone(&tools, dir.path(), TRIAL_SIZE);
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();
    let av1 = [VideoCodec::Av1];
    let not_cancelled = AtomicBool::new(false);
    let picked = step_decoder(&tools.ffmpeg, &tools.decode_on, &av1, &not_cancelled).unwrap();
    assert!(!decodes_av1 || picked.hardware.is_some(), "{picked:?}");

    for encoder in encoders {
        for (route, synced) in [("plain", false), ("synced", true)] {
            let case = format!("an AV1 source on {encoder:?} {route}");
            let output = dir
                .path()
                .join(format!("{encoder:?}-av1-source-{route}.mkv"));
            let encode = encode_on(encoder, VideoCodec::Hevc);
            let spec = encoding(&probe, &source, &output, &encode);
            let spec = if synced {
                with_the_audio_synced(spec)
            } else {
                spec
            };

            let (events, report) = run_job(&runtime, &tools, &spec, &case);
            assert_ran_clean_on(encoder, &events, &report, &case);
            let decoder = JobEvent::Decoder(picked.name.clone());
            assert!(events.contains(&decoder), "{case}: {events:?}");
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
    let source = rewritten_by_ffmpeg(&tools.ffmpeg, &written);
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
                        ..encode_on(encoder, VideoCodec::Hevc)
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

/// Runs on a GPU, where `REMUXKIT_GPU_ENCODERS` names NVENC. NVENC is
/// given an expert setting's parameters in a plain encode and in a bake.
/// A keyframe interval of 6 frames gives the plain source's 48 frames
/// eight key frames, and the baked source's 12 frames two. Each job names
/// NVENC and verifies clean
#[test]
#[ignore = "needs a GPU"]
fn gpu_nvenc_runs_with_the_parameters_of_an_expert_setting_in_an_encode_and_in_a_bake() {
    if !gpu_encoders().contains(&VideoEncoder::Nvenc) {
        eprintln!("REMUXKIT_GPU_ENCODERS does not name nvenc, so nothing is encoded");
        return;
    }

    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let probed = |file: &Path| runtime.block_on(probe::probe_with(&tools, file)).unwrap();
    let line = [
        ("preset", "p4"),
        ("rc", "constqp"),
        ("qp", "24"),
        ("bf", "0"),
        ("g", "6"),
    ];
    let nvenc = expert_encode(&encode_on(VideoEncoder::Nvenc, VideoCodec::Hevc), &line);

    let plain = dir.path().join("plain");
    std::fs::create_dir(&plain).unwrap();
    let source = hdr10_source(&tools, &plain, false);
    let probe = probed(&source);
    let output = plain.join("out.mkv");
    let spec = encoding(&probe, &source, &output, &nvenc);
    let (events, report) = run_job(&runtime, &tools, &spec, "a plain encode");
    assert_ran_clean_on(VideoEncoder::Nvenc, &events, &report, "a plain encode");
    assert_eq!(key_frame_count(&output), 8);

    let baked = dir.path().join("baked");
    std::fs::create_dir(&baked).unwrap();
    let written = DualLayerSource::write_sized(&tools.ffmpeg, &baked, TRIAL_SIZE);
    let source = rewritten_by_ffmpeg(&tools.ffmpeg, &written);
    let probe = probed(&source);
    let output = baked.join("out.mkv");
    let mut spec = RemuxSpec::keeping_all(&probe, &source, &output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(VideoEncode {
                fel: Some(FelUse::Composed),
                ..nvenc
            }),
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
        }),
    }];
    let (events, report) = run_job(&runtime, &tools, &spec, "a bake");
    assert_ran_clean_on(VideoEncoder::Nvenc, &events, &report, "a bake");
    assert_eq!(key_frame_count(&output), 2);
}

/// Runs on a GPU. `REMUXKIT_GPU_AV1_ENCODERS` names the encoders whose AV1
/// this machine has, such as `qsv`. The synthetic Dolby Vision source,
/// tagged PQ with BT.2020 primaries and matrix, is encoded to AV1 on each,
/// beside its sound as it is and synced, which the mux writes alike. Quick
/// Sync's AV1 is rewrapped by a second ffmpeg first. The job names the GPU
/// encoder and verifies clean. Each frame holds its source frame's RPU and
/// HDR10+, HDR10+ first. The record says 10.1, over RPUs of profile 8. The
/// av1C holds neither
#[test]
#[ignore = "needs a GPU"]
fn gpu_a_dolby_vision_source_is_encoded_to_av1_on_each_gpu_encoder_beside_its_sound_synced_or_not()
{
    let encoders = gpu_av1_encoders();
    if encoders.is_empty() {
        eprintln!("REMUXKIT_GPU_AV1_ENCODERS names no encoder, so nothing is encoded");
        return;
    }

    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let source = dolby_vision_source(&tools, dir.path(), &[PQ_COLOUR]);
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();

    for encoder in encoders {
        for (route, synced) in [("plain", false), ("synced", true)] {
            let case = format!("{encoder:?} into AV1 {route}");
            let output = dir.path().join(format!("{encoder:?}-av1-{route}.mkv"));
            let encode = encode_on(encoder, VideoCodec::Av1);
            let spec = encoding(&probe, &source, &output, &encode);
            let spec = if synced {
                with_the_audio_synced(spec)
            } else {
                spec
            };

            let (events, report) = run_job(&runtime, &tools, &spec, &case);
            assert_ran_clean_on(encoder, &events, &report, &case);
            assert_carried_synthetic_metadata(&output);
            let written = runtime
                .block_on(probe::probe_with(&tools, &output))
                .unwrap();
            assert_record_10_1(&written, &output, &case);
        }
    }
}

/// Runs on a GPU. `REMUXKIT_GPU_AV1_ENCODERS` names the encoders whose AV1
/// this machine has, such as `qsv`. The synthetic profile 7 source, with
/// static values below its FEL's L6 in its header, is baked into AV1 on
/// each, at `TRIAL_SIZE`. Three jobs run on each encoder. The first keeps
/// the track with its RPUs at 8.1 and measures its HDR10+. The second
/// extracts the track alone into IVF. The third keeps it with nothing to
/// carry. Each job names the GPU encoder and verifies clean. In each
/// output, each unit that holds a sequence header holds the bake's static
/// values right after it, and no other unit holds any. libdav1d reads them
/// onto every frame. The first output's record says 10.1
#[test]
#[ignore = "needs a GPU"]
fn gpu_a_profile_7_source_is_baked_into_av1_on_each_gpu_encoder() {
    let encoders = gpu_av1_encoders();
    if encoders.is_empty() {
        eprintln!("REMUXKIT_GPU_AV1_ENCODERS names no encoder, so nothing is baked");
        return;
    }

    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let written = DualLayerSource::write_sized(&tools.ffmpeg, dir.path(), TRIAL_SIZE);
    let rewritten = rewritten_by_ffmpeg(&tools.ffmpeg, &written);
    let source = with_static_hdr10(&rewritten);
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();
    let baked = StaticHdr10::from(baked_hdr10(probe.video(0).unwrap(), None));
    let baked_obus = static_hdr10_obus(baked);

    for encoder in encoders {
        let encode = VideoEncode {
            fel: Some(FelUse::Composed),
            ..encode_on(encoder, VideoCodec::Av1)
        };
        let baked_as = |target, hdr10plus| {
            Intents::Video(VideoIntents {
                encode: Some(encode.clone()),
                dolby_vision: Some(DolbyVision {
                    target,
                    ..DolbyVision::default()
                }),
                hdr10plus,
            })
        };
        let file = |name: &str| dir.path().join(format!("{encoder:?}-{name}"));
        let (kept, extracted, alone) = (file("kept.mkv"), file("baked.ivf"), file("alone.mkv"));

        let mut keeping = RemuxSpec::keeping_all(&probe, &source, &kept);
        keeping.transforms = vec![TrackTransform {
            track: VIDEO,
            intents: baked_as(DvTarget::Profile81, Some(Hdr10Plus::Measured)),
        }];
        let mut extracting = keeping.clone();
        extracting.destination = Destination::Untouched;
        extracting.transforms[0].intents = baked_as(DvTarget::Profile81, None);
        extracting.extracts = vec![Extraction::track(VIDEO, &extracted)];
        let mut carrying_nothing = RemuxSpec::keeping_all(&probe, &source, &alone);
        carrying_nothing.transforms = vec![TrackTransform {
            track: VIDEO,
            intents: baked_as(DvTarget::Removed, None),
        }];

        let jobs = [
            ("kept", &keeping, &kept),
            ("extracted", &extracting, &extracted),
            ("carrying nothing", &carrying_nothing, &alone),
        ];
        for (run, spec, output) in jobs {
            let case = format!("a bake into AV1 on {encoder:?}, {run}");
            let (events, report) = run_job(&runtime, &tools, spec, &case);
            assert_ran_clean_on(encoder, &events, &report, &case);

            let units = av1_units(output);
            let key_units = assert_static_hdr10_in_key_units(&case, &units, &baked_obus);
            assert!(key_units > 0, "{case}: no unit holds a sequence header");
            let decoded = dav1d_static_hdr10(output);
            let on_every_frame =
                (decoded.iter()).all(|frame| *frame == DecodedStaticHdr10::of(baked));
            assert!(on_every_frame, "{case}: {decoded:?}");
        }

        let case = format!("a bake into AV1 on {encoder:?}");
        let written = runtime.block_on(probe::probe_with(&tools, &kept)).unwrap();
        assert_record_10_1(&written, &kept, &case);
    }
}

/// Runs on a GPU. `REMUXKIT_GPU_AV1_ENCODERS` names the encoders whose AV1
/// this machine has, such as `qsv`. The synthetic HDR10 source is encoded
/// to AV1 on each, beside its sound as it is and synced, which the mux
/// writes alike, once with its static values in its frames and once in its
/// Matroska header alone. The job names the GPU encoder. Only NVENC's
/// stream takes a pass, which writes its static values. The output passes
/// its verify, which reads the siting and the static values in the AV1
/// stream. The stream holds the source's display, its light level and its
/// top-left siting. It holds no dynamic metadata the encoder made up
#[test]
#[ignore = "needs a GPU"]
fn gpu_an_hdr10_source_is_encoded_to_av1_on_each_gpu_encoder() {
    let encoders = gpu_av1_encoders();
    if encoders.is_empty() {
        eprintln!("REMUXKIT_GPU_AV1_ENCODERS names no encoder, so nothing is encoded");
        return;
    }

    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    // a coordinate or a floor may be one AV1 step off, or a rounding of it
    let near = |actual: Option<f64>, expected: f64| {
        actual.is_some_and(|actual| (actual - expected).abs() < 0.0001)
    };

    for (values, in_header) in [("frames", false), ("header", true)] {
        let source_dir = dir.path().join(values);
        std::fs::create_dir(&source_dir).unwrap();
        let source = hdr10_source(&tools, &source_dir, in_header);
        let probe = runtime
            .block_on(probe::probe_with(&tools, &source))
            .unwrap();

        for &encoder in &encoders {
            for (route, synced) in [("plain", false), ("synced", true)] {
                let case = format!("{encoder:?} {route}, the values in the {values}");
                let output = source_dir.join(format!("{encoder:?}-{route}.mkv"));
                let encode = encode_on(encoder, VideoCodec::Av1);
                let spec = encoding(&probe, &source, &output, &encode);
                let spec = if synced {
                    with_the_audio_synced(spec)
                } else {
                    spec
                };

                let (events, report) = run_job(&runtime, &tools, &spec, &case);
                assert_ran_clean_on(encoder, &events, &report, &case);
                // the mux runs NVENC's pass inside its one step
                let steps = (events.iter())
                    .filter(|event| matches!(event, JobEvent::Step(_)))
                    .count();
                assert_eq!(steps, 1, "{case}: {events:?}");

                let encoded = runtime
                    .block_on(probe::probe_with(&tools, &output))
                    .unwrap();
                let video = encoded.video(0).expect("the output has its video");
                let in_band = (video.av1_in_band)
                    .unwrap_or_else(|| panic!("{case}: the probe reads the AV1 stream"));
                assert_eq!(in_band.chroma_sample_position, 2, "{case}: top-left");
                let hdr10 = in_band.hdr10;
                assert_eq!(
                    (hdr10.max_cll, hdr10.max_fall),
                    (Some(1000), Some(400)),
                    "{case}"
                );
                assert_eq!(hdr10.max_luminance, Some(1000.0), "{case}");
                assert!(
                    near(hdr10.min_luminance, P3_1000.min_luminance),
                    "{case}: {hdr10:?}"
                );
                let primaries = hdr10
                    .mastering_primaries
                    .expect("the stream holds a display");
                let expected = P3_1000.primaries;
                let points = [
                    (primaries.red, expected.red),
                    (primaries.green, expected.green),
                    (primaries.blue, expected.blue),
                    (primaries.white_point, expected.white_point),
                ];
                let same_points = (points.into_iter())
                    .all(|((x, y), (ex, ey))| near(Some(x), ex) && near(Some(y), ey));
                assert!(same_points, "{case}: {primaries:?}");

                // the source has no dynamic metadata, and the encode makes none
                let frame = (video.bitstream.as_ref())
                    .unwrap_or_else(|| panic!("{case}: the probe reads the first frame"));
                assert!(!frame.dv_rpu && !frame.hdr10plus, "{case}");
            }
        }
    }
}

/// Runs on a GPU. The AV1 source is SVT-AV1's encode of the synthetic Dolby
/// Vision source, tagged PQ with BT.2020 primaries and matrix, with its
/// metadata carried. It is encoded to HEVC on each encoder
/// `REMUXKIT_GPU_ENCODERS` names, and to AV1 on each one
/// `REMUXKIT_GPU_AV1_ENCODERS` names, beside its sound as it is and synced,
/// which the mux writes alike. It decodes on what the pick gives AV1, a GPU
/// where `REMUXKIT_GPU_AV1_DECODERS` names an API. Each job names that
/// decoder and the GPU encoder, and verifies clean. Each output's RPUs and
/// HDR10+ extract to the source's files byte for byte. The record follows
/// the output's codec
#[test]
#[ignore = "needs a GPU"]
fn gpu_an_av1_source_carries_its_metadata_on_each_gpu_encoder_beside_its_sound_synced_or_not() {
    let into_hevc = gpu_encoders().into_iter().map(|e| (e, VideoCodec::Hevc));
    let into_av1 = gpu_av1_encoders().into_iter().map(|e| (e, VideoCodec::Av1));
    let encodes: Vec<_> = into_hevc.chain(into_av1).collect();
    let decodes_av1 = !gpu_av1_decoders().is_empty();
    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let hevc = dolby_vision_source(&tools, dir.path(), &[PQ_COLOUR]);
    let hevc_probe = runtime.block_on(probe::probe_with(&tools, &hevc)).unwrap();
    let source = dir.path().join("av1-source.mkv");
    let made = encoding(&hevc_probe, &hevc, &source, &fast_encode(VideoCodec::Av1));
    let (events, report) = run_job(&runtime, &tools, &made, "the AV1 source");
    assert_eq!(report.outcome, JobOutcome::Success, "{events:?}");
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();
    let own = extracted_metadata(&tools, &source, &probe, dir.path(), "own");
    let own = runtime.block_on(own);
    let av1 = [VideoCodec::Av1];
    let not_cancelled = AtomicBool::new(false);
    let picked = step_decoder(&tools.ffmpeg, &tools.decode_on, &av1, &not_cancelled).unwrap();
    assert!(!decodes_av1 || picked.hardware.is_some(), "{picked:?}");

    for (encoder, codec) in encodes {
        for (route, synced) in [("plain", false), ("synced", true)] {
            let case = format!("{encoder:?}-{codec}-{route}");
            let output = dir.path().join(format!("{case}.mkv"));
            let spec = encoding(&probe, &source, &output, &encode_on(encoder, codec));
            let spec = if synced {
                with_the_audio_synced(spec)
            } else {
                spec
            };

            let (events, report) = run_job(&runtime, &tools, &spec, &case);
            assert_ran_clean_on(encoder, &events, &report, &case);
            let decoder = JobEvent::Decoder(picked.name.clone());
            assert!(events.contains(&decoder), "{case}: {events:?}");

            let written = runtime
                .block_on(probe::probe_with(&tools, &output))
                .unwrap();
            let carried = extracted_metadata(&tools, &output, &written, dir.path(), &case);
            assert!(
                runtime.block_on(carried) == own,
                "{case}: the metadata read back differs"
            );
            match codec {
                VideoCodec::Hevc => assert_record_8_1(&written, &case),
                VideoCodec::Av1 => {
                    assert_carried_synthetic_metadata(&output);
                    assert_record_10_1(&written, &output, &case);
                }
            }
        }
    }
}
