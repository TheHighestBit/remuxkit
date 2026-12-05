use std::path::{Path, PathBuf};

use super::bake::baked_hdr10;
use super::graph::{self, Graph};
use super::mux::planned_uids;
use super::tests::{paths, render};
use super::{Step, compile, remux};
use crate::dovi::StreamFormat;
use crate::fel::bake::Bake;
use crate::gpu_stream::GpuStreamPatch;
use crate::mux::{BakedStream, Baking, Mux, Source};
use crate::probe::{
    Av1InBand, BitstreamInfo, ColorInfo, DoviInfo, DvProfile, Hdr10Info, HdrFormat, Level6,
    MediaInfo, Rational, Track, TrackHeader, VideoTrack,
};
use crate::spec::{
    Destination, DolbyVision, DvTarget, Edit, Extraction, FelUse, Hdr10Plus, Intents, PeakSource,
    RemuxSpec, RpuSource, SpecError, TrackRef, TrackTransform, VideoCodec, VideoIntents,
};
use crate::static_hdr10::StaticHdr10;
use crate::static_hdr10::tests::P3_D65;
use crate::testing::{
    audio, brighter_fel, matroska_info, nvenc_encode, plan_context, svt_av1_encode, x265_encode,
};

pub(super) const VIDEO: TrackRef = TrackRef::input(0);

/// The steps of a job that bakes the film's video and carries its
/// metadata, in the order they run. The mux reads the bake's stream and
/// carries the metadata into it
pub(super) const BAKED_AND_CARRIED: [&str; 2] =
    ["bake (ffmpeg)", "encode (remuxkit, dolby_vision)"];

/// The steps of a job that keeps the film's baked video beside a track the
/// muxer does not take, in the order they run. mkvmerge muxes the bake's
/// stream for the carry, and writes the output
pub(super) const BAKED_AND_CARRIED_BY_MKVMERGE: [&str; 4] = [
    "bake (ffmpeg)",
    "remux (mkvmerge)",
    "convert (dolby_vision)",
    "remux (mkvmerge)",
];

/// The mux among the steps of `graph`
pub(super) fn the_mux(graph: &Graph) -> &Mux {
    let mut order = graph.order().unwrap().into_iter();
    let mux = order.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux),
        _ => None,
    });

    mux.unwrap_or_else(|| panic!("a mux among {:?}", steps(graph)))
}

/// The one bake whose stream the mux of `graph` reads
pub(super) fn the_baking(graph: &Graph) -> &Baking {
    let bakings: Vec<&Baking> = the_mux(graph).bakings().collect();
    let [baking] = bakings[..] else {
        panic!("one bake read by the mux, got {}", bakings.len());
    };

    baking
}

/// The bake among the steps of `graph`
pub(super) fn the_bake(graph: &Graph) -> &Bake {
    let mut order = graph.order().unwrap().into_iter();
    let bake = order.find_map(|ix| match &graph[ix].step {
        Step::Bake(bake) => Some(bake),
        _ => None,
    });

    bake.unwrap_or_else(|| panic!("a bake among {:?}", steps(graph)))
}

/// The film of `film` with its audio track's entry left without a number,
/// which keeps a job that keeps it from the muxer
pub(super) fn beside_an_unnumbered_track(film: &MediaInfo) -> MediaInfo {
    let mut unnumbered = film.clone();
    unnumbered.tracks[1].common_mut().unwrap().number = None;

    unnumbered
}

/// A Matroska film of 1000 frames: `testing::brighter_fel` as a 3840 by
/// 2160 PQ picture with P3 primaries, and an audio track. Its video's
/// header declares the frame rate, the colour and the base layer's HDR10
/// metadata
pub(super) fn film() -> MediaInfo {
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

pub(super) fn edit_video(file: &mut MediaInfo, edit: impl FnOnce(&mut VideoTrack)) {
    let Track::Video(video) = &mut file.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    edit(video);
}

pub(super) fn edit_video_intents(spec: &mut RemuxSpec, edit: impl FnOnce(&mut VideoIntents)) {
    let Intents::Video(set) = &mut spec.transforms[0].intents else {
        unreachable!("the video's intents");
    };
    edit(set);
}

/// The film kept whole in `out.mkv`. Its video is encoded with x265, which
/// bakes its FEL by default. Its Dolby Vision is written as `target` and
/// its HDR10+ as `hdr10plus` says
pub(super) fn baking(
    probe: &MediaInfo,
    target: DvTarget,
    hdr10plus: Option<Hdr10Plus>,
) -> RemuxSpec {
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

pub(super) fn compiled(spec: &RemuxSpec, probe: &MediaInfo) -> Graph {
    compile(spec, &plan_context(probe), graph::anchor(spec))
}

/// The title and the engine of each step, in the order they run
pub(super) fn steps(graph: &Graph) -> Vec<String> {
    let order = graph.order().unwrap();
    let steps = order.iter().map(|&node| &graph[node].step);

    steps.map(crate::ops::graph::step_label).collect()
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

/// The mux reads the bake's stream with the file of its times, which the
/// bake writes to the nanosecond. It carries the track's metadata into the
/// baked frames as into an encode's. Beside a track the muxer does not
/// take, mkvmerge muxes the bake's stream at times on grids of frames, the
/// carry reads that, and mkvmerge writes the output
#[test]
fn a_baked_track_is_muxed_with_its_times_and_carried_like_an_encode() {
    let probe = film();
    let graph = compiled(&baking(&probe, DvTarget::Profile81, None), &probe);
    let steps_of_the_mux = steps(&graph);
    assert_eq!(
        steps_of_the_mux, BAKED_AND_CARRIED,
        "no ffmpeg encodes the track"
    );
    let order = graph.order().unwrap();
    let [bake, mux] = [0, 1].map(|at| &graph[order[at]]);

    let (baked, baked_times) = ("out.mkv.remuxkit-tmp.0.hevc", "out.mkv.remuxkit-tmp.0.txt");
    assert_eq!(bake.reads, paths(&["in.mkv"]));
    assert_eq!(bake.writes, paths(&[baked, baked_times]));
    assert_eq!(mux.reads, paths(&["in.mkv", baked, baked_times]));
    assert_eq!(mux.writes, paths(&["out.mkv"]));

    let bake = the_bake(&graph);
    assert_eq!((bake.track, bake.size), (Some(1), (3840, 2160)));
    assert_eq!(bake.frame_duration, None, "times to the nanosecond");
    assert_eq!(bake.hdr10plus_measurement, None);
    let read_by_the_mux = the_baking(&graph);
    let BakedStream::Hevc(stream) = &read_by_the_mux.stream else {
        panic!("a bare HEVC stream");
    };
    assert_eq!(stream.path, PathBuf::from(baked));
    assert_eq!(stream.times, Some(PathBuf::from(baked_times)));
    let carry = read_by_the_mux.carry.as_ref().expect("a carry");
    assert_eq!(
        (carry.source.as_path(), carry.track),
        (Path::new("in.mkv"), 1)
    );
    assert_eq!(carry.encoded, None, "the mux reads the bake's stream");
    assert!(carry.baked);
    insta::assert_snapshot!("baked", render(&graph));

    let unnumbered = beside_an_unnumbered_track(&probe);
    let graph = compiled(&baking(&unnumbered, DvTarget::Profile81, None), &unnumbered);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED_BY_MKVMERGE);
    let order = graph.order().unwrap();
    let [bake, mux, carry, output_remux] = [0, 1, 2, 3].map(|at| &graph[order[at]]);
    let muxed = "out.mkv.remuxkit-tmp.1.mkv";
    let (stream, times) = ("out.mkv.remuxkit-tmp.2.hevc", "out.mkv.remuxkit-tmp.2.txt");
    assert_eq!(bake.writes, paths(&[baked, baked_times]));
    assert_eq!(mux.reads, paths(&[baked, baked_times]));
    assert_eq!(mux.writes, paths(&[muxed]));
    assert_eq!(carry.reads, paths(&["in.mkv", muxed]));
    assert_eq!(carry.writes, paths(&[stream, times]));
    assert_eq!(output_remux.reads, paths(&["in.mkv", stream, times]));

    assert_eq!(the_bake(&graph).frame_duration, Some(41_708_333));
    let Step::Carry(carry) = &carry.step else {
        panic!("a carry");
    };
    assert_eq!(carry.encoded, Some((PathBuf::from(muxed), 1)));
    assert_eq!(carry.file_start, 0, "the bake's times are the source's");
    assert!(carry.baked);
    insta::assert_snapshot!("baked-by-mkvmerge", render(&graph));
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
    assert!(graph[order[0]].writes.contains(&json));
    let measured = the_bake(&graph).hdr10plus_measurement.as_ref().unwrap();
    assert_eq!(
        (&measured.files.json, &measured.files.level1),
        (&json, &None)
    );
    // the mux reads the JSON once the bake has written it
    assert!(graph[order[1]].reads.contains(&json));
    let carry = the_baking(&graph).carry.as_ref().expect("a carry");
    assert_eq!(carry.hdr10plus_in, Some(json));
}

#[test]
fn a_bake_that_carries_nothing_is_the_tracks_stream() {
    let probe = film();
    let graph = compiled(&baking(&probe, DvTarget::Removed, None), &probe);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "remux (remuxkit)"]);
    let order = graph.order().unwrap();

    let (baked, baked_times) = ("out.mkv.remuxkit-tmp.0.hevc", "out.mkv.remuxkit-tmp.0.txt");
    assert_eq!(graph[order[0]].writes, paths(&[baked, baked_times]));
    assert_eq!(
        graph[order[1]].reads,
        paths(&["in.mkv", baked, baked_times])
    );
    let baking = the_baking(&graph);
    assert_eq!((&baking.carry, baking.gpu_stream_patch), (&None, None));
    insta::assert_snapshot!("baked-alone", render(&graph));
}

/// `baking`, with the video encoded on NVENC
fn baking_on_nvenc(probe: &MediaInfo, target: DvTarget) -> RemuxSpec {
    let mut spec = baking(probe, target, None);
    edit_video_intents(&mut spec, |set| set.encode = Some(nvenc_encode()));

    spec
}

/// The static HDR10 values of the film's video once it is baked
pub(super) fn baked_static_hdr10(probe: &MediaInfo) -> StaticHdr10 {
    StaticHdr10::from(baked_hdr10(probe.video(0).unwrap(), None))
}

/// The mux writes the static values of the bake into the frames of a GPU's
/// bake that carries nothing. mkvmerge's route writes them in a pass of
/// their own
#[test]
fn a_gpu_bake_that_carries_nothing_gets_its_static_values_from_the_mux() {
    let probe = film();
    let graph = compiled(&baking_on_nvenc(&probe, DvTarget::Removed), &probe);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "encode (remuxkit)"]);

    let bake = the_bake(&graph);
    assert_eq!(bake.encoder, nvenc_encode().codec_encoder());
    // NVENC's siting and colour go through hevc_metadata
    let patch = GpuStreamPatch {
        static_hdr10: Some(baked_static_hdr10(&probe)),
        sps_colour: None,
    };
    let baking = the_baking(&graph);
    assert_eq!(
        (&baking.carry, baking.gpu_stream_patch),
        (&None, Some(patch))
    );
    insta::assert_snapshot!("baked-on-gpu-alone", render(&graph));

    let unnumbered = beside_an_unnumbered_track(&probe);
    let graph = compiled(
        &baking_on_nvenc(&unnumbered, DvTarget::Removed),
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
    let Step::PatchGpuStream(pass) = &graph[order[2]].step else {
        panic!("the pass of the patch");
    };
    let muxed = PathBuf::from("out.mkv.remuxkit-tmp.1.mkv");
    assert_eq!(pass.encoded, (muxed, 1));
    assert_eq!(pass.patch, patch);
}

#[test]
fn a_gpu_bakes_carry_writes_the_static_values_of_the_bake() {
    let probe = film();
    let graph = compiled(&baking_on_nvenc(&probe, DvTarget::Profile81), &probe);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);

    let carry = the_baking(&graph).carry.as_ref().expect("a carry");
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
    assert_eq!(steps[0], "encode (remuxkit, dolby_vision, ffmpeg)");
    assert!(!steps.contains(&"bake (ffmpeg)".to_owned()));
}

/// `baking`, with the video encoded with SVT-AV1, which bakes its FEL by
/// default too
fn baking_into_av1(probe: &MediaInfo, target: DvTarget) -> RemuxSpec {
    let mut spec = baking(probe, target, None);
    edit_video_intents(&mut spec, |set| set.encode = Some(svt_av1_encode()));

    spec
}

/// `film` with its frame rate, which an extracted AV1 file counts its
/// frames' times in
pub(super) fn rated_film() -> MediaInfo {
    let mut film = film();
    edit_video(&mut film, |video| {
        video.frame_rate = Some(Rational {
            num: 24000,
            den: 1001,
        });
    });

    film
}

/// The bake into AV1 writes IVF, which the mux reads at the bake's times
/// and carries into, with a record of 10.1. Beside a track the muxer does
/// not take, the carry writes a Matroska copy of mkvmerge's mux of the IVF
#[test]
fn a_bake_into_av1_writes_ivf_which_the_mux_carries_into_with_a_10_1_record() {
    let probe = film();
    let spec = baking_into_av1(&probe, DvTarget::Profile81);
    assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);
    let order = graph.order().unwrap();
    let [bake, mux] = [0, 1].map(|at| &graph[order[at]]);

    let (baked, baked_times) = ("out.mkv.remuxkit-tmp.0.ivf", "out.mkv.remuxkit-tmp.0.txt");
    assert_eq!(bake.writes, paths(&[baked, baked_times]));
    assert_eq!(mux.reads, paths(&["in.mkv", baked, baked_times]));
    let ivf = the_bake(&graph).ivf.clone().expect("an IVF file");
    assert_eq!((ivf.path, ivf.is_extraction), (PathBuf::from(baked), false));

    let baking = the_baking(&graph);
    let BakedStream::Av1(stream) = &baking.stream else {
        panic!("an IVF file");
    };
    assert_eq!(stream.path, PathBuf::from(baked));
    assert_eq!(stream.times, Some(PathBuf::from(baked_times)));
    let carry = baking.carry.as_ref().expect("a carry");
    assert_eq!(carry.codec, VideoCodec::Av1);
    assert!(carry.baked);
    // 10.1 at level 6: the baked RPUs are 8.1, on a PQ picture
    let [record] = &carry.mappings[..] else {
        panic!("one mapping");
    };
    assert_eq!(record.extra_data[..5], [0x01, 0x00, 0x14, 0x35, 0x10]);
    insta::assert_snapshot!("baked-into-av1", render(&graph));

    let unnumbered = beside_an_unnumbered_track(&probe);
    let graph = compiled(
        &baking_into_av1(&unnumbered, DvTarget::Profile81),
        &unnumbered,
    );
    assert_eq!(steps(&graph), BAKED_AND_CARRIED_BY_MKVMERGE);
    let order = graph.order().unwrap();
    let [mux, carry, output_remux] = [1, 2, 3].map(|at| &graph[order[at]]);
    let muxed = "out.mkv.remuxkit-tmp.1.mkv";
    let (copy, times) = ("out.mkv.remuxkit-tmp.2.mkv", "out.mkv.remuxkit-tmp.2.txt");
    assert_eq!(mux.reads, paths(&[baked, baked_times]));
    assert_eq!(carry.reads, paths(&["in.mkv", muxed]));
    assert_eq!(carry.writes, paths(&[copy, times]));
    assert_eq!(output_remux.reads, paths(&["in.mkv", copy, times]));
    let Step::Carry(carry) = &carry.step else {
        panic!("a carry");
    };
    assert_eq!(carry.output_format, StreamFormat::Matroska);
    assert_eq!(carry.encoded, Some((PathBuf::from(muxed), 1)));
}

#[test]
fn an_extracted_bake_into_av1_is_written_as_ivf_by_its_carry() {
    let probe = rated_film();
    let mut spec = baking_into_av1(&probe, DvTarget::Profile81);
    spec.destination = Destination::Untouched;
    spec.extracts = vec![Extraction::track(VIDEO, "baked.ivf")];
    assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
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
    assert_eq!(carry.timestamps, None, "only mkvmerge reads the times");
    insta::assert_snapshot!("baked-into-av1-extracted", render(&graph));

    // kept as well, the tap of the kept track writes the IVF file from the
    // carried frames, in the frame rate the track declares
    let mut spec = baking_into_av1(&probe, DvTarget::Profile81);
    spec.extracts = vec![Extraction::track(VIDEO, "baked.ivf")];
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);
    let order = graph.order().unwrap();
    assert_eq!(graph[order[1]].writes, paths(&["out.mkv", "baked.ivf"]));
    let ivf = the_bake(&graph).ivf.clone().expect("an IVF file");
    assert_eq!(ivf.path, PathBuf::from("out.mkv.remuxkit-tmp.0.ivf"));
    let mux = the_mux(&graph);
    assert_eq!(mux.tracks[0].tap, Some(PathBuf::from("baked.ivf")));
    assert_eq!(the_baking(&graph).ivf_rate, Some((24000, 1001)));
}

/// The muxer's step of `graph` that writes `output`
fn mux_writing<'g>(graph: &'g Graph, output: &str) -> &'g Mux {
    let mut order = graph.order().unwrap().into_iter();
    let mux = order.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) if mux.output == Path::new(output) => Some(mux),
        _ => None,
    });

    mux.unwrap_or_else(|| panic!("a mux of {output} among {:?}", steps(graph)))
}

/// A bake that the output does not keep, whose frames a carry changes, is
/// muxed into a scratch Matroska file by remuxkit's muxer. The bake writes
/// its frames' times to the nanosecond. The mux reads the bake's stream
/// with that times file as its one source, and writes the stream's track
/// alone. The carry reads that track, numbered 1, where the bake's times
/// are the source's own. No mkvmerge runs
#[test]
fn a_bake_the_output_does_not_keep_is_muxed_into_scratch_by_remuxkit() {
    let probe = film();
    let mut spec = baking(&probe, DvTarget::Profile81, None);
    spec.destination = Destination::Untouched;
    spec.extracts = vec![Extraction::track(VIDEO, "baked.hevc")];
    let graph = compiled(&spec, &probe);
    let expected = [
        "bake (ffmpeg)",
        "remux (remuxkit)",
        "convert (dolby_vision)",
    ];
    assert_eq!(steps(&graph), expected);
    assert_eq!(
        the_bake(&graph).frame_duration,
        None,
        "times to the nanosecond"
    );

    let order = graph.order().unwrap();
    let [bake, mux, carry] = [0, 1, 2].map(|at| &graph[order[at]]);
    let (stream, times) = (
        "baked.hevc.remuxkit-tmp.0.hevc",
        "baked.hevc.remuxkit-tmp.0.txt",
    );
    let muxed = "baked.hevc.remuxkit-tmp.1.mkv";
    assert_eq!(bake.writes, paths(&[stream, times]));
    assert_eq!(mux.reads, paths(&[stream, times]));
    assert_eq!(mux.writes, paths(&[muxed]));
    assert_eq!(carry.reads, paths(&["in.mkv", muxed]));
    assert_eq!(carry.writes, paths(&["baked.hevc"]));

    let scratch = mux_writing(&graph, muxed);
    let [Source::BareHevc(read)] = &scratch.sources[..] else {
        panic!("the bake's stream alone: {:?}", scratch.sources);
    };
    assert_eq!(read.path, PathBuf::from(stream));
    assert_eq!(read.times, Some(PathBuf::from(times)));
    assert!(
        read.dolby_vision_records.is_empty(),
        "the bake writes no RPU"
    );
    let [track] = &scratch.tracks[..] else {
        panic!("one track");
    };
    let read_as = (track.source, track.number, &track.tap, &track.conversion);
    assert_eq!(read_as, (0, 0, &None, &None));
    assert!(!scratch.webm);
    let Step::Carry(carry) = &carry.step else {
        panic!("a carry");
    };
    assert_eq!(carry.encoded, Some((PathBuf::from(muxed), 1)));
    assert_eq!(carry.file_start, 0);
    assert!(carry.baked);
}

/// The muxer reads the IVF file of a bake into AV1 at the bake's times, and
/// at the frame rate the track declares. It writes the scratch file of a
/// bake only extracted beside a remux, ahead of the mux of the output. The
/// UIDs that verify expects are those of the output's mux. A job in place
/// expects none of the scratch file's
#[test]
fn the_scratch_file_of_a_bake_is_no_output_of_the_job() {
    let mut probe = rated_film();
    probe.tracks[1].common_mut().unwrap().uid = None;
    let mut spec = baking_into_av1(&probe, DvTarget::Profile81);
    spec.select_tracks(&[TrackRef::input(1)]).unwrap();
    spec.extracts = vec![Extraction::track(VIDEO, "baked.ivf")];
    let graph = compiled(&spec, &probe);
    let expected = [
        "bake (ffmpeg)",
        "remux (remuxkit)",
        "convert (dolby_vision)",
        "remux (remuxkit)",
    ];
    assert_eq!(steps(&graph), expected);
    let (stream, times) = ("out.mkv.remuxkit-tmp.0.ivf", "out.mkv.remuxkit-tmp.0.txt");
    let scratch = mux_writing(&graph, "out.mkv.remuxkit-tmp.1.mkv");
    let [Source::Ivf(read)] = &scratch.sources[..] else {
        panic!("the bake's IVF file alone: {:?}", scratch.sources);
    };
    assert_eq!(read.path, PathBuf::from(stream));
    assert_eq!(read.times, Some(PathBuf::from(times)));
    assert_eq!(read.frame_rate, Some((24000, 1001)));
    assert!(read.mappings.is_empty());

    let order = graph.order().unwrap();
    let steps_run = order.iter().map(|&ix| &graph[ix].step);
    let drawn = mux_writing(&graph, "out.mkv").tracks[0].uid;
    assert_eq!(planned_uids(steps_run, Path::new("out.mkv")), [(0, drawn)]);

    let mut spec = baking_into_av1(&probe, DvTarget::Profile81);
    spec.destination = Destination::InPlace;
    spec.title = Edit::Set("Film".to_owned());
    spec.extracts = vec![Extraction::track(VIDEO, "baked.ivf")];
    let graph = compiled(&spec, &probe);
    let expected = [
        "bake (ffmpeg)",
        "remux (remuxkit)",
        "convert (dolby_vision)",
        "edit (remuxkit)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let steps = order.iter().map(|&ix| &graph[ix].step);
    assert_eq!(planned_uids(steps, Path::new("in.mkv")), []);
}

#[test]
fn a_bake_into_av1_that_carries_nothing_is_the_tracks_ivf() {
    let probe = rated_film();
    let graph = compiled(&baking_into_av1(&probe, DvTarget::Removed), &probe);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "remux (remuxkit)"]);
    let order = graph.order().unwrap();

    // the mux reads the IVF file at the bake's times. SVT-AV1 writes no
    // dynamic metadata into it
    let (baked, baked_times) = ("out.mkv.remuxkit-tmp.0.ivf", "out.mkv.remuxkit-tmp.0.txt");
    assert_eq!(graph[order[0]].writes, paths(&[baked, baked_times]));
    assert_eq!(
        graph[order[1]].reads,
        paths(&["in.mkv", baked, baked_times])
    );
    insta::assert_snapshot!("baked-into-av1-alone", render(&graph));

    // extracted alone, the bake writes the extraction
    let mut spec = baking_into_av1(&probe, DvTarget::Removed);
    spec.destination = Destination::Untouched;
    spec.extracts = vec![Extraction::track(VIDEO, "baked.ivf")];
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), ["bake (ffmpeg)"]);
    let order = graph.order().unwrap();
    let times = "baked.ivf.remuxkit-tmp.0.txt";
    assert_eq!(graph[order[0]].writes, paths(&["baked.ivf", times]));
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

    // the mux is given the written L6 for the header
    let static_hdr10 = the_baking(&graph).static_hdr10;
    assert_eq!(
        (static_hdr10.max_cll, static_hdr10.max_fall),
        (Some(1900), Some(600))
    );
    assert_eq!(static_hdr10.max_luminance, Some(2000.0));
}

/// `film` as its bake writes it: profile 8.1 with one layer and an
/// unmapped RPU, its HDR10 metadata the L6 of its FEL. The output keeps its
/// track's UID
pub(super) fn baked_film() -> MediaInfo {
    let mut baked = film();
    let hdr10_of_l6 = Hdr10Info {
        max_cll: Some(5183),
        max_fall: Some(1180),
        min_luminance: Some(0.005),
        max_luminance: Some(4000.0),
        mastering_primaries: Some(P3_D65),
    };
    edit_video(&mut baked, |video| {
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
pub(super) fn verified(spec: &RemuxSpec, probe: &MediaInfo, output: &MediaInfo) -> Vec<String> {
    let divergences = remux::verify(spec, &plan_context(probe), output, &[]);

    divergences.iter().map(ToString::to_string).collect()
}

#[test]
fn a_baked_track_is_described_and_verified_by_the_l6_of_its_fel() {
    let probe = film();
    let spec = baking(&probe, DvTarget::Profile81, None);

    // the mux is given the L6 values for the header
    let graph = compiled(&spec, &probe);
    let static_hdr10 = the_baking(&graph).static_hdr10;
    assert_eq!(
        (static_hdr10.max_cll, static_hdr10.max_luminance),
        (Some(5183), Some(4000.0))
    );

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

#[test]
fn a_bake_into_av1_writes_an_l6_floor_of_0_as_a_floor_of_0_nits() {
    // the FEL's L6 has a floor of 0, and the track has no floor
    let mut probe = film();
    edit_video(&mut probe, |video| {
        video.hdr10.as_mut().unwrap().min_luminance = None;
        video.header.as_mut().unwrap().min_luminance = None;
        let level6 = video.rpu.as_mut().unwrap().level6.as_mut().unwrap();
        level6.min_display_mastering_luminance = 0;
    });
    let spec = baking_into_av1(&probe, DvTarget::Profile81);

    let graph = compiled(&spec, &probe);
    let order = graph.order().unwrap();
    let Step::Bake(bake) = &graph[order[0]].step else {
        panic!("a bake");
    };
    let args: Vec<_> = (bake.encode_args.iter())
        .map(|arg| arg.to_string_lossy())
        .collect();
    let display = args.iter().find(|arg| arg.contains("mastering-display="));
    let display = display.expect("the bake's SVT-AV1 parameters");
    assert!(display.contains("L(4000,0):"), "{display}");

    // the stream holds a floor of 0, which verify expects. Without a
    // display, the stream lacks it
    let written = |floor: Option<f64>| {
        let mut baked = baked_film();
        edit_video(&mut baked, |video| {
            video.common.codec = "av1".to_owned();
            video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
            video.dovi.as_mut().unwrap().profile = 10;
            let hdr10 = Hdr10Info {
                min_luminance: floor,
                max_luminance: floor.map(|_| 4000.0),
                ..video.hdr10.unwrap()
            };
            video.hdr10 = Some(hdr10);
            video.bitstream.as_mut().unwrap().hdr10 = Some(hdr10);
            video.header.as_mut().unwrap().min_luminance = None;
            video.av1_in_band = Some(Av1InBand {
                chroma_sample_position: 0,
                hdr10,
                dynamic_metadata_in_av1c: false,
            });
        });
        baked
    };
    assert_eq!(
        verified(&spec, &probe, &written(Some(0.0))),
        Vec::<String>::new()
    );
    let bare = verified(&spec, &probe, &written(None));
    let in_the_stream = "track 0 mastering display in the stream: expected R(0.68, 0.32) \
                         G(0.265, 0.69) B(0.15, 0.06) WP(0.3127, 0.329) 0 to 4000 nits, got (none)";
    assert!(bare.iter().any(|line| line == in_the_stream), "{bare:?}");
}
