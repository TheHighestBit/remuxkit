use std::path::{Path, PathBuf};

use super::Step;
use super::bake_tests::{
    BAKED_AND_CARRIED, baked_film, baked_static_hdr10, baking, beside_an_unnumbered_track,
    compiled, edit_video, edit_video_intents, film, rated_film, steps, the_bake, the_baking,
    the_mux, verified,
};
use super::tests::{paths, render};
use crate::dovi::StreamFormat;
use crate::gpu_stream::GpuStreamPatch;
use crate::plan::PlanContext;
use crate::probe::{Av1InBand, DvProfile, Hdr10Info, HdrFormat, MediaInfo};
use crate::spec::{
    Destination, DvTarget, Extraction, RemuxSpec, TrackRef, VideoCodec, VideoEncoder,
};
use crate::testing::{plan_context, qsv_av1_encode};

const VIDEO: TrackRef = TrackRef::input(0);

/// `bake_tests::baking`, with the video encoded to AV1 on Quick Sync, which
/// bakes its FEL by default as the CPU does
fn baking_on_qsv_av1(probe: &MediaInfo, target: DvTarget) -> RemuxSpec {
    let mut spec = baking(probe, target, None);
    edit_video_intents(&mut spec, |set| set.encode = Some(qsv_av1_encode()));

    spec
}

/// What the pass writes into the film's bake on a GPU's AV1: the baked
/// picture's static values. Its display is whole, and av1_metadata writes
/// the siting
fn baked_patch(probe: &MediaInfo) -> GpuStreamPatch {
    GpuStreamPatch {
        static_hdr10: Some(baked_static_hdr10(probe)),
        sps_colour: None,
    }
}

/// Asserts that `spec` passes validation where Quick Sync's AV1 is offered
fn assert_valid_where_offered(spec: &RemuxSpec, context: &PlanContext) {
    if VideoEncoder::Qsv.offers(VideoCodec::Av1) {
        assert_eq!(spec.validate(context), Ok(()));
    }
}

#[test]
fn a_bake_into_av1_on_a_gpu_carries_the_static_values_of_the_bake() {
    let probe = film();
    let spec = baking_on_qsv_av1(&probe, DvTarget::Profile81);
    assert_valid_where_offered(&spec, &plan_context(&probe));
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);

    assert_eq!(the_bake(&graph).encoder, qsv_av1_encode().codec_encoder());
    // the mux's carry writes the values into the key units
    let carry = the_baking(&graph).carry.as_ref().expect("a carry");
    assert_eq!(carry.codec, VideoCodec::Av1);
    assert!(carry.baked);
    assert_eq!(carry.gpu_stream_patch, Some(baked_patch(&probe)));
    // the source's own values are not the bake's
    let source_values = probe.video(0).unwrap().static_values();
    let patch_values = baked_patch(&probe).static_hdr10;
    assert_ne!(patch_values, source_values.map(Into::into));
    insta::assert_snapshot!("baked-into-av1-on-qsv", render(&graph));
}

#[test]
fn an_extracted_bake_into_av1_on_a_gpu_carries_the_static_values_into_ivf() {
    let probe = rated_film();
    let mut spec = baking_on_qsv_av1(&probe, DvTarget::Profile81);
    spec.destination = Destination::Untouched;
    spec.extracts = vec![Extraction::track(VIDEO, "baked.ivf")];
    assert_valid_where_offered(&spec, &plan_context(&probe));
    let graph = compiled(&spec, &probe);
    let expected = [
        "bake (ffmpeg)",
        "remux (remuxkit)",
        "convert (dolby_vision)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    assert_eq!(graph[order[2]].writes, paths(&["baked.ivf"]));
    let Step::Carry(carry) = &graph[order[2]].step else {
        panic!("a carry");
    };
    assert_eq!(carry.output_format, StreamFormat::Ivf);
    assert_eq!(carry.gpu_stream_patch, Some(baked_patch(&probe)));
    insta::assert_snapshot!("baked-into-av1-on-qsv-extracted", render(&graph));

    // kept as well, the mux's carry writes the values into the kept track,
    // and the track's tap writes the IVF file
    let mut spec = baking_on_qsv_av1(&probe, DvTarget::Profile81);
    spec.extracts = vec![Extraction::track(VIDEO, "baked.ivf")];
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);
    let carry = the_baking(&graph).carry.as_ref().expect("a carry");
    assert_eq!(carry.gpu_stream_patch, Some(baked_patch(&probe)));
    let tap = the_mux(&graph).tracks[0].tap.as_deref();
    assert_eq!(tap, Some(Path::new("baked.ivf")));
    insta::assert_snapshot!("baked-into-av1-on-qsv-kept-and-extracted", render(&graph));
}

/// The mux writes the static values of the bake into the frames of a GPU's
/// AV1 bake that carries nothing. Beside a track the muxer does not take,
/// a pass of their own writes them
#[test]
fn a_bake_into_av1_on_a_gpu_that_carries_nothing_gets_its_static_values_from_the_mux() {
    let probe = rated_film();
    let spec = baking_on_qsv_av1(&probe, DvTarget::Removed);
    assert_valid_where_offered(&spec, &plan_context(&probe));
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "encode (remuxkit)"]);
    let baking = the_baking(&graph);
    let patched = (&baking.carry, baking.gpu_stream_patch);
    assert_eq!(patched, (&None, Some(baked_patch(&probe))));
    insta::assert_snapshot!("baked-into-av1-on-qsv-alone", render(&graph));

    let unnumbered = beside_an_unnumbered_track(&probe);
    let graph = compiled(
        &baking_on_qsv_av1(&unnumbered, DvTarget::Removed),
        &unnumbered,
    );
    let expected = [
        "bake (ffmpeg)",
        "remux (mkvmerge)",
        "write hdr10 (remuxkit)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();

    // the pass reads the bake through mkvmerge's Matroska file, and writes
    // IVF in the track's frame rate. mkvmerge muxes it at the frames' times
    let Step::PatchGpuStream(pass) = &graph[order[2]].step else {
        panic!("the pass of the patch");
    };
    let muxed = PathBuf::from("out.mkv.remuxkit-tmp.1.mkv");
    assert_eq!(pass.encoded, (muxed, 1));
    assert_eq!(pass.codec, VideoCodec::Av1);
    assert_eq!(pass.frame_rate, Some((24000, 1001)));
    assert_eq!(pass.patch, baked_patch(&probe));
    let (written, times) = ("out.mkv.remuxkit-tmp.2.ivf", "out.mkv.remuxkit-tmp.2.txt");
    assert_eq!(graph[order[2]].writes, paths(&[written, times]));
    assert_eq!(graph[order[3]].reads, paths(&["in.mkv", written, times]));

    // extracted alone, the pass writes the extraction. remuxkit's muxer
    // writes the bake's stream into the Matroska file the pass reads
    let mut spec = baking_on_qsv_av1(&probe, DvTarget::Removed);
    spec.destination = Destination::Untouched;
    spec.extracts = vec![Extraction::track(VIDEO, "baked.ivf")];
    let graph = compiled(&spec, &probe);
    let expected = [
        "bake (ffmpeg)",
        "remux (remuxkit)",
        "write hdr10 (remuxkit)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    assert_eq!(graph[order[2]].writes, paths(&["baked.ivf"]));
    insta::assert_snapshot!("baked-into-av1-on-qsv-alone-extracted", render(&graph));
}

#[test]
fn a_bake_into_av1_on_a_gpu_is_verified_by_the_static_values_in_its_stream() {
    let probe = film();
    let spec = baking_on_qsv_av1(&probe, DvTarget::Profile81);
    let written = |in_band: Hdr10Info| {
        let mut baked = baked_film();
        edit_video(&mut baked, |video| {
            video.common.codec = "av1".to_owned();
            video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
            video.dovi.as_mut().unwrap().profile = 10;
            video.av1_in_band = Some(Av1InBand {
                chroma_sample_position: 0,
                hdr10: in_band,
                dynamic_metadata_in_av1c: false,
            });
        });
        baked
    };
    let baked_values = baked_film().video(0).unwrap().hdr10.unwrap();
    assert_eq!(
        verified(&spec, &probe, &written(baked_values)),
        Vec::<String>::new()
    );

    // a stream the pass did not write lacks them
    let bare = verified(&spec, &probe, &written(Hdr10Info::default()));
    let lost = [
        "track 0 mastering display in the stream: expected R(0.68, 0.32) G(0.265, 0.69) \
         B(0.15, 0.06) WP(0.3127, 0.329) 0.005 to 4000 nits, got (none)",
        "track 0 light level in the stream: expected MaxCLL 5183, MaxFALL 1180, got (none)",
    ];
    assert_eq!(bare, lost);
}
