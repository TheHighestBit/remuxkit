use std::path::Path;

use super::tests::{TestCtx, av1_source_with_tone, whole_job_tools};
use super::video_encode_tests::with_the_audio_synced;
use super::{Step, check_decode_gpu, compile, graph};
use crate::backends::ffmpeg::DecodedStream;
use crate::error::Error;
use crate::job::{self, JobError, JobEvent, JobOutcome, Verification};
use crate::probe::{self, MediaInfo};
use crate::spec::{
    Intents, Preset, RemuxSpec, TrackRef, TrackTransform, VideoCodec, VideoEncode, VideoIntents,
    X265Preset,
};
use crate::testing::{plan_context, x265_encode};
use crate::tools::{DecodeOn, ToolProgram};

const VIDEO: TrackRef = TrackRef::input(0);

/// The width and height of the synthetic AV1 source's picture
const SOURCE_SIZE: (usize, usize) = (256, 144);

/// The decode of the AV1 stream at `index` of an input
fn av1_stream(index: u64) -> DecodedStream {
    DecodedStream {
        index,
        codec: VideoCodec::Av1,
    }
}

/// An x265 encode of the AV1 stream at `index` of an input
fn x265_encode_of_av1(index: u64) -> Step {
    Step::Encode {
        args: Vec::new(),
        duration: None,
        tracks: Vec::new(),
        counted: None,
        encoders: vec![x265_encode().codec_encoder()],
        videos: vec![(VIDEO, av1_stream(index))],
        ivfs: Vec::new(),
    }
}

#[tokio::test]
async fn an_encode_of_an_av1_source_on_the_cpu_names_dav1d_its_decoder() {
    let (mut ctx, _events) = TestCtx::new();
    ctx.tools.decode_on = DecodeOn::Cpu;
    let step = x265_encode_of_av1(0);

    let coders = step.coders(&ctx.borrow()).await.unwrap();
    assert_eq!(coders.args(), ["-c:0", "libdav1d"]);
}

#[tokio::test]
async fn a_named_gpu_is_checked_against_the_steps_codecs_before_the_first_step() {
    // VideoToolbox takes no GPU's name
    if cfg!(target_os = "macos") {
        return;
    }

    let (mut ctx, _events) = TestCtx::new();
    ctx.tools.ffmpeg = ToolProgram::External("no-such-ffmpeg".into());
    let extract = Step::Extract(Box::default());
    let steps = [extract, x265_encode_of_av1(0)];

    // nothing is checked unless a GPU is named
    ctx.tools.decode_on = DecodeOn::Default;
    let unnamed = check_decode_gpu(&ctx.tools, &steps, &ctx.cancel).await;
    assert!(unnamed.is_ok(), "{unnamed:?}");

    // a GPU no listing names decodes no step's AV1
    ctx.tools.decode_on = DecodeOn::Gpu("RTX".to_owned());
    let named = check_decode_gpu(&ctx.tools, &steps, &ctx.cancel).await;
    assert!(
        matches!(named, Err(Error::Job(JobError::DecodeGpu { .. }))),
        "{named:?}"
    );
    // a job whose steps decode nothing checks nothing
    let extract_only = check_decode_gpu(&ctx.tools, &steps[..1], &ctx.cancel).await;
    assert!(extract_only.is_ok(), "{extract_only:?}");
}

/// The job that keeps `source` whole in `output`, its video encoded to HEVC
/// by x265 at its fastest
fn fast_hevc_encoding(probe: &MediaInfo, source: &Path, output: &Path) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, source, output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(VideoEncode {
                quality: 30,
                preset: Some(Preset::X265(X265Preset::UltraFast)),
                ..x265_encode()
            }),
            ..VideoIntents::default()
        }),
    }];

    spec
}

/// The decode of each video stream that `spec`'s plan from `probe` encodes:
/// the mux's or the copy's encodes of the fed tracks, or the encode steps'
/// videos
fn planned_decodes(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<DecodedStream> {
    let graph = compile(spec, &plan_context(probe), graph::anchor(spec));
    let order = graph.order().unwrap();

    (order.iter())
        .flat_map(|&node| match &graph[node].step {
            Step::Mux(mux) => (mux.encodings())
                .filter_map(|encoding| encoding.run.decoded)
                .collect(),
            Step::Rewrite(rewrite) => (rewrite.encodes.iter())
                .filter_map(|encoding| encoding.decoded)
                .collect(),
            Step::Encode { videos, .. } => videos.iter().map(|&(_, stream)| stream).collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// Runs with MKVToolNix in tools/. A synthetic AV1 source is encoded to
/// HEVC on the CPU, beside its sound as it is and synced, which the mux
/// writes alike. The plan decodes its stream as AV1, which dav1d decodes.
/// The job names the CPU, and verifies clean
#[tokio::test]
async fn an_av1_source_is_decoded_on_the_cpu_and_encoded_beside_its_sound_synced_or_not() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let source = av1_source_with_tone(&tools, dir.path(), SOURCE_SIZE);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    for (route, synced) in [("plain", false), ("synced", true)] {
        let output = dir.path().join(format!("{route}.mkv"));
        let spec = fast_hevc_encoding(&probe, &source, &output);
        let spec = if synced {
            with_the_audio_synced(spec)
        } else {
            spec
        };
        spec.validate(&plan_context(&probe)).unwrap();
        assert_eq!(planned_decodes(&spec, &probe), [av1_stream(0)], "{route}");

        let mut running = job::run(&tools, &spec);
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }
        let report = running.wait().await.unwrap();
        assert_eq!(report.outcome, JobOutcome::Success, "{route}: {events:?}");
        assert!(
            matches!(report.verification, Verification::Clean),
            "{route}: {:?}",
            report.verification
        );
        let cpu = JobEvent::Decoder("CPU".to_owned());
        assert!(events.contains(&cpu), "{route}: {events:?}");
    }
}
