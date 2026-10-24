use std::path::PathBuf;

use super::tests::{paths, render};
use super::{Step, compile, graph, remux};
use crate::copy::{Encoding, Rewrite};
use crate::gpu_stream::tests::{P3_1000_PATCH, TOPLEFT};
use crate::matroska::OutputTrack;
use crate::ops::graph::Graph;
use crate::probe::{
    Av1InBand, BitstreamInfo, ContainerCrop, DoviInfo, DvProfile, Hdr10Info, HdrFormat, MediaInfo,
    RpuInfo, Track, TrackHeader, TrackKind, VideoTrack,
};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Destination, DolbyVision, DvTarget, Extraction,
    Hdr10Plus, Intents, PeakSource, PictureCrop, Preset, RemuxSpec, RpuSource, ScaleToFit,
    TrackRef, TrackSync, TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
};
use crate::static_hdr10::tests::P3_1000_PROBED;
use crate::testing::{
    amf_encode, audio, hdr10, matroska_info, nvenc_encode, plan_context, qsv_av1_encode,
    x265_encode,
};

const VIDEO: TrackRef = TrackRef::input(0);
const AUDIO: TrackRef = TrackRef::input(1);

/// A Matroska film of 1000 frames: a 3840 by 2160 HEVC video with
/// Dolby Vision 8.1 and HDR10+, and an audio track. Its video's header
/// declares the frame rate and the colour
fn film() -> MediaInfo {
    let mut film = matroska_info(vec![hdr10(0), audio(1)]);
    edit_video(&mut film, |video| {
        (video.width, video.height) = (3840, 2160);
        video.common.frames = Some(1000);
        video.common.duration_secs = Some(41.7);
        video.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
        video.dovi = Some(DoviInfo {
            profile: 8,
            level: 6,
            rpu_present: true,
            el_present: false,
            bl_present: true,
            compat_id: 1,
        });
        video.rpu = Some(RpuInfo {
            profile: 8,
            enhancement: None,
            dm_version: 2,
            active_area: None,
            level6: None,
            mapped: false,
            el_units: false,
            rpus_in_access_unit: 1,
        });
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            dv_rpu: true,
            ..BitstreamInfo::default()
        });
        video.header = Some(TrackHeader {
            default_duration: Some(41_708_333),
            color_primaries: Some(9),
            color_transfer_characteristics: Some(16),
            color_matrix_coefficients: Some(9),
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

/// Takes the Dolby Vision and the HDR10+ metadata off `video`
fn without_dynamic_metadata(video: &mut VideoTrack) {
    video.hdr = HdrFormat::Hdr10;
    video.dovi = None;
    video.rpu = None;
    video.bitstream = Some(BitstreamInfo::default());
}

/// Gives `video` the static values of a 1000 cd/m² P3 display
fn with_static_values(video: &mut VideoTrack) {
    video.hdr10 = Some(P3_1000_PROBED);
}

/// Gives `video` top-left chroma, and BT.2020's primaries and matrix
fn with_topleft_bt2020(video: &mut VideoTrack) {
    video.chroma_location = Some("topleft".to_owned());
    video.color.primaries = Some("bt2020".to_owned());
    video.color.matrix = Some("bt2020nc".to_owned());
}

/// The film with static values and no dynamic metadata
fn static_film() -> MediaInfo {
    let mut probe = film();
    edit_video(&mut probe, |video| {
        without_dynamic_metadata(video);
        with_static_values(video);
    });

    probe
}

fn svt_av1() -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Av1,
        encoder: VideoEncoder::Cpu,
        quality: 25,
        preset: Some(Preset::SvtAv1(4)),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    }
}

/// The film kept whole in `out.mkv`, its video given `set`
fn keeping(probe: &MediaInfo, set: VideoIntents) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(set),
    }];

    spec
}

/// The film kept whole in `out.mkv`, its video encoded with `encode`
fn encoding(probe: &MediaInfo, encode: VideoEncode) -> RemuxSpec {
    keeping(
        probe,
        VideoIntents {
            encode: Some(encode),
            ..VideoIntents::default()
        },
    )
}

/// `spec` with its audio, track 1, moved by 40 ms. The copy moves no
/// track's times, so the job goes through mkvmerge
pub(super) fn through_mkvmerge(mut spec: RemuxSpec) -> RemuxSpec {
    let shift = Some(TrackSync {
        shift_ms: 40,
        stretch: None,
    });
    match spec.transforms.iter_mut().find(|t| t.track == AUDIO) {
        Some(transform) => transform.intents = transform.intents.clone().with_sync(shift),
        None => spec.transforms.push(TrackTransform {
            track: AUDIO,
            intents: Intents::of(TrackKind::Audio).with_sync(shift),
        }),
    }

    spec
}

/// The film's audio encoded to FLAC
fn flac_audio() -> TrackTransform {
    TrackTransform {
        track: AUDIO,
        intents: Intents::Audio(AudioIntents {
            encode: Some(AudioEncode {
                codec: AudioCodec::Flac,
                bitrate_kbps: None,
                downmix: None,
            }),
            sync: None,
        }),
    }
}

fn compiled(spec: &RemuxSpec, probe: &MediaInfo) -> Graph {
    compile(spec, &plan_context(probe), graph::anchor(spec))
}

/// The copy that is the only step of `graph`
fn the_copy(graph: &Graph) -> &Rewrite {
    let order = graph.order().unwrap();
    let [only] = order[..] else {
        panic!("one step, got {:?}", steps(graph));
    };
    let Step::Rewrite(rewrite) = &graph[only].step else {
        panic!("a copy, got {:?}", steps(graph));
    };

    rewrite
}

/// The title and the engine of each step, in the order they run
fn steps(graph: &Graph) -> Vec<String> {
    let order = graph.order().unwrap();
    let infos = order.iter().map(|&node| graph[node].step.info());

    infos
        .map(|info| format!("{} ({})", info.title, info.engine))
        .collect()
}

/// What `remux::verify` reports of `output`, written for `spec` from
/// `probe`
fn verified(spec: &RemuxSpec, probe: &MediaInfo, output: &MediaInfo) -> Vec<String> {
    let divergences = remux::verify(spec, &plan_context(probe), output);

    divergences.iter().map(ToString::to_string).collect()
}

#[test]
fn a_kept_encode_without_a_carry_is_taken_from_the_scratch_file() {
    let probe = film();
    let graph = compiled(&through_mkvmerge(encoding(&probe, svt_av1())), &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
    let order = graph.order().unwrap();
    let (encode, remux) = (&graph[order[0]], &graph[order[1]]);

    // a scratch file with video is a `.mkv`
    let scratch = "out.mkv.remuxkit-tmp.0.mkv";
    assert_eq!(encode.reads, paths(&["in.mkv"]));
    assert_eq!(encode.writes, paths(&[scratch]));
    assert_eq!(remux.reads, paths(&["in.mkv", scratch]));
    let Step::Encode {
        duration,
        tracks,
        counted,
        ..
    } = &encode.step
    else {
        panic!("an encode");
    };
    assert_eq!(*duration, Some(41.7));
    assert_eq!(*tracks, [[VIDEO]]);
    assert_eq!(*counted, Some((VIDEO, 1000)), "no carry counts the frames");
    insta::assert_snapshot!("video-kept", render(&graph));
}

#[test]
fn a_kept_encode_with_a_carry_is_taken_from_the_carried_stream() {
    let probe = film();
    let graph = compiled(&through_mkvmerge(encoding(&probe, x265_encode())), &probe);
    let expected = [
        "encode (ffmpeg)",
        "convert (dolby_vision)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let (encode, carry, remux) = (&graph[order[0]], &graph[order[1]], &graph[order[2]]);

    let scratch = "out.mkv.remuxkit-tmp.0.mkv";
    let (stream, times) = ("out.mkv.remuxkit-tmp.1.hevc", "out.mkv.remuxkit-tmp.1.txt");
    assert_eq!(encode.writes, paths(&[scratch]));
    assert_eq!(carry.reads, paths(&["in.mkv", scratch]));
    assert_eq!(carry.writes, paths(&[stream, times]));
    // mkvmerge reads the stream and its times, and never the scratch
    // file. The times are kept until it has run
    assert_eq!(remux.reads, paths(&["in.mkv", stream, times]));
    assert_eq!(graph.freed_by(&order, 1), paths(&[scratch]));
    assert_eq!(graph.freed_by(&order, 2), paths(&[stream, times]));
    let Step::Encode { counted, .. } = &encode.step else {
        panic!("an encode");
    };
    assert_eq!(*counted, None, "the carry counts the frames");
    let Step::Carry(carry) = &carry.step else {
        panic!("a carry");
    };
    assert_eq!((carry.track, carry.name.as_str()), (1, "video #0"));
    assert_eq!(carry.encoded, Some((PathBuf::from(scratch), 1)));
    assert_eq!(carry.frame_duration, Some(41_708_333));
    insta::assert_snapshot!("video-kept-with-carry", render(&graph));
}

#[test]
fn a_carry_knows_what_the_encode_and_the_container_cut_off_the_picture() {
    let mut probe = film();
    edit_video(&mut probe, |video| {
        video.cropping = Some(ContainerCrop {
            left: 0,
            right: 0,
            top: 4,
            bottom: 4,
        });
    });
    let cropped = VideoEncode {
        crop: Some(PictureCrop {
            left: 0,
            right: 0,
            top: 272,
            bottom: 272,
        }),
        scale: Some(ScaleToFit {
            width: 1920,
            height: 1080,
        }),
        ..x265_encode()
    };
    let graph = compiled(&through_mkvmerge(encoding(&probe, cropped)), &probe);
    let order = graph.order().unwrap();
    let Step::Carry(carry) = &graph[order[1]].step else {
        panic!("a carry");
    };

    // the container shows 3840 by 2152, and the encode keeps 1608 rows
    assert_eq!(carry.picture.cut, [0, 0, 276, 276]);
    assert_eq!(carry.picture.source, (3840, 2160));
    assert_eq!(carry.picture.encoded, (1920, 804));
    insta::assert_snapshot!("video-cropped-with-carry", render(&graph));
}

#[test]
fn a_kept_and_extracted_encode_is_made_once() {
    let probe = film();
    // without a carry, mkvextract writes the extraction out of the
    // scratch file
    let mut spec = encoding(&probe, svt_av1());
    spec.extracts = vec![Extraction::track(VIDEO, "in.ivf")];
    let graph = compiled(&spec, &probe);
    let expected = [
        "encode (ffmpeg)",
        "extract (mkvextract)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let scratch = "out.mkv.remuxkit-tmp.0.mkv";
    assert_eq!(graph[order[1]].reads, paths(&[scratch]));
    assert_eq!(graph[order[1]].writes, paths(&["in.ivf"]));
    insta::assert_snapshot!("video-kept-and-extracted", render(&graph));

    // the carry writes the extraction, and mkvmerge reads it
    let mut spec = encoding(&probe, x265_encode());
    spec.extracts = vec![Extraction::track(VIDEO, "in.hevc")];
    let graph = compiled(&spec, &probe);
    let expected = [
        "encode (ffmpeg)",
        "convert (dolby_vision)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let times = "out.mkv.remuxkit-tmp.1.txt";
    assert_eq!(graph[order[1]].writes, paths(&["in.hevc", times]));
    assert_eq!(graph[order[2]].reads, paths(&["in.mkv", "in.hevc", times]));
    insta::assert_snapshot!("video-kept-and-extracted-with-carry", render(&graph));
}

#[test]
fn an_extracted_encode_of_an_untouched_container_needs_no_remux() {
    let probe = film();
    let extracting = |encode: VideoEncode, path: &str| {
        let mut spec = encoding(&probe, encode);
        spec.destination = Destination::Untouched;
        spec.tracks.clear();
        spec.extracts = vec![Extraction::track(VIDEO, path)];
        compiled(&spec, &probe)
    };

    // ffmpeg writes the file itself
    let graph = extracting(svt_av1(), "in.ivf");
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);
    assert!(graph.scratch().is_empty());
    insta::assert_snapshot!("video-extracted-only", render(&graph));

    // so does Quick Sync's AV1, which needs no rewrap into a file. The
    // sequence headers are all an IVF file holds of the siting and the
    // colour
    let mut sited = film();
    edit_video(&mut sited, with_topleft_bt2020);
    let mut spec = encoding(&sited, qsv_av1_encode());
    spec.destination = Destination::Untouched;
    spec.tracks.clear();
    spec.extracts = vec![Extraction::track(VIDEO, "in.ivf")];
    let graph = compiled(&spec, &sited);
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);
    assert!(graph.scratch().is_empty());
    insta::assert_snapshot!("video-extracted-only-av1-qsv", render(&graph));

    // the carry reads the encode out of a scratch file, and needs no
    // times for mkvmerge
    let graph = extracting(x265_encode(), "in.hevc");
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "convert (dolby_vision)"]);
    let order = graph.order().unwrap();
    assert_eq!(graph[order[1]].writes, paths(&["in.hevc"]));
    insta::assert_snapshot!("video-extracted-only-with-carry", render(&graph));
}

#[test]
fn the_video_and_the_audio_of_one_source_share_its_run() {
    let probe = film();
    let mut spec = encoding(&probe, svt_av1());
    spec.transforms.push(flac_audio());
    let graph = compiled(&through_mkvmerge(spec), &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
    let order = graph.order().unwrap();
    let Step::Encode { tracks, .. } = &graph[order[0]].step else {
        panic!("an encode");
    };
    assert_eq!(*tracks, [[VIDEO, AUDIO]]);
    insta::assert_snapshot!("video-and-audio", render(&graph));
}

#[test]
fn a_measurement_of_an_encoded_track_reads_the_picture_the_encode_makes() {
    let probe = film();
    let crop = PictureCrop {
        left: 0,
        right: 0,
        top: 140,
        bottom: 140,
    };
    let measured = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Measured),
        encode: Some(VideoEncode {
            crop: Some(crop),
            ..x265_encode()
        }),
        ..VideoIntents::default()
    };
    let graph = compiled(&through_mkvmerge(keeping(&probe, measured.clone())), &probe);
    let expected = [
        "encode (ffmpeg)",
        "measure (ffmpeg)",
        "convert (dolby_vision)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let Step::MeasureHdr10Plus(measurement) = &graph[order[1]].step else {
        panic!("a measurement");
    };
    // the encode's own filters, its colour among them
    let filters = ["setparams=color_trc=smpte2084", "crop=3840:1880:0:140"];
    assert_eq!(measurement.filters, filters);
    let Step::Carry(carry) = &graph[order[2]].step else {
        panic!("a carry");
    };
    assert_eq!(carry.hdr10plus_in, Some(measurement.files.json.clone()));

    // the copy measures the same picture, and its carry reads the JSON
    let graph = compiled(&keeping(&probe, measured), &probe);
    assert_eq!(steps(&graph), ["measure (ffmpeg)", "encode (ffmpeg)"]);
    let order = graph.order().unwrap();
    let Step::MeasureHdr10Plus(measurement) = &graph[order[0]].step else {
        panic!("a measurement");
    };
    assert_eq!(measurement.filters, filters);
    assert!(graph[order[1]].reads.contains(&measurement.files.json));
    let Step::Rewrite(copy) = &graph[order[1]].step else {
        panic!("a copy");
    };
    let [carry] = &copy.carries[..] else {
        panic!("one carry");
    };
    assert_eq!(carry.hdr10plus_in, Some(measurement.files.json.clone()));
}

#[test]
fn an_encode_takes_the_rpus_generated_before_it() {
    let probe = film();
    let generated = VideoIntents {
        dolby_vision: Some(DolbyVision {
            source: RpuSource::Hdr10Plus {
                peak: PeakSource::Histogram,
                file: Some("other.json".into()),
            },
            level6: Some(Default::default()),
            ..DolbyVision::default()
        }),
        encode: Some(x265_encode()),
        ..VideoIntents::default()
    };
    let graph = compiled(&through_mkvmerge(keeping(&probe, generated)), &probe);
    let expected = [
        "encode (ffmpeg)",
        "generate (dolby_vision)",
        "convert (dolby_vision)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let Step::Carry(carry) = &graph[order[2]].step else {
        panic!("a carry");
    };
    let rpus = PathBuf::from("out.mkv.remuxkit-tmp.1.rpu.bin");
    assert_eq!(carry.rpu_in, Some(rpus));
    insta::assert_snapshot!("video-beside-generated-rpus", render(&graph));
}

#[test]
fn an_encode_that_carries_nothing_has_no_chain() {
    let mut probe = film();
    edit_video(&mut probe, |video| {
        video.rpu = None;
        video.bitstream = None;
    });

    // a picture without dynamic metadata, encoded to HEVC
    let graph = compiled(&through_mkvmerge(encoding(&probe, x265_encode())), &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
}

#[test]
fn a_gpu_encode_that_carries_nothing_dynamic_gets_its_static_values_from_a_pass_of_its_own() {
    let probe = static_film();
    let graph = compiled(&through_mkvmerge(encoding(&probe, nvenc_encode())), &probe);
    let expected = [
        "encode (ffmpeg)",
        "write hdr10 (remuxkit)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let (encode, pass, remux) = (&graph[order[0]], &graph[order[1]], &graph[order[2]]);

    let scratch = "out.mkv.remuxkit-tmp.0.mkv";
    let (stream, times) = ("out.mkv.remuxkit-tmp.1.hevc", "out.mkv.remuxkit-tmp.1.txt");
    assert_eq!(pass.reads, paths(&[scratch]));
    assert_eq!(pass.writes, paths(&[stream, times]));
    assert_eq!(remux.reads, paths(&["in.mkv", stream, times]));
    let Step::Encode { counted, .. } = &encode.step else {
        panic!("an encode");
    };
    assert_eq!(*counted, Some((VIDEO, 1000)), "the pass counts no frame");
    let Step::PatchGpuStream(pass) = &pass.step else {
        panic!("the pass of the static values");
    };
    assert_eq!(pass.encoded, (PathBuf::from(scratch), 1));
    assert_eq!(pass.patch, P3_1000_PATCH);
    assert_eq!(pass.frame_duration, Some(41_708_333));
    insta::assert_snapshot!("video-kept-static-hdr10", render(&graph));

    // x265 writes them itself
    let graph = compiled(&through_mkvmerge(encoding(&probe, x265_encode())), &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
}

#[test]
fn a_gpu_encode_carries_its_static_values_beside_its_dynamic_metadata() {
    let mut probe = film();
    edit_video(&mut probe, with_static_values);
    let graph = compiled(&through_mkvmerge(encoding(&probe, nvenc_encode())), &probe);
    let expected = [
        "encode (ffmpeg)",
        "convert (dolby_vision)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let Step::Carry(carry) = &graph[order[1]].step else {
        panic!("a carry");
    };
    assert_eq!(carry.gpu_stream_patch, Some(P3_1000_PATCH));

    let graph = compiled(&encoding(&probe, nvenc_encode()), &probe);
    let [carry] = &the_copy(&graph).carries[..] else {
        panic!("one carry");
    };
    assert_eq!(carry.gpu_stream_patch, Some(P3_1000_PATCH));
}

#[test]
fn the_copy_writes_the_static_values_of_a_gpu_encode_that_carries_nothing_dynamic() {
    let probe = static_film();
    let graph = compiled(&encoding(&probe, nvenc_encode()), &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);

    // no carry, so the encode keeps its own times and gets no mapping
    let copy = the_copy(&graph);
    assert!(copy.carries.is_empty() && copy.edits.carried.is_empty());
    let [encoding] = &copy.encodes[..] else {
        panic!("one encode");
    };
    assert_eq!(encoding.gpu_stream_patch, Some(P3_1000_PATCH));
    let OutputTrack::Spliced(video) = &copy.edits.tracks[0] else {
        panic!("the video is spliced");
    };
    assert!(video.mappings.is_empty());
    insta::assert_snapshot!("copy-video-static-hdr10", render(&graph));
}

#[test]
fn a_gpu_encode_with_its_dynamic_metadata_dropped_writes_its_static_values_alone() {
    let mut probe = film();
    edit_video(&mut probe, with_static_values);
    let dropped = VideoIntents {
        encode: Some(nvenc_encode()),
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Removed,
            ..DolbyVision::default()
        }),
        hdr10plus: Some(Hdr10Plus::Drop),
    };
    let graph = compiled(&keeping(&probe, dropped), &probe);

    // no RPU is written back, and the output declares no Dolby Vision
    let copy = the_copy(&graph);
    assert!(copy.carries.is_empty());
    assert_eq!(copy.encodes[0].gpu_stream_patch, Some(P3_1000_PATCH));
    let OutputTrack::Spliced(video) = &copy.edits.tracks[0] else {
        panic!("the video is spliced");
    };
    assert!(video.mappings.is_empty());
}

#[test]
fn an_mp4_or_an_avc_source_gets_its_static_values_from_the_pass() {
    let steps_of = |probe: &MediaInfo, spec: RemuxSpec| steps(&compiled(&spec, probe));
    let expected = [
        "encode (ffmpeg)",
        "write hdr10 (remuxkit)",
        "remux (mkvmerge)",
    ];

    let mut mp4 = static_film();
    mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let mut from_mp4 = encoding(&mp4, nvenc_encode());
    from_mp4.input = "in.mp4".into();
    assert_eq!(steps_of(&mp4, from_mp4), expected);

    let mut avc = static_film();
    edit_video(&mut avc, |video| {
        video.common.codec = "h264".to_owned();
        video.common.codec_id = Some("V_MPEG4/ISO/AVC".to_owned());
    });
    let from_avc = through_mkvmerge(encoding(&avc, nvenc_encode()));
    assert_eq!(steps_of(&avc, from_avc), expected);
}

#[test]
fn an_amf_encode_takes_the_sources_siting_from_the_pass() {
    let mut probe = film();
    edit_video(&mut probe, |video| {
        without_dynamic_metadata(video);
        with_topleft_bt2020(video);
    });
    let amf = amf_encode();
    let graph = compiled(&through_mkvmerge(encoding(&probe, amf)), &probe);
    let expected = [
        "encode (ffmpeg)",
        "write colour (remuxkit)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let Step::PatchGpuStream(pass) = &graph[order[1]].step else {
        panic!("the pass of the patch");
    };
    assert_eq!(pass.patch.sps_colour, Some(TOPLEFT));
    insta::assert_snapshot!("video-kept-amf-siting", render(&graph));

    // with static values the step is titled write hdr10
    edit_video(&mut probe, with_static_values);
    let graph = compiled(&through_mkvmerge(encoding(&probe, amf)), &probe);
    assert_eq!(steps(&graph)[1], "write hdr10 (remuxkit)");
}

#[test]
fn a_quick_sync_av1_encode_writes_its_siting_and_static_values_without_a_pass() {
    let mut probe = static_film();
    edit_video(&mut probe, with_topleft_bt2020);
    let spec = through_mkvmerge(encoding(&probe, qsv_av1_encode()));
    let graph = compiled(&spec, &probe);

    // av1_metadata writes the siting, and av1_qsv the static values of the
    // frames, so no pass writes into the stream
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
    insta::assert_snapshot!("video-kept-av1-qsv-siting", render(&graph));
}

#[test]
fn the_copy_takes_a_kept_video_encode() {
    let probe = film();
    let graph = compiled(&encoding(&probe, svt_av1()), &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);

    // AV1 holds no dynamic metadata, so the copy carries none
    let copy = the_copy(&graph);
    assert!(copy.carries.is_empty() && copy.conversions.is_empty());
    assert!(copy.edits.carried.is_empty());
    let fed: Vec<_> = (copy.encodes.iter())
        .map(|encoding| (encoding.fed, encoding.name()))
        .collect();
    assert_eq!(fed, [(1, "video #0".to_owned())]);
    insta::assert_snapshot!("copy-video", render(&graph));
}

#[test]
fn the_copy_rewraps_quick_syncs_av1_into_matroska_with_a_second_ffmpeg() {
    let probe = film();
    let graph = compiled(&encoding(&probe, qsv_av1_encode()), &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);

    // the snapshot shows the encode's NUT and the rewrap's arguments
    let copy = the_copy(&graph);
    let [encode] = &copy.encodes[..] else {
        panic!("one encode");
    };
    assert!(encode.rewrap.is_some());
    insta::assert_snapshot!("copy-video-av1-qsv", render(&graph));

    // the copy writes each other encode as Matroska itself
    let graph = compiled(&encoding(&probe, svt_av1()), &probe);
    assert_eq!(the_copy(&graph).encodes[0].rewrap, None);
}

#[test]
fn the_copy_carries_the_metadata_of_a_kept_encode() {
    let probe = film();
    let graph = compiled(&encoding(&probe, x265_encode()), &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);

    // the copy hands the carry the frames, so the carry names no file
    let copy = the_copy(&graph);
    let [carry] = &copy.carries[..] else {
        panic!("one carry");
    };
    assert_eq!((carry.track, carry.name.as_str()), (1, "video #0"));
    let files = (&carry.encoded, &carry.output, &carry.timestamps);
    assert_eq!(files, (&None, &None, &None));
    assert_eq!(copy.edits.carried, [1]);

    // the entry of the spliced track gets the Dolby Vision record of the
    // RPUs the carry writes
    let OutputTrack::Spliced(video) = &copy.edits.tracks[0] else {
        panic!("the video is spliced");
    };
    assert_eq!(video.mappings.len(), 1);
    insta::assert_snapshot!("copy-video-with-carry", render(&graph));
}

#[test]
fn the_copy_runs_an_ffmpeg_for_each_encoded_track() {
    let probe = film();
    let mut spec = encoding(&probe, x265_encode());
    spec.transforms.push(flac_audio());
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);
    let names: Vec<String> = (the_copy(&graph).encodes.iter())
        .map(Encoding::name)
        .collect();
    assert_eq!(names, ["video #0", "audio #1"]);
    insta::assert_snapshot!("copy-video-and-audio", render(&graph));
}

#[test]
fn a_video_encode_the_copy_does_not_take_goes_through_mkvmerge() {
    let probe = film();
    let last_step = |spec: &RemuxSpec| steps(&compiled(spec, &probe)).pop().unwrap();

    // the copy's ffmpeg writes no bare stream beside its Matroska stream
    let mut extracted = encoding(&probe, svt_av1());
    extracted.extracts = vec![Extraction::track(VIDEO, "in.ivf")];
    assert_eq!(last_step(&extracted), "remux (mkvmerge)");

    // the copy moves no track's times
    let synced = through_mkvmerge(encoding(&probe, svt_av1()));
    assert_eq!(last_step(&synced), "remux (mkvmerge)");

    // the copy reads Matroska alone
    let mut mp4 = probe.clone();
    mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let mut from_mp4 = encoding(&mp4, svt_av1());
    from_mp4.input = "in.mp4".into();
    let graph = compiled(&from_mp4, &mp4);
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
    insta::assert_snapshot!("video-from-mp4", render(&graph));
}

#[test]
fn a_kept_encode_is_verified_against_its_source_and_its_encode() {
    let mut probe = film();
    edit_video(&mut probe, |video| video.common.start_secs = Some(0.083));
    let scaled = VideoEncode {
        scale: Some(ScaleToFit {
            width: 1920,
            height: 1080,
        }),
        ..x265_encode()
    };
    let spec = encoding(&probe, scaled);

    // mkvmerge gives the encoded track a UID of its own and works out its
    // DefaultDuration from the frame times. The picture is the scaled one
    let mut done = probe.clone();
    edit_video(&mut done, |video| {
        video.common.uid = Some(999);
        (video.width, video.height) = (1920, 1080);
        video.header.as_mut().unwrap().default_duration = Some(41_708_000);
    });
    assert_eq!(verified(&spec, &probe, &done), Vec::<String>::new());

    // the track as it was
    assert_eq!(
        verified(&spec, &probe, &probe),
        ["track 0 picture size: expected 1920x1080, got 3840x2160"]
    );

    // 16 leading frames may be left out, and no more
    let mut short = done.clone();
    edit_video(&mut short, |video| video.common.frames = Some(984));
    assert_eq!(verified(&spec, &probe, &short), Vec::<String>::new());
    edit_video(&mut short, |video| video.common.frames = Some(983));
    assert_eq!(
        verified(&spec, &probe, &short),
        ["track 0 frames: expected 1000, got 983"]
    );

    // a video that was moved to 0 no longer sits where its audio does
    let mut moved = done.clone();
    edit_video(&mut moved, |video| video.common.start_secs = Some(0.0));
    assert_eq!(
        verified(&spec, &probe, &moved),
        ["track 0 start: expected 0.083 s, got 0.000 s"]
    );

    // the colour the lowering passes on, and the metadata the carry
    // writes
    let mut bare = done.clone();
    edit_video(&mut bare, |video| {
        video.header = Some(TrackHeader::default());
        without_dynamic_metadata(video);
    });
    assert_eq!(
        verified(&spec, &probe, &bare),
        [
            "track 0 colour primaries: expected 9, got (none)",
            "track 0 colour transfer characteristics: expected 16, got (none)",
            "track 0 colour matrix coefficients: expected 9, got (none)",
            "track 0 Dolby Vision: expected P8.1, got HDR10",
            "track 0 RPU profile: expected 8, got (none)",
            "track 0 HDR10+: expected present, got (none)",
        ]
    );

    // an encode that lost the light level of its source
    let mut lit = probe.clone();
    edit_video(&mut lit, |video| {
        video.hdr10 = Some(Hdr10Info {
            max_cll: Some(1000),
            max_fall: Some(400),
            ..Hdr10Info::default()
        });
    });
    assert_eq!(
        verified(&encoding(&lit, scaled), &lit, &done),
        [
            "track 0 MaxCLL: expected 1000, got (none)",
            "track 0 MaxFALL: expected 400, got (none)",
        ]
    );
}

#[test]
fn an_encode_the_pass_cannot_carry_across_is_verified_to_hold_no_dynamic_metadata() {
    let probe = film();
    let carried = [
        "track 0 Dolby Vision: expected (none), got P8.1",
        "track 0 RPU: expected (none), got present",
        "track 0 HDR10+: expected (none), got present",
    ];

    // AV1 holds neither RPUs nor HDR10+ metadata
    let spec = encoding(&probe, svt_av1());
    let mut av1 = probe.clone();
    edit_video(&mut av1, |video| {
        video.common.codec = "av1".to_owned();
        // the stream holds what the film has: no siting and no static values
        video.av1_in_band = Some(Av1InBand {
            chroma_sample_position: 0,
            hdr10: Hdr10Info::default(),
        });
    });
    assert_eq!(verified(&spec, &probe, &av1), carried);
    edit_video(&mut av1, without_dynamic_metadata);
    assert_eq!(verified(&spec, &probe, &av1), Vec::<String>::new());

    // the pass reads no MP4 file, so nothing is carried from one
    let mut mp4 = probe.clone();
    mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let spec = encoding(&mp4, x265_encode());
    assert_eq!(verified(&spec, &mp4, &probe), carried);
    let mut hevc = probe.clone();
    edit_video(&mut hevc, without_dynamic_metadata);
    assert_eq!(verified(&spec, &mp4, &hevc), Vec::<String>::new());
}
