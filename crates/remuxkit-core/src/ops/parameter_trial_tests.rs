use std::path::Path;

use super::av1_conversion_tests::video_of;
use super::bake_tests::VIDEO;
use super::expert_encode_tests::{baked_to_8_1, dual_layer_source, encoding};
use super::gpu_encode_tests::{TRIAL_SIZE, encode_on, gpu_test_runtime};
use super::tests::{run_clean, whole_job_tools};
use super::{ParameterTrial, TriedParameters, TriedTrack, try_parameters};
use crate::error::Error;
use crate::job::{self, JobError, JobEvent};
use crate::probe::{self, MediaInfo, Rational, Track};
use crate::spec::{FelUse, ScaleToFit, VideoCodec, VideoEncode, VideoEncoder};
use crate::testing::{
    dev_tools, expert_encode, ffmpeg_to_file, gpu_encoders, gpu_lock, hevc_source, plan_context,
    pq_source, svt_av1_encode, x265_encode,
};
use crate::tools::Tools;

/// The trial of the one encode of a job that encodes the video of `source`
/// with `encode`
async fn trial_of(
    tools: &Tools,
    probe: &MediaInfo,
    source: &Path,
    encode: VideoEncode,
) -> ParameterTrial {
    let spec = encoding(probe, source, Path::new("out.mkv"), encode, None);
    let tried = try_parameters(tools, &spec, &plan_context(probe)).await;
    let [tried]: [TriedTrack; 1] = tried.unwrap().try_into().unwrap();
    assert_eq!(tried.track, VIDEO);

    tried.trial
}

/// The reasons of a trial that was refused
fn reasons(trial: ParameterTrial) -> Vec<String> {
    match trial {
        ParameterTrial::Refused { reasons } => reasons,
        ParameterTrial::Passed { notes } => panic!("the trial passed: {notes:?}"),
    }
}

/// The notes of a trial that passed
fn notes(trial: ParameterTrial) -> Vec<String> {
    match trial {
        ParameterTrial::Passed { notes } => notes,
        ParameterTrial::Refused { reasons } => panic!("the trial was refused: {reasons:?}"),
    }
}

/// x265 says what it makes of a line it takes. `rd-refine` needs an RD
/// level above 4, and x265 turns it off below
#[tokio::test]
async fn a_line_x265_takes_passes_with_what_x265_says_of_it() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();

    let line = [("preset", "ultrafast"), ("crf", "30"), ("rd-refine", "1")];
    let encode = expert_encode(&x265_encode(), &line);
    let said = notes(trial_of(&tools, &probe, &source, encode).await);
    let turned_off = "--rd-refine disabled, requires RD level > 4 and adaptive quant";
    assert!(said.iter().any(|note| note == turned_off), "{said:?}");
}

/// A front end tries a line again only when what a trial reads changed
#[tokio::test]
async fn what_a_trial_tries_changes_with_the_line_the_picture_and_the_gpu_alone() {
    let mut tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let context = plan_context(&probe);
    let spec_of = |encode| encoding(&probe, &source, Path::new("out.mkv"), encode, None);

    let line = expert_encode(&x265_encode(), &[("crf", "30")]);
    let spec = spec_of(line.clone());
    let tried = TriedParameters::of(&tools, &spec, &context);
    assert!(!tried.is_empty());
    assert!(TriedParameters::of(&tools, &spec_of(x265_encode()), &context).is_empty());

    let elsewhere = Path::new("elsewhere.mkv");
    let renamed = encoding(&probe, &source, elsewhere, line.clone(), None);
    assert_eq!(TriedParameters::of(&tools, &renamed, &context), tried);

    let other_line = spec_of(expert_encode(&x265_encode(), &[("crf", "31")]));
    assert_ne!(TriedParameters::of(&tools, &other_line, &context), tried);
    let scale = Some(ScaleToFit {
        width: 64,
        height: 36,
    });
    let scaled = spec_of(VideoEncode { scale, ..line });
    assert_ne!(TriedParameters::of(&tools, &scaled, &context), tried);

    // a trial of one picture speaks for others of its kind, and `main` takes
    // no picture of 10 bits
    let mut of_8_bits = probe.clone();
    let Track::Video(video) = &mut of_8_bits.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    assert_eq!(video.pix_fmt.as_deref(), Some("yuv420p10le"));
    video.pix_fmt = Some("yuv420p".to_owned());
    let of_8_bits = TriedParameters::of(&tools, &spec, &plan_context(&of_8_bits));
    assert!(tried.is_like(&tried) && !tried.is_like(&of_8_bits));

    // the GPU picked for an encoder matters to that encoder's lines alone
    let nvenc = VideoEncode {
        encoder: VideoEncoder::Nvenc,
        ..x265_encode()
    };
    let on_nvenc = spec_of(expert_encode(&nvenc, &[("cq", "30")]));
    let on_its_default_gpu = TriedParameters::of(&tools, &on_nvenc, &context);
    let picked = "GPU B".to_owned();
    tools.encode_gpus.insert(VideoEncoder::Nvenc, picked);
    let on_the_picked_gpu = TriedParameters::of(&tools, &on_nvenc, &context);
    assert_ne!(on_the_picked_gpu, on_its_default_gpu);
    assert_eq!(TriedParameters::of(&tools, &spec, &context), tried);
}

/// An encode whose settings are no line has no trial
#[tokio::test]
async fn an_encode_without_a_line_is_not_tried() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();

    let spec = encoding(&probe, &source, Path::new("out.mkv"), x265_encode(), None);
    let tried = try_parameters(&tools, &spec, &plan_context(&probe)).await;
    assert_eq!(tried.unwrap(), []);
}

/// x265 and SVT-AV1 each refuse to open on a value out of its range, and
/// say which
#[tokio::test]
async fn a_line_its_encoder_does_not_open_with_is_refused_with_the_encoders_reason() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();

    let x265 = expert_encode(
        &x265_encode(),
        &[("preset", "ultrafast"), ("aq-mode", "99")],
    );
    let why = reasons(trial_of(&tools, &probe, &source, x265).await);
    assert_eq!(why[0], "Aq-Mode is out of range", "{why:?}");

    let svt_av1 = expert_encode(&svt_av1_encode(), &[("preset", "12"), ("tune", "99")]);
    let why = reasons(trial_of(&tools, &probe, &source, svt_av1).await);
    assert!(why[0].starts_with("Invalid tune flag "), "{why:?}");
    assert!(why[0].ends_with(" your input: 99"), "{why:?}");
}

/// x265 reads `masking-strength` as six numbers once `scenecut-aware-qp`
/// is 3. ffmpeg warns of the three, and encodes without the parameter
#[tokio::test]
async fn a_parameter_the_encode_would_run_without_is_refused() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();

    let line = [
        ("preset", "ultrafast"),
        ("scenecut-aware-qp", "3"),
        ("masking-strength", "500,5,6"),
    ];
    let encode = expert_encode(&x265_encode(), &line);
    let why = reasons(trial_of(&tools, &probe, &source, encode).await);
    assert_eq!(why, ["Invalid value for masking-strength: 500,5,6."]);
}

/// x265 warns that `hdr10-opt` wants BT.2020's primaries on frames that
/// state another colour, or none. The trial's frames state the source's
#[tokio::test]
async fn the_trials_frames_state_the_colour_of_the_source() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let (pq, sdr) = (dir.path().join("pq.mkv"), dir.path().join("sdr.mkv"));
    pq_source(&tools.ffmpeg, &[], &pq);
    hevc_source(&tools.ffmpeg, &[], &[], &sdr);
    let encode = expert_encode(
        &x265_encode(),
        &[("preset", "ultrafast"), ("hdr10-opt", "1")],
    );
    let warned = |said: Vec<String>| {
        (said.iter()).any(|note| note.starts_with("Recommended Settings for HDR10-opt"))
    };

    let probe = probe::probe_with(&tools, &pq).await.unwrap();
    let said = notes(trial_of(&tools, &probe, &pq, encode.clone()).await);
    assert!(!warned(said.clone()), "{said:?}");

    let probe = probe::probe_with(&tools, &sdr).await.unwrap();
    let said = notes(trial_of(&tools, &probe, &sdr, encode).await);
    assert!(warned(said.clone()), "{said:?}");
}

/// ffprobe reads thousands of frames a second for a track whose frames lie
/// off every frame rate. ffmpeg encodes such a track at its average rate.
/// SVT-AV1 opens at up to 480 frames a second
#[tokio::test]
async fn a_line_runs_on_a_track_of_a_variable_frame_rate() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    // one frame in seven is left out, and each of the rest comes up to 28
    // ms late
    let picture = "testsrc2=size=128x72:rate=30:duration=4,select='not(eq(mod(n\\,7)\\,3))',\
                   settb=1/1000,setpts='PTS+floor(random(0)*29)',format=yuv420p";
    let source = ffmpeg_to_file(
        dir.path(),
        "in.mp4",
        &[
            &["-f", "lavfi", "-i", picture][..],
            &["-fps_mode", "passthrough", "-enc_time_base", "1:1000"],
            &["-c:v", "libsvtav1", "-preset", "12"],
        ]
        .concat(),
    );
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let read_rate = video_of(&probe).frame_rate.and_then(Rational::to_f64);
    assert!(read_rate.is_some_and(|rate| rate > 480.0), "{read_rate:?}");

    let encode = expert_encode(&svt_av1_encode(), &[("preset", "12")]);
    let output = dir.path().join("out.mkv");
    run_clean(&tools, &encoding(&probe, &source, &output, encode, None)).await;
}

/// Without Annex B's start codes x265 opens, and ffmpeg's Matroska writer
/// refuses the stream. A bake writes a bare stream, which takes any
/// packets. So the line is refused for an encode that reads its track,
/// and passes for a bake
#[tokio::test]
async fn a_trial_writes_the_kind_of_output_its_job_writes() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = dual_layer_source(&tools, dir.path()).await;
    let line = [("preset", "ultrafast"), ("annexb", "0")];
    let of_the_base_layer = VideoEncode {
        fel: Some(FelUse::BaseLayer),
        ..expert_encode(&x265_encode(), &line)
    };
    let of_a_bake = VideoEncode {
        fel: Some(FelUse::Composed),
        ..of_the_base_layer.clone()
    };
    let trial = async |encode: VideoEncode| {
        let spec = encoding(
            &probe,
            &source,
            Path::new("out.mkv"),
            encode,
            baked_to_8_1(),
        );
        let tried = try_parameters(&tools, &spec, &plan_context(&probe)).await;
        let [tried]: [TriedTrack; 1] = tried.unwrap().try_into().unwrap();

        tried.trial
    };

    reasons(trial(of_the_base_layer).await);
    notes(trial(of_a_bake.clone()).await);

    // a bake's encoder refuses a value out of its range all the same
    let refused = VideoEncode {
        fel: Some(FelUse::Composed),
        ..expert_encode(
            &x265_encode(),
            &[("preset", "ultrafast"), ("aq-mode", "99")],
        )
    };
    let why = reasons(trial(refused).await);
    assert_eq!(why[0], "Aq-Mode is out of range", "{why:?}");
}

/// No system starts a program with an argument of more than a megabyte
#[tokio::test]
async fn a_line_too_long_for_a_command_line_is_refused_in_plain_words() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();

    let zones: Vec<String> = (0..80_000).map(|at| format!("{at},{at},b=0.9")).collect();
    let zones = zones.join("/");
    assert!(zones.len() > 1 << 20);
    let encode = expert_encode(
        &x265_encode(),
        &[("preset", "ultrafast"), ("zones", &zones)],
    );
    let why = reasons(trial_of(&tools, &probe, &source, encode).await);
    assert_eq!(why, ["the parameters are too long for a command line"]);
}

/// The table has no fault with the line, and x265 leaves a parameter of
/// it out. The job fails ahead of its first step, and writes no file
#[tokio::test]
async fn a_job_fails_before_its_first_step_on_a_line_whose_trial_is_refused() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let line = [
        ("preset", "ultrafast"),
        ("crf", "30"),
        ("scenecut-aware-qp", "3"),
        ("masking-strength", "500,5,6"),
    ];
    let output = dir.path().join("made").join("out.mkv");
    let spec = encoding(
        &probe,
        &source,
        &output,
        expert_encode(&x265_encode(), &line),
        None,
    );
    spec.validate(&plan_context(&probe)).unwrap();

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let error = running.wait().await.unwrap_err();

    let Error::Job(JobError::ParameterTrial {
        track,
        encoder,
        reasons,
    }) = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!((*track, *encoder), (VIDEO, "x265"));
    assert_eq!(reasons, &["Invalid value for masking-strength: 500,5,6."]);
    assert_eq!(
        error.to_string(),
        "x265 refused the parameters of video #0: Invalid value for masking-strength: 500,5,6."
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, JobEvent::Step(_)))
    );
    assert!(!output.parent().unwrap().exists());
}

/// Runs on a GPU. `REMUXKIT_GPU_ENCODERS` names the encoders this machine
/// has. A line of nothing but a GPU encoder's own start passes on the GPU
/// the job's step picks. `crf` is an option of x265's and SVT-AV1's, which
/// ffmpeg leaves out for a GPU encoder with a warning
#[test]
#[ignore = "needs a GPU"]
fn gpu_a_line_is_tried_on_the_gpu_its_job_encodes_on() {
    let encoders = gpu_encoders();
    let _gpu = gpu_lock();
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let runtime = gpu_test_runtime();
    let source = dir.path().join("in.mkv");
    let (width, height) = TRIAL_SIZE;
    pq_source(
        &tools.ffmpeg,
        &[&format!("scale={width}:{height}")],
        &source,
    );
    let probe = runtime
        .block_on(probe::probe_with(&tools, &source))
        .unwrap();

    for encoder in encoders {
        let started = encode_on(encoder, VideoCodec::Hevc);
        let taken = expert_encode(&started, &[]);
        let passed = runtime.block_on(trial_of(&tools, &probe, &source, taken));
        notes(passed);

        let left_out = expert_encode(&started, &[("crf", "20")]);
        let why = reasons(runtime.block_on(trial_of(&tools, &probe, &source, left_out)));
        let not_used = |reason: &String| reason.contains(" has not been used for any stream");
        assert!(why.iter().any(not_used), "{encoder:?}: {why:?}");
    }
}
