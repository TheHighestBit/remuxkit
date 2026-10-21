use std::path::PathBuf;

use super::bake::baked_hdr10;
use super::graph::{self, Graph};
use super::tests::{paths, render};
use super::{Step, compile, remux};
use crate::fel::compose_track_tests::DualLayerSource;
use crate::gpu_stream::GpuStreamPatch;
use crate::job::{self, JobOutcome, Verification};
use crate::probe::{
    self, BitstreamInfo, ColorInfo, DoviInfo, DvProfile, Hdr10Info, HdrFormat, Level6, MediaInfo,
    Track, TrackHeader, VideoTrack,
};
use crate::spec::{
    DolbyVision, DvTarget, FelUse, Hdr10Plus, Intents, PeakSource, Preset, RemuxSpec, RpuSource,
    SpecError, TrackRef, TrackTransform, VideoCodec, VideoEncode, VideoIntents, X265Preset,
};
use crate::static_hdr10::StaticHdr10;
use crate::static_hdr10::tests::P3_D65;
use crate::testing::{
    audio, brighter_fel, dev_tools, matroska_info, nvenc_encode, plan_context, run_tool,
    x265_encode,
};
use crate::tools::{DecodeOn, ToolProgram, Tools};

const VIDEO: TrackRef = TrackRef::input(0);

/// The steps of a job that bakes the film's video and carries its
/// metadata, in the order they run
const BAKED_AND_CARRIED: [&str; 4] = [
    "bake (ffmpeg)",
    "remux (mkvmerge)",
    "convert (dolby_vision)",
    "remux (mkvmerge)",
];

/// A Matroska film of 1000 frames: `testing::brighter_fel` as a 3840 by
/// 2160 PQ picture with P3 primaries, and an audio track. Its video's
/// header declares the frame rate, the colour and the base layer's HDR10
/// metadata
fn film() -> MediaInfo {
    let mut film = matroska_info(vec![brighter_fel(0), audio(1)]);
    edit_video(&mut film, |video| {
        (video.width, video.height) = (3840, 2160);
        video.common.codec = "hevc".to_owned();
        video.common.frames = Some(1000);
        video.common.duration_secs = Some(41.7);
        video.pix_fmt = Some("yuv420p10le".to_owned());
        video.color = ColorInfo {
            primaries: Some("bt2020".to_owned()),
            transfer: Some("smpte2084".to_owned()),
            matrix: Some("bt2020nc".to_owned()),
            range: Some("tv".to_owned()),
        };
        video.hdr10.as_mut().unwrap().mastering_primaries = Some(P3_D65);
        video.header = Some(TrackHeader {
            default_duration: Some(41_708_333),
            color_primaries: Some(9),
            color_transfer_characteristics: Some(16),
            color_matrix_coefficients: Some(9),
            max_content_light: Some(1000),
            max_frame_light: Some(400),
            // Matroska stores a luminance as a 32-bit float
            min_luminance: Some(f64::from(0.005_f32)),
            max_luminance: Some(1000.0),
            ..TrackHeader::default()
        });
    });

    film
}

fn edit_video(file: &mut MediaInfo, edit: impl FnOnce(&mut VideoTrack)) {
    let Track::Video(video) = &mut file.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    edit(video);
}

fn edit_video_intents(spec: &mut RemuxSpec, edit: impl FnOnce(&mut VideoIntents)) {
    let Intents::Video(set) = &mut spec.transforms[0].intents else {
        unreachable!("the video's intents");
    };
    edit(set);
}

/// The film kept whole in `out.mkv`. Its video is encoded with x265, which
/// bakes its FEL by default. Its Dolby Vision is written as `target` and
/// its HDR10+ as `hdr10plus` says
fn baking(probe: &MediaInfo, target: DvTarget, hdr10plus: Option<Hdr10Plus>) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(x265_encode()),
            dolby_vision: Some(DolbyVision {
                target,
                ..DolbyVision::default()
            }),
            hdr10plus,
        }),
    }];

    spec
}

fn compiled(spec: &RemuxSpec, probe: &MediaInfo) -> Graph {
    compile(spec, &plan_context(probe), graph::anchor(spec))
}

/// The title and the engine of each step, in the order they run
fn steps(graph: &Graph) -> Vec<String> {
    let order = graph.order().unwrap();
    let infos = order.iter().map(|&node| graph[node].step.info());

    infos
        .map(|info| format!("{} ({})", info.title, info.engine))
        .collect()
}

#[test]
fn a_baked_tracks_hdr10_is_the_l6_of_its_fel_with_the_sources_primaries() {
    let mut source = film().video(0).unwrap().clone();
    // L6 says a 4000-nit master, MaxCLL 5183 and MaxFALL 1180. The base
    // layer's metadata says 1000 nits
    let expected = Hdr10Info {
        max_cll: Some(5183),
        max_fall: Some(1180),
        min_luminance: Some(0.005),
        max_luminance: Some(4000.0),
        mastering_primaries: Some(P3_D65),
    };
    assert_eq!(baked_hdr10(&source, None), expected);

    // a value L6 leaves out is the track's own
    let level6 = source.rpu.as_mut().unwrap().level6.as_mut().unwrap();
    level6.max_content_light_level = 0;
    assert_eq!(baked_hdr10(&source, None).max_cll, Some(1000));

    // the frames' SEI gives primaries the container's record leaves out
    let record = source.hdr10.as_mut().unwrap();
    let primaries = record.mastering_primaries.take();
    assert_eq!(baked_hdr10(&source, None).mastering_primaries, None);
    source.bitstream = Some(BitstreamInfo {
        hdr10: Some(Hdr10Info {
            mastering_primaries: primaries,
            ..Hdr10Info::default()
        }),
        ..BitstreamInfo::default()
    });
    assert_eq!(baked_hdr10(&source, None).mastering_primaries, Some(P3_D65));
}

#[test]
fn a_baked_track_is_muxed_with_its_times_and_carried_like_an_encode() {
    let probe = film();
    let graph = compiled(&baking(&probe, DvTarget::Profile81, None), &probe);
    let steps = steps(&graph);
    assert_eq!(steps, BAKED_AND_CARRIED, "no ffmpeg encodes the track");
    let order = graph.order().unwrap();
    let [bake, mux, carry, output_remux] = [0, 1, 2, 3].map(|at| &graph[order[at]]);

    let (baked, baked_times) = ("out.mkv.remuxkit-tmp.0.hevc", "out.mkv.remuxkit-tmp.0.txt");
    let muxed = "out.mkv.remuxkit-tmp.1.mkv";
    let (stream, times) = ("out.mkv.remuxkit-tmp.2.hevc", "out.mkv.remuxkit-tmp.2.txt");
    assert_eq!(bake.reads, paths(&["in.mkv"]));
    assert_eq!(bake.writes, paths(&[baked, baked_times]));
    assert_eq!(mux.reads, paths(&[baked, baked_times]));
    assert_eq!(mux.writes, paths(&[muxed]));
    assert_eq!(carry.reads, paths(&["in.mkv", muxed]));
    assert_eq!(carry.writes, paths(&[stream, times]));
    assert_eq!(output_remux.reads, paths(&["in.mkv", stream, times]));

    let Step::Bake(bake) = &bake.step else {
        panic!("a bake");
    };
    assert_eq!((bake.track, bake.size), (Some(1), (3840, 2160)));
    assert_eq!(bake.frame_duration, Some(41_708_333));
    assert_eq!(bake.hdr10plus_measurement, None);
    let Step::Carry(carry) = &carry.step else {
        panic!("a carry");
    };
    assert_eq!(carry.encoded, Some((PathBuf::from(muxed), 1)));
    assert_eq!(carry.file_start, 0, "the bake's times are the source's");
    assert!(carry.baked);
    insta::assert_snapshot!("baked", render(&graph));
}

#[test]
fn a_bake_measures_the_hdr10plus_that_its_carry_writes() {
    let probe = film();
    let spec = baking(&probe, DvTarget::Profile81, Some(Hdr10Plus::Measured));
    let graph = compiled(&spec, &probe);
    let steps = steps(&graph);
    assert_eq!(
        steps, BAKED_AND_CARRIED,
        "the bake measures in its own pass"
    );
    let order = graph.order().unwrap();

    let json = PathBuf::from("out.mkv.remuxkit-tmp.0.json");
    let bake = &graph[order[0]];
    assert!(bake.writes.contains(&json));
    let Step::Bake(bake) = &bake.step else {
        panic!("a bake");
    };
    let measured = bake.hdr10plus_measurement.as_ref().unwrap();
    assert_eq!(
        (&measured.files.json, &measured.files.level1),
        (&json, &None)
    );
    let Step::Carry(carry) = &graph[order[2]].step else {
        panic!("a carry");
    };
    assert_eq!(carry.hdr10plus_in, Some(json));
}

#[test]
fn a_bake_that_carries_nothing_is_the_tracks_stream() {
    let probe = film();
    let graph = compiled(&baking(&probe, DvTarget::Removed, None), &probe);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "remux (mkvmerge)"]);
    let order = graph.order().unwrap();

    let (baked, baked_times) = ("out.mkv.remuxkit-tmp.0.hevc", "out.mkv.remuxkit-tmp.0.txt");
    assert_eq!(graph[order[0]].writes, paths(&[baked, baked_times]));
    assert_eq!(
        graph[order[1]].reads,
        paths(&["in.mkv", baked, baked_times])
    );
    insta::assert_snapshot!("baked-alone", render(&graph));
}

/// `baking`, with the video encoded on NVENC
fn baking_on_nvenc(probe: &MediaInfo, target: DvTarget) -> RemuxSpec {
    let mut spec = baking(probe, target, None);
    edit_video_intents(&mut spec, |set| set.encode = Some(nvenc_encode()));

    spec
}

/// The static HDR10 values of the film's video once it is baked
fn baked_static_hdr10(probe: &MediaInfo) -> StaticHdr10 {
    StaticHdr10::from(baked_hdr10(probe.video(0).unwrap(), None))
}

#[test]
fn a_gpu_bake_that_carries_nothing_gets_its_static_values_from_a_pass() {
    let probe = film();
    let graph = compiled(&baking_on_nvenc(&probe, DvTarget::Removed), &probe);
    let expected = [
        "bake (ffmpeg)",
        "remux (mkvmerge)",
        "write hdr10 (remuxkit)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();

    let Step::Bake(bake) = &graph[order[0]].step else {
        panic!("a bake");
    };
    assert_eq!(bake.encoder, nvenc_encode().codec_encoder());
    let Step::PatchGpuStream(pass) = &graph[order[2]].step else {
        panic!("the pass of the patch");
    };
    let muxed = PathBuf::from("out.mkv.remuxkit-tmp.1.mkv");
    assert_eq!(pass.encoded, (muxed, 1));
    // NVENC's siting and colour go through hevc_metadata
    let patch = GpuStreamPatch {
        static_hdr10: Some(baked_static_hdr10(&probe)),
        sps_colour: None,
    };
    assert_eq!(pass.patch, patch);
    insta::assert_snapshot!("baked-on-gpu-alone", render(&graph));
}

#[test]
fn a_gpu_bakes_carry_writes_the_static_values_of_the_bake() {
    let probe = film();
    let graph = compiled(&baking_on_nvenc(&probe, DvTarget::Profile81), &probe);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);
    let order = graph.order().unwrap();

    let Step::Carry(carry) = &graph[order[2]].step else {
        panic!("a carry");
    };
    let patch = carry.gpu_stream_patch.expect("a GPU bake's carry patches");
    assert_eq!(patch.static_hdr10, Some(baked_static_hdr10(&probe)));
    // the source's own values are not the bake's
    let source_values = probe
        .video(0)
        .unwrap()
        .static_values()
        .map(StaticHdr10::from);
    assert_ne!(patch.static_hdr10, source_values);
}

#[test]
fn a_base_layer_encode_runs_no_bake() {
    let probe = film();
    let mut spec = baking(&probe, DvTarget::Profile81, None);
    edit_video_intents(&mut spec, |set| {
        set.encode.as_mut().unwrap().fel = Some(FelUse::BaseLayer);
    });

    let steps = steps(&compiled(&spec, &probe));
    assert_eq!(steps[0], "encode (ffmpeg)");
    assert!(!steps.contains(&"bake (ffmpeg)".to_owned()));
}

#[test]
fn a_bake_into_av1_is_planned_as_a_plain_encode() {
    let probe = film();
    let mut spec = baking(&probe, DvTarget::Removed, None);
    edit_video_intents(&mut spec, |set| {
        set.encode = Some(VideoEncode {
            codec: VideoCodec::Av1,
            preset: Some(Preset::SvtAv1(4)),
            fel: Some(FelUse::Composed),
            ..x265_encode()
        });
    });

    let refused = spec.validate(&plan_context(&probe)).unwrap_err();
    let bake_codec = SpecError::BakeCodec {
        track: VIDEO,
        codec: VideoCodec::Av1,
    };
    assert!(refused.contains(&bake_codec));
    let graph = compiled(&spec, &probe);
    let order = graph.order().unwrap();
    assert_eq!(order.len(), 1);
    let Step::Rewrite(rewrite) = &graph[order[0]].step else {
        panic!("a rewrite");
    };
    assert_eq!(rewrite.encodes.len(), 1, "the video's encode");
}

#[test]
fn a_bake_of_generated_rpus_is_planned_without_the_generate() {
    let probe = film();
    let mut spec = baking(&probe, DvTarget::Keep, None);
    edit_video_intents(&mut spec, |set| {
        set.dolby_vision.as_mut().unwrap().source = RpuSource::MeasuredHdr10Plus {
            peak: PeakSource::default(),
        };
    });

    let refused = spec.validate(&plan_context(&probe)).unwrap_err();
    assert!(refused.contains(&SpecError::BakeForeignRpus { track: VIDEO }));
    assert_eq!(steps(&compiled(&spec, &probe)), BAKED_AND_CARRIED);
}

#[test]
fn a_bake_takes_its_hdr10_from_the_l6_the_spec_writes() {
    let probe = film();
    let mut spec = baking(&probe, DvTarget::Profile81, None);
    let written = Level6 {
        max_display_mastering_luminance: 2000,
        min_display_mastering_luminance: 1,
        max_content_light_level: 1900,
        max_frame_average_light_level: 600,
    };
    edit_video_intents(&mut spec, |set| {
        set.dolby_vision.as_mut().unwrap().level6 = Some(written);
    });

    let graph = compiled(&spec, &probe);
    let order = graph.order().unwrap();
    let Step::Bake(bake) = &graph[order[0]].step else {
        panic!("a bake");
    };
    let args: Vec<_> = bake
        .encode_args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect();
    let x265_params = args.iter().find(|arg| arg.starts_with("master-display="));
    let x265_params = x265_params.expect("the bake's x265 parameters");
    // x265 counts the luminances in units of 0.0001 nits: 2000 nits and
    // 0.0001 nits
    let hdr10 = "L(20000000,1):max-cll=1900,600";
    assert!(x265_params.ends_with(hdr10), "{x265_params}");

    // mkvmerge is given the written L6 for the header
    let Step::Remux { args } = &graph[order[3]].step else {
        panic!("a remux");
    };
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into()).collect();
    let max_content_light = ["--max-content-light", "0:1900"];
    assert!(args.windows(2).any(|w| w == max_content_light), "{args:?}");
}

/// `film` as its bake writes it: profile 8.1 with one layer and an
/// unmapped RPU, its HDR10 metadata the L6 of its FEL. mkvmerge gives
/// it a UID of its own and works out its DefaultDuration
fn baked_film() -> MediaInfo {
    let mut baked = film();
    let hdr10_of_l6 = Hdr10Info {
        max_cll: Some(5183),
        max_fall: Some(1180),
        min_luminance: Some(0.005),
        max_luminance: Some(4000.0),
        mastering_primaries: Some(P3_D65),
    };
    edit_video(&mut baked, |video| {
        video.common.uid = Some(999);
        video.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
        video.dovi = Some(DoviInfo {
            profile: 8,
            level: 6,
            rpu_present: true,
            el_present: false,
            bl_present: true,
            compat_id: 1,
        });
        let rpu = video.rpu.as_mut().unwrap();
        (rpu.profile, rpu.enhancement) = (8, None);
        (rpu.mapped, rpu.el_units) = (false, false);
        video.hdr10 = Some(hdr10_of_l6);
        video.bitstream = Some(BitstreamInfo {
            dv_rpu: true,
            hdr10: Some(hdr10_of_l6),
            ..BitstreamInfo::default()
        });
        let header = video.header.as_mut().unwrap();
        header.default_duration = Some(41_708_000);
        (header.max_content_light, header.max_frame_light) = (Some(5183), Some(1180));
        header.max_luminance = Some(4000.0);
    });

    baked
}

/// What `remux::verify` reports of `output`, written for `spec` from
/// `probe`
fn verified(spec: &RemuxSpec, probe: &MediaInfo, output: &MediaInfo) -> Vec<String> {
    let divergences = remux::verify(spec, &plan_context(probe), output);

    divergences.iter().map(ToString::to_string).collect()
}

#[test]
fn a_baked_track_is_described_and_verified_by_the_l6_of_its_fel() {
    let probe = film();
    let spec = baking(&probe, DvTarget::Profile81, None);

    // mkvmerge is given the L6 values for the header
    let graph = compiled(&spec, &probe);
    let order = graph.order().unwrap();
    let Step::Remux { args } = &graph[order[3]].step else {
        panic!("a remux");
    };
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into()).collect();
    let header = [
        ["--max-content-light", "0:5183"],
        ["--max-luminance", "0:4000"],
    ];
    for pair in header {
        assert!(args.windows(2).any(|w| w == pair), "{pair:?} in {args:?}");
    }

    let done = baked_film();
    assert_eq!(verified(&spec, &probe, &done), Vec::<String>::new());

    // a mapping left on would map the baked picture again
    let mut mapped = done.clone();
    edit_video(&mut mapped, |video| {
        video.rpu.as_mut().unwrap().mapped = true
    });
    assert_eq!(
        verified(&spec, &probe, &mapped),
        ["track 0 RPU mapping: expected identity, got mapped"]
    );

    // the base layer's HDR10 metadata is not the composed picture's
    let mut as_the_base_layer = done.clone();
    edit_video(&mut as_the_base_layer, |video| {
        video.header = probe.video(0).unwrap().header.clone();
        video.header.as_mut().unwrap().default_duration = Some(41_708_000);
    });
    assert_eq!(
        verified(&spec, &probe, &as_the_base_layer),
        [
            "track 0 max content light: expected 5183, got 1000",
            "track 0 max frame light: expected 1180, got 400",
            "track 0 max luminance: expected 4000, got 1000",
        ]
    );

    // a GPU encoder writes none of the L6 values into a bake's stream
    let mut unvalued = done.clone();
    edit_video(&mut unvalued, |video| {
        video.hdr10 = None;
        video.bitstream.as_mut().unwrap().hdr10 = None;
    });
    let lost = [
        "track 0 MaxCLL: expected 5183, got (none)",
        "track 0 MaxFALL: expected 1180, got (none)",
        "track 0 mastering display floor: expected 0.005 nits, got (none)",
        "track 0 mastering display peak: expected 4000 nits, got (none)",
        "track 0 mastering display primaries: expected R(0.68, 0.32) G(0.265, 0.69) \
         B(0.15, 0.06) WP(0.3127, 0.329), got (none)",
    ];
    assert_eq!(verified(&spec, &probe, &unvalued), lost);

    // a source whose first frame was read expects the values in the
    // stream as well
    let mut framed = film();
    edit_video(&mut framed, |video| {
        video.bitstream = Some(BitstreamInfo {
            dv_rpu: true,
            hdr10: video.hdr10,
            ..BitstreamInfo::default()
        });
    });
    let framed_spec = baking(&framed, DvTarget::Profile81, None);
    let stream = "track 0 static HDR10 in the stream: expected present, got (none)";
    assert_eq!(
        verified(&framed_spec, &framed, &unvalued),
        [&lost[..], &[stream]].concat()
    );
}

/// Runs with MKVToolNix and MediaInfo in tools/. The synthetic profile 7
/// source is baked through a whole job, its RPUs written at 8.1. The
/// output passes the job's verify, and its RPU maps by the identity
#[tokio::test]
async fn a_bake_runs_through_a_whole_job() {
    let tools = Tools {
        // the source is smaller than a hardware decoder takes. The
        // decoder's fallback to the CPU would end the job with a warning
        decode_on: DecodeOn::Cpu,
        ..dev_tools()
    };
    if !(tools.mkvmerge.is_file() && tools.mediainfo.is_file()) {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    let source = rewritten_for_mkvmerge(&tools.ffmpeg, &written);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let output = dir.path().join("baked.mkv");
    let mut spec = RemuxSpec::keeping_all(&probe, &source, &output);
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(VideoEncode {
                preset: Some(Preset::X265(X265Preset::UltraFast)),
                fel: Some(FelUse::Composed),
                ..x265_encode()
            }),
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
        }),
    }];
    spec.validate(&plan_context(&probe)).unwrap();

    let mut running = job::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );

    let baked = probe::probe_with(&tools, &output).await.unwrap();
    assert_rpus_at_8_1(&baked, "an x265 bake");
}

/// Writes `written` again as `source.mkv` beside it, and returns its
/// path. mkvmerge reads no track of the hand-written file. ffmpeg copies
/// every packet as it was
pub(super) fn rewritten_for_mkvmerge(ffmpeg: &ToolProgram, written: &DualLayerSource) -> PathBuf {
    let source = written.path.with_file_name("source.mkv");
    let (from, to) = (written.path.to_str().unwrap(), source.to_str().unwrap());
    run_tool(
        ffmpeg,
        &["-v", "error", "-i", from, "-map", "0", "-c", "copy", to],
    );

    source
}

/// Asserts that the RPUs of the video of `baked` are profile 8, with one
/// layer and an identity mapping. `case` names the bake in a failure
pub(super) fn assert_rpus_at_8_1(baked: &MediaInfo, case: &str) {
    let rpu = baked.video(0).and_then(|video| video.rpu).unwrap();
    assert_eq!(
        (rpu.profile, rpu.enhancement, rpu.mapped, rpu.el_units),
        (8, None, false, false),
        "{case}"
    );
}
