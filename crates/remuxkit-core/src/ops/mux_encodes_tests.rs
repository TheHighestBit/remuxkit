//! The plans of jobs whose encodes remuxkit's muxer runs, and of the jobs
//! whose encodes it does not run. The runs of the encodes of a Matroska
//! input's tracks are held to the runs the Matroska copy planned for the
//! same jobs [measured: the copy's plans, before its removal]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::slice::from_ref;

use super::graph::{Graph, anchor, step_label};
use super::remux::{record_by_remuxkit, verify};
use super::{NotForTheMuxer, Step, TrackRefusal, compile, mux};
use crate::backends::ffmpeg::DecodedStream;
use crate::backends::ffmpeg::fed_encode::EncodeRun;
use crate::estimate::estimate;
use crate::mux::{Encoding, Mux, Source};
use crate::plan::{PlanContext, StepKind};
use crate::probe::{MediaInfo, Mp4Answer, Track, TrackEncoding, TrackKind, Unnumbered};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Destination, DolbyVision, DvTarget, Extraction, Intents,
    PictureCrop, Rational, RemuxSpec, SpecError, TrackRef, TrackSync, TrackTransform, VideoCodec,
    VideoEncode, VideoIntents,
};
use crate::testing::{
    audio, dolby_vision_7, give_tracks_numbers_and_uids, hdr10, info, matroska_info,
    mp4_extraction_facts, nvenc_encode, plan_context, qsv_av1_encode, subtitle, svt_av1_encode,
    video, x265_encode,
};
use crate::warnings::{Warning, warnings};

const VIDEO: TrackRef = TrackRef::input(0);
const FIRST_AUDIO: TrackRef = TrackRef::input(1);
const SECOND_AUDIO: TrackRef = TrackRef::input(2);

/// A Matroska film of a profile 7 video, two audio tracks and a subtitle,
/// numbered 1 to 4 with the UIDs 101 to 104
fn film() -> MediaInfo {
    matroska_info(vec![dolby_vision_7(0), audio(1), audio(2), subtitle(3)])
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

/// The encode of the video track `track` with `encode`
fn picture_encode(track: TrackRef, encode: &VideoEncode) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Video(VideoIntents {
            encode: Some(encode.clone()),
            ..VideoIntents::default()
        }),
    }
}

/// The conversion of the video track `track` to profile 8.1
fn to_81(track: TrackRef) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        }),
    }
}

/// A shift of `shift_ms`
fn shifted(shift_ms: i64) -> Option<TrackSync> {
    Some(TrackSync {
        shift_ms,
        stretch: None,
    })
}

/// A job on the sources `probes` hold, the input's first
fn context_of(probes: &[MediaInfo]) -> PlanContext {
    PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    }
}

fn compiled(spec: &RemuxSpec, context: &PlanContext) -> Graph {
    compile(spec, context, anchor(spec)).unwrap()
}

/// The label of each step of `graph`, in the order they run
fn labels(graph: &Graph) -> Vec<String> {
    let order = graph.order().unwrap().into_iter();

    order.map(|ix| step_label(&graph[ix].step)).collect()
}

/// The mux among the steps of `graph`
fn the_mux(graph: &Graph) -> &Mux {
    let mut order = graph.order().unwrap().into_iter();
    let mux = order.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux),
        _ => None,
    });

    mux.unwrap_or_else(|| panic!("a mux among {:?}", labels(graph)))
}

/// The run of an ffmpeg fed track `fed` of the input, which `label` names
/// and which writes the tracks `log_tracks`, with the arguments `args`. No
/// second ffmpeg rewraps its stream
fn run_of(fed: TrackRef, label: &str, log_tracks: Vec<Vec<TrackRef>>, args: &[&str]) -> EncodeRun {
    let kind = match fed.id {
        0 => TrackKind::Video,
        _ => TrackKind::Audio,
    };

    EncodeRun {
        label: label.to_owned(),
        kind,
        args: args.iter().map(OsString::from).collect(),
        log_tracks,
        rewrap: None,
        encoder: None,
        decoded: None,
    }
}

/// Asserts that `mux` runs `expected`, an encode of each of the fed tracks
/// of the input that `expected` gives by number, in their order, none with
/// a patch
fn assert_runs(mux: &Mux, expected: &[(u64, EncodeRun)], case: &str) {
    let encodings: Vec<&Encoding> = mux.encodings().collect();
    assert_eq!(encodings.len(), expected.len(), "{case}");
    for (encoding, (fed, run)) in encodings.into_iter().zip(expected) {
        assert_eq!(
            (encoding.fed_source, encoding.fed_number),
            (0, *fed),
            "{case}"
        );
        assert_eq!(encoding.fed_path, PathBuf::from("in.mkv"), "{case}");
        assert_eq!(encoding.gpu_stream_patch, None, "{case}");
        assert_eq!(encoding.run, *run, "{case}");
    }
}

/// Each job of a Matroska input's encodes is one step of the mux. The mux
/// runs one ffmpeg for each fed track, with the arguments the Matroska copy
/// planned for the same job [measured: the copy's plans, before its
/// removal]. A step that encodes is titled for its work, and names ffmpeg
/// beside remuxkit
#[test]
fn each_job_of_a_matroska_inputs_encodes_is_one_step_of_the_mux() {
    let probe = film();
    let context = plan_context(&probe);
    let derived = [1, 2].map(|n| FIRST_AUDIO.nth_derived(n));

    let mut kept_and_extracted = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    kept_and_extracted.transforms = vec![sound_encode(FIRST_AUDIO, AudioCodec::Flac, None)];
    kept_and_extracted.extracts = vec![Extraction::track(FIRST_AUDIO, "in.flac")];

    let mut two_derived = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    for track in derived {
        two_derived.keep_derived(track, from_ref(&probe)).unwrap();
    }
    two_derived.transforms = vec![
        sound_encode(derived[0], AudioCodec::Ac3, Some(640)),
        sound_encode(derived[1], AudioCodec::Opus, Some(256)),
    ];

    let mut only_extracted = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    only_extracted.transforms = vec![sound_encode(derived[0], AudioCodec::Ac3, Some(640))];
    only_extracted.extracts = vec![Extraction::track(derived[0], "in.ac3")];

    let mut beside_a_conversion = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    beside_a_conversion
        .keep_derived(derived[0], from_ref(&probe))
        .unwrap();
    beside_a_conversion.transforms = vec![
        to_81(VIDEO),
        sound_encode(derived[0], AudioCodec::Ac3, Some(640)),
        sound_encode(SECOND_AUDIO, AudioCodec::Flac, None),
    ];

    #[rustfmt::skip]
    let kept_and_extracted_args = [
        "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
        "-map", "0:0", "-c:a:0", "flac", "-frame_size:a:0", "1152",
        "-map_metadata", "-1", "-map_chapters", "-1", "-f", "matroska", "pipe:1",
        "-map", "0:0", "-c:a:0", "flac", "-frame_size:a:0", "1152",
        "-map_metadata", "-1", "-map_chapters", "-1", "-f", "flac", "file:in.flac",
    ];
    #[rustfmt::skip]
    let two_derived_args = [
        "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
        "-map", "0:0", "-c:a:0", "ac3", "-b:a:0", "640k",
        "-map", "0:0", "-c:a:1", "libopus", "-b:a:1", "256k", "-mapping_family:a:1", "1",
        "-map_metadata", "-1", "-map_chapters", "-1", "-f", "matroska", "pipe:1",
    ];
    #[rustfmt::skip]
    let only_extracted_args = [
        "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
        "-map", "0:0", "-c:a:0", "ac3", "-b:a:0", "640k",
        "-map_metadata", "-1", "-map_chapters", "-1", "-f", "ac3", "file:in.ac3",
    ];
    #[rustfmt::skip]
    let ac3_args = [
        "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
        "-map", "0:0", "-c:a:0", "ac3", "-b:a:0", "640k",
        "-map_metadata", "-1", "-map_chapters", "-1", "-f", "matroska", "pipe:1",
    ];
    #[rustfmt::skip]
    let flac_args = [
        "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
        "-map", "0:0", "-c:a:0", "flac", "-frame_size:a:0", "1152",
        "-map_metadata", "-1", "-map_chapters", "-1", "-f", "matroska", "pipe:1",
    ];
    let first = |derived: &[TrackRef]| vec![derived.to_vec()];

    let cases = [
        (
            "kept and extracted",
            kept_and_extracted,
            "encode",
            vec![(
                2,
                run_of(
                    FIRST_AUDIO,
                    "audio #1",
                    vec![vec![FIRST_AUDIO], vec![FIRST_AUDIO]],
                    &kept_and_extracted_args,
                ),
            )],
        ),
        (
            "two derived",
            two_derived,
            "encode",
            vec![(
                2,
                run_of(FIRST_AUDIO, "audio #1", first(&derived), &two_derived_args),
            )],
        ),
        (
            "only extracted",
            only_extracted,
            "encode",
            vec![(
                2,
                run_of(
                    FIRST_AUDIO,
                    "audio #1",
                    first(&derived[..1]),
                    &only_extracted_args,
                ),
            )],
        ),
        (
            "beside a conversion",
            beside_a_conversion,
            "convert",
            vec![
                (
                    2,
                    run_of(FIRST_AUDIO, "audio #1", first(&derived[..1]), &ac3_args),
                ),
                (
                    3,
                    run_of(
                        SECOND_AUDIO,
                        "audio #2",
                        vec![vec![SECOND_AUDIO]],
                        &flac_args,
                    ),
                ),
            ],
        ),
    ];
    for (case, spec, title, runs) in cases {
        let graph = compiled(&spec, &context);
        let [label] = &labels(&graph)[..] else {
            panic!("{case}: one step, got {:?}", labels(&graph));
        };
        let engine = match title {
            "convert" => "remuxkit, dolby_vision, ffmpeg",
            _ => "remuxkit, ffmpeg",
        };
        assert_eq!(*label, format!("{title} ({engine})"), "{case}");
        let mux = the_mux(&graph);
        assert_runs(mux, &runs, case);
        // ffmpeg writes a sound encode's own file
        assert!(mux.tracks.iter().all(|track| track.tap.is_none()), "{case}");
    }
}

/// Quick Sync's AV1 writes its header late, so a second ffmpeg rewraps its
/// stream. The mux runs the two ffmpegs the Matroska copy planned for the
/// same job [measured: the copy's plans, before its removal]
#[test]
fn quick_syncs_av1_is_rewrapped_by_a_second_ffmpeg() {
    let probe = matroska_info(vec![hdr10(0), audio(1)]);
    let context = plan_context(&probe);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.transforms = vec![picture_encode(VIDEO, &qsv_av1_encode())];
    let graph = compiled(&spec, &context);

    assert_eq!(labels(&graph), ["encode (remuxkit, ffmpeg)"]);
    let mux = the_mux(&graph);
    let [encoding] = &mux.encodings().collect::<Vec<_>>()[..] else {
        panic!("one encode");
    };
    assert!(encoding.run.rewrap.is_some());
    #[rustfmt::skip]
    let args = [
        "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
        "-map", "0:0", "-c:v:0", "av1_qsv", "-global_quality:v:0", "17", "-g:v:0", "248",
        "-fps_mode:v:0", "passthrough", "-enc_time_base:v:0", "demux",
        "-filter:v:0", "format=p010le",
        "-bsf:v:0", "av1_metadata=color_primaries=2:matrix_coefficients=2",
        "-map_metadata", "-1", "-map_chapters", "-1", "-avoid_negative_ts", "disabled",
        "-f", "nut", "pipe:1",
    ];
    #[rustfmt::skip]
    let rewrap = [
        "-copyts", "-f", "nut", "-i", "pipe:0", "-map", "0", "-c", "copy", "-map_metadata", "-1",
        "-f", "matroska", "pipe:1",
    ];
    let run = EncodeRun {
        rewrap: Some(rewrap.iter().map(OsString::from).collect()),
        encoder: Some(qsv_av1_encode().codec_encoder()),
        decoded: Some(DecodedStream {
            index: 0,
            codec: VideoCodec::Hevc,
        }),
        ..run_of(VIDEO, "video #0", vec![vec![VIDEO]], &args)
    };
    assert_runs(mux, &[(1, run)], "Quick Sync's AV1");
}

/// An encoded track is read from the source of its encode, after the job's
/// files, by its place in the encode's stream: the kept encodes of one fed
/// track in the output's order. One that takes its fed track's place keeps
/// that track's UID. A derived track is kept beside its fed track, and gets
/// a UID drawn, no track's of the file
#[test]
fn an_encoded_track_is_read_from_its_encode_by_its_place_there() {
    let probe = film();
    let derived = [1, 2].map(|n| FIRST_AUDIO.nth_derived(n));
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    for track in derived {
        spec.keep_derived(track, from_ref(&probe)).unwrap();
    }
    spec.transforms = vec![
        sound_encode(FIRST_AUDIO, AudioCodec::Flac, None),
        sound_encode(derived[0], AudioCodec::Ac3, Some(640)),
        sound_encode(derived[1], AudioCodec::Opus, Some(256)),
    ];
    let graph = compiled(&spec, &plan_context(&probe));
    let mux = the_mux(&graph);

    let [Source::Matroska(input), Source::Encoded(encoding)] = &mux.sources[..] else {
        panic!("the input, then the encode: {:?}", mux.sources);
    };
    assert_eq!(input, Path::new("in.mkv"));
    assert_eq!(
        (
            encoding.fed_source,
            encoding.fed_number,
            &encoding.derived[..]
        ),
        (0, 2, &[2, 3][..])
    );
    let placed: Vec<(&str, usize, u64)> = (mux.tracks.iter())
        .map(|track| (track.label.as_str(), track.source, track.number))
        .collect();
    assert_eq!(
        placed,
        [
            ("0", 0, 1),
            ("1", 1, 1),
            ("1.1", 1, 2),
            ("1.2", 1, 3),
            ("2", 0, 3),
            ("3", 0, 4)
        ]
    );
    let replaced = &mux.tracks[1];
    assert_eq!((replaced.uid, replaced.drawn()), (102, false));
    for derived in &mux.tracks[2..4] {
        assert!(derived.drawn(), "{}", derived.label);
        assert!(![0, 101, 102, 103, 104].contains(&derived.uid));
    }
    assert_ne!(mux.tracks[2].uid, mux.tracks[3].uid);

    // a derived track whose fed track the output drops names no track of
    // the file either
    spec.tracks.retain(|t| t.track_ref() != FIRST_AUDIO);
    spec.transforms.remove(0);
    let graph = compiled(&spec, &plan_context(&probe));
    let derived = &the_mux(&graph).tracks[1];
    assert_eq!((derived.label.as_str(), derived.named), ("1.1", None));
    assert!(derived.drawn() && derived.uid != 102);
}

/// A sync of an encoded track is made on the packets of its encode, as
/// mkvmerge makes it on ffmpeg's file. The job is one step of the mux. The
/// track's own file is ffmpeg's
#[test]
fn a_sync_of_an_encoded_track_is_made_on_its_encode() {
    let probe = film();
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    let mut flac = sound_encode(FIRST_AUDIO, AudioCodec::Flac, None);
    flac.intents = flac.intents.with_sync(shifted(-80));
    spec.transforms = vec![flac];

    let graph = compiled(&spec, &plan_context(&probe));
    assert_eq!(labels(&graph), ["encode (remuxkit, ffmpeg)"]);
    let mux = the_mux(&graph);
    let synced = &mux.tracks[1];
    assert!(matches!(mux.sources[synced.source], Source::Encoded(_)));
    assert_eq!((synced.sync, synced.alone), (shifted(-80), false));
    insta::assert_snapshot!("mux-encode-synced", super::tests::render(&graph));

    // extracted too, it is ffmpeg's further output, at the fed track's times
    spec.extracts = vec![Extraction::track(FIRST_AUDIO, "in.flac")];
    let graph = compiled(&spec, &plan_context(&probe));
    assert_eq!(labels(&graph), ["encode (remuxkit, ffmpeg)"]);
    let mux = the_mux(&graph);
    let synced = &mux.tracks[1];
    assert_eq!((synced.sync, &synced.tap), (shifted(-80), &None));
    let [encoding] = &mux.encodings().collect::<Vec<_>>()[..] else {
        panic!("one encode");
    };
    let args: Vec<_> = (encoding.run.args.iter())
        .map(|arg| arg.to_string_lossy())
        .collect();
    assert!(args.contains(&"file:in.flac".into()), "{args:?}");
}

/// A job with a WebM output, a track without a UID, or two tracks with one
/// UID is one step of the mux, which runs its encode. It writes WebM for
/// its name, and draws the UIDs the tracks lack
#[test]
fn a_webm_output_and_tracks_without_a_uid_of_their_own_are_one_step_of_the_mux() {
    let probe = film();
    let mut webm = RemuxSpec::keeping_all(&probe, "in.mkv", "out.webm");
    webm.select_tracks(&[FIRST_AUDIO]).unwrap();
    webm.transforms = vec![sound_encode(FIRST_AUDIO, AudioCodec::Opus, Some(128))];
    let changed = |change: &dyn Fn(&mut MediaInfo)| {
        let mut probe = film();
        change(&mut probe);
        probe
    };
    let unnamed = changed(&|p| p.tracks[3].common_mut().unwrap().uid = None);
    // the UID of track 2
    let shared = changed(&|p| p.tracks[3].common_mut().unwrap().uid = Some(103));
    let encoding = |probe: &MediaInfo| {
        let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
        spec.transforms = vec![sound_encode(FIRST_AUDIO, AudioCodec::Flac, None)];
        spec
    };

    let cases = [
        ("a WebM output", webm, probe.clone()),
        ("a track without a UID", encoding(&unnamed), unnamed.clone()),
        ("two tracks with one UID", encoding(&shared), shared.clone()),
    ];
    for (case, spec, probe) in cases {
        let graph = compiled(&spec, &plan_context(&probe));
        assert_eq!(labels(&graph), ["encode (remuxkit, ffmpeg)"], "{case}");
        let mux = the_mux(&graph);
        assert_eq!(mux.webm, case == "a WebM output", "{case}");
        let encodes = mux.encodings().count();
        assert_eq!(encodes, 1, "{case}");
    }

    let graph = compiled(&encoding(&unnamed), &plan_context(&unnamed));
    let subtitles = &the_mux(&graph).tracks[3];
    assert_eq!((subtitles.named, subtitles.drawn()), (None, true));
    let graph = compiled(&encoding(&shared), &plan_context(&shared));
    let subtitles = &the_mux(&graph).tracks[3];
    assert_eq!((subtitles.named, subtitles.drawn()), (None, true));
}

/// A kept picture encode that is also extracted is encoded once. The tap of
/// the kept track writes the extraction, from the frames the output gets,
/// and ffmpeg writes no file of its own. A carry carries the RPUs into the
/// frames first
#[test]
fn a_kept_picture_encode_is_extracted_by_the_tap_of_its_track() {
    let plain = matroska_info(vec![video(0), audio(1)]);
    for (case, probe, carried) in [("plain", plain, false), ("carried", film(), true)] {
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms = vec![picture_encode(VIDEO, &x265_encode())];
        spec.extracts = vec![Extraction::track(VIDEO, "in.hevc")];
        let graph = compiled(&spec, &plan_context(&probe));
        let order = graph.order().unwrap();
        let [only] = order[..] else {
            panic!("{case}: one step, got {:?}", labels(&graph));
        };
        assert!(
            graph[only].writes.contains(&PathBuf::from("in.hevc")),
            "{case}"
        );

        let mux = the_mux(&graph);
        assert_eq!(mux.tracks[0].tap, Some(PathBuf::from("in.hevc")), "{case}");
        let [encoding] = &mux.encodings().collect::<Vec<_>>()[..] else {
            panic!("{case}: one encode");
        };
        let writes_a_file =
            (encoding.run.args.iter()).any(|arg| arg.to_string_lossy().contains("in.hevc"));
        assert!(!writes_a_file, "{case}: {:?}", encoding.run.args);
        assert_eq!(encoding.carry.is_some(), carried, "{case}");
        assert_eq!(encoding.derived, Vec::<u64>::new(), "{case}");
    }
}

/// The mux feeds a track of an MP4 file that remuxkit's MP4 reader serves,
/// as the reader reads it: the job is one step of the mux. A sound and a
/// picture alike. The encode of the picture is fed no `setpts`: the reader
/// gives its frames the times of the plain remux
#[test]
fn an_mp4_files_track_is_fed_by_the_mux() {
    let mp4 = mp4_film();
    for (track, transform) in [
        (
            FIRST_AUDIO,
            sound_encode(FIRST_AUDIO, AudioCodec::Flac, None),
        ),
        (VIDEO, picture_encode(VIDEO, &x265_encode())),
    ] {
        let mut spec = RemuxSpec::keeping_all(&mp4, "in.mp4", "out.mkv");
        spec.transforms = vec![transform];
        let graph = compiled(&spec, &plan_context(&mp4));
        assert_eq!(graph.order().unwrap().len(), 1, "{:?}", labels(&graph));
        let mux = the_mux(&graph);
        let [encoding] = &mux.encodings().collect::<Vec<_>>()[..] else {
            panic!("one encode");
        };
        let number = track.id + 1;
        assert_eq!((encoding.fed_source, encoding.fed_number), (0, number));
        let args = encoding.run.args.iter().map(|arg| arg.to_string_lossy());
        assert!(!args.clone().any(|arg| arg.contains("setpts")), "{args:?}");
    }
}

/// The plan shows an MP4 file's encoded picture at the aspect its probe
/// gives the picture: the shape of its pixels over the picture the encode
/// crops, in lowest terms. A picture of 320 by 240 with pixels of 4:3 is
/// 16:9, and 14:9 with 40 columns cropped. The fed entry and ffmpeg's show
/// a Matroska file's picture, so the plan gives its encode no aspect
#[test]
fn the_plan_gives_an_mp4_files_encoded_picture_the_aspect_of_its_probe() {
    let anamorphic = |probe: &mut MediaInfo| {
        if let Track::Video(video) = &mut probe.tracks[0] {
            (video.width, video.height) = (320, 240);
            video.sample_aspect = Some(Rational { num: 4, den: 3 });
        }
    };
    let aspect = |probe: &MediaInfo, crop: Option<PictureCrop>| {
        let mut spec = RemuxSpec::keeping_all(probe, "in.mp4", "out.mkv");
        let encode = VideoEncode {
            crop,
            ..x265_encode()
        };
        spec.transforms = vec![picture_encode(VIDEO, &encode)];
        let graph = compiled(&spec, &plan_context(probe));
        let encoding = the_mux(&graph).encodings().next().map(|e| e.shown_aspect);
        encoding.expect("one encode")
    };
    let mut mp4 = mp4_film();
    anamorphic(&mut mp4);
    assert_eq!(aspect(&mp4, None), Some((16, 9)));
    let columns = PictureCrop {
        left: 20,
        right: 20,
        top: 0,
        bottom: 0,
    };
    assert_eq!(aspect(&mp4, Some(columns)), Some((14, 9)));

    let mut matroska = film();
    anamorphic(&mut matroska);
    assert_eq!(aspect(&matroska, None), None);
}

/// A picture encode that is only extracted runs as a step of its own, so
/// the file it reads decides nothing of the mux. Here it reads a track of
/// an MP4 file that the muxer does not take, as the track has no track_ID.
/// The mux runs the encode of the sound it feeds all the same
#[test]
fn a_picture_encode_only_extracted_leaves_the_sound_encode_with_the_mux() {
    let probe = film();
    let mut mp4 = mp4_film();
    mp4.tracks[0].common_mut().unwrap().number = None;
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.add_extra("extra.mp4".into(), &mp4).unwrap();
    spec.select_tracks(&[VIDEO, FIRST_AUDIO]).unwrap();
    let of_the_extra = TrackRef::new(1, 0);
    spec.transforms = vec![
        picture_encode(of_the_extra, &x265_encode()),
        sound_encode(FIRST_AUDIO, AudioCodec::Flac, None),
    ];
    spec.extracts = vec![Extraction::track(of_the_extra, "extra.hevc")];

    let graph = compiled(&spec, &context_of(&[probe, mp4]));
    let fed: Vec<(usize, u64)> = (the_mux(&graph).encodings())
        .map(|encoding| (encoding.fed_source, encoding.fed_number))
        .collect();
    assert_eq!(fed, [(0, 2)], "{:?}", labels(&graph));
    let steps = graph.order().unwrap().len();
    assert_eq!(steps, 2, "{:?}", labels(&graph));
}

/// A Matroska extra's track is fed from the extra, which the mux reads for
/// it. ffmpeg's messages name the track by its file's letter. Its ffmpeg
/// takes the arguments that the encode of a track of the input takes
#[test]
fn an_extras_track_is_fed_from_the_extra() {
    let probe = film();
    let extra = matroska_info(vec![audio(0)]);
    let probes = [probe.clone(), extra.clone()];
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.add_extra("extra.mka".into(), &extra).unwrap();
    let borrowed = TrackRef::new(1, 0);
    spec.transforms = vec![sound_encode(borrowed, AudioCodec::Flac, None)];
    let graph = compiled(&spec, &context_of(&probes));
    let order = graph.order().unwrap();
    let [only] = order[..] else {
        panic!("one step, got {:?}", labels(&graph));
    };

    assert_eq!(
        graph[only].reads,
        [PathBuf::from("in.mkv"), PathBuf::from("extra.mka")]
    );
    let mux = the_mux(&graph);
    let [encoding] = &mux.encodings().collect::<Vec<_>>()[..] else {
        panic!("one encode");
    };
    assert_eq!(
        (encoding.fed_source, encoding.fed_number),
        (1, 1),
        "the extra's track 1"
    );
    assert_eq!(encoding.fed_path, PathBuf::from("extra.mka"));
    #[rustfmt::skip]
    let flac_args = [
        "-copyts", "-drc_scale", "0", "-f", "matroska", "-i", "pipe:0",
        "-map", "0:0", "-c:a:0", "flac", "-frame_size:a:0", "1152",
        "-map_metadata", "-1", "-map_chapters", "-1", "-f", "matroska", "pipe:1",
    ];
    let run = EncodeRun {
        label: "audio #A0".to_owned(),
        kind: TrackKind::Audio,
        args: flac_args.iter().map(OsString::from).collect(),
        log_tracks: vec![vec![borrowed]],
        rewrap: None,
        encoder: None,
        decoded: None,
    };
    assert_eq!(encoding.run, run);
    let kept = mux.tracks.last().unwrap();
    assert_eq!((kept.source, kept.number), (2, 1));
    // the extra's track has the UID of the input's video
    assert_eq!(kept.named, Some(101));
    assert!(kept.drawn() && kept.uid != 101);
}

/// A sound encode that is only extracted, in a job the mux writes, is fed
/// by the mux. Its ffmpeg writes the extraction alone, to which the mux
/// writes no stream. A picture encode that is only extracted keeps its own
/// step, which reads the file itself
#[test]
fn only_a_picture_encode_that_is_only_extracted_keeps_its_own_step() {
    let probe = film();
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.select_tracks(&[VIDEO, FIRST_AUDIO]).unwrap();
    spec.transforms = vec![sound_encode(SECOND_AUDIO, AudioCodec::Flac, None)];
    spec.extracts = vec![Extraction::track(SECOND_AUDIO, "in.flac")];
    let graph = compiled(&spec, &plan_context(&probe));
    let order = graph.order().unwrap();
    let [only] = order[..] else {
        panic!("one step, got {:?}", labels(&graph));
    };

    assert!(graph[only].writes.contains(&PathBuf::from("in.flac")));
    let mux = the_mux(&graph);
    let [encoding] = &mux.encodings().collect::<Vec<_>>()[..] else {
        panic!("one encode");
    };
    let args: Vec<_> = encoding
        .run
        .args
        .iter()
        .map(|a| a.to_string_lossy())
        .collect();
    assert!(args.contains(&"file:in.flac".into()), "{args:?}");
    assert!(!args.contains(&"pipe:1".into()), "{args:?}");
    assert_eq!(mux.tracks.len(), 2);
    assert!(mux.tracks.iter().all(|track| track.source == 0));

    // the video's encode is a run of its own beside a kept sound encode
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.select_tracks(&[FIRST_AUDIO]).unwrap();
    spec.transforms = vec![
        picture_encode(VIDEO, &x265_encode()),
        sound_encode(FIRST_AUDIO, AudioCodec::Flac, None),
    ];
    spec.extracts = vec![Extraction::track(VIDEO, "in.hevc")];
    let graph = compiled(&spec, &plan_context(&probe));
    let labels = labels(&graph);
    assert!(
        labels.contains(&"encode (remuxkit, ffmpeg)".to_owned()),
        "{labels:?}"
    );
    assert!(labels.contains(&"encode (ffmpeg)".to_owned()), "{labels:?}");
    let mux = the_mux(&graph);
    assert_eq!(mux.encodings().count(), 1);
}

/// The probe of an MP4 file of a video and an audio track, each under its
/// track_ID as its number, which remuxkit's MP4 reader serves
fn mp4_film() -> MediaInfo {
    let mut probe = info(vec![video(0), audio(1)]);
    probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    for track in &mut probe.tracks {
        let common = track.common_mut().unwrap();
        common.number = Some(u64::from(common.index) + 1);
        common.uid = None;
        common.mp4 = Some(mp4_extraction_facts(Mp4Answer::Served));
    }

    probe
}

/// A bare ADTS file of one AAC track, which remuxkit's ADTS reader reads
fn adts_file() -> MediaInfo {
    let mut probe = info(vec![audio(0)]);
    probe.container.format = Some("aac".to_owned());
    probe.tracks[0].common_mut().unwrap().codec = "aac".to_owned();

    probe
}

/// A file of `format` whose tracks are of `codecs`, as ffprobe names them,
/// each starting at the seconds `starts` gives it. The first is a picture
/// where `codecs` has more than one, and the rest are sound
fn file_of(format: &str, codecs: &[&str], starts: &[f64]) -> MediaInfo {
    let pictured = codecs.len() > 1;
    let tracks = (0..codecs.len()).map(|index| match index {
        0 if pictured => video(0),
        index => audio(index as u32),
    });
    let mut probe = info(tracks.collect());
    probe.container.format = Some(format.to_owned());
    let of_tracks = probe.tracks.iter_mut().zip(codecs.iter().zip(starts));
    for (track, (codec, start)) in of_tracks {
        let common = track.common_mut().unwrap();
        (common.codec, common.start_secs) = ((*codec).to_owned(), Some(*start));
    }

    probe
}

/// The mux feeds the encode of a track of each kind of file that its
/// readers read, as the reader of the file reads it: a bare ADTS file's
/// track, and a track of a file that ffmpeg's pipe carries, such as a
/// transport stream's, a program stream's and a bare AC-3 file's. So it
/// does for the file as the input and as an extra. The job is one step of
/// the mux, which writes the output
#[test]
fn the_mux_feeds_the_encode_of_a_track_of_each_file_its_readers_read() {
    let matroska = film();
    let cases = [
        ("an ADTS file", adts_file(), 0),
        (
            "a transport stream",
            file_of("mpegts", &["hevc", "ac3"], &[10.0, 10.0]),
            1,
        ),
        (
            "a program stream",
            file_of("mpeg", &["mpeg2video", "ac3"], &[0.5, 0.5]),
            1,
        ),
        ("a bare AC-3 file", file_of("ac3", &["ac3"], &[0.0]), 0),
    ];
    for (case, probe, id) in cases {
        let as_input = {
            let mut spec = RemuxSpec::keeping_all(&probe, "in", "out.mkv");
            spec.transforms = vec![sound_encode(TrackRef::input(id), AudioCodec::Flac, None)];
            spec
        };
        let as_extra = {
            let mut spec = RemuxSpec::keeping_all(&matroska, "in.mkv", "out.mkv");
            spec.add_extra("extra".into(), &probe).unwrap();
            let of_extra = TrackRef::new(1, id);
            spec.transforms = vec![sound_encode(of_extra, AudioCodec::Flac, None)];
            spec
        };
        let jobs = [
            (as_input, vec![probe.clone()], 0),
            (as_extra, vec![matroska.clone(), probe.clone()], 1),
        ];
        for (spec, probes, source) in jobs {
            let graph = compiled(&spec, &context_of(&probes));
            let labels = labels(&graph);
            assert_eq!(labels, ["encode (remuxkit, ffmpeg)"], "{case}");
            let fed: Vec<(usize, u64)> = (the_mux(&graph).encodings())
                .map(|encoding| (encoding.fed_source, encoding.fed_number))
                .collect();
            assert_eq!(fed, [(source, id)], "{case}");
        }
    }
}

/// What a plan says of its mux, by shape: its steps, each kept track's
/// label, whether it is read from an encode, its sync and its tap, and the
/// arguments of each encode's ffmpeg. The number a track is read by is the
/// TrackNumber of a Matroska file's track and the index of a piped file's
fn shape(graph: &Graph) -> (Vec<String>, Vec<String>, Vec<Vec<String>>) {
    let mux = the_mux(graph);
    let tracks = mux.tracks.iter().map(|track| {
        let encoded = matches!(mux.sources[track.source], Source::Encoded(_));
        format!(
            "{} encoded {encoded} {:?} {:?}",
            track.label, track.sync, track.tap
        )
    });
    let args = mux.encodings().map(|encoding| {
        let args = encoding.run.args.iter();
        args.map(|arg| arg.to_string_lossy().into_owned()).collect()
    });

    (labels(graph), tracks.collect(), args.collect())
}

/// The mux runs the encode of a transport stream's sound as it runs a
/// Matroska file's: beside a sync either way, kept and extracted, only
/// extracted, into a WebM file, beside the encode of another track, as an
/// extra's beside a Matroska input, and beside the encode of a track of
/// that input. Each plan is the one
/// of the Matroska twin of the file, a file of the same tracks at the same
/// starts
#[test]
fn the_routes_of_a_transport_streams_encode_are_a_matroska_files() {
    let ts = file_of("mpegts", &["hevc", "ac3", "ac3"], &[0.0, 0.0, 0.0]);
    let mut twin = ts.clone();
    twin.container.format = Some("matroska,webm".to_owned());
    give_tracks_numbers_and_uids(&mut twin);
    let film = film();
    let sound = TrackRef::input(2);
    let synced = |shift_ms| {
        let mut encode = sound_encode(sound, AudioCodec::Flac, None);
        encode.intents = encode.intents.with_sync(shifted(shift_ms));
        encode
    };
    let flac = sound_encode(sound, AudioCodec::Flac, None);
    type Route = (&'static str, fn(&mut RemuxSpec), Vec<TrackTransform>);
    let routes: [Route; 6] = [
        ("250 ms later", |_| {}, vec![synced(250)]),
        ("250 ms earlier", |_| {}, vec![synced(-250)]),
        (
            "kept and extracted",
            |spec| spec.extracts = vec![Extraction::track(TrackRef::input(2), "in.flac")],
            vec![flac.clone()],
        ),
        (
            "only extracted",
            |spec| {
                spec.select_tracks(&[VIDEO, FIRST_AUDIO]).unwrap();
                spec.extracts = vec![Extraction::track(TrackRef::input(2), "in.flac")];
            },
            vec![flac.clone()],
        ),
        (
            "into WebM",
            |spec| {
                spec.destination = Destination::new_file("out.webm");
                spec.select_tracks(&[TrackRef::input(2)]).unwrap();
            },
            vec![sound_encode(sound, AudioCodec::Opus, Some(256))],
        ),
        (
            "beside the encode of another track",
            |_| {},
            vec![flac, sound_encode(FIRST_AUDIO, AudioCodec::Flac, None)],
        ),
    ];
    for (case, edit, transforms) in routes {
        let plan = |probe: &MediaInfo| {
            let mut spec = RemuxSpec::keeping_all(probe, "in", "out.mkv");
            edit(&mut spec);
            spec.transforms = transforms.clone();
            shape(&compiled(&spec, &plan_context(probe)))
        };
        assert_eq!(plan(&ts), plan(&twin), "{case}");
    }

    // the file as an extra beside a Matroska input, and its encode beside
    // the input's
    let of_extra = TrackRef::new(1, 2);
    for (case, also) in [
        ("an extra's", None),
        ("beside the input's", Some(FIRST_AUDIO)),
    ] {
        let plan = |extra: &MediaInfo| {
            let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
            spec.add_extra("extra".into(), extra).unwrap();
            spec.transforms = vec![sound_encode(of_extra, AudioCodec::Flac, None)];
            let input = also.map(|track| sound_encode(track, AudioCodec::Ac3, Some(640)));
            spec.transforms.extend(input);
            shape(&compiled(
                &spec,
                &context_of(&[film.clone(), extra.clone()]),
            ))
        };
        assert_eq!(plan(&ts), plan(&twin), "{case}");
    }
}

/// The read of a transport stream moves the file so that its earliest kept
/// track starts at 0, and the feed of an encode keeps the read's times. The
/// file of an encode's extraction starts at 0. So ffmpeg moves that file
/// back by what its track starts after the earliest kept track
#[test]
fn the_extraction_of_a_fed_encode_starts_at_0_after_the_move_of_the_kept_tracks() {
    let ts = file_of("mpegts", &["hevc", "ac3", "ac3"], &[10.0, 10.0, 10.5]);
    let second = TrackRef::input(2);
    let mut spec = RemuxSpec::keeping_all(&ts, "in.ts", "out.mkv");
    spec.transforms = vec![sound_encode(second, AudioCodec::Flac, None)];
    spec.extracts = vec![Extraction::track(second, "in.flac")];

    let graph = compiled(&spec, &plan_context(&ts));
    let encodings: Vec<&Encoding> = the_mux(&graph).encodings().collect();
    let [encoding] = &encodings[..] else {
        panic!("one encode: {encodings:?}");
    };
    let args: Vec<_> = (encoding.run.args.iter())
        .map(|arg| arg.to_string_lossy())
        .collect();
    let moved_back = (args.iter())
        .position(|arg| arg == "-output_ts_offset")
        .map(|at| &*args[at + 1]);
    assert_eq!(moved_back, Some("-0.5"), "{args:?}");
}

/// The read of a transport stream moves the file so that its earliest kept
/// track starts at 0, and leaves out what lies ahead of that. A sound track
/// that starts earlier and that the output keeps no track of, whose encode
/// is only extracted, is read by a reader of its own. That read starts the
/// track at 0, so that the extraction holds each of its frames. A track the
/// output keeps, as it is or encoded, is read with its file
#[test]
fn an_unkept_track_of_a_piped_file_whose_encode_is_only_extracted_is_read_alone() {
    let ts = file_of("mpegts", &["hevc", "ac3", "ac3"], &[10.0, 10.0, 9.9]);
    let second = TrackRef::input(2);
    let mut spec = RemuxSpec::keeping_all(&ts, "in.ts", "out.mkv");
    spec.select_tracks(&[VIDEO, FIRST_AUDIO]).unwrap();
    spec.transforms = vec![sound_encode(second, AudioCodec::Flac, None)];
    spec.extracts = vec![Extraction::track(second, "in.flac")];
    let moved_of = |spec: &RemuxSpec| {
        let graph = compiled(spec, &plan_context(&ts));
        let mux = the_mux(&graph);
        let Source::Remuxed(remuxing) = &mux.sources[0] else {
            panic!("{:?}", mux.sources);
        };
        let encodings: Vec<&Encoding> = mux.encodings().collect();
        let [encoding] = &encodings[..] else {
            panic!("one encode: {encodings:?}");
        };
        let alone = encoding.read_alone.as_ref().map(|alone| alone.moved_nanos);
        let streams: Vec<u64> = remuxing.sound.iter().map(|sound| sound.stream).collect();

        (remuxing.moved_nanos, alone, streams)
    };

    assert_eq!(
        moved_of(&spec),
        (-10_000_000_000, Some(-9_900_000_000), vec![1, 2])
    );

    let mut kept = RemuxSpec::keeping_all(&ts, "in.ts", "out.mkv");
    kept.transforms = vec![sound_encode(second, AudioCodec::Flac, None)];
    assert_eq!(moved_of(&kept), (-9_900_000_000, None, vec![1, 2]));

    let derived = second.nth_derived(1);
    let mut beside = RemuxSpec::keeping_all(&ts, "in.ts", "out.mkv");
    beside.keep_derived(derived, from_ref(&ts)).unwrap();
    beside.transforms = vec![sound_encode(derived, AudioCodec::Flac, None)];
    beside.extracts = vec![Extraction::track(derived, "in.flac")];
    assert_eq!(moved_of(&beside), (-9_900_000_000, None, vec![1, 2]));
}

/// A job with a kept track the muxer does not take, encoded or not, is
/// refused by that track. So is a converted track of a file ffmpeg's pipe
/// carries beside an encode, which validate refuses by the pass's own
/// refusal. A job in place has no mux. Beside a job the mux writes, a
/// picture encode that is only extracted keeps its own step, an MP4
/// track's as a Matroska track's
#[test]
fn the_jobs_whose_encodes_the_mux_does_not_run() {
    let probe = film();
    let mp4 = mp4_film();

    let mut unnumbered = probe.clone();
    unnumbered.tracks[3].common_mut().unwrap().number = None;
    let mut of_unnumbered = RemuxSpec::keeping_all(&unnumbered, "in.mkv", "out.mkv");
    of_unnumbered.transforms = vec![sound_encode(FIRST_AUDIO, AudioCodec::Flac, None)];

    let mut unnumbered_audio = probe.clone();
    unnumbered_audio.tracks[1].common_mut().unwrap().number = None;
    let mut of_unnumbered_audio = RemuxSpec::keeping_all(&unnumbered_audio, "in.mkv", "out.mkv");
    of_unnumbered_audio.transforms = vec![sound_encode(FIRST_AUDIO, AudioCodec::Flac, None)];

    let mut transport_stream = info(vec![dolby_vision_7(0), audio(1)]);
    transport_stream.container.format = Some("mpegts".to_owned());
    for (track, codec) in transport_stream.tracks.iter_mut().zip(["hevc", "ac3"]) {
        track.common_mut().unwrap().codec = codec.to_owned();
    }
    let sound = matroska_info(vec![audio(0)]);
    let mut piped = RemuxSpec::keeping_all(&transport_stream, "in.ts", "out.mkv");
    piped.add_extra("sound.mka".into(), &sound).unwrap();
    piped.transforms = vec![
        to_81(VIDEO),
        sound_encode(TrackRef::new(1, 0), AudioCodec::Flac, None),
    ];

    let mut in_place = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    in_place.destination = Destination::InPlace;
    in_place.transforms = vec![sound_encode(FIRST_AUDIO, AudioCodec::Flac, None)];
    in_place.extracts = vec![Extraction::track(FIRST_AUDIO, "in.flac")];

    let mut mp4_extracted = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    mp4_extracted.add_extra("extra.mp4".into(), &mp4).unwrap();
    mp4_extracted.select_tracks(&[VIDEO, FIRST_AUDIO]).unwrap();
    let of_the_extra = TrackRef::new(1, 0);
    mp4_extracted.transforms = vec![picture_encode(of_the_extra, &x265_encode())];
    mp4_extracted.extracts = vec![Extraction::track(of_the_extra, "extra.hevc")];

    let unnumbered_track = |track| NotForTheMuxer::Track {
        track,
        refusal: TrackRefusal::Unnumbered(Unnumbered::NoNumber),
    };
    let refused = [
        (
            of_unnumbered,
            vec![unnumbered],
            unnumbered_track(TrackRef::input(3)),
        ),
        (
            of_unnumbered_audio,
            vec![unnumbered_audio],
            unnumbered_track(FIRST_AUDIO),
        ),
        (
            piped.clone(),
            vec![transport_stream.clone(), sound.clone()],
            NotForTheMuxer::SpecRefused { track: VIDEO },
        ),
    ];
    for (spec, probes, refusal) in refused {
        assert_eq!(mux::not_for_the_muxer(&spec, &probes), Some(refusal));
    }
    let context = context_of(&[transport_stream, sound]);
    let unread = SpecError::TransformContainerUnread { track: VIDEO };
    assert_eq!(piped.validate(&context), Err(vec![unread]));

    let cases: [(&str, RemuxSpec, Vec<MediaInfo>); 2] = [
        ("in place", in_place, vec![probe.clone()]),
        (
            "an MP4 picture only extracted",
            mp4_extracted,
            vec![probe.clone(), mp4],
        ),
    ];
    let mut out = String::new();
    for (case, spec, probes) in cases {
        let context = context_of(&probes);
        let graph = compiled(&spec, &context);
        let encoded_by_the_mux = graph.order().unwrap().into_iter().any(
            |ix| matches!(&graph[ix].step, Step::Mux(mux) if mux.encodings().next().is_some()),
        );
        assert!(!encoded_by_the_mux, "{case}");
        out.push_str(&format!("{case}: {}\n", labels(&graph).join(", ")));
    }
    insta::assert_snapshot!("mux-encode-routes-kept", out);
}

/// A step of the mux that encodes is the encode, a transform. Beside a
/// conversion it is the conversion's pass. A carry injects where its RPUs
/// are new to the track. The step decodes the fed video's codec
#[test]
fn a_mux_that_encodes_is_titled_for_its_work_and_decodes_its_fed_videos() {
    let probe = film();
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.transforms = vec![picture_encode(VIDEO, &x265_encode())];
    let graph = compiled(&spec, &plan_context(&probe));
    let order = graph.order().unwrap();
    let step = &graph[order[0]].step;
    let info = step.info();
    assert_eq!(
        (info.title.as_str(), info.verb, info.kind),
        ("encode", "encoding", StepKind::Transform)
    );
    assert_eq!(step_label(step), "encode (remuxkit, dolby_vision, ffmpeg)");
    assert_eq!(step.decoded_codecs(), [VideoCodec::Hevc]);

    // a sound encode decodes no picture
    spec.transforms = vec![sound_encode(FIRST_AUDIO, AudioCodec::Flac, None)];
    let graph = compiled(&spec, &plan_context(&probe));
    let order = graph.order().unwrap();
    assert!(graph[order[0]].step.decoded_codecs().is_empty());

    // a plain remux stays the remux
    let plain = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    let graph = compiled(&plain, &plan_context(&probe));
    let order = graph.order().unwrap();
    let info = graph[order[0]].step.info();
    assert_eq!((info.title.as_str(), info.kind), ("remux", StepKind::Remux));
}

/// Verify expects the UID the plan gives an encoded track: its fed track's
/// where it takes that track's place, and a drawn one where it is derived.
/// remuxkit writes the record of a picture the mux encodes and carries
#[test]
fn verify_expects_the_uid_the_plan_gives_each_encoded_track() {
    let probe = film();
    let derived = FIRST_AUDIO.nth_derived(1);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.keep_derived(derived, from_ref(&probe)).unwrap();
    spec.transforms = vec![
        picture_encode(VIDEO, &x265_encode()),
        sound_encode(derived, AudioCodec::Ac3, Some(640)),
    ];
    let context = plan_context(&probe);
    let graph = compiled(&spec, &context);
    let steps: Vec<&Step> = (graph.order().unwrap().into_iter())
        .map(|ix| &graph[ix].step)
        .collect();
    let planned = mux::planned_uids(steps.iter().copied(), Path::new("out.mkv"));
    let drawn = the_mux(&graph).tracks[2].uid;
    assert_eq!(planned, [(0, 101), (2, drawn)]);

    // an output of the input's tracks, the derived one at its place
    let mut output = probe.clone();
    let mut ac3 = audio(4);
    ac3.common_mut().unwrap().uid = Some(drawn);
    output.tracks.insert(2, ac3);
    for (index, track) in output.tracks.iter_mut().enumerate() {
        track.common_mut().unwrap().index = index as u32;
    }
    let uid_divergences = |output: &MediaInfo| {
        let found = verify(&spec, &context, output, &planned);
        let uids = found.into_iter().filter(|d| d.field == "uid");
        uids.map(|d| (d.track, d.expected)).collect::<Vec<_>>()
    };
    assert_eq!(uid_divergences(&output), []);

    let video_uid = &mut output.tracks[0].common_mut().unwrap().uid;
    *video_uid = Some(7);
    assert_eq!(uid_divergences(&output), [(Some(0), "101".to_owned())]);

    assert!(record_by_remuxkit(&spec, from_ref(&probe), VIDEO));
}

/// The entry of a derived track's encode is no default track, whatever its
/// fed track is. Where the job makes it one, the plan sets the flag. Where
/// the job says it is none, the entry has it so already
#[test]
fn a_derived_track_is_no_default_track_unless_the_job_makes_it_one() {
    let mut probe = film();
    probe.tracks[1].common_mut().unwrap().default = true;
    let derived = FIRST_AUDIO.nth_derived(1);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.keep_derived(derived, from_ref(&probe)).unwrap();
    spec.transforms = vec![sound_encode(derived, AudioCodec::Ac3, Some(640))];
    let flags_of = |spec: &RemuxSpec| {
        let graph = compiled(spec, &plan_context(&probe));
        let mux = the_mux(&graph);
        let track = mux.tracks.iter().find(|t| t.label == "1.1").unwrap();
        let flags = track.entry.flags.iter().map(|(flag, on)| (*flag, *on));
        flags.collect::<Vec<_>>()
    };
    assert_eq!(flags_of(&spec), []);

    let at = spec
        .tracks
        .iter()
        .position(|t| t.track_ref() == derived)
        .unwrap();
    spec.tracks[at].default = Some(true);
    assert_eq!(flags_of(&spec), [(muxkit::TrackFlag::Default, true)]);
    spec.tracks[at].default = Some(false);
    assert_eq!(flags_of(&spec), []);
}

/// A transport stream says of none of its tracks whether it is a default
/// one, and its plain remux makes each a default track. So is the encode
/// that takes a track's place. A derived track's encode is no default
/// track, as for a Matroska file's track. Where the job makes it one, the
/// plan sets the flag
#[test]
fn an_encode_of_a_transport_streams_track_is_a_default_track_and_a_derived_one_is_not() {
    let ts = file_of("mpegts", &["hevc", "ac3"], &[0.0, 0.0]);
    let derived = FIRST_AUDIO.nth_derived(1);
    let mut spec = RemuxSpec::keeping_all(&ts, "in.ts", "out.mkv");
    spec.keep_derived(derived, from_ref(&ts)).unwrap();
    spec.transforms = vec![
        sound_encode(FIRST_AUDIO, AudioCodec::Flac, None),
        sound_encode(derived, AudioCodec::Ac3, Some(640)),
    ];
    let flags_of = |spec: &RemuxSpec, label: &str| {
        let graph = compiled(spec, &plan_context(&ts));
        let mux = the_mux(&graph);
        let track = mux.tracks.iter().find(|t| t.label == label).unwrap();
        let flags = track.entry.flags.iter().map(|(flag, on)| (*flag, *on));
        flags.collect::<Vec<_>>()
    };
    assert_eq!(flags_of(&spec, "1"), []);
    assert_eq!(
        flags_of(&spec, "1.1"),
        [(muxkit::TrackFlag::Default, false)]
    );

    let at = (spec.tracks.iter())
        .position(|t| t.track_ref() == derived)
        .unwrap();
    spec.tracks[at].default = Some(true);
    assert_eq!(flags_of(&spec, "1.1"), [(muxkit::TrackFlag::Default, true)]);
}

/// The output of a job the mux writes holds the encode of an encoded track,
/// not the track as its file stores it. The estimate counts the encode's
/// size alone, and no warning says the track stays as it is stored
#[test]
fn an_encoded_track_of_a_compressed_source_comes_out_as_its_encode() {
    let mut probe = film();
    probe.container.size_bytes = Some(1_000_000_000);
    for track in &mut probe.tracks {
        let common = track.common_mut().unwrap();
        (common.size_bytes, common.duration_secs) = (Some(1_000_000), Some(100.0));
    }
    probe.tracks[1].common_mut().unwrap().content_encodings = vec![TrackEncoding {
        kind: 0,
        algorithm: 0,
    }];
    let compressed_with_bzlib = TrackEncoding {
        kind: 0,
        algorithm: 1,
    };
    probe.tracks[2].common_mut().unwrap().content_encodings = vec![compressed_with_bzlib];
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.transforms = vec![
        sound_encode(FIRST_AUDIO, AudioCodec::Ac3, Some(640)),
        sound_encode(SECOND_AUDIO, AudioCodec::Ac3, Some(640)),
    ];
    let context = plan_context(&probe);
    assert!(mux::muxes(&spec, from_ref(&probe)));

    // 640 kbps over 100 s, in place of 1 MB, for each of the two
    let output = estimate(&spec, &context).output_bytes;
    assert_eq!(output, Some(1_000_000_000 - 2 * 1_000_000 + 2 * 8_000_000));
    let kept_encoded = |warning: &Warning| matches!(warning, Warning::KeptEncoded { .. });
    assert!(!warnings(&spec, &context).iter().any(kept_encoded));
}

/// A CPU encode beside a GPU encode of another file asks for one GPU
/// encoder. The mux runs both
#[test]
fn a_cpu_encode_beside_a_gpu_encode_of_another_file_is_the_muxs() {
    let probe = film();
    let second_film = matroska_info(vec![video(0)]);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.add_extra("second.mkv".into(), &second_film).unwrap();
    spec.transforms = vec![
        picture_encode(VIDEO, &nvenc_encode()),
        picture_encode(TrackRef::new(1, 0), &x265_encode()),
    ];
    let graph = compiled(&spec, &context_of(&[probe, second_film]));
    assert_eq!(the_mux(&graph).encodings().count(), 2);
}

/// The tap of a kept AV1 encode that is also extracted is given the frame
/// rate its source track declares. Its IVF file takes the rate that fits
/// its frames' times, this one first, as the file of the encode extracted
/// alone does. No other encode has an IVF rate
#[test]
fn the_tap_of_a_kept_av1_encode_is_given_its_sources_declared_frame_rate() {
    let mut probe = matroska_info(vec![video(0), audio(1)]);
    if let Track::Video(video) = &mut probe.tracks[0] {
        video.frame_rate = Some(Rational {
            num: 24000,
            den: 1001,
        });
        (video.common.frames, video.common.duration_secs) = (Some(1000), Some(41.708));
    }
    let rate_of = |encode: &VideoEncode, extracted: bool| {
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms = vec![picture_encode(VIDEO, encode)];
        if extracted {
            spec.extracts = vec![Extraction::track(VIDEO, "in.ivf")];
        }
        let graph = compiled(&spec, &plan_context(&probe));
        let mut encodings = the_mux(&graph).encodings();
        encodings.next().expect("an encode").ivf_rate
    };

    assert_eq!(rate_of(&svt_av1_encode(), true), Some((24000, 1001)));
    assert_eq!(rate_of(&svt_av1_encode(), false), None);
    assert_eq!(rate_of(&x265_encode(), true), None);
}
