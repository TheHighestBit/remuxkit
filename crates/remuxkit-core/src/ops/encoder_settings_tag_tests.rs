use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use muxkit::MatroskaFile;

use super::expert_encode_tests::{baked_to_8_1, dual_layer_source, encoding};
use super::tests::{run_clean, whole_job_tools};
use crate::probe;
use crate::spec::{FelUse, RemuxSpec, VideoEncode};
use crate::testing::{expert_encode, hevc_source, plan_context, svt_av1_encode, x265_encode};

/// What the tags of `file` say of its first track under ENCODER,
/// ENCODER_SETTINGS and COMMENT, each as `NAME=value`
fn said_of_the_video(file: &Path) -> Vec<String> {
    let reader = MatroskaFile::open(BufReader::new(File::open(file).unwrap())).unwrap();
    let uid = reader.tracks()[0].uid().unwrap();
    let said = reader.tags().map(|tags| tags.simple_tags_of_track(uid));
    let said = said.unwrap_or_default().into_iter();
    let read = said
        .filter(|(name, _)| ["ENCODER", "ENCODER_SETTINGS", "COMMENT"].contains(&name.as_str()));

    read.map(|(name, value)| format!("{name}={value}"))
        .collect()
}

/// The source's video track has three tags. ffmpeg names its encoder in
/// ENCODER. A track the job does not encode keeps the three. An encoded
/// track loses the two of the old stream's encoder, whatever encodes it.
/// SVT-AV1's stream holds no record of its settings, so its track gets the
/// line of the encode's parameters as ENCODER_SETTINGS: a simple setting's
/// own, or the expert setting's. x265's stream holds a record, and its
/// track gets no tag
#[tokio::test]
async fn an_encoded_track_says_its_own_settings_and_none_of_the_sources_encoder() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    let tags = ["ENCODER_SETTINGS=the old settings", "COMMENT=kept"];
    let tags = tags.map(|tag| ["-metadata:s:v:0", tag]).concat();
    hevc_source(&tools.ffmpeg, &[], &tags, &source);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let written_as = async |name: &str, encode: Option<VideoEncode>| {
        let output = dir.path().join(name);
        let spec = match encode {
            Some(encode) => encoding(&probe, &source, &output, encode, None),
            None => RemuxSpec::keeping_all(&probe, &source, &output),
        };
        spec.validate(&plan_context(&probe)).unwrap();
        run_clean(&tools, &spec).await;

        said_of_the_video(&output)
    };

    let kept = written_as("kept.mkv", None).await;
    let [encoder, settings, comment] = &kept[..] else {
        panic!("{kept:?}");
    };
    assert!(
        encoder.starts_with("ENCODER=Lavc") && encoder.ends_with(" libx265"),
        "{encoder}"
    );
    assert_eq!(settings, "ENCODER_SETTINGS=the old settings");
    assert_eq!(comment, "COMMENT=kept");

    assert_eq!(
        written_as("svt-av1.mkv", Some(svt_av1_encode())).await,
        ["COMMENT=kept", "ENCODER_SETTINGS=--preset 4 --crf 25"]
    );
    let line = [("preset", "12"), ("crf", "50"), ("keyint", "12")];
    let expert = expert_encode(&svt_av1_encode(), &line);
    assert_eq!(
        written_as("expert.mkv", Some(expert)).await,
        [
            "COMMENT=kept",
            "ENCODER_SETTINGS=--preset 12 --crf 50 --keyint 12"
        ]
    );
    assert_eq!(
        written_as("x265.mkv", Some(x265_encode())).await,
        ["COMMENT=kept"]
    );
}

/// A baked track gets the tag of an SVT-AV1 bake too
#[tokio::test]
async fn a_baked_track_says_the_settings_of_its_svt_av1_bake() {
    let tools = whole_job_tools();
    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = dual_layer_source(&tools, dir.path()).await;
    let line = [("preset", "12"), ("crf", "50")];
    let bake = VideoEncode {
        fel: Some(FelUse::Composed),
        ..expert_encode(&svt_av1_encode(), &line)
    };
    let output = dir.path().join("out.mkv");
    let spec = encoding(&probe, &source, &output, bake, baked_to_8_1());
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    assert_eq!(
        said_of_the_video(&output),
        ["ENCODER_SETTINGS=--preset 12 --crf 50"]
    );
}
