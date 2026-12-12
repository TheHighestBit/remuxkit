use std::fs;
use std::path::{Path, PathBuf};

use super::bake_job_tests::rewritten_by_ffmpeg;
use super::bake_tests::VIDEO;
use super::tests::{run_clean, whole_job_tools};
use crate::fel::compose_track_tests::{DualLayerSource, FRAMES};
use crate::probe::{self, MediaInfo};
use crate::spec::{
    DolbyVision, DvTarget, FelUse, Intents, RemuxSpec, TrackTransform, VideoEncode, VideoIntents,
};
use crate::testing::{
    PQ_COLOUR, expert_encode, hevc_source, key_frame_count, plan_context, svt_av1_encode,
    x265_encode,
};
use crate::tools::Tools;

/// The job that writes `source`, probed as `probe`, into `output` with its
/// video encoded by `encode`. `dolby_vision` is what the job does with the
/// track's Dolby Vision
pub(super) fn encoding(
    probe: &MediaInfo,
    source: &Path,
    output: &Path,
    encode: VideoEncode,
    dolby_vision: Option<DolbyVision>,
) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, source, output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(encode),
            dolby_vision,
            hdr10plus: None,
        }),
    }];

    spec
}

/// Whether `file` holds `text` among its bytes
fn holds(file: &Path, text: &str) -> bool {
    let bytes = fs::read(file).unwrap();

    (bytes.windows(text.len())).any(|window| window == text.as_bytes())
}

/// The profile 7 source of the bake tests, and its probe
pub(super) async fn dual_layer_source(tools: &Tools, dir: &Path) -> (PathBuf, MediaInfo) {
    let written = DualLayerSource::write(&tools.ffmpeg, dir);
    let source = rewritten_by_ffmpeg(&tools.ffmpeg, &written);
    let probe = probe::probe_with(tools, &source).await.unwrap();

    (source, probe)
}

/// What a job that bakes the FEL does with the track's Dolby Vision: it
/// writes the RPUs at 8.1
pub(super) fn baked_to_8_1() -> Option<DolbyVision> {
    Some(DolbyVision {
        target: DvTarget::Profile81,
        ..DolbyVision::default()
    })
}

/// x265 writes the parameters it ran with into its stream. An encode with
/// an expert setting runs through a whole job and verifies clean. Its
/// stream names the setting's parameters, the value with a colon among
/// them. x265 without a preset writes four B-frames, and `ultrafast` three
#[tokio::test]
async fn x265_runs_with_the_parameters_of_an_expert_setting_a_value_with_a_colon_too() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[PQ_COLOUR], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let line = [
        ("preset", "ultrafast"),
        ("crf", "30"),
        ("deblock", "-1:-1"),
        ("rd", "3"),
    ];
    let output = dir.path().join("out.mkv");
    let encode = expert_encode(&x265_encode(), &line);
    let spec = encoding(&probe, &source, &output, encode, None);
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    for recorded in [" bframes=3 ", " crf=30.0 ", " deblock=-1:-1 ", " rd=3 "] {
        assert!(holds(&output, recorded), "{recorded}");
    }
}

/// SVT-AV1 writes no record of its parameters. A keyframe interval of 12
/// frames gives the source's 48 frames four key frames, where SVT-AV1's
/// own interval of about five seconds gives them one. The job verifies
/// clean
#[tokio::test]
async fn svt_av1_runs_with_the_parameters_of_an_expert_setting() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&tools.ffmpeg, &[PQ_COLOUR], &[], &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let line = [("preset", "12"), ("crf", "50"), ("keyint", "12")];
    let output = dir.path().join("out.mkv");
    let encode = expert_encode(&svt_av1_encode(), &line);
    let spec = encoding(&probe, &source, &output, encode, None);
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    assert_eq!(key_frame_count(&output), 4);
}

/// A bake gives its encoder an expert setting's parameters too. x265's
/// stream names them. SVT-AV1 at a keyframe interval of 6 frames gives the
/// source's 12 frames two key frames. Each job verifies clean
#[tokio::test]
async fn a_bake_runs_with_the_parameters_of_an_expert_setting_on_each_cpu_encoder() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = dual_layer_source(&tools, dir.path()).await;
    assert_eq!(FRAMES, 12);
    let composed = |encode: VideoEncode| VideoEncode {
        fel: Some(FelUse::Composed),
        ..encode
    };

    let line = [("preset", "ultrafast"), ("crf", "18"), ("deblock", "-1:-1")];
    let x265 = composed(expert_encode(&x265_encode(), &line));
    let output = dir.path().join("x265.mkv");
    let spec = encoding(&probe, &source, &output, x265, baked_to_8_1());
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;
    for recorded in [" bframes=3 ", " crf=18.0 ", " deblock=-1:-1 "] {
        assert!(holds(&output, recorded), "{recorded}");
    }

    let line = [("preset", "12"), ("crf", "50"), ("keyint", "6")];
    let svt_av1 = composed(expert_encode(&svt_av1_encode(), &line));
    let output = dir.path().join("svt-av1.mkv");
    let spec = encoding(&probe, &source, &output, svt_av1, baked_to_8_1());
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;
    assert_eq!(key_frame_count(&output), 2);
}
