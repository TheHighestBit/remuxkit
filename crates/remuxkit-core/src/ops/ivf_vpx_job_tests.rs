//! Whole jobs of IVF files of VP8 and VP9: the probe, a plan whose one step
//! is remuxkit's muxer, the run and a clean verify. The files are written
//! by hand (`crate::testing::vpx`)

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use muxkit::{MatroskaFile, TrackEntry, id};

use super::graph::anchor;
use super::tests::run_clean;
use super::{Step, compile};
use crate::probe::{self, MediaInfo, Rational, Track};
use crate::spec::RemuxSpec;
use crate::testing::{
    Vp9Format, dev_tools, plan_context, vp8_inter_frame, vp8_key_frame, vp9_inter_frame,
    vp9_key_frame, vp9_superframe, vpx_ivf,
};

/// The output's one entry, and the time and BlockDuration of each of its
/// blocks, in whole milliseconds
fn written(output: &Path) -> (TrackEntry, Vec<(u64, Option<u64>)>) {
    let mut file = MatroskaFile::open(File::open(output).unwrap()).unwrap();
    let [entry] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };
    let entry = entry.clone();
    let millis = |time: Duration| u64::try_from(time.as_millis()).unwrap();
    let mut blocks = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        let duration = packet.duration.filter(|_| packet.keep_duration).map(millis);
        blocks.push((millis(packet.time), duration));
    }

    (entry, blocks)
}

/// Whether each step of the plan of `spec` is remuxkit's muxer. `probe` is
/// the input's probe
fn muxed_alone(spec: &RemuxSpec, probe: &MediaInfo) -> bool {
    let graph = compile(spec, &plan_context(probe), anchor(spec)).unwrap();
    let order = graph.order().unwrap();

    !order.is_empty()
        && order
            .iter()
            .all(|&ix| matches!(graph[ix].step, Step::Mux(_)))
}

/// The frame rate the probe reads of the file's track
fn probed_frame_rate(probe: &MediaInfo) -> Option<Rational> {
    match &probe.tracks[..] {
        [Track::Video(video)] => video.frame_rate,
        _ => None,
    }
}

/// An IVF file of VP8 at 25 fps under a header of a millisecond, with an
/// alternate reference frame 1 ms after its first frame, as libvpx times
/// it [measured: libvpx under 1/1000]. The probe reads 25 fps of the 48
/// frames that show a picture. The muxer alone writes the file, with a
/// DefaultDuration of 40 ms. Each block lies at its frame's time, and none
/// states a duration. The output verifies clean
#[tokio::test]
async fn a_remux_of_vp8_with_an_alternate_reference_frame_is_the_muxers_alone() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.ivf");
    let mut frames = vec![(0, vp8_key_frame((64, 48))), (1, vp8_inter_frame(false))];
    frames.extend((1..48).map(|frame| (frame * 40, vp8_inter_frame(true))));
    std::fs::write(&input, vpx_ivf(b"VP80", (64, 48), (1000, 1), &frames)).unwrap();

    let probe = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(probe.container.ivf_frames_untimed, None);
    assert_eq!(
        probed_frame_rate(&probe),
        Some(Rational { num: 25, den: 1 })
    );
    let output = dir.path().join("out.mkv");
    let spec = RemuxSpec::keeping_all(&probe, &input, &output);
    assert!(muxed_alone(&spec, &probe));
    run_clean(&tools, &spec).await;

    let (entry, blocks) = written(&output);
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_VP8"[..]));
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
    let mut times = vec![(0, None), (1, None)];
    times.extend((1..48).map(|frame| (frame * 40, None)));
    assert_eq!(blocks, times);
}

/// An IVF file of VP9 of 10 bits at 30000/1001, with alternate reference
/// frames in superframes, into Matroska and into WebM: the muxer alone
/// writes each, under the CodecPrivate of its key frame, and each verifies
/// clean
#[tokio::test]
async fn a_remux_of_vp9_into_matroska_and_webm_is_the_muxers_alone() {
    let tools = dev_tools();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.ivf");
    let ten = Vp9Format {
        profile: 2,
        bit_depth: 10,
        subsampling: (true, true),
        rgb: false,
    };
    let with_hidden = vp9_superframe(&[vp9_inter_frame(2, false), vp9_inter_frame(2, true)]);
    let frames = [
        (0, vp9_key_frame(ten, (64, 48))),
        (1, with_hidden),
        (2, vp9_inter_frame(2, true)),
        (3, vp9_inter_frame(2, true)),
    ];
    std::fs::write(&input, vpx_ivf(b"VP90", (64, 48), (30000, 1001), &frames)).unwrap();
    let probe = probe::probe_with(&tools, &input).await.unwrap();

    for name in ["out.mkv", "out.webm"] {
        let output = dir.path().join(name);
        let spec = RemuxSpec::keeping_all(&probe, &input, &output);
        assert!(muxed_alone(&spec, &probe), "{name}");
        run_clean(&tools, &spec).await;

        let (entry, blocks) = written(&output);
        assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_VP9"[..]), "{name}");
        let private = [1, 1, 2, 3, 1, 10, 4, 1, 1];
        assert_eq!(entry.codec_private(), Some(&private[..]), "{name}");
        assert_eq!(blocks, [(0, None), (33, None), (67, None), (100, None)]);
    }
}
