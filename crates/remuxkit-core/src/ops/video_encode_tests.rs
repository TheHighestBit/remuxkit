use std::path::{Path, PathBuf};

use super::tests::{
    assert_hdr10plus_then_rpu_on_each_frame, dolby_vision_source_with_tone, paths, render,
    run_clean, whole_job_tools,
};
use super::video_encode_check::AV1_FLOOR_STEP;
use super::{Step, compile, graph, remux, transform};
use crate::dovi::{Av1c, StreamFormat, frame_rate_fraction, ivf_frame_times};
use crate::gpu_stream::tests::{P3_1000_PATCH, TOPLEFT};
use crate::mux::{Encoding, Mux};
use crate::ops::graph::Graph;
use crate::probe::{
    self, Av1InBand, BitstreamInfo, ContainerCrop, ContainerInfo, DoviInfo, DvProfile, Hdr10Info,
    HdrFormat, MediaInfo, RpuInfo, Track, TrackHeader, TrackKind, VideoTrack,
};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Destination, DolbyVision, DvTarget, Extraction,
    Hdr10Plus, HdrMetadataFiles, Intents, PeakSource, PictureCrop, Preset, Rational, RemuxSpec,
    RpuSource, ScaleToFit, TrackRef, TrackSync, TrackTransform, VideoCodec, VideoEncode,
    VideoEncoder, VideoIntents,
};
use crate::static_hdr10::StaticHdr10;
use crate::static_hdr10::tests::{LEVEL6_1000, P3_1000_PROBED};
use crate::testing::av1::matroska_av1_codec_private;
use crate::testing::{
    PQ_COLOUR, amf_encode, as_av1_track, audio, hdr10, matroska_info, nvenc_encode, plan_context,
    qsv_av1_encode, run_mkvmerge, svt_av1_encode, x265_encode,
};
use crate::tools::Tools;

const VIDEO: TrackRef = TrackRef::input(0);
const AUDIO: TrackRef = TrackRef::input(1);

/// The first bytes of a record of 10.1 at level 6, as the film's 8.1 RPUs on
/// a PQ picture get it
pub(super) const RECORD_10_1_AT_LEVEL_6: [u8; 5] = [0x01, 0x00, 0x14, 0x35, 0x10];

/// A Matroska film of 1000 frames: a 3840 by 2160 HEVC video with
/// Dolby Vision 8.1 and HDR10+, and an audio track. Its video's header
/// declares the frame rate and the colour
pub(super) fn film() -> MediaInfo {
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

pub(super) fn edit_video(file: &mut MediaInfo, edit: impl FnOnce(&mut VideoTrack)) {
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

/// The film without its Dolby Vision and its HDR10+
fn plain_film() -> MediaInfo {
    let mut probe = film();
    edit_video(&mut probe, without_dynamic_metadata);

    probe
}

/// The film with static values and no dynamic metadata
fn static_film() -> MediaInfo {
    let mut probe = plain_film();
    edit_video(&mut probe, with_static_values);

    probe
}

/// Makes `video` an AV1 track of a Matroska file. Its stream declares no
/// siting, as the film declares none, and holds the static values `hdr10`
fn as_av1_in_matroska(video: &mut VideoTrack, hdr10: Hdr10Info) {
    as_av1_track(video);
    video.av1_in_band = Some(Av1InBand {
        chroma_sample_position: 0,
        hdr10,
        dynamic_metadata_in_av1c: false,
    });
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
pub(super) fn encoding(probe: &MediaInfo, encode: VideoEncode) -> RemuxSpec {
    keeping(
        probe,
        VideoIntents {
            encode: Some(encode),
            ..VideoIntents::default()
        },
    )
}

/// `spec` with its audio, track 1, moved by 40 ms. The mux makes the sync.
/// The job goes through mkvmerge where the audio's entry has no
/// TrackNumber (`kept_by_mkvmerge`)
pub(super) fn with_the_audio_synced(mut spec: RemuxSpec) -> RemuxSpec {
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

/// `probe` with the entry of its audio, track 1, without a TrackNumber.
/// remuxkit's muxer takes a Matroska file's track by its TrackNumber, so a
/// job that keeps the audio goes through mkvmerge
pub(super) fn kept_by_mkvmerge(probe: &MediaInfo) -> MediaInfo {
    let mut probe = probe.clone();
    probe.tracks[1].common_mut().unwrap().number = None;

    probe
}

/// The film's audio, track 1, encoded to FLAC
pub(super) fn flac_audio() -> TrackTransform {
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

/// The mux that is the only step of `graph`
pub(super) fn the_mux(graph: &Graph) -> &Mux {
    let order = graph.order().unwrap();
    let [only] = order[..] else {
        panic!("one step, got {:?}", steps(graph));
    };
    let Step::Mux(mux) = &graph[only].step else {
        panic!("a mux, got {:?}", steps(graph));
    };

    mux
}

/// The one encode that the mux of `graph` runs
pub(super) fn the_encode(graph: &Graph) -> &Encoding {
    let mut encodings = the_mux(graph).encodings();
    let (Some(encoding), None) = (encodings.next(), encodings.next()) else {
        panic!("one encode, got {:?}", steps(graph));
    };

    encoding
}

/// The title and the engine of each step, in the order they run
fn steps(graph: &Graph) -> Vec<String> {
    let order = graph.order().unwrap();
    let steps = order.iter().map(|&node| &graph[node].step);

    steps.map(crate::ops::graph::step_label).collect()
}

/// What `remux::verify` reports of `output`, written for `spec` from
/// `probe`
fn verified(spec: &RemuxSpec, probe: &MediaInfo, output: &MediaInfo) -> Vec<String> {
    let divergences = remux::verify(spec, &plan_context(probe), output, &[]);

    divergences.iter().map(ToString::to_string).collect()
}

#[test]
fn a_kept_encode_without_a_carry_is_taken_from_the_scratch_file() {
    let probe = plain_film();
    let spec = with_the_audio_synced(encoding(&probe, svt_av1_encode()));
    let graph = compiled(&spec, &kept_by_mkvmerge(&probe));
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
    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, x265_encode())),
        &kept_by_mkvmerge(&probe),
    );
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
fn a_kept_av1_encode_with_a_carry_is_taken_from_a_matroska_copy_of_its_encode() {
    let probe = film();
    // ffmpeg writes Quick Sync's AV1 into its scratch file, which it can
    // seek in. The carry reads it there, as it reads SVT-AV1's
    let encodes = [
        (svt_av1_encode(), "video-kept-av1-with-carry"),
        (qsv_av1_encode(), "video-kept-av1-qsv-with-carry"),
    ];
    for (encode, snapshot) in encodes {
        let mut spec = encoding(&probe, encode);
        spec.transforms.push(flac_audio());
        let graph = compiled(&with_the_audio_synced(spec), &kept_by_mkvmerge(&probe));
        let expected = [
            "encode (ffmpeg)",
            "convert (dolby_vision)",
            "remux (mkvmerge)",
        ];
        assert_eq!(steps(&graph), expected, "{snapshot}");
        let order = graph.order().unwrap();
        let (carry, remux) = (&graph[order[1]], &graph[order[2]]);

        // the copy holds the video alone. The audio stays in ffmpeg's
        // scratch file, and mkvmerge reads the copy as a file ffmpeg wrote
        let scratch = "out.mkv.remuxkit-tmp.0.mkv";
        let (copy, times) = ("out.mkv.remuxkit-tmp.1.mkv", "out.mkv.remuxkit-tmp.1.txt");
        assert_eq!(carry.reads, paths(&["in.mkv", scratch]), "{snapshot}");
        assert_eq!(carry.writes, paths(&[copy, times]), "{snapshot}");
        assert_eq!(remux.reads, paths(&["in.mkv", copy, scratch, times]));
        let Step::Carry(carry) = &carry.step else {
            panic!("a carry");
        };
        assert_eq!(carry.output_format, StreamFormat::Matroska);
        assert_eq!(carry.encoded, Some((PathBuf::from(scratch), 1)));
        let [record] = &carry.mappings[..] else {
            panic!("one mapping");
        };
        assert_eq!(record.extra_data[..5], RECORD_10_1_AT_LEVEL_6, "{snapshot}");
        insta::assert_snapshot!(snapshot, render(&graph));
    }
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
    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, cropped)),
        &kept_by_mkvmerge(&probe),
    );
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
fn an_av1_encode_into_webm_carries_the_hdr10plus_and_leaves_the_tracks_own_rpus_out() {
    let probe = film();
    let mut spec = encoding(&probe, svt_av1_encode());
    spec.destination = Destination::new_file("out.webm");
    spec.select_tracks(&[VIDEO]).unwrap();
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), ["encode (remuxkit, dolby_vision, ffmpeg)"]);

    // a WebM file holds no record, so no RPU goes in either
    let carry = the_encode(&graph).carry.as_ref().expect("a carry");
    let target = carry.dolby_vision.as_ref().map(|dv| dv.target);
    assert_eq!((target, &carry.hdr10plus), (Some(DvTarget::Removed), &None));
    assert!(carry.mappings.is_empty());
}

#[test]
fn a_kept_and_extracted_encode_is_made_once() {
    let plain = plain_film();
    // without a carry, the extraction step writes the file out of the
    // scratch file
    let mut spec = encoding(&plain, svt_av1_encode());
    spec.extracts = vec![Extraction::track(VIDEO, "in.ivf")];
    let graph = compiled(&spec, &kept_by_mkvmerge(&plain));
    let expected = ["encode (ffmpeg)", "extract (remuxkit)", "remux (mkvmerge)"];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let scratch = "out.mkv.remuxkit-tmp.0.mkv";
    assert_eq!(graph[order[1]].reads, paths(&[scratch]));
    assert_eq!(graph[order[1]].writes, paths(&["in.ivf"]));

    // an AV1 carry writes a Matroska copy of the encode, which mkvmerge
    // takes the track from. The carry writes the extraction beside it
    let probe = kept_by_mkvmerge(&film());
    let mut spec = encoding(&probe, svt_av1_encode());
    spec.extracts = vec![Extraction::track(VIDEO, "in.ivf")];
    let graph = compiled(&spec, &probe);
    let expected = [
        "encode (ffmpeg)",
        "convert (dolby_vision)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let (copy, times) = ("out.mkv.remuxkit-tmp.1.mkv", "out.mkv.remuxkit-tmp.1.txt");
    assert_eq!(graph[order[1]].writes, paths(&[copy, times, "in.ivf"]));
    assert_eq!(graph[order[2]].reads, paths(&["in.mkv", copy, times]));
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
    let extracting = |probe: &MediaInfo, encode: VideoEncode, path: &str| {
        let mut spec = encoding(probe, encode);
        spec.destination = Destination::Untouched;
        spec.tracks.clear();
        spec.extracts = vec![Extraction::track(VIDEO, path)];
        compiled(&spec, probe)
    };

    // without a carry, ffmpeg writes the file itself
    let graph = extracting(&plain_film(), svt_av1_encode(), "in.ivf");
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);
    assert!(graph.scratch().is_empty());

    // so does Quick Sync's AV1, which needs no rewrap into a file. The
    // sequence headers are all an IVF file holds of the siting and the
    // colour
    let mut sited = plain_film();
    edit_video(&mut sited, with_topleft_bt2020);
    let graph = extracting(&sited, qsv_av1_encode(), "in.ivf");
    assert_eq!(steps(&graph), ["encode (ffmpeg)"]);
    assert!(graph.scratch().is_empty());
    insta::assert_snapshot!("video-extracted-only-av1-qsv", render(&graph));

    // the carry reads the encode out of a scratch file, and needs no
    // times for mkvmerge. It writes AV1 as IVF, in the track's frame rate
    let mut rated = film();
    edit_video(&mut rated, |video| {
        video.frame_rate = Some(Rational {
            num: 24000,
            den: 1001,
        });
    });
    let graph = extracting(&rated, svt_av1_encode(), "in.ivf");
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "convert (dolby_vision)"]);
    let order = graph.order().unwrap();
    assert_eq!(graph[order[1]].writes, paths(&["in.ivf"]));
    let Step::Carry(carry) = &graph[order[1]].step else {
        panic!("a carry");
    };
    assert_eq!(carry.output_format, StreamFormat::Ivf);
    assert_eq!(carry.frame_rate, Some((24000, 1001)));
    insta::assert_snapshot!("video-extracted-only", render(&graph));

    // the carry reads Quick Sync's AV1 out of its scratch file as it reads
    // SVT-AV1's
    let graph = extracting(&rated, qsv_av1_encode(), "in.ivf");
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "convert (dolby_vision)"]);
    let order = graph.order().unwrap();
    let Step::Carry(carry) = &graph[order[1]].step else {
        panic!("a carry");
    };
    assert_eq!(carry.output_format, StreamFormat::Ivf);
    insta::assert_snapshot!("video-extracted-only-av1-qsv-with-carry", render(&graph));

    let graph = extracting(&film(), x265_encode(), "in.hevc");
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "convert (dolby_vision)"]);
    let order = graph.order().unwrap();
    assert_eq!(graph[order[1]].writes, paths(&["in.hevc"]));
    insta::assert_snapshot!("video-extracted-only-with-carry", render(&graph));
}

/// In a job mkvmerge keeps, the encodes of a source's video and audio are
/// one ffmpeg run of the source
#[test]
fn the_video_and_the_audio_of_one_source_share_its_run_in_a_job_mkvmerge_keeps() {
    let probe = plain_film();
    let mut spec = encoding(&probe, svt_av1_encode());
    spec.transforms.push(flac_audio());
    let graph = compiled(&with_the_audio_synced(spec), &kept_by_mkvmerge(&probe));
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
    let graph = compiled(
        &with_the_audio_synced(keeping(&probe, measured.clone())),
        &kept_by_mkvmerge(&probe),
    );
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

    // the mux's encode measures the same picture, and its carry reads the
    // JSON
    let graph = compiled(&keeping(&probe, measured), &probe);
    let expected = [
        "measure (ffmpeg)",
        "encode (remuxkit, dolby_vision, ffmpeg)",
    ];
    assert_eq!(steps(&graph), expected);
    let order = graph.order().unwrap();
    let Step::MeasureHdr10Plus(measurement) = &graph[order[0]].step else {
        panic!("a measurement");
    };
    assert_eq!(measurement.filters, filters);
    assert!(graph[order[1]].reads.contains(&measurement.files.json));
    let Step::Mux(mux) = &graph[order[1]].step else {
        panic!("a mux");
    };
    let [carry] = &mux
        .encodings()
        .filter_map(|e| e.carry.as_ref())
        .collect::<Vec<_>>()[..]
    else {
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
    let graph = compiled(
        &with_the_audio_synced(keeping(&probe, generated)),
        &kept_by_mkvmerge(&probe),
    );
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

/// In a job mkvmerge keeps, an encode of a picture without dynamic
/// metadata is ffmpeg's run alone, with no pass beside it
#[test]
fn an_encode_that_carries_nothing_has_no_chain_in_a_job_mkvmerge_keeps() {
    let mut probe = film();
    edit_video(&mut probe, |video| {
        video.rpu = None;
        video.bitstream = None;
    });

    // a picture without dynamic metadata, encoded to HEVC
    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, x265_encode())),
        &kept_by_mkvmerge(&probe),
    );
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
}

#[test]
fn a_gpu_encode_that_carries_nothing_dynamic_gets_its_static_values_from_a_pass_of_its_own() {
    let probe = static_film();
    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, nvenc_encode())),
        &kept_by_mkvmerge(&probe),
    );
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
    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, x265_encode())),
        &kept_by_mkvmerge(&probe),
    );
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
}

#[test]
fn a_gpu_encode_carries_its_static_values_beside_its_dynamic_metadata() {
    let mut probe = film();
    edit_video(&mut probe, with_static_values);
    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, nvenc_encode())),
        &kept_by_mkvmerge(&probe),
    );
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
    let carry = the_encode(&graph).carry.as_ref().expect("a carry");
    assert_eq!(carry.gpu_stream_patch, Some(P3_1000_PATCH));
}

#[test]
fn the_mux_writes_the_static_values_of_a_gpu_encode_that_carries_nothing_dynamic() {
    let probe = static_film();
    let graph = compiled(&encoding(&probe, nvenc_encode()), &probe);
    assert_eq!(steps(&graph), ["encode (remuxkit, ffmpeg)"]);

    // no carry, so the encode keeps its own times and gets no mapping
    let encoding = the_encode(&graph);
    assert_eq!(encoding.carry, None);
    assert_eq!(encoding.gpu_stream_patch, Some(P3_1000_PATCH));
    insta::assert_snapshot!("mux-video-static-hdr10", render(&graph));
}

#[test]
fn the_static_values_of_nvencs_av1_are_written_on_both_routes() {
    let probe = static_film();
    let nvenc_av1 = VideoEncode {
        codec: VideoCodec::Av1,
        quality: 26,
        ..nvenc_encode()
    };

    let graph = compiled(&encoding(&probe, nvenc_av1), &probe);
    assert_eq!(steps(&graph), ["encode (remuxkit, ffmpeg)"]);
    assert_eq!(the_encode(&graph).gpu_stream_patch, Some(P3_1000_PATCH));

    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, nvenc_av1)),
        &kept_by_mkvmerge(&probe),
    );
    let expected = [
        "encode (ffmpeg)",
        "write hdr10 (remuxkit)",
        "remux (mkvmerge)",
    ];
    assert_eq!(steps(&graph), expected);
}

#[test]
fn an_ivf_stream_takes_the_shape_of_its_pixels_on_mkvmerges_command_line() {
    let mut probe = static_film();
    edit_video(&mut probe, |video| {
        video.sample_aspect = Some(Rational { num: 4, den: 3 });
    });
    let (width, height) = probe.video(0).unwrap().shown_size();
    let display_size = |encode| {
        let spec = with_the_audio_synced(encoding(&probe, encode));
        let args = last_remux_args(&compiled(&spec, &kept_by_mkvmerge(&probe)));
        let at = args.iter().position(|arg| arg == "--display-dimensions");

        at.map(|at| args[at + 1].clone())
    };

    let nvenc_av1 = VideoEncode {
        codec: VideoCodec::Av1,
        quality: 26,
        ..nvenc_encode()
    };
    let shown = format!("0:{}x{height}", width * 4 / 3);
    assert_eq!(display_size(nvenc_av1), Some(shown));

    // an HEVC stream states the shape itself
    assert_eq!(display_size(nvenc_encode()), None);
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
    let encoding = the_encode(&graph);
    assert_eq!(encoding.carry, None);
    assert_eq!(encoding.gpu_stream_patch, Some(P3_1000_PATCH));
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
    let from_avc = with_the_audio_synced(encoding(&avc, nvenc_encode()));
    assert_eq!(steps_of(&kept_by_mkvmerge(&avc), from_avc), expected);
}

#[test]
fn an_amf_encode_takes_the_sources_siting_from_the_pass() {
    let mut probe = film();
    edit_video(&mut probe, |video| {
        without_dynamic_metadata(video);
        with_topleft_bt2020(video);
    });
    let amf = amf_encode();
    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, amf)),
        &kept_by_mkvmerge(&probe),
    );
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
    let graph = compiled(
        &with_the_audio_synced(encoding(&probe, amf)),
        &kept_by_mkvmerge(&probe),
    );
    assert_eq!(steps(&graph)[1], "write hdr10 (remuxkit)");
}

#[test]
fn a_quick_sync_av1_encode_writes_its_siting_and_static_values_without_a_pass() {
    let mut probe = static_film();
    edit_video(&mut probe, with_topleft_bt2020);
    let spec = with_the_audio_synced(encoding(&probe, qsv_av1_encode()));
    let graph = compiled(&spec, &kept_by_mkvmerge(&probe));

    // av1_metadata writes the siting, and av1_qsv the static values of the
    // frames, so no pass writes into the stream
    assert_eq!(steps(&graph), ["encode (ffmpeg)", "remux (mkvmerge)"]);
    insta::assert_snapshot!("video-kept-av1-qsv-siting", render(&graph));
}

#[test]
fn the_mux_takes_a_kept_video_encode() {
    let probe = static_film();
    let graph = compiled(&encoding(&probe, svt_av1_encode()), &probe);
    assert_eq!(steps(&graph), ["encode (remuxkit, ffmpeg)"]);

    // the picture has no dynamic metadata, so the mux carries none
    let mux = the_mux(&graph);
    assert!(mux.converted().next().is_none());
    let encoding = the_encode(&graph);
    assert_eq!(encoding.carry, None);
    assert_eq!(
        (encoding.fed_number, encoding.run.label.as_str()),
        (1, "video #0")
    );
    insta::assert_snapshot!("mux-video", render(&graph));
}

#[test]
fn the_mux_rewraps_quick_syncs_av1_into_matroska_with_a_second_ffmpeg() {
    let probe = plain_film();
    let graph = compiled(&encoding(&probe, qsv_av1_encode()), &probe);
    assert_eq!(steps(&graph), ["encode (remuxkit, ffmpeg)"]);

    // the snapshot shows the encode's NUT and the rewrap's arguments
    assert!(the_encode(&graph).run.rewrap.is_some());
    insta::assert_snapshot!("mux-video-av1-qsv", render(&graph));

    // the encode writes each other encoder's Matroska itself
    let graph = compiled(&encoding(&probe, svt_av1_encode()), &probe);
    assert_eq!(the_encode(&graph).run.rewrap, None);
}

#[test]
fn the_mux_carries_the_metadata_of_a_kept_encode() {
    let probe = film();
    let graph = compiled(&encoding(&probe, x265_encode()), &probe);
    assert_eq!(steps(&graph), ["encode (remuxkit, dolby_vision, ffmpeg)"]);

    // the mux hands the carry the frames, so the carry names no file
    let carry = the_encode(&graph).carry.as_ref().expect("a carry");
    assert_eq!((carry.track, carry.name.as_str()), (1, "video #0"));
    let files = (&carry.encoded, &carry.output, &carry.timestamps);
    assert_eq!(files, (&None, &None, &None));

    // the entry of the encoded track gets the Dolby Vision record of the
    // RPUs the carry writes
    assert_eq!(carry.mappings.len(), 1);
    insta::assert_snapshot!("mux-video-with-carry", render(&graph));
}

#[test]
fn the_mux_carries_the_metadata_of_a_kept_av1_encode_with_a_record_of_profile_10() {
    let probe = film();
    // the carry takes the frames the second ffmpeg returns of Quick Sync's
    // AV1, as it takes SVT-AV1's
    let encodes = [
        (svt_av1_encode(), None),
        (qsv_av1_encode(), Some("mux-video-av1-qsv-with-carry")),
    ];
    for (encode, snapshot) in encodes {
        let case = encode.encoder.label();
        let graph = compiled(&encoding(&probe, encode), &probe);
        let expected = ["encode (remuxkit, dolby_vision, ffmpeg)"];
        assert_eq!(steps(&graph), expected, "{case}");

        let encoding = the_encode(&graph);
        let carry = encoding.carry.as_ref().expect("a carry");
        let rewrapped = encode.encoder == VideoEncoder::Qsv;
        assert_eq!(encoding.run.rewrap.is_some(), rewrapped, "{case}");
        assert_eq!(carry.codec, VideoCodec::Av1);
        assert_eq!((&carry.dolby_vision, &carry.hdr10plus), (&None, &None));

        let [record] = &carry.mappings[..] else {
            panic!("one mapping");
        };
        assert_eq!(record.id_type, u64::from(u32::from_be_bytes(*b"dvvC")));
        assert_eq!(record.extra_data[..5], RECORD_10_1_AT_LEVEL_6, "{case}");
        if let Some(snapshot) = snapshot {
            insta::assert_snapshot!(snapshot, render(&graph));
        }
    }
}

#[test]
fn an_av1_encode_carries_the_tracks_own_hdr10plus_only_from_its_first_frame() {
    // the film's first frame has no HDR10+, so the carry writes none of the
    // track's own into AV1
    let mut probe = film();
    edit_video(&mut probe, |video| {
        video.bitstream.as_mut().unwrap().hdr10plus = false;
    });
    let carried = |encode: VideoEncode| {
        let graph = compiled(&encoding(&probe, encode), &probe);
        let carry = the_encode(&graph).carry.as_ref().expect("a carry");
        carry.hdr10plus.clone()
    };

    assert_eq!(carried(svt_av1_encode()), Some(Hdr10Plus::Drop));
    assert_eq!(carried(x265_encode()), None);
}

/// The film's static values without a luminance, as a swapped floor and
/// peak leave a mastering display
const WITHOUT_LUMINANCE: Hdr10Info = Hdr10Info {
    min_luminance: None,
    max_luminance: None,
    ..P3_1000_PROBED
};

/// The film with a mastering display of no valid luminance. Its frames keep
/// the display's primaries and their light levels. Its header holds a
/// MaxCLL and a MaxFALL of 0. Its RPUs' L6 says 1000 cd/m²
fn film_mastered_by_level6() -> MediaInfo {
    let mut probe = film();
    edit_video(&mut probe, |video| {
        video.hdr10 = Some(Hdr10Info {
            max_cll: Some(0),
            max_fall: Some(0),
            ..WITHOUT_LUMINANCE
        });
        video.bitstream.as_mut().unwrap().hdr10 = Some(WITHOUT_LUMINANCE);
        video.rpu.as_mut().unwrap().level6 = Some(LEVEL6_1000);
        let header = video.header.as_mut().unwrap();
        (header.max_content_light, header.max_frame_light) = (Some(0), Some(0));
    });

    probe
}

/// The value `graph`'s video encode gives `option`, in the mux or in a run
/// of its own
fn encode_option(graph: &Graph, option: &str) -> Option<String> {
    let order = graph.order().unwrap();
    let args = order.iter().find_map(|&node| match &graph[node].step {
        Step::Mux(mux) => Some(&mux.encodings().next()?.run.args),
        Step::Encode { args, .. } => Some(args),
        _ => None,
    })?;
    let at = args.iter().position(|arg| arg == option)?;

    Some(args[at + 1].to_string_lossy().into_owned())
}

#[test]
fn an_av1_encode_takes_its_mastering_display_from_l6_when_its_track_gives_none() {
    let probe = film_mastered_by_level6();
    let encoder_params = |spec: &RemuxSpec, probe: &MediaInfo, option: &str| {
        encode_option(&compiled(spec, probe), option)
    };
    let svt_av1 = encoding(&probe, svt_av1_encode());

    // L6's luminances with the track's primaries. The light levels of the
    // track's frames stay
    assert_eq!(
        encoder_params(&svt_av1, &probe, "-svtav1-params:v:0").as_deref(),
        Some(
            "mastering-display=G(0.265,0.69)B(0.15,0.06)R(0.68,0.32)WP(0.3127,0.329)\
             L(1000,0.0001):content-light=1000,400"
        )
    );
    // RPUs the encode leaves out give no L6
    let removed = keeping(
        &probe,
        VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
            encode: Some(svt_av1_encode()),
            ..VideoIntents::default()
        },
    );
    assert_eq!(encoder_params(&removed, &probe, "-svtav1-params:v:0"), None);
    let mut into_webm = svt_av1.clone();
    into_webm.destination = Destination::new_file("out.webm");
    into_webm.select_tracks(&[VIDEO]).unwrap();
    assert_eq!(
        encoder_params(&into_webm, &probe, "-svtav1-params:v:0"),
        None
    );
    // a track with a whole display keeps its own
    let mut mastered = probe.clone();
    edit_video(&mut mastered, with_static_values);
    let svt_av1_of_mastered = encoding(&mastered, svt_av1_encode());
    let mastered_params = encoder_params(&svt_av1_of_mastered, &mastered, "-svtav1-params:v:0");
    assert_eq!(mastered_params, None);

    // mkvmerge's route passes the header on as it is, as the mux keeps it
    let graph = compiled(
        &with_the_audio_synced(svt_av1.clone()),
        &kept_by_mkvmerge(&probe),
    );
    let order = graph.order().unwrap();
    let Step::Remux { args } = &graph[order[order.len() - 1]].step else {
        panic!("a remux last");
    };
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into()).collect();
    for pair in [["--max-content-light", "0:0"], ["--max-frame-light", "0:0"]] {
        assert!(args.windows(2).any(|w| w == pair), "{args:?}");
    }

    // verify expects the display L6 gives in the frames, and the source's
    // header
    let mut av1 = probe.clone();
    edit_video(&mut av1, |video| {
        video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
        video.dovi.as_mut().unwrap().profile = 10;
        let written = Hdr10Info {
            min_luminance: Some(2.0 * AV1_FLOOR_STEP),
            max_luminance: Some(1000.0),
            ..P3_1000_PROBED
        };
        as_av1_in_matroska(video, written);
        video.bitstream.as_mut().unwrap().hdr10 = Some(written);
    });
    assert_eq!(verified(&svt_av1, &probe, &av1), Vec::<String>::new());
    let mut without_display = av1.clone();
    edit_video(&mut without_display, |video| {
        as_av1_in_matroska(video, WITHOUT_LUMINANCE);
        video.bitstream.as_mut().unwrap().hdr10 = Some(WITHOUT_LUMINANCE);
    });
    assert_eq!(
        verified(&svt_av1, &probe, &without_display),
        [
            "track 0 mastering display floor: expected 0.0001 nits, got (none)",
            "track 0 mastering display peak: expected 1000 nits, got (none)",
            "track 0 mastering display in the stream: expected R(0.68, 0.32) G(0.265, 0.69) \
             B(0.15, 0.06) WP(0.3127, 0.329) 0.0001 to 1000 nits, got (none)",
        ]
    );

    // a GPU's AV1 encoder takes no option for the values. Its carry writes
    // them into the key units. The frames lose their own on the way to the
    // encoder, so it writes none into its stream or its av1C
    let qsv_av1 = encoding(&probe, qsv_av1_encode());
    let graph = compiled(&qsv_av1, &probe);
    assert_eq!(encode_option(&graph, "-svtav1-params:v:0"), None);
    let filters = encode_option(&graph, "-filter:v:0").expect("the encode's filters");
    let deleted = "sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA,\
                   sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL";
    assert!(filters.contains(deleted), "{filters}");
    let carry = the_encode(&graph).carry.as_ref().expect("a carry");
    let from_level6 = Hdr10Info {
        min_luminance: Some(0.0001),
        max_luminance: Some(1000.0),
        ..P3_1000_PROBED
    };
    let patch = carry.gpu_stream_patch.expect("the carry writes the values");
    assert_eq!(patch.static_hdr10, Some(StaticHdr10::from(from_level6)));
    insta::assert_snapshot!("video-kept-av1-qsv-level6", render(&graph));
    // through mkvmerge too
    let graph = compiled(
        &with_the_audio_synced(qsv_av1.clone()),
        &kept_by_mkvmerge(&probe),
    );
    let order = graph.order().unwrap();
    let Step::Carry(carry) = &graph[order[1]].step else {
        panic!("a carry");
    };
    assert_eq!(carry.gpu_stream_patch, Some(patch));

    // verify expects L6's display in the stream, as of SVT-AV1's. A stream
    // with the frames' light level alone lost it
    assert_eq!(verified(&qsv_av1, &probe, &av1), Vec::<String>::new());
    let mut from_frames = probe.clone();
    edit_video(&mut from_frames, |video| {
        video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
        video.dovi.as_mut().unwrap().profile = 10;
        let light_level = Hdr10Info {
            max_cll: Some(1000),
            max_fall: Some(400),
            ..Hdr10Info::default()
        };
        as_av1_in_matroska(video, light_level);
    });
    let lost = "track 0 mastering display in the stream: expected R(0.68, 0.32) G(0.265, 0.69) \
                B(0.15, 0.06) WP(0.3127, 0.329) 0.0001 to 1000 nits, got (none)";
    let verified_qsv = verified(&qsv_av1, &probe, &from_frames);
    assert!(
        verified_qsv.iter().any(|line| line == lost),
        "{verified_qsv:?}"
    );
}

/// The arguments of the last remux of `graph`
fn last_remux_args(graph: &Graph) -> Vec<String> {
    let order = graph.order().unwrap();
    let Step::Remux { args } = &graph[order[order.len() - 1]].step else {
        panic!("a remux last");
    };

    args.iter().map(|a| a.to_string_lossy().into()).collect()
}

#[test]
fn mkvmerge_passes_on_the_light_level_a_pass_writes_into_a_gpus_av1() {
    // the film's header holds no light level
    let mut probe = film_mastered_by_level6();
    edit_video(&mut probe, |video| {
        let header = video.header.as_mut().unwrap();
        (header.max_content_light, header.max_frame_light) = (None, None);
    });
    let remuxed = |probe: &MediaInfo, encode| {
        let spec = with_the_audio_synced(encoding(probe, encode));
        last_remux_args(&compiled(&spec, &kept_by_mkvmerge(probe)))
    };
    let passes = |args: &[String], [max_cll, max_fall]: [&str; 2]| {
        let pairs = [
            ["--max-content-light", max_cll],
            ["--max-frame-light", max_fall],
        ];
        pairs.iter().all(|pair| args.windows(2).any(|w| w == pair))
    };

    // the frames lose their light level on the way to Quick Sync, and the
    // pass writes it back into the stream
    let qsv_args = remuxed(&probe, qsv_av1_encode());
    assert!(passes(&qsv_args, ["0:1000", "0:400"]), "{qsv_args:?}");
    // SVT-AV1's frames keep theirs, which ffmpeg's track entry holds
    let svt_args = remuxed(&probe, svt_av1_encode());
    let light_option = |arg: &String| arg == "--max-content-light";
    assert!(!svt_args.iter().any(light_option), "{svt_args:?}");

    // frames without a light level take L6's
    let mut unlit = probe.clone();
    edit_video(&mut unlit, |video| {
        let frame = video.bitstream.as_mut().unwrap().hdr10.as_mut().unwrap();
        (frame.max_cll, frame.max_fall) = (None, None);
    });
    let qsv_args = remuxed(&unlit, qsv_av1_encode());
    assert!(passes(&qsv_args, ["0:800", "0:300"]), "{qsv_args:?}");

    // a light level the header holds stays
    let qsv_args = remuxed(&film_mastered_by_level6(), qsv_av1_encode());
    assert!(passes(&qsv_args, ["0:0", "0:0"]), "{qsv_args:?}");
}

#[test]
fn an_l6_floor_of_0_is_written_and_verified_as_a_floor_of_0_nits() {
    let mut probe = film_mastered_by_level6();
    edit_video(&mut probe, |video| {
        let level6 = video.rpu.as_mut().unwrap().level6.as_mut().unwrap();
        level6.min_display_mastering_luminance = 0;
    });
    let svt_av1 = encoding(&probe, svt_av1_encode());

    let params = encode_option(&compiled(&svt_av1, &probe), "-svtav1-params:v:0");
    let params = params.expect("SVT-AV1's parameters");
    assert!(params.contains("L(1000,0):"), "{params}");

    // the stream holds a floor of 0, which verify expects
    let written = |floor| {
        let mut av1 = probe.clone();
        edit_video(&mut av1, |video| {
            video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
            video.dovi.as_mut().unwrap().profile = 10;
            let written = Hdr10Info {
                min_luminance: floor,
                max_luminance: floor.map(|_| 1000.0),
                ..P3_1000_PROBED
            };
            as_av1_in_matroska(video, written);
            video.bitstream.as_mut().unwrap().hdr10 = Some(written);
        });
        av1
    };
    assert_eq!(
        verified(&svt_av1, &probe, &written(Some(0.0))),
        Vec::<String>::new()
    );
    assert_eq!(
        verified(&svt_av1, &probe, &written(None)),
        [
            "track 0 mastering display floor: expected 0 nits, got (none)",
            "track 0 mastering display peak: expected 1000 nits, got (none)",
            "track 0 mastering display in the stream: expected R(0.68, 0.32) G(0.265, 0.69) \
             B(0.15, 0.06) WP(0.3127, 0.329) 0 to 1000 nits, got (none)",
        ]
    );
}

#[test]
fn an_x265_encode_takes_its_mastering_display_from_l6_when_its_track_gives_none() {
    let probe = film_mastered_by_level6();
    let x265 = encoding(&probe, x265_encode());

    // L6's luminances with the track's primaries, in x265's steps of 0.00002
    // and 0.0001 nits. The light levels of the track's frames stay
    assert_eq!(
        encode_option(&compiled(&x265, &probe), "-x265-params:v:0").as_deref(),
        Some(
            "master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)\
             L(10000000,1):max-cll=1000,400"
        )
    );
    let from_level6 = Hdr10Info {
        min_luminance: Some(0.0001),
        max_luminance: Some(1000.0),
        ..P3_1000_PROBED
    };
    // the pass of a GPU's HEVC writes them in the encoder's place
    let nvenc = encoding(&probe, nvenc_encode());
    let graph = compiled(&nvenc, &probe);
    assert_eq!(encode_option(&graph, "-x265-params:v:0"), None);
    let carry = the_encode(&graph).carry.as_ref().expect("a carry");
    let patch = carry.gpu_stream_patch.expect("the carry writes the values");
    assert_eq!(patch.static_hdr10, Some(StaticHdr10::from(from_level6)));

    // verify expects the display L6 gives in the frames, of either encoder
    let written = |display: Hdr10Info| {
        let mut hevc = probe.clone();
        edit_video(&mut hevc, |video| {
            video.bitstream.as_mut().unwrap().hdr10 = Some(display);
        });
        hevc
    };
    for spec in [&x265, &nvenc] {
        assert_eq!(
            verified(spec, &probe, &written(from_level6)),
            Vec::<String>::new()
        );
        assert_eq!(
            verified(spec, &probe, &written(WITHOUT_LUMINANCE)),
            [
                "track 0 mastering display floor: expected 0.0001 nits, got (none)",
                "track 0 mastering display peak: expected 1000 nits, got (none)",
            ]
        );
    }
}

#[test]
fn the_mux_runs_an_ffmpeg_for_each_encoded_track() {
    let probe = film();
    let mut spec = encoding(&probe, x265_encode());
    spec.transforms.push(flac_audio());
    let graph = compiled(&spec, &probe);
    assert_eq!(steps(&graph), ["encode (remuxkit, dolby_vision, ffmpeg)"]);
    let names: Vec<&str> = (the_mux(&graph).encodings())
        .map(|encoding| encoding.run.label.as_str())
        .collect();
    assert_eq!(names, ["video #0", "audio #1"]);
    insta::assert_snapshot!("mux-video-and-audio", render(&graph));
}

#[test]
fn a_video_encode_goes_to_the_mux_unless_its_track_is_an_mp4_files() {
    let probe = film();
    let last_step = |spec: &RemuxSpec| steps(&compiled(spec, &probe)).pop().unwrap();
    let encoded_by_the_mux = "encode (remuxkit, dolby_vision, ffmpeg)";

    // the tap of the kept track writes its file
    let mut extracted = encoding(&probe, svt_av1_encode());
    extracted.extracts = vec![Extraction::track(VIDEO, "in.ivf")];
    assert_eq!(last_step(&extracted), encoded_by_the_mux);

    // the mux moves a track's times
    let synced = with_the_audio_synced(encoding(&probe, svt_av1_encode()));
    assert_eq!(last_step(&synced), encoded_by_the_mux);

    // the mux feeds an MP4 file's track to no encode
    let mut mp4 = probe.clone();
    mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let mut from_mp4 = encoding(&mp4, svt_av1_encode());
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

    // the pass reads no MP4 file, so nothing is carried from one
    let mut mp4 = probe.clone();
    mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let spec = encoding(&mp4, x265_encode());
    assert_eq!(verified(&spec, &mp4, &probe), carried);
    let mut hevc = probe.clone();
    edit_video(&mut hevc, without_dynamic_metadata);
    assert_eq!(verified(&spec, &mp4, &hevc), Vec::<String>::new());
}

#[test]
fn an_av1_encode_into_webm_is_verified_to_hold_its_hdr10plus_and_none_of_its_rpus() {
    let probe = film();
    let mut spec = encoding(&probe, svt_av1_encode());
    spec.destination = Destination::new_file("out.webm");
    spec.select_tracks(&[VIDEO]).unwrap();
    let mut av1 = probe.clone();
    av1.tracks.truncate(1);
    edit_video(&mut av1, |video| {
        as_av1_in_matroska(video, Hdr10Info::default());
    });
    assert_eq!(
        verified(&spec, &probe, &av1),
        [
            "track 0 Dolby Vision: expected (none), got P8.1",
            "track 0 RPU: expected (none), got present",
        ]
    );

    edit_video(&mut av1, |video| {
        without_dynamic_metadata(video);
        video.bitstream.as_mut().unwrap().hdr10plus = true;
    });
    assert_eq!(verified(&spec, &probe, &av1), Vec::<String>::new());
}

#[test]
fn an_ivf_of_an_av1_encode_is_verified_by_its_first_rpu_and_its_hdr10plus() {
    let probe = film();
    let source = probe.video(0).unwrap();
    let intents = Intents::Video(VideoIntents {
        encode: Some(svt_av1_encode()),
        ..VideoIntents::default()
    });
    let ivf = ContainerInfo {
        format: Some("ivf".to_owned()),
        ..ContainerInfo::default()
    };
    let files = HdrMetadataFiles::new();
    let checked = |written: &VideoTrack| {
        let found = transform::check(
            &intents,
            source,
            &probe.container,
            written,
            &ivf,
            &files,
            false,
            false,
        );
        found.iter().map(ToString::to_string).collect::<Vec<_>>()
    };

    // an IVF file holds no record, so the RPUs alone say 10
    let mut written = source.clone();
    written.common.codec = "av1".to_owned();
    written.hdr = HdrFormat::DolbyVision(DvProfile::Other(10));
    written.dovi = None;
    assert_eq!(checked(&written), Vec::<String>::new());

    written.rpu = None;
    written.bitstream.as_mut().unwrap().hdr10plus = false;
    assert_eq!(
        checked(&written),
        [
            "RPU profile: expected 8, got (none)",
            "HDR10+: expected present, got (none)",
        ]
    );
}

#[test]
fn an_av1_encode_in_the_mux_is_verified_to_hold_a_record_of_10_and_its_rpus_own_profile() {
    let probe = film();
    let spec = encoding(&probe, svt_av1_encode());
    let mut av1 = probe.clone();
    edit_video(&mut av1, |video| {
        as_av1_in_matroska(video, Hdr10Info::default());
        video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
        let record = video.dovi.as_mut().unwrap();
        record.profile = 10;
    });
    assert_eq!(verified(&spec, &probe, &av1), Vec::<String>::new());

    // the record of the source's profile, a record of another colour, no
    // record, and RPUs that went missing
    let mut recorded_8 = av1.clone();
    edit_video(&mut recorded_8, |video| {
        video.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
    });
    assert_eq!(
        verified(&spec, &probe, &recorded_8),
        ["track 0 Dolby Vision: expected P10.1, got P8.1"]
    );
    let mut recorded_10_4 = av1.clone();
    edit_video(&mut recorded_10_4, |video| {
        video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 4 });
    });
    assert_eq!(
        verified(&spec, &probe, &recorded_10_4),
        ["track 0 Dolby Vision: expected P10.1, got P10.4"]
    );
    let mut without_record = av1.clone();
    edit_video(&mut without_record, |video| {
        video.hdr = HdrFormat::DolbyVision(DvProfile::Other(10));
        video.dovi = None;
    });
    assert_eq!(
        verified(&spec, &probe, &without_record),
        ["track 0 Dolby Vision: expected P10.1, got P10"]
    );
    let mut without_rpus = av1;
    edit_video(&mut without_rpus, |video| video.rpu = None);
    assert_eq!(
        verified(&spec, &probe, &without_rpus),
        ["track 0 RPU profile: expected 8, got (none)"]
    );
}

/// The frames of the synthetic Dolby Vision source
const SYNTHETIC_FRAMES: u32 = 48;

/// Writes the synthetic Dolby Vision source into `dir`, beside a tone,
/// with the tools of `tools`. Returns the source and its probe. The
/// picture is PQ with BT.2020 primaries and matrix, and large enough for
/// SVT-AV1. Its frame i holds HDR10+ of average maxRGB i, and an RPU of
/// top offset i
async fn dynamic_hdr_source(tools: &Tools, dir: &Path) -> (PathBuf, MediaInfo) {
    let picture = ["scale=256:144", PQ_COLOUR];
    let source = dolby_vision_source_with_tone(tools, dir, &picture);
    let probe = probe::probe_with(tools, &source).await.unwrap();

    (source, probe)
}

/// `encoding` of the synthetic source `source` with a fast AV1 encode,
/// written to `destination`
fn fast_av1_encoding(source: &Path, probe: &MediaInfo, destination: Destination) -> RemuxSpec {
    let fast = VideoEncode {
        quality: 50,
        preset: Some(Preset::SvtAv1(12)),
        ..svt_av1_encode()
    };

    RemuxSpec {
        input: source.to_owned(),
        destination,
        ..encoding(probe, fast)
    }
}

/// Asserts that each frame of the AV1 track of `file` holds the metadata
/// of the synthetic source's frame. It decodes with one HDR10+ entry and
/// one Dolby Vision entry, in display order, with its source frame's
/// values. Each metadata OBU stands before the frame's shown frame,
/// HDR10+ first
pub(super) fn assert_carried_synthetic_metadata(file: &Path) {
    let averages: Vec<u32> = (0..SYNTHETIC_FRAMES).collect();
    assert_hdr10plus_then_rpu_on_each_frame(file, &averages, |frame, rpu| {
        let area = Some([0, 0, frame as u16, 0]);
        assert_eq!(rpu.active_area, area, "frame {frame}");
    });
}

/// Asserts that the HEVC track of `written`, the probe of an output, has a
/// record of 8.1. `case` names the encode in a failure
pub(super) fn assert_record_8_1(written: &MediaInfo, case: &str) {
    let video = written.video(0).expect("the output has its video");
    let record = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
    assert_eq!(video.hdr, record, "{case}");
}

/// Asserts that the AV1 track of the Matroska file `file`, which probes as
/// `written`, has a record of 10.1 over RPUs of profile 8. Its av1C holds
/// no RPU and no HDR10+. `case` names the encode in a failure
pub(super) fn assert_record_10_1(written: &MediaInfo, file: &Path, case: &str) {
    let video = written.video(0).expect("the output has its video");
    let record = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
    assert_eq!(video.hdr, record, "{case}");
    assert_eq!(video.rpu.map(|rpu| rpu.profile), Some(8), "{case}");

    let av1c = matroska_av1_codec_private(file);
    let held = Av1c::read(&av1c).unwrap().holds_dynamic_metadata();
    assert_eq!(held, Ok(false), "{case}: an RPU or HDR10+ in the av1C");
}

/// Runs with MKVToolNix in tools/. The synthetic Dolby
/// Vision source is encoded to AV1 through a whole job, inside the mux.
/// Each frame of the output holds its source frame's metadata. The record
/// says 10.1, and the job verifies clean
#[tokio::test]
async fn an_av1_encode_carries_dolby_vision_and_hdr10plus_through_a_whole_job() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = dynamic_hdr_source(&tools, dir.path()).await;
    let output = dir.path().join("av1.mkv");
    let spec = fast_av1_encoding(&source, &probe, Destination::new_file(&output));
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    let written = probe::probe_with(&tools, &output).await.unwrap();
    assert_record_10_1(&written, &output, "SVT-AV1");
    assert_carried_synthetic_metadata(&output);
}

/// Runs with MKVToolNix in tools/. The synthetic Dolby
/// Vision source is encoded to AV1 beside its tone, which a sync moves.
/// The mux makes the sync, carries the metadata into the encode's frames
/// and writes the record. The job verifies clean
#[tokio::test]
async fn a_kept_av1_encode_with_the_audio_synced_carries_dolby_vision_and_hdr10plus() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = dynamic_hdr_source(&tools, dir.path()).await;
    let output = dir.path().join("av1.mkv");
    let encoding = fast_av1_encoding(&source, &probe, Destination::new_file(&output));
    let spec = with_the_audio_synced(encoding);
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    let written = probe::probe_with(&tools, &output).await.unwrap();
    assert_record_10_1(&written, &output, "SVT-AV1");
    assert_carried_synthetic_metadata(&output);
}

/// Runs with MKVToolNix in tools/. The synthetic Dolby
/// Vision source is encoded to AV1 and extracted alone. The carry writes
/// the IVF file, whose header names the track's frame rate and whose
/// times count frames. The job verifies clean
#[tokio::test]
async fn an_extracted_av1_encode_carries_dolby_vision_and_hdr10plus_into_ivf() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = dynamic_hdr_source(&tools, dir.path()).await;
    let ivf = dir.path().join("av1.ivf");
    let mut spec = fast_av1_encoding(&source, &probe, Destination::Untouched);
    spec.extracts = vec![Extraction::track(VIDEO, &ivf)];
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    assert_carried_synthetic_metadata(&ivf);
    let (header, times) = ivf_frame_times(&ivf).unwrap();
    let rate = probe.video(0).and_then(frame_rate_fraction);
    assert_eq!(Some((header.rate, header.scale)), rate);
    let frames: Vec<u64> = (0..u64::from(SYNTHETIC_FRAMES)).collect();
    assert_eq!(times, frames);
}

/// Runs with MKVToolNix in tools/. The synthetic Dolby
/// Vision source is encoded to AV1, kept and extracted. The mux carries
/// the metadata into the kept encode, and its tap writes the IVF file
/// beside it. Both hold the carried metadata, and the job verifies clean
#[tokio::test]
async fn a_kept_and_extracted_av1_encode_carries_dolby_vision_and_hdr10plus_into_both() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let (source, probe) = dynamic_hdr_source(&tools, dir.path()).await;
    let (output, ivf) = (dir.path().join("av1.mkv"), dir.path().join("av1.ivf"));
    let mut spec = fast_av1_encoding(&source, &probe, Destination::new_file(&output));
    spec.extracts = vec![Extraction::track(VIDEO, &ivf)];
    spec.validate(&plan_context(&probe)).unwrap();
    run_clean(&tools, &spec).await;

    let written = probe::probe_with(&tools, &output).await.unwrap();
    assert_record_10_1(&written, &output, "SVT-AV1");
    assert_carried_synthetic_metadata(&output);
    assert_carried_synthetic_metadata(&ivf);
}

/// Runs with MKVToolNix in tools/. The synthetic Dolby
/// Vision source's video starts two frames after 0, as a source whose
/// leading frames no decoder shows does. Its AV1 encode is extracted alone,
/// and kept and extracted, where the carry writes the IVF file beside its
/// Matroska copy. Both files hold the same bytes, with each frame's time
/// counted from 0
#[tokio::test]
async fn an_av1_encode_that_starts_after_0_is_extracted_alike_alone_and_kept() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let (source, _) = dynamic_hdr_source(&tools, dir.path()).await;
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let late = dir.path().join("late.mkv");
    let shift = ["-q", "-o", &text(&late), "--sync", "0:83", &text(&source)];
    run_mkvmerge(&tools.mkvmerge, &shift);
    let probe = probe::probe_with(&tools, &late).await.unwrap();

    let alone = dir.path().join("alone.ivf");
    let mut extracted = fast_av1_encoding(&late, &probe, Destination::Untouched);
    extracted.extracts = vec![Extraction::track(VIDEO, &alone)];
    run_clean(&tools, &extracted).await;
    let (output, beside) = (dir.path().join("av1.mkv"), dir.path().join("beside.ivf"));
    let mut kept = fast_av1_encoding(&late, &probe, Destination::new_file(&output));
    kept.extracts = vec![Extraction::track(VIDEO, &beside)];
    run_clean(&tools, &kept).await;

    let frames: Vec<u64> = (2..2 + u64::from(SYNTHETIC_FRAMES)).collect();
    assert_eq!(ivf_frame_times(&alone).unwrap().1, frames);
    assert!(
        std::fs::read(&alone).unwrap() == std::fs::read(&beside).unwrap(),
        "the IVF file extracted alone and the one kept beside differ"
    );
}

/// Runs with MKVToolNix in tools/. The synthetic Dolby
/// Vision source's DefaultDuration is rounded to 42 ms, which declares
/// 500/21. Its AV1 encode, kept and extracted, gets the IVF file of the
/// encode extracted alone: a rate its frames lie on at one frame per step,
/// at their own times. Rounding each time puts two frames on one step there. Both
/// jobs verify clean
#[tokio::test]
async fn an_av1_encode_of_a_track_with_a_rounded_frame_duration_is_extracted_alike_alone_and_kept()
{
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let (source, _) = dynamic_hdr_source(&tools, dir.path()).await;
    let rounded = ["--edit", "track:v1", "--set", "default-duration=42000000"];
    let mkvpropedit = crate::testing::dev_tool("mkvpropedit").unwrap_or_default();
    let edited = std::process::Command::new(mkvpropedit)
        .arg(&source)
        .args(rounded)
        .output()
        .unwrap();
    assert!(edited.status.success(), "{edited:?}");
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let declared = probe.video(0).and_then(frame_rate_fraction);
    assert_eq!(declared, Some((500, 21)));

    let alone = dir.path().join("alone.ivf");
    let mut extracted = fast_av1_encoding(&source, &probe, Destination::Untouched);
    extracted.extracts = vec![Extraction::track(VIDEO, &alone)];
    run_clean(&tools, &extracted).await;
    let (output, beside) = (dir.path().join("av1.mkv"), dir.path().join("beside.ivf"));
    let mut kept = fast_av1_encoding(&source, &probe, Destination::new_file(&output));
    kept.extracts = vec![Extraction::track(VIDEO, &beside)];
    run_clean(&tools, &kept).await;

    let (header, times) = ivf_frame_times(&beside).unwrap();
    assert_ne!((header.rate, header.scale), (500, 21));
    let frames: Vec<u64> = (0..u64::from(SYNTHETIC_FRAMES)).collect();
    assert_eq!(times, frames);
    assert!(
        std::fs::read(&alone).unwrap() == std::fs::read(&beside).unwrap(),
        "the IVF file extracted alone and the one kept beside differ"
    );
}

/// ffmpeg's encode of an MP4 track leaves out the frames outside its edit
/// list. The probe counts the blocks mkvmerge keeps, so neither the
/// progress nor verify takes the probe's count for the encode's
#[test]
fn an_mp4_encode_is_not_counted_by_the_probes_frames() {
    let matroska = plain_film();
    let mut mp4 = matroska.clone();
    mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let encoded = |probe: &MediaInfo| {
        let spec = with_the_audio_synced(encoding(probe, x265_encode()));
        let graph = compiled(&spec, &kept_by_mkvmerge(probe));
        let order = graph.order().unwrap();
        let Step::Encode { counted, .. } = graph[order[0]].step else {
            panic!("an encode first");
        };
        (spec, counted)
    };
    let mut done = matroska.clone();
    edit_video(&mut done, |video| {
        video.common.uid = Some(999);
        video.common.frames = Some(900);
        video.header.as_mut().unwrap().default_duration = Some(41_708_000);
    });
    let frames = |spec: &RemuxSpec, probe: &MediaInfo| {
        let found = verified(spec, probe, &done);
        found
            .into_iter()
            .filter(|d| d.contains("frames"))
            .collect::<Vec<_>>()
    };

    let (spec, counted) = encoded(&matroska);
    assert_eq!(counted, Some((VIDEO, 1000)));
    assert_eq!(
        frames(&spec, &matroska),
        ["track 0 frames: expected 1000, got 900"]
    );
    let (spec, counted) = encoded(&mp4);
    assert_eq!(counted, None);
    assert_eq!(frames(&spec, &mp4), Vec::<String>::new());
}
