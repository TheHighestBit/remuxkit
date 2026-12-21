//! The plans of jobs that bake a track. The mux reads the stream of a kept
//! bake as a source of its own, in a job it writes. A bake beside a track
//! or an encode the muxer does not take is refused by that track. The
//! muxer writes the stream of a bake that the output does not keep into
//! scratch, for the pass that changes the bake's frames

use std::fs;
use std::path::{Path, PathBuf};
use std::slice::from_ref;

use muxkit::Language;

use super::bake_tests::{
    BAKED_AND_CARRIED, baked_film, baking, beside_an_unnumbered_track, compiled, edit_video,
    edit_video_intents, film, rated_film, steps, the_bake, the_baking, the_mux,
};
use super::graph::Graph;
use super::mp4_bake_tests::{baking_mp4, film_in_mp4};
use super::mp4_carry_tests::PRIMING_NANOS;
use super::remux::{record_by_remuxkit, verify};
use super::tests::paths;
use super::{Step, mux};
use crate::fel::bake::BakedIvf;
use crate::mux::{BAKED_TRACK_NUMBER, BakedStream, Source};
use crate::plan::{PlanContext, StepKind};
use crate::probe::{FragmentedTrack, Hdr10Info, MediaInfo, Mp4Answer, Mp4Facts};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Destination, DolbyVision, DvTarget, Edit, Extraction,
    FelUse, Hdr10Plus, Intents, RemuxSpec, TrackRef, TrackSync, TrackTransform, VideoCodec,
    VideoEncode, VideoEncoder, VideoIntents, read_hdr_metadata_files,
};
use crate::static_hdr10::tests::P3_D65;
use crate::testing::{
    amf_encode, audio, dolby_vision_7, hdr10plus_frame, hdr10plus_json, info, matroska_info,
    nvenc_encode, plan_context, qsv_av1_encode, subtitle, svt_av1_encode, video,
};

const VIDEO: TrackRef = TrackRef::input(0);
const AUDIO: TrackRef = TrackRef::input(1);

/// The static HDR10 values of the film's video once it is baked: the L6 of
/// its FEL, a master from 0.005 to 4000 nits of MaxCLL 5183 and MaxFALL
/// 1180, with the track's primaries
const BAKED_VALUES: Hdr10Info = Hdr10Info {
    max_cll: Some(5183),
    max_fall: Some(1180),
    min_luminance: Some(0.005),
    max_luminance: Some(4000.0),
    mastering_primaries: Some(P3_D65),
};

/// `spec` with the encode of the video set to `encode`
fn encoded_with(mut spec: RemuxSpec, encode: &VideoEncode) -> RemuxSpec {
    edit_video_intents(&mut spec, |set| set.encode = Some(encode.clone()));
    spec
}

/// The encode of the audio track `track` to `codec` at `bitrate_kbps`
fn sound_encode(track: TrackRef, codec: AudioCodec, bitrate_kbps: Option<u32>) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            sync: None,
            encode: Some(AudioEncode {
                codec,
                bitrate_kbps,
                downmix: None,
            }),
        }),
    }
}

/// A bare ADTS file of one AAC track, which remuxkit's ADTS reader reads.
/// The muxer takes no encode of its track
fn adts_file() -> MediaInfo {
    let mut probe = info(vec![audio(0)]);
    probe.container.format = Some("aac".to_owned());
    probe.tracks[0].common_mut().unwrap().codec = "aac".to_owned();

    probe
}

/// `probe` as the probe gives a fragmented file: the reader's facts of
/// each track apart, under its track_ID
fn fragmented(probe: &MediaInfo) -> MediaInfo {
    let mut fragmented = probe.clone();
    fragmented.container.mp4_fragmented = true;
    for track in &mut fragmented.tracks {
        let common = track.common_mut().unwrap();
        let track_id = common.number.take().unwrap() as u32;
        let facts = common.mp4.take().unwrap();
        common.fragmented = Some(FragmentedTrack {
            track_id,
            codec_id: None,
            facts,
        });
    }

    fragmented
}

/// A job on the sources `probes` hold, the input's first
pub(super) fn context_of(probes: &[MediaInfo]) -> PlanContext {
    PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    }
}

/// What the plan of `spec` on `probes` is: each step's label in the order
/// they run, and the form of the times each bake writes. Or the errors that
/// refuse the job
fn route(spec: &RemuxSpec, probes: &[MediaInfo]) -> String {
    let context = PlanContext {
        files: read_hdr_metadata_files(spec),
        ..context_of(probes)
    };
    if let Err(errors) = spec.validate(&context) {
        let errors: Vec<String> = errors.iter().map(ToString::to_string).collect();
        return format!("refused: {}", errors.join("; "));
    }

    let graph = super::compile(spec, &context, super::graph::anchor(spec)).unwrap();
    let order = graph.order().unwrap();
    // a bake writes the times of its frames to the nanosecond
    let times = order.iter().filter_map(|&ix| match &graph[ix].step {
        Step::Bake(_) => Some("times to the nanosecond"),
        _ => None,
    });

    [steps(&graph).join(", ")]
        .into_iter()
        .chain(times.map(str::to_owned))
        .collect::<Vec<String>>()
        .join(" · ")
}

/// The route of each shape of a job that bakes the film's video. The mux
/// writes a job that keeps the bake: in HEVC or AV1, on the CPU or a GPU,
/// with a carry or without one, with HDR10+ measured or from a JSON, beside
/// sound encodes of a Matroska and of an ADTS file, a sync and a derived
/// track, kept and extracted, out of Matroska and MP4. The bake runs first
/// and writes the times of its frames to the nanosecond. A bake beside a
/// track or an encode that the muxer does not take is refused by that
/// track. The carry of a bake only extracted, beside a remux or in a job in
/// place reads the bake's stream out of a scratch file of remuxkit's muxer.
/// That bake writes its times to the nanosecond. A fragmented MP4, a bare
/// stream and a transport stream stay refused. A bake into AV1 on Quick
/// Sync takes the route of the CPU's AV1 on a platform where Quick Sync's
/// AV1 is offered. It is refused on every other platform
#[test]
fn the_route_of_each_shape_of_a_bake_job() {
    let film = film();
    let rated = rated_film();
    let primed = film_in_mp4(0, -PRIMING_NANOS);
    // HDR10+ for each of the film's 1000 frames
    let dir = tempfile::tempdir().unwrap();
    let json = dir.path().join("in.json");
    let frames: Vec<String> = (0..1000)
        .map(|frame| hdr10plus_frame(400 + frame % 100))
        .collect();
    fs::write(&json, hdr10plus_json(&frames)).unwrap();
    let extracting = |mut spec: RemuxSpec, extracts: Vec<Extraction>| {
        spec.extracts = extracts;
        spec
    };
    let with_derived_sound = {
        let mut spec = baking(&film, DvTarget::Profile81, None);
        let derived = AUDIO.nth_derived(1);
        spec.keep_derived(derived, from_ref(&film)).unwrap();
        let synced = sound_encode(AUDIO, AudioCodec::Flac, None);
        let sync = TrackSync {
            shift_ms: 250,
            stretch: None,
        };
        spec.transforms.push(TrackTransform {
            intents: synced.intents.with_sync(Some(sync)),
            ..synced
        });
        spec.transforms
            .push(sound_encode(derived, AudioCodec::Ac3, Some(640)));
        spec
    };
    let adts = adts_file();
    let beside_adts = {
        let mut spec = baking(&film, DvTarget::Profile81, None);
        spec.add_extra("extra.aac".into(), &adts).unwrap();
        spec.transforms
            .push(sound_encode(TrackRef::new(1, 0), AudioCodec::Flac, None));
        spec
    };
    let unnumbered = beside_an_unnumbered_track(&film);
    let beside_an_unnumbered_encode = {
        let mut spec = baking(&unnumbered, DvTarget::Profile81, None);
        spec.transforms
            .push(sound_encode(AUDIO, AudioCodec::Flac, None));
        spec
    };
    let only_extracted = {
        let mut spec = baking(&film, DvTarget::Profile81, None);
        spec.destination = Destination::Untouched;
        spec.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
        spec
    };
    let extracted_beside_a_remux = {
        let mut spec = baking(&film, DvTarget::Profile81, None);
        spec.select_tracks(&[AUDIO]).unwrap();
        spec.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
        spec
    };
    let in_place = {
        let mut spec = baking(&film, DvTarget::Profile81, None);
        spec.destination = Destination::InPlace;
        spec.title = Edit::Set("Film".to_owned());
        spec.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
        spec
    };
    let composed = |mut spec: RemuxSpec| {
        edit_video_intents(&mut spec, |set| {
            set.encode.as_mut().unwrap().fel = Some(FelUse::Composed);
        });
        spec
    };
    // the film's picture alone, in a file of `format`
    let of_container = |format: &str| {
        let mut probe = film.clone();
        probe.container.format = Some(format.to_owned());
        probe.tracks.truncate(1);
        probe
    };
    let (bare, transport_stream) = (of_container("hevc"), of_container("mpegts"));
    let fragmented_mp4 = fragmented(&primed);

    let one = |probe: &MediaInfo| vec![probe.clone()];
    let cases: Vec<(&str, RemuxSpec, Vec<MediaInfo>)> = vec![
        (
            "HEVC, no Dolby Vision",
            baking(&film, DvTarget::Removed, None),
            one(&film),
        ),
        (
            "HEVC at 8.1",
            baking(&film, DvTarget::Profile81, None),
            one(&film),
        ),
        (
            "HEVC at 8.1, its HDR10+ measured",
            baking(&film, DvTarget::Profile81, Some(Hdr10Plus::Measured)),
            one(&film),
        ),
        (
            "HEVC at 8.1, its HDR10+ from a JSON",
            baking(
                &film,
                DvTarget::Profile81,
                Some(Hdr10Plus::File(json.clone())),
            ),
            one(&film),
        ),
        (
            "HEVC on NVENC, no Dolby Vision",
            encoded_with(baking(&film, DvTarget::Removed, None), &nvenc_encode()),
            one(&film),
        ),
        (
            "HEVC on NVENC at 8.1",
            encoded_with(baking(&film, DvTarget::Profile81, None), &nvenc_encode()),
            one(&film),
        ),
        (
            "AV1, no Dolby Vision",
            encoded_with(baking(&film, DvTarget::Removed, None), &svt_av1_encode()),
            one(&film),
        ),
        (
            "AV1 at 10.1",
            encoded_with(baking(&film, DvTarget::Profile81, None), &svt_av1_encode()),
            one(&film),
        ),
        (
            "beside a sound encode, a sync and a derived track",
            with_derived_sound,
            one(&film),
        ),
        (
            "kept and extracted, no Dolby Vision",
            extracting(
                baking(&film, DvTarget::Removed, None),
                vec![Extraction::track(VIDEO, "out.hevc")],
            ),
            one(&film),
        ),
        (
            "kept and extracted at 8.1, with its RPUs and HDR10+",
            extracting(
                baking(&film, DvTarget::Profile81, Some(Hdr10Plus::Measured)),
                vec![
                    Extraction::track(VIDEO, "out.hevc"),
                    Extraction::rpu(VIDEO, "out.rpu.bin"),
                    Extraction::hdr10plus(VIDEO, "out.json"),
                ],
            ),
            one(&film),
        ),
        (
            "AV1 kept and extracted, no Dolby Vision",
            extracting(
                encoded_with(baking(&rated, DvTarget::Removed, None), &svt_av1_encode()),
                vec![Extraction::track(VIDEO, "out.ivf")],
            ),
            one(&rated),
        ),
        (
            "AV1 kept and extracted at 10.1",
            extracting(
                encoded_with(baking(&rated, DvTarget::Profile81, None), &svt_av1_encode()),
                vec![Extraction::track(VIDEO, "out.ivf")],
            ),
            one(&rated),
        ),
        (
            "MP4, no Dolby Vision",
            baking_mp4(&primed, DvTarget::Removed, None),
            one(&primed),
        ),
        (
            "MP4 at 8.1",
            baking_mp4(&primed, DvTarget::Profile81, None),
            one(&primed),
        ),
        (
            "beside a track the muxer does not take",
            baking(&unnumbered, DvTarget::Profile81, None),
            one(&unnumbered),
        ),
        (
            "beside an encode the muxer does not take",
            beside_an_unnumbered_encode,
            one(&unnumbered),
        ),
        (
            "beside an encode of an ADTS file's track",
            beside_adts,
            vec![film.clone(), adts],
        ),
        ("only extracted", only_extracted, one(&film)),
        (
            "only extracted, beside a remux",
            extracted_beside_a_remux,
            one(&film),
        ),
        ("in place", in_place, one(&film)),
        (
            "a fragmented MP4",
            composed(baking_mp4(&fragmented_mp4, DvTarget::Profile81, None)),
            one(&fragmented_mp4),
        ),
        (
            "a bare stream",
            composed(baking(&bare, DvTarget::Profile81, None)),
            one(&bare),
        ),
        (
            "a transport stream",
            composed(baking(&transport_stream, DvTarget::Profile81, None)),
            one(&transport_stream),
        ),
    ];

    let mut out = String::new();
    for (case, spec, probes) in cases {
        out.push_str(&format!("{case}: {}\n", route(&spec, &probes)));
    }
    insta::assert_snapshot!("bake-routes", out);

    // the snapshot is one text for every platform, so this case stays out
    let on_quick_sync = encoded_with(baking(&film, DvTarget::Profile81, None), &qsv_av1_encode());
    let expected = match VideoEncoder::Qsv.offers(VideoCodec::Av1) {
        true => "bake (ffmpeg), encode (remuxkit, dolby_vision) · times to the nanosecond",
        false => "refused: track 0 cannot be encoded: AV1 with Quick Sync is not supported here",
    };
    assert_eq!(route(&on_quick_sync, &one(&film)), expected);
}

/// A kept bake is a source of the mux of its own, after the files and the
/// encodes. The baked track is read from it as the stream's one track, and
/// keeps its track's UID. The bake reads the track by its number and writes
/// the times of its frames to the nanosecond. The mux reads the track for
/// the carry of its RPUs into the baked frames. The bake's static values
/// are the L6 of its FEL
#[test]
fn a_kept_bake_is_a_source_of_the_mux_after_the_files_and_the_encodes() {
    let probe = film();
    let mut spec = baking(&probe, DvTarget::Profile81, None);
    spec.transforms
        .push(sound_encode(AUDIO, AudioCodec::Flac, None));
    let graph = compiled(&spec, &probe);
    assert_eq!(
        steps(&graph),
        ["bake (ffmpeg)", "encode (remuxkit, dolby_vision, ffmpeg)"]
    );

    let mux = the_mux(&graph);
    let [
        Source::Matroska(input),
        Source::Encoded(encoding),
        Source::Baked(baked_source),
    ] = &mux.sources[..]
    else {
        panic!("the input, the encode and the bake: {:?}", mux.sources);
    };
    assert_eq!(input, Path::new("in.mkv"));
    assert_eq!((encoding.fed_source, encoding.fed_number), (0, 2));
    let placed: Vec<(&str, usize, u64, u64, Option<u64>)> = (mux.tracks.iter())
        .map(|track| {
            let label = track.label.as_str();
            (label, track.source, track.number, track.uid, track.named)
        })
        .collect();
    assert_eq!(
        placed,
        [
            ("0", 2, BAKED_TRACK_NUMBER, 101, Some(101)),
            ("1", 1, 1, 102, Some(102))
        ]
    );
    assert_eq!(mux.tracks[0].tap, None);

    let (stream, times) = ("out.mkv.remuxkit-tmp.0.hevc", "out.mkv.remuxkit-tmp.0.txt");
    let BakedStream::Hevc(baked) = &baked_source.stream else {
        panic!("a bare HEVC stream");
    };
    assert_eq!(baked.path, PathBuf::from(stream));
    assert_eq!(baked.times, Some(PathBuf::from(times)));
    assert!(
        baked.dolby_vision_records.is_empty(),
        "the bake writes no RPU"
    );
    assert_eq!(
        (
            baked_source.fed_source,
            baked_source.fed_number,
            baked_source.fed_path.as_path()
        ),
        (0, 1, Path::new("in.mkv"))
    );
    assert_eq!(baked_source.label, "video #0");
    assert_eq!(baked_source.static_hdr10, BAKED_VALUES);
    assert_eq!(
        (baked_source.gpu_stream_patch, baked_source.ivf_rate),
        (None, None)
    );
    let carry = baked_source.carry.as_ref().expect("a carry");
    assert!(carry.baked);
    assert_eq!(
        (carry.source.as_path(), carry.track),
        (Path::new("in.mkv"), 1)
    );
    let target = carry.dolby_vision.as_ref().map(|dv| dv.target);
    assert_eq!(target, Some(DvTarget::Profile81));
    assert_eq!((&carry.rpu_in, &carry.hdr10plus_in), (&None, &None));

    let bake = the_bake(&graph);
    assert_eq!(
        (bake.input.as_path(), bake.track),
        (Path::new("in.mkv"), Some(1))
    );
    assert_eq!(bake.timestamps, PathBuf::from(times));
    assert_eq!(bake.moved_nanos, 0);
    let order = graph.order().unwrap();
    assert_eq!(graph[order[1]].reads, paths(&["in.mkv", stream, times]));
}

/// A bake whose frames neither a carry nor a GPU's patch changes writes the
/// track's extraction itself, which the mux reads as the bake's stream. No
/// tap writes the file again. The bake gives the frames of an AV1
/// extraction the times of the source's frames, in the frame rate the
/// track declares
#[test]
fn a_bake_the_mux_does_not_change_writes_the_extraction_the_mux_reads() {
    let probe = film();
    let mut spec = baking(&probe, DvTarget::Removed, None);
    spec.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "remux (remuxkit)"]);
    let order = graph.order().unwrap();
    let [bake, mux] = [0, 1].map(|at| &graph[order[at]]);
    let times = "out.mkv.remuxkit-tmp.0.txt";
    assert_eq!(bake.writes, paths(&["out.hevc", times]));
    assert_eq!(mux.reads, paths(&["in.mkv", "out.hevc", times]));
    assert_eq!(mux.writes, paths(&["out.mkv"]));
    assert_eq!(the_mux(&graph).tracks[0].tap, None);
    assert_eq!(the_baking(&graph).stream.path(), Path::new("out.hevc"));

    let rated = rated_film();
    let mut spec = encoded_with(baking(&rated, DvTarget::Removed, None), &svt_av1_encode());
    spec.extracts = vec![Extraction::track(VIDEO, "out.ivf")];
    let graph = compiled(&spec, &rated);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "remux (remuxkit)"]);
    let ivf = BakedIvf {
        path: "out.ivf".into(),
        declared_rate: Some((24000, 1001)),
        is_extraction: true,
    };
    assert_eq!(the_bake(&graph).ivf, Some(ivf));
    let baking = the_baking(&graph);
    let BakedStream::Av1(read) = &baking.stream else {
        panic!("an IVF file");
    };
    assert_eq!(read.path, PathBuf::from("out.ivf"));
    assert_eq!(read.frame_rate, Some((24000, 1001)));
    assert_eq!(read.times, Some(PathBuf::from(times)));
    assert_eq!(
        (baking.ivf_rate, &the_mux(&graph).tracks[0].tap),
        (None, &None)
    );
}

/// The tap of a kept bake writes its extraction where a carry or a GPU's
/// patch changes the baked frames, as for an encoded picture. The bake then
/// writes its stream to scratch. The tap of an AV1 bake takes the frame
/// rate the track declares
#[test]
fn a_bake_the_mux_changes_is_extracted_by_the_tap_of_its_track() {
    let rated = rated_film();
    let mut spec = encoded_with(baking(&rated, DvTarget::Profile81, None), &svt_av1_encode());
    spec.extracts = vec![Extraction::track(VIDEO, "out.ivf")];
    let graph = compiled(&spec, &rated);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);
    let ivf = the_bake(&graph).ivf.clone().expect("an IVF file");
    let scratch = PathBuf::from("out.mkv.remuxkit-tmp.0.ivf");
    assert_eq!((&ivf.path, ivf.is_extraction), (&scratch, false));
    assert_eq!(the_baking(&graph).stream.path(), scratch);
    assert_eq!(the_baking(&graph).ivf_rate, Some((24000, 1001)));
    let tap = the_mux(&graph).tracks[0].tap.clone();
    assert_eq!(tap, Some(PathBuf::from("out.ivf")));
    let order = graph.order().unwrap();
    assert_eq!(graph[order[1]].writes, paths(&["out.mkv", "out.ivf"]));

    let probe = film();
    let mut spec = encoded_with(baking(&probe, DvTarget::Removed, None), &nvenc_encode());
    spec.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "encode (remuxkit)"]);
    let patched = the_baking(&graph);
    let scratch = PathBuf::from("out.mkv.remuxkit-tmp.0.hevc");
    assert_eq!(patched.stream.path(), scratch);
    assert!(patched.gpu_stream_patch.is_some());
    assert_eq!(patched.ivf_rate, None, "HEVC has no IVF file");
    let tap = the_mux(&graph).tracks[0].tap.clone();
    assert_eq!(tap, Some(PathBuf::from("out.hevc")));

    // a track without static values of its own gets the bake's, the L6 of
    // its FEL, from the patch
    let mut unvalued = film();
    edit_video(&mut unvalued, |video| {
        (video.hdr10, video.bitstream) = (None, None);
        let header = video.header.as_mut().unwrap();
        (header.max_content_light, header.max_frame_light) = (None, None);
        (header.min_luminance, header.max_luminance) = (None, None);
    });
    let mut spec = encoded_with(baking(&unvalued, DvTarget::Removed, None), &nvenc_encode());
    edit_video_intents(&mut spec, |set| {
        set.encode.as_mut().unwrap().fel = Some(FelUse::Composed);
    });
    spec.extracts = vec![Extraction::track(VIDEO, "out.hevc")];
    let graph = compiled(&spec, &unvalued);
    let patch = the_baking(&graph).gpu_stream_patch.expect("a patch");
    let values = patch.static_hdr10.and_then(|values| values.light_level);
    let light = values.map(|light| (light.max_cll, light.max_fall));
    assert_eq!(light, Some((5183, 1180)));
    let tap = the_mux(&graph).tracks[0].tap.clone();
    assert_eq!(tap, Some(PathBuf::from("out.hevc")));
}

/// The carry in the mux takes the HDR10+ the bake measured on the composed
/// picture, once the bake has written it. It writes the RPU and HDR10+
/// extractions of the baked track
#[test]
fn the_carry_in_the_mux_takes_the_bakes_measurement_and_writes_the_metadata_files() {
    let probe = film();
    let mut spec = baking(&probe, DvTarget::Profile81, Some(Hdr10Plus::Measured));
    spec.extracts = vec![
        Extraction::rpu(VIDEO, "out.rpu.bin"),
        Extraction::hdr10plus(VIDEO, "out.json"),
    ];
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);
    let json = PathBuf::from("out.mkv.remuxkit-tmp.0.json");
    let order = graph.order().unwrap();
    let [bake, mux] = [0, 1].map(|at| &graph[order[at]]);
    assert!(bake.writes.contains(&json));
    assert!(mux.reads.contains(&json));
    assert_eq!(mux.writes, paths(&["out.mkv", "out.rpu.bin", "out.json"]));

    let carry = the_baking(&graph).carry.as_ref().expect("a carry");
    assert_eq!(carry.hdr10plus_in, Some(json));
    let made = (carry.rpu_out.as_deref(), carry.hdr10plus_out.as_deref());
    assert_eq!(
        made,
        (Some(Path::new("out.rpu.bin")), Some(Path::new("out.json")))
    );
}

/// The film of `film_in_mp4` beside a QuickTime text track, which the
/// reader starts 100 ms before the video and the AAC. remuxkit's muxer
/// takes it
fn mp4_beside_early_text() -> MediaInfo {
    let mut probe = film_in_mp4(0, 0);
    edit_video(&mut probe, |video| {
        (video.common.start_secs, video.common.duration_secs) = (Some(0.0), Some(41.7));
        let facts = video.common.mp4.as_mut().unwrap();
        facts.end_nanos = Some(41_700_000_000);
    });
    let mut text = subtitle(2);
    let common = text.common_mut().unwrap();
    (common.number, common.uid) = (Some(3), None);
    common.codec_id = Some("S_TEXT/UTF8".to_owned());
    common.mp4 = Some(Mp4Facts {
        start_nanos: Some(-100_000_000),
        first_block_nanos: Some(-100_000_000),
        ..crate::testing::mp4_extraction_facts(Mp4Answer::Served)
    });
    probe.tracks.push(text);

    probe
}

/// The bake of an MP4 video is read by the mux by the track's track_ID. It
/// writes its frames at the move the mux gives the file's kept tracks,
/// which brings the earliest of them to 0. The AAC's priming starts it
/// first. A kept track of QuickTime text counts too. The baked track takes
/// a UID drawn, since an MP4 track has none
#[test]
fn the_bake_of_an_mp4_video_takes_the_move_of_every_kept_track() {
    let mut primed = film_in_mp4(0, -PRIMING_NANOS);
    edit_video(&mut primed, |video| {
        video.common.language_ietf = Some("de".to_owned());
    });
    let spec = baking_mp4(&primed, DvTarget::Profile81, None);
    let graph = compiled(&spec, &primed);
    assert_eq!(steps(&graph), BAKED_AND_CARRIED);
    assert_eq!(the_bake(&graph).moved_nanos, PRIMING_NANOS);
    let baking = the_baking(&graph);
    let fed = (
        baking.fed_source,
        baking.fed_number,
        baking.fed_path.as_path(),
    );
    assert_eq!(fed, (0, 1, Path::new("in.mp4")));
    let mux = the_mux(&graph);
    assert!(matches!(
        mux.sources[..],
        [Source::Mp4(_), Source::Baked(_)]
    ));
    let baked = &mux.tracks[0];
    assert_eq!((baked.source, baked.number), (1, BAKED_TRACK_NUMBER));
    assert!(baked.drawn() && baked.named.is_none());
    // the entry of the MP4 reader states the language the probe gives
    let german = Language {
        iso_639_2: "ger".to_owned(),
        bcp47: "de".to_owned(),
    };
    assert_eq!(baked.entry.language, Some(german));

    let beside_text = mp4_beside_early_text();
    let spec = baking_mp4(&beside_text, DvTarget::Profile81, None);
    assert!(mux::muxes(&spec, from_ref(&beside_text)));
    let graph = compiled(&spec, &beside_text);
    assert_eq!(the_bake(&graph).moved_nanos, 100_000_000);
    let carried = the_baking(&graph)
        .carry
        .as_ref()
        .and_then(|carry| carry.mp4);
    let moved = carried.map(|clock| clock.moved_nanos);
    assert_eq!(
        moved,
        Some(100_000_000),
        "the carry reads at the bake's move"
    );
}

/// Verify expects the baked track where the mux puts it: at the reader's
/// start of the MP4 video, moved by the move of every kept track of the
/// file. A QuickTime text track 100 ms ahead of the video moves it
#[test]
fn verify_expects_the_baked_track_of_an_mp4_at_the_muxs_move() {
    let probe = mp4_beside_early_text();
    let spec = baking_mp4(&probe, DvTarget::Profile81, None);
    let context = plan_context(&probe);
    let written = |start: f64| {
        let mut written = baked_film();
        edit_video(&mut written, |video| {
            (video.common.start_secs, video.common.duration_secs) = (Some(start), Some(41.7));
        });
        written.tracks.push(subtitle(2));
        written
    };
    let found = |output: &MediaInfo| -> Vec<String> {
        let divergences = verify(&spec, &context, output, &[]);
        divergences.iter().map(ToString::to_string).collect()
    };

    assert_eq!(found(&written(0.1)), Vec::<String>::new());
    assert_eq!(
        found(&written(0.0)),
        ["track 0 start: expected 0.100 s, got 0.000 s"]
    );
}

/// Verify expects the baked track under its track's UID, which the plan
/// gives it, and the Dolby Vision record remuxkit writes
#[test]
fn verify_expects_a_baked_track_under_its_tracks_uid_with_remuxkits_record() {
    let probe = film();
    let spec = baking(&probe, DvTarget::Profile81, None);
    let context = plan_context(&probe);
    let graph = compiled(&spec, &probe);
    let planned = planned_of(&graph);
    assert_eq!(planned, [(0, 101)]);
    assert!(record_by_remuxkit(&spec, from_ref(&probe), VIDEO));

    let uids = |output: &MediaInfo| {
        let found = verify(&spec, &context, output, &planned).into_iter();
        let uids = found.filter(|d| d.field == "uid");
        uids.map(|d| (d.track, d.expected)).collect::<Vec<_>>()
    };
    let mut output = baked_film();
    assert_eq!(uids(&output), []);
    output.tracks[0].common_mut().unwrap().uid = Some(7);
    assert_eq!(uids(&output), [(Some(0), "101".to_owned())]);
}

/// The UIDs the plan of `graph` gives the tracks of its output, `out.mkv`
fn planned_of(graph: &Graph) -> Vec<(usize, u64)> {
    let order = graph.order().unwrap();

    mux::planned_uids(
        order.iter().map(|&ix| &graph[ix].step),
        Path::new("out.mkv"),
    )
}

/// A bake's encoder reads raw frames, which say nothing of the shape of
/// their pixels. The plan shows the baked picture of a Matroska file at
/// the shape the probe gives its pixels, over the picture left once the
/// container's crop and the encode's are off, in lowest terms. A scale
/// keeps it
#[test]
fn a_baked_picture_of_a_matroska_file_is_shown_at_the_shape_of_its_pixels() {
    let mut cropped = film();
    edit_video(&mut cropped, |video| {
        video.sample_aspect = Some(crate::probe::Rational { num: 4, den: 3 });
        video.cropping = Some(crate::probe::ContainerCrop {
            left: 0,
            right: 0,
            top: 140,
            bottom: 140,
        });
    });
    let aspect = |encode: &VideoEncode| {
        let spec = encoded_with(baking(&cropped, DvTarget::Profile81, None), encode);
        the_baking(&compiled(&spec, &cropped)).shown_aspect
    };
    let x265 = crate::testing::x265_encode();
    // 3840 by 1880 pixels of 4:3 are 15360 by 5640
    assert_eq!(aspect(&x265), Some((128, 47)));
    // 3800 by 1880 pixels of 4:3 are 15200 by 5640, scaled or not
    let columns = crate::spec::PictureCrop {
        left: 20,
        right: 20,
        top: 0,
        bottom: 0,
    };
    let cropped_encode = VideoEncode {
        crop: Some(columns),
        ..x265
    };
    assert_eq!(aspect(&cropped_encode), Some((380, 141)));
    let scaled = VideoEncode {
        scale: Some(crate::spec::ScaleToFit {
            width: 1920,
            height: 1080,
        }),
        ..cropped_encode
    };
    assert_eq!(aspect(&scaled), Some((380, 141)));
}

/// The mux after a bake is titled as the mux after an encode is. One that
/// carries onto the baked track or patches it is the encode. One that also
/// converts a track is that track's pass. One that only reads the baked
/// stream is the remux. dolby_vision carries, and no ffmpeg runs in it
#[test]
fn the_mux_after_a_bake_is_titled_as_the_mux_after_an_encode() {
    let probe = film();
    let info_of = |spec: &RemuxSpec, probes: &[MediaInfo]| {
        let context = PlanContext {
            files: read_hdr_metadata_files(spec),
            ..context_of(probes)
        };
        let graph = super::compile(spec, &context, super::graph::anchor(spec)).unwrap();
        let mux = graph.order().unwrap().into_iter().find_map(|ix| {
            let step = &graph[ix].step;
            matches!(step, Step::Mux(_)).then(|| (step.info(), super::graph::step_label(step)))
        });
        let (info, label) = mux.expect("a mux");
        (info.title, info.verb, info.kind, label)
    };
    let titled =
        |title: &str, verb, kind, label: &str| (title.to_owned(), verb, kind, label.to_owned());

    let carried = baking(&probe, DvTarget::Profile81, None);
    assert_eq!(
        info_of(&carried, from_ref(&probe)),
        titled(
            "encode",
            "encoding",
            StepKind::Transform,
            "encode (remuxkit, dolby_vision)"
        )
    );
    let patched = encoded_with(baking(&probe, DvTarget::Removed, None), &nvenc_encode());
    assert_eq!(
        info_of(&patched, from_ref(&probe)),
        titled(
            "encode",
            "encoding",
            StepKind::Transform,
            "encode (remuxkit)"
        )
    );
    let plain = baking(&probe, DvTarget::Removed, None);
    assert_eq!(
        info_of(&plain, from_ref(&probe)),
        titled("remux", "remuxing", StepKind::Remux, "remux (remuxkit)")
    );

    // an extra's video converted to 8.1 beside the carried bake
    let extra = matroska_info(vec![dolby_vision_7(0)]);
    let mut converting = baking(&probe, DvTarget::Profile81, None);
    converting.add_extra("extra.mkv".into(), &extra).unwrap();
    converting.transforms.push(TrackTransform {
        track: TrackRef::new(1, 0),
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        }),
    });
    assert_eq!(
        info_of(&converting, &[probe.clone(), extra.clone()]),
        titled(
            "convert",
            "converting",
            StepKind::Transform,
            "convert (remuxkit, dolby_vision)"
        )
    );

    // HDR10+ added to the extra's video injects. The carry onto the bake
    // converts, so the step converts
    let dir = tempfile::tempdir().unwrap();
    let json = dir.path().join("extra.json");
    fs::write(&json, hdr10plus_json(&[hdr10plus_frame(400)])).unwrap();
    converting.transforms[1].intents = Intents::Video(VideoIntents {
        hdr10plus: Some(Hdr10Plus::File(json)),
        ..VideoIntents::default()
    });
    assert_eq!(
        info_of(&converting, &[probe.clone(), extra]),
        titled(
            "convert",
            "converting",
            StepKind::Transform,
            "convert (remuxkit, dolby_vision)"
        )
    );
}

/// The mux reads the stream of each kept bake as a source of its own, in
/// the order of the tracks in the output, whatever order the job asks the
/// bakes in. Each baked track is the one track of its bake's stream. The
/// mux reads an extra whose baked track is its only kept one
#[test]
fn two_bakes_are_read_in_the_order_of_their_tracks() {
    let probe = film();
    let mut extra = film();
    extra.tracks.truncate(1);
    edit_video(&mut extra, |video| video.common.number = Some(5));
    let mut spec = baking(&probe, DvTarget::Profile81, None);
    spec.add_extra("extra.mkv".into(), &extra).unwrap();
    let of_the_extra = TrackRef::new(1, 0);
    let mut baked_extra = spec.transforms[0].clone();
    baked_extra.track = of_the_extra;
    spec.transforms.insert(0, baked_extra);
    let probes = [probe, extra];
    let context = context_of(&probes);
    let graph = super::compile(&spec, &context, super::graph::anchor(&spec)).unwrap();
    let carried = "encode (remuxkit, dolby_vision)";
    assert_eq!(steps(&graph), ["bake (ffmpeg)", "bake (ffmpeg)", carried]);

    let mux = the_mux(&graph);
    let placed: Vec<(&str, usize, u64)> = (mux.tracks.iter())
        .map(|track| (track.label.as_str(), track.source, track.number))
        .collect();
    assert_eq!(
        placed,
        [
            ("0", 2, BAKED_TRACK_NUMBER),
            ("1", 0, 2),
            ("A0", 3, BAKED_TRACK_NUMBER)
        ]
    );
    let fed: Vec<(usize, u64)> = (mux.bakings())
        .map(|baking| (baking.fed_source, baking.fed_number))
        .collect();
    assert_eq!(fed, [(0, 1), (1, 5)]);
    let order = graph.order().unwrap();
    let reads = &graph[*order.last().unwrap()].reads;
    assert!(reads.contains(&PathBuf::from("extra.mkv")), "{reads:?}");
}

/// A bake's encoder has ended when the mux starts, so a bake on a GPU asks
/// the mux for no encoder. The mux runs a GPU encode of another file's
/// video beside it, on another encoder
#[test]
fn a_bake_on_a_gpu_asks_the_mux_for_no_gpu_encoder() {
    let probe = film();
    let second_film = matroska_info(vec![video(0)]);
    let mut spec = encoded_with(baking(&probe, DvTarget::Removed, None), &nvenc_encode());
    spec.add_extra("second.mkv".into(), &second_film).unwrap();
    spec.transforms.push(TrackTransform {
        track: TrackRef::new(1, 0),
        intents: Intents::Video(VideoIntents {
            encode: Some(amf_encode()),
            ..VideoIntents::default()
        }),
    });
    let probes = [probe, second_film];
    assert!(mux::muxes(&spec, &probes));
    let context = context_of(&probes);
    let graph = super::compile(&spec, &context, super::graph::anchor(&spec)).unwrap();
    let mux = the_mux(&graph);
    let fed: Vec<(usize, u64)> = (mux.encodings())
        .map(|encoding| (encoding.fed_source, encoding.fed_number))
        .collect();
    assert_eq!(fed, [(1, 1)]);
    assert_eq!(mux.bakings().count(), 1);
}
