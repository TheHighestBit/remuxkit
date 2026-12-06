//! Which jobs with a converted track the mux writes, converting the track's
//! frames as it writes them, and which are refused: one case for each
//! condition of the mux's, and one for each kind of encode beside the
//! conversion

use std::path::{Path, PathBuf};

use super::graph::anchor;
use super::mux::{muxes, not_for_the_muxer};
use super::remux::record_by_remuxkit;
use super::{NotForTheMuxer, Step, TrackRefusal, compile};
use crate::dovi::StreamFormat;
use crate::mp4::SampleCountMismatch;
use crate::mux::Source;
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, Mp4Answer, Mp4Refusal};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Destination, DolbyVision, DvTarget, Extraction,
    Hdr10Plus, Intents, RemuxSpec, RpuSource, SpecError, TrackRef, TrackSelection, TrackSync,
    TrackTransform, VideoIntents,
};
use crate::testing::{
    audio, dolby_vision_7, hdr10, info, matroska_info, mp4_extraction_facts, plan_context,
    svt_av1_encode,
};

const VIDEO: TrackRef = TrackRef::input(0);

/// What a step of a plan is, as the steps of these jobs differ
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// remuxkit's muxer, converting the tracks at these places of the
    /// output from these sources
    Converting(Vec<(usize, StreamFormat, Option<u64>)>),
    /// remuxkit's muxer, converting no track
    Mux,
    /// The Matroska copy
    Copy,
    /// mkvmerge
    Mkvmerge,
    /// A pass of its own over a track, which writes a stream or only
    /// metadata files
    Pass { writes_a_stream: bool },
    /// Any other step
    Other,
}

/// The kinds of the steps of the plan of `spec`, in their order. `probes`
/// holds the probe of each source
fn steps_of(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Kind> {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec));
    let order = graph.order().unwrap().into_iter();

    order
        .map(|ix| match &graph[ix].step {
            Step::Mux(mux) => {
                let converted = (mux.tracks.iter().enumerate()).filter_map(|(place, track)| {
                    let conversion = track.conversion.as_ref()?;
                    Some((place, conversion.format, conversion.track))
                });
                let converted: Vec<_> = converted.collect();
                match converted.is_empty() {
                    true => Kind::Mux,
                    false => Kind::Converting(converted),
                }
            }
            Step::Rewrite(_) => Kind::Copy,
            Step::Remux { .. } => Kind::Mkvmerge,
            Step::Convert(pass) => Kind::Pass {
                writes_a_stream: pass.output.is_some(),
            },
            _ => Kind::Other,
        })
        .collect()
}

/// A film of a profile 7 video and two audio tracks, numbered 1 to 3 with
/// the UIDs 101 to 103
fn film() -> MediaInfo {
    matroska_info(vec![dolby_vision_7(0), audio(1), audio(2)])
}

/// The conversion of `track` to profile 8.1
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

/// The audio track `track` moved later by `shift_ms`
fn synced(track: TrackRef, shift_ms: i64) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            sync: Some(TrackSync {
                shift_ms,
                stretch: None,
            }),
            encode: None,
        }),
    }
}

/// The job that keeps every track of `probe`, from `input` into `output`,
/// with its video converted to 8.1
fn converting(probe: &MediaInfo, input: &str, output: &str) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, input, output);
    spec.transforms.push(to_81(VIDEO));

    spec
}

/// The conversion that the mux makes of the input's video, a Matroska
/// file's track 1, at the output's first place
fn of_the_input() -> Kind {
    Kind::Converting(vec![(0, StreamFormat::Matroska, Some(1))])
}

/// A job that converts a track of a Matroska input and encodes none goes
/// to the mux, which converts the track as it writes the output: a new
/// Matroska file, one with a sync of another track, even a sync of 0, and
/// a WebM file
#[test]
fn a_conversion_without_an_encode_is_the_muxers() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);

    let plain = converting(&probe, "in.mkv", "out.mkv");
    assert_eq!(steps_of(&plain, probes), [of_the_input()]);
    assert!(muxes(&plain, probes));

    for shift_ms in [40, 0] {
        let mut beside_a_sync = converting(&probe, "in.mkv", "out.mkv");
        beside_a_sync
            .transforms
            .push(synced(TrackRef::input(1), shift_ms));
        assert_eq!(
            steps_of(&beside_a_sync, probes),
            [of_the_input()],
            "{shift_ms}"
        );
    }

    let webm = converting(&probe, "in.mkv", "out.webm");
    assert_eq!(steps_of(&webm, probes), [of_the_input()]);
}

/// The FLAC encode of the audio track `track`
fn to_flac(track: TrackRef) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            sync: None,
            encode: Some(AudioEncode {
                codec: AudioCodec::Flac,
                bitrate_kbps: None,
                downmix: None,
            }),
        }),
    }
}

/// A new Matroska file of the input's tracks with an encode is the mux's,
/// with a conversion beside the encode or without one. Each kind of encode
/// is the mux's: of a kept track, of a derived track, and of a track that
/// is only extracted
#[test]
fn a_job_with_an_encode_is_the_muxs_too() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);
    let derived = TrackRef::input(1).nth_derived(1);

    let mut kept = converting(&probe, "in.mkv", "out.mkv");
    kept.transforms.push(to_flac(TrackRef::input(1)));
    let mut of_derived = converting(&probe, "in.mkv", "out.mkv");
    of_derived.keep_derived(derived, probes).unwrap();
    of_derived.transforms.push(to_flac(derived));
    let mut extracted = converting(&probe, "in.mkv", "out.mkv");
    extracted
        .select_tracks(&[VIDEO, TrackRef::input(1)])
        .unwrap();
    extracted.transforms.push(to_flac(TrackRef::input(2)));
    extracted
        .extracts
        .push(Extraction::track(TrackRef::input(2), Path::new("in.flac")));
    let mut alone = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    alone.transforms.push(to_flac(TrackRef::input(1)));

    let cases = [
        ("a kept track encoded", kept, of_the_input()),
        ("a derived track encoded", of_derived, of_the_input()),
        (
            "a track encoded and only extracted",
            extracted,
            of_the_input(),
        ),
        ("an encode and no conversion", alone, Kind::Mux),
    ];
    for (case, spec, kind) in cases {
        assert_eq!(steps_of(&spec, probes), [kind], "{case}");
        assert!(muxes(&spec, probes), "{case}");
    }
}

/// The mux takes a track whose chain is one pass, and a track it encodes
/// with its conversion or without one. An encode of another track beside
/// the conversion is the mux's as well
#[test]
fn a_chain_of_one_pass_or_an_encode_is_the_muxers() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);
    let mut spec = converting(&probe, "in.mkv", "out.webm");
    assert!(muxes(&spec, probes));

    for converted in [false, true] {
        let mut encoded = spec.clone();
        let dolby_vision = converted.then(|| DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        });
        encoded.transforms = vec![TrackTransform {
            track: VIDEO,
            intents: Intents::Video(VideoIntents {
                dolby_vision,
                encode: Some(svt_av1_encode()),
                ..VideoIntents::default()
            }),
        }];
        assert!(
            muxes(&encoded, probes),
            "the video encoded, converted: {converted}"
        );
    }

    spec.transforms.push(TrackTransform {
        track: TrackRef::input(1),
        intents: Intents::Audio(AudioIntents {
            sync: None,
            encode: Some(AudioEncode {
                codec: AudioCodec::Opus,
                bitrate_kbps: Some(128),
                downmix: None,
            }),
        }),
    });
    assert!(muxes(&spec, probes), "another track encoded");
    assert_eq!(steps_of(&spec, probes), [of_the_input()]);
}

/// The film's video as an extra of an input of sound alone
fn extra_film() -> [MediaInfo; 2] {
    [matroska_info(vec![audio(0)]), film()]
}

/// The probe of an MP4 file of a profile 7 video and an audio track,
/// numbered by their track_IDs. remuxkit's MP4 reader serves both
fn mp4_film() -> MediaInfo {
    let mut probe = info(vec![dolby_vision_7(0), audio(1)]);
    probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    for track in &mut probe.tracks {
        let common = track.common_mut().unwrap();
        common.number = Some(u64::from(common.index) + 1);
        common.uid = None;
        common.mp4 = Some(mp4_extraction_facts(Mp4Answer::Served));
    }

    probe
}

/// A converted track of each of the muxer's own readers is the muxer's: a
/// Matroska extra's, and an MP4 input's. The mux converts the track out of
/// its file, by its number there. An MP4 track that the muxer does not take
/// from its file is refused
#[test]
fn a_converted_track_of_each_reader_of_the_mux_is_the_muxers() {
    let [input, extra] = extra_film();
    let mut spec = RemuxSpec::keeping_all(&input, "in.mka", "out.mkv");
    spec.extras.push(PathBuf::from("extra.mkv"));
    let video = TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap();
    spec.tracks.push(video);
    spec.transforms.push(to_81(TrackRef::new(1, 0)));
    let converted = Kind::Converting(vec![(1, StreamFormat::Matroska, Some(1))]);
    assert_eq!(steps_of(&spec, &[input, extra]), [converted]);

    let mp4 = mp4_film();
    let spec = converting(&mp4, "in.mp4", "out.mkv");
    let converted = Kind::Converting(vec![(0, StreamFormat::Mp4, Some(1))]);
    assert_eq!(steps_of(&spec, std::slice::from_ref(&mp4)), [converted]);

    let mut disagreeing = mp4.clone();
    let facts = disagreeing.tracks[1].common_mut().unwrap().mp4.as_mut();
    facts.unwrap().table_mismatch = Some(SampleCountMismatch {
        sized: 2,
        timed: 1,
        chunked: 2,
    });
    let probes = std::slice::from_ref(&disagreeing);
    let counts = SampleCountMismatch {
        sized: 2,
        timed: 1,
        chunked: 2,
    };
    let refused = NotForTheMuxer::Track {
        track: TrackRef::input(1),
        refusal: TrackRefusal::Mp4(Mp4Refusal::TablesDisagree(counts)),
    };
    assert_eq!(not_for_the_muxer(&spec, probes), Some(refused));
}

/// A transport stream of an HEVC video and an AC-3 track, which ffmpeg's
/// pipe carries
fn transport_stream() -> MediaInfo {
    let mut probe = info(vec![dolby_vision_7(0), audio(1)]);
    probe.container.format = Some("mpegts".to_owned());
    let codecs = ["hevc", "ac3"];
    for (track, codec) in probe.tracks.iter_mut().zip(codecs) {
        track.common_mut().unwrap().codec = codec.to_owned();
    }

    probe
}

/// The mux converts no track of a file that ffmpeg's pipe carries. The pipe
/// carries the file as it is. Validate refuses such a conversion by the
/// pass's own refusal, and names nothing that keeps the job from the muxer
#[test]
fn a_converted_track_of_a_file_the_pipe_carries_is_refused_by_validate() {
    let ts = transport_stream();
    let probes = std::slice::from_ref(&ts);
    let plain = RemuxSpec::keeping_all(&ts, "in.ts", "out.mkv");
    assert_eq!(steps_of(&plain, probes), [Kind::Mux]);

    let spec = converting(&ts, "in.ts", "out.mkv");
    let spec_refused = NotForTheMuxer::SpecRefused { track: VIDEO };
    assert_eq!(not_for_the_muxer(&spec, probes), Some(spec_refused));
    let unread = SpecError::TransformContainerUnread { track: VIDEO };
    assert_eq!(spec.validate(&plan_context(&ts)), Err(vec![unread]));
}

/// A converted track that the output does not keep is only extracted. Its
/// pass stays a step of its own, which writes its stream, and the mux
/// takes the other tracks from their files. A job in place writes no new
/// file, and its pass writes the extraction alone
#[test]
fn a_converted_track_only_extracted_keeps_its_own_pass() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);
    let mut dropped = converting(&probe, "in.mkv", "out.mkv");
    dropped
        .select_tracks(&[TrackRef::input(1), TrackRef::input(2)])
        .unwrap();
    dropped
        .extracts
        .push(Extraction::track(VIDEO, Path::new("video.hevc")));
    let writes_a_stream = Kind::Pass {
        writes_a_stream: true,
    };
    assert_eq!(
        steps_of(&dropped, probes),
        [writes_a_stream.clone(), Kind::Mux]
    );

    let mut in_place = converting(&probe, "in.mkv", "out.mkv");
    in_place.destination = Destination::InPlace;
    in_place
        .extracts
        .push(Extraction::track(VIDEO, Path::new("video.hevc")));
    assert!(!muxes(&in_place, probes));
    let steps = steps_of(&in_place, probes);
    assert!(steps.contains(&writes_a_stream), "{steps:?}");
    assert!(!steps.contains(&of_the_input()), "{steps:?}");
}

/// A converted track that the output keeps and that is extracted too goes
/// through the mux, which writes the extraction from the packets the
/// output gets. No step of its own writes the track's stream
#[test]
fn a_kept_and_extracted_converted_track_is_tapped_by_the_mux() {
    let probe = film();
    let mut spec = converting(&probe, "in.mkv", "out.mkv");
    spec.extracts
        .push(Extraction::track(VIDEO, Path::new("video.hevc")));
    let context = plan_context(&probe);
    let graph = compile(&spec, &context, anchor(&spec));
    let steps: Vec<&Step> = (graph.order().unwrap().into_iter())
        .map(|ix| &graph[ix].step)
        .collect();

    let [Step::Mux(mux)] = &steps[..] else {
        panic!("one step of the mux");
    };
    let taps: Vec<Option<&Path>> = (mux.tracks.iter())
        .map(|track| track.tap.as_deref())
        .collect();
    assert_eq!(taps, [Some(Path::new("video.hevc")), None, None]);
    assert!(matches!(mux.sources[..], [Source::Matroska(_)]));
}

/// The steps that make the metadata files a conversion reads stay steps of
/// their own, ahead of the mux. The mux reads the files they write
#[test]
fn the_steps_that_make_a_conversions_files_come_ahead_of_the_mux() {
    let probe = film();
    let mut spec = converting(&probe, "in.mkv", "out.webm");
    spec.transforms[0].intents = Intents::Video(VideoIntents {
        hdr10plus: Some(crate::spec::Hdr10Plus::Measured),
        ..VideoIntents::default()
    });
    let context = plan_context(&probe);
    let graph = compile(&spec, &context, anchor(&spec));
    let order = graph.order().unwrap();
    let &[measure, mux] = order.as_slice() else {
        panic!("two steps, got {}", order.len());
    };

    let Step::MeasureHdr10Plus(measurement) = &graph[measure].step else {
        panic!("the measurement first");
    };
    let Step::Mux(mux_of_it) = &graph[mux].step else {
        panic!("the mux after it");
    };
    let json = &measurement.files.json;
    let conversion = mux_of_it.tracks[0].conversion.as_ref();
    assert_eq!(conversion.and_then(|c| c.hdr10plus_in.as_ref()), Some(json));
    assert!(graph[mux].reads.contains(json));
}

/// The mux's step reads the metadata files its conversion writes into the
/// frames, and writes the files it extracts of the frames
#[test]
fn the_mux_lists_the_metadata_files_its_conversions_read_and_write() {
    let probe = film();
    let mut spec = converting(&probe, "in.mkv", "out.mkv");
    spec.transforms = vec![
        TrackTransform {
            track: VIDEO,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::File(PathBuf::from("in.rpu.bin")),
                    ..DolbyVision::default()
                }),
                hdr10plus: Some(Hdr10Plus::File(PathBuf::from("in.json"))),
                ..VideoIntents::default()
            }),
        },
        synced(TrackRef::input(1), 40),
    ];
    spec.extracts.extend([
        Extraction::rpu(VIDEO, "out.rpu.bin"),
        Extraction::hdr10plus(VIDEO, "out.json"),
    ]);
    let graph = compile(&spec, &plan_context(&probe), anchor(&spec));
    let order = graph.order().unwrap();

    let &[mux] = order.as_slice() else {
        panic!("one step, got {}", order.len());
    };
    assert!(matches!(graph[mux].step, Step::Mux(_)));
    let paths = |names: [&str; 2]| names.map(PathBuf::from);
    for read in paths(["in.rpu.bin", "in.json"]) {
        assert!(graph[mux].reads.contains(&read), "{}", read.display());
    }
    for written in paths(["out.rpu.bin", "out.json"]) {
        assert!(
            graph[mux].writes.contains(&written),
            "{}",
            written.display()
        );
    }
}

/// A mux that converts tracks is titled as its tracks' passes. It injects
/// where every pass only adds metadata its track lacks. It converts where
/// one pass changes its track's own metadata, as a profile 7 video made 8.1
/// beside a video given an HDR10+ file
#[test]
fn a_mux_injects_where_every_pass_injects_and_converts_otherwise() {
    let [input, extra] = [film(), matroska_info(vec![hdr10(0)])];
    let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
    spec.extras.push(PathBuf::from("extra.mkv"));
    spec.tracks
        .push(TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap());
    let with_hdr10plus = |track| TrackTransform {
        track,
        intents: Intents::Video(VideoIntents {
            hdr10plus: Some(Hdr10Plus::File(PathBuf::from("in.json"))),
            ..VideoIntents::default()
        }),
    };
    let extra_video = TrackRef::new(1, 0);
    let probes = [input, extra];
    let titled = |spec: &RemuxSpec| {
        let context = PlanContext {
            sources: probes.to_vec(),
            ..plan_context(&probes[0])
        };
        let graph = compile(spec, &context, anchor(spec));
        let order = graph.order().unwrap();
        let &[mux] = order.as_slice() else {
            panic!("one step, got {}", order.len());
        };
        let Step::Mux(muxed) = &graph[mux].step else {
            panic!("the mux");
        };
        let converted = muxed.tracks.iter().filter(|t| t.conversion.is_some());
        assert_eq!(converted.count(), 2, "both videos converted");

        graph[mux].step.info().title
    };

    spec.transforms = vec![to_81(VIDEO), with_hdr10plus(extra_video)];
    assert_eq!(titled(&spec), "convert");
    spec.transforms = vec![with_hdr10plus(VIDEO), with_hdr10plus(extra_video)];
    assert_eq!(titled(&spec), "inject");
}

/// Verify expects of a converted track the record its writer writes. The
/// mux, which also converts beside an encode, writes remuxkit's record,
/// whose compatibility id is the colour's. A job beside an encode of an MP4
/// file's track that the muxer does not take is refused
#[test]
fn remuxkit_writes_the_record_of_a_track_the_mux_converts() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);
    let written_by_remuxkit =
        |spec: &RemuxSpec, probes: &[MediaInfo]| record_by_remuxkit(spec, probes, VIDEO);

    let mut beside_an_encode = converting(&probe, "in.mkv", "out.mkv");
    beside_an_encode
        .transforms
        .push(to_flac(TrackRef::input(1)));
    assert_eq!(steps_of(&beside_an_encode, probes), [of_the_input()]);
    assert!(written_by_remuxkit(&beside_an_encode, probes));

    for output in ["out.mkv", "out.webm"] {
        let muxed = converting(&probe, "in.mkv", output);
        assert_eq!(steps_of(&muxed, probes), [of_the_input()], "{output}");
        assert!(written_by_remuxkit(&muxed, probes), "{output}");
    }

    // an extra's MP4 track without a track_ID, which the muxer does not
    // take
    let mut mp4 = mp4_film();
    mp4.tracks[1].common_mut().unwrap().number = None;
    let with_mp4 = [probe.clone(), mp4.clone()];
    let mut beside_mp4 = converting(&probe, "in.mkv", "out.mkv");
    beside_mp4.extras.push(PathBuf::from("extra.mp4"));
    let of_mp4 = TrackRef::new(1, 1);
    let sound = TrackSelection::keeping_from(1, &mp4.tracks[1]).unwrap();
    beside_mp4.tracks.push(sound);
    beside_mp4.transforms.push(to_flac(of_mp4));
    let refused = NotForTheMuxer::Track {
        track: of_mp4,
        refusal: TrackRefusal::Mp4(Mp4Refusal::NoTrack),
    };
    assert_eq!(not_for_the_muxer(&beside_mp4, &with_mp4), Some(refused));
}
