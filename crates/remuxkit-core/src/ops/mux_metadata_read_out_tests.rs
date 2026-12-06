//! Which jobs that extract a video track's RPUs or HDR10+ metadata have the
//! mux read the metadata out of the track as it writes the track, and
//! which keep a read of the track of its own. The mux does so for a kept
//! track that no pass changes, of a Matroska file or a bare HEVC stream,
//! where it writes the output. Such a job is one read of the file, titled
//! and counted as a remux

use std::path::{Path, PathBuf};

use super::graph::{Graph, anchor};
use super::mux::{not_for_the_muxer, reads_metadata_out_as_it_writes};
use super::{NotForTheMuxer, Step, TrackRefusal, compile};
use crate::dovi::StreamFormat;
use crate::plan::{PlanContext, StepKind};
use crate::probe::{CodedHeaders, MediaInfo, Mp4Answer, Mp4Refusal, Track};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, DolbyVision, DvTarget, Extraction, Hdr10Plus, Intents,
    RemuxSpec, TrackRef, TrackSelection, TrackSync, TrackTransform, VideoIntents,
};
use crate::testing::{
    audio, dolby_vision_7, green_mile_in_ivf, hdr10, info, matroska_info, mp4_extraction_facts,
    plan_context,
};

const VIDEO: TrackRef = TrackRef::input(0);

/// What a step of a plan is, as the steps of these jobs differ
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// remuxkit's muxer. Each pass of its tracks, by the track's place in
    /// the output, the format and the number it reads the track by, and
    /// whether the pass changes the frames
    Mux(Vec<(usize, StreamFormat, Option<u64>, bool)>),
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

/// The plan of `spec` over `probes`, the probe of each source
fn planned(spec: &RemuxSpec, probes: &[MediaInfo]) -> Graph {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };

    compile(spec, &context, anchor(spec))
}

/// The kinds of the steps of the plan of `spec`, in their order
fn steps_of(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Kind> {
    let graph = planned(spec, probes);
    let order = graph.order().unwrap().into_iter();

    order
        .map(|ix| match &graph[ix].step {
            Step::Mux(mux) => {
                let passes = (mux.tracks.iter().enumerate()).filter_map(|(place, track)| {
                    let c = track.conversion.as_ref()?;
                    Some((place, c.format, c.track, c.changes_frames()))
                });
                Kind::Mux(passes.collect())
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

/// A pass of its own that writes only metadata files
const READ_OF_ITS_OWN: Kind = Kind::Pass {
    writes_a_stream: false,
};

/// The job that keeps every track of `probe`, from `input` into `output`,
/// and extracts the RPUs and the HDR10+ metadata of its first track
fn extracting(probe: &MediaInfo, input: &str, output: &str) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, input, output);
    spec.extracts = vec![
        Extraction::rpu(VIDEO, "out.rpu.bin"),
        Extraction::hdr10plus(VIDEO, "out.json"),
    ];

    spec
}

/// A film of a profile 7 video and an audio track, numbered 1 and 2
fn film() -> MediaInfo {
    matroska_info(vec![dolby_vision_7(0), audio(1)])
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

/// A bare HEVC stream of an HDR10 video, as ffprobe names it
fn bare_stream() -> MediaInfo {
    let mut stream = info(vec![hdr10(0)]);
    stream.container.format = Some("hevc".to_owned());

    stream
}

/// An IVF file of AV1, whose first frame holds a sequence header
fn ivf_file() -> MediaInfo {
    let mut probe = green_mile_in_ivf();
    if let Track::Video(video) = &mut probe.tracks[0] {
        video.coded = Some(CodedHeaders::default());
    }

    probe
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

/// The pass that only reads the input's track, by the format and the
/// number its reader takes it by, at the output's first place
fn reading(format: StreamFormat, number: Option<u64>) -> Kind {
    Kind::Mux(vec![(0, format, number, false)])
}

/// The mux reads the metadata out of a kept track as it writes it, from a
/// Matroska file and from a bare HEVC stream. The job is one step of the
/// muxer, which reads the file once and writes the extractions. No read of
/// its own is left
#[test]
fn the_mux_reads_the_metadata_out_of_a_kept_track_of_a_matroska_file_or_a_bare_stream() {
    let cases = [
        (film(), "in.mkv", reading(StreamFormat::Matroska, Some(1))),
        (bare_stream(), "in.hevc", reading(StreamFormat::Raw, None)),
    ];

    for (probe, input, read) in cases {
        let probes = std::slice::from_ref(&probe);
        let spec = extracting(&probe, input, "out.mkv");
        assert!(
            reads_metadata_out_as_it_writes(&spec, probes, VIDEO),
            "{input}"
        );
        assert_eq!(steps_of(&spec, probes), [read], "{input}");

        let graph = planned(&spec, probes);
        let [mux] = graph.order().unwrap()[..] else {
            panic!("{input}: one step");
        };
        assert_eq!(graph[mux].reads, [PathBuf::from(input)], "{input}");
        let written = [
            Path::new("out.mkv"),
            Path::new("out.rpu.bin"),
            Path::new("out.json"),
        ];
        assert_eq!(graph[mux].writes, written, "{input}");
    }
}

/// The mux reads a track out only for an extraction of its RPUs or its
/// HDR10+ metadata. Neither a plain remux nor an extraction of the track's
/// own stream gives the track a pass
#[test]
fn only_an_extraction_of_metadata_has_the_mux_read_a_track_out() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    assert!(!reads_metadata_out_as_it_writes(&spec, probes, VIDEO));
    assert_eq!(steps_of(&spec, probes), [Kind::Mux(vec![])]);

    spec.extracts = vec![Extraction::track(VIDEO, "video.hevc")];
    assert!(!reads_metadata_out_as_it_writes(&spec, probes, VIDEO));
    let steps = steps_of(&spec, probes);
    assert_eq!(steps.last(), Some(&Kind::Mux(vec![])), "{steps:?}");
}

/// The MP4 reader and the IVF reader end a track at a frame the file ends
/// inside, where a read of the track of its own fails. A kept track of an
/// MP4 or an IVF file keeps the read of its own beside the mux
#[test]
fn a_track_of_an_mp4_or_an_ivf_file_keeps_its_own_read() {
    for (probe, input) in [(mp4_film(), "in.mp4"), (ivf_file(), "in.ivf")] {
        let probes = std::slice::from_ref(&probe);
        let spec = extracting(&probe, input, "out.mkv");
        assert!(
            !reads_metadata_out_as_it_writes(&spec, probes, VIDEO),
            "{input}"
        );
        let steps = steps_of(&spec, probes);
        assert_eq!(steps, [READ_OF_ITS_OWN, Kind::Mux(vec![])], "{input}");
    }
}

/// The mux reads the metadata out of a Matroska extra's kept track, and of
/// a track it writes into WebM
#[test]
fn the_mux_reads_the_metadata_out_of_an_extras_track_and_into_webm() {
    let input = matroska_info(vec![audio(0)]);
    let extra = film();
    let mut spec = RemuxSpec::keeping_all(&input, "in.mka", "out.mkv");
    spec.extras.push(PathBuf::from("extra.mkv"));
    let video = TrackRef::new(1, 0);
    spec.tracks
        .push(TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap());
    spec.extracts = vec![Extraction::rpu(video, "out.rpu.bin")];
    let probes = [input, extra];
    let read = Kind::Mux(vec![(1, StreamFormat::Matroska, Some(1), false)]);
    assert_eq!(steps_of(&spec, &probes), [read]);

    let probe = film();
    let webm = extracting(&probe, "in.mkv", "out.webm");
    let read = reading(StreamFormat::Matroska, Some(1));
    assert_eq!(steps_of(&webm, std::slice::from_ref(&probe)), [read]);
}

/// A track of a file that ffmpeg's pipe carries keeps the read of its own:
/// the mux writes the output, and a pass reads the track for the files
#[test]
fn a_track_of_a_file_the_pipe_carries_keeps_its_own_read() {
    let ts = transport_stream();
    let probes = std::slice::from_ref(&ts);
    let spec = extracting(&ts, "in.ts", "out.mkv");

    assert!(!reads_metadata_out_as_it_writes(&spec, probes, VIDEO));
    assert_eq!(
        steps_of(&spec, probes),
        [READ_OF_ITS_OWN, Kind::Mux(vec![])]
    );
}

/// A track the output drops keeps the read of its own. So does a job that
/// writes no new file
#[test]
fn a_track_the_output_drops_keeps_its_own_read() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);
    let mut dropped = extracting(&probe, "in.mkv", "out.mkv");
    dropped.select_tracks(&[TrackRef::input(1)]).unwrap();

    assert!(!reads_metadata_out_as_it_writes(&dropped, probes, VIDEO));
    assert_eq!(
        steps_of(&dropped, probes),
        [READ_OF_ITS_OWN, Kind::Mux(vec![])]
    );

    let mut untouched = extracting(&probe, "in.mkv", "out.mkv");
    untouched.destination = crate::spec::Destination::Untouched;
    untouched.tracks.clear();
    assert!(!reads_metadata_out_as_it_writes(&untouched, probes, VIDEO));
    assert_eq!(steps_of(&untouched, probes), [READ_OF_ITS_OWN]);
}

/// The FLAC encode of the audio track `track`
fn audio_to_flac(track: TrackRef) -> TrackTransform {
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

/// A job with an encode is the mux's, which reads the metadata out of the
/// track as it writes it. A job that the muxer does not write reads none
/// out: one that encodes a track of an MP4 file that the muxer does not
/// take, which is refused
#[test]
fn a_job_with_an_encode_is_the_muxers_and_reads_the_metadata_out() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);

    let mut encoding = extracting(&probe, "in.mkv", "out.mkv");
    encoding.transforms.push(audio_to_flac(TrackRef::input(1)));
    assert!(reads_metadata_out_as_it_writes(&encoding, probes, VIDEO));
    let read_out = Kind::Mux(vec![(0, StreamFormat::Matroska, Some(1), false)]);
    assert_eq!(steps_of(&encoding, probes), [read_out]);

    // an extra's MP4 track without a track_ID, which the muxer does not
    // take
    let mut mp4 = mp4_film();
    mp4.tracks[1].common_mut().unwrap().number = None;
    let with_mp4 = [probe.clone(), mp4.clone()];
    let mut beside_mp4 = extracting(&probe, "in.mkv", "out.mkv");
    beside_mp4.extras.push(PathBuf::from("extra.mp4"));
    let of_mp4 = TrackSelection::keeping_from(1, &mp4.tracks[1]).unwrap();
    beside_mp4.tracks.push(of_mp4);
    beside_mp4
        .transforms
        .push(audio_to_flac(TrackRef::new(1, 1)));
    assert!(!reads_metadata_out_as_it_writes(
        &beside_mp4,
        &with_mp4,
        VIDEO
    ));
    let refused = NotForTheMuxer::Track {
        track: TrackRef::new(1, 1),
        refusal: TrackRefusal::Mp4(Mp4Refusal::NoTrack),
    };
    assert_eq!(not_for_the_muxer(&beside_mp4, &with_mp4), Some(refused));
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

/// A track that a pass converts is no track the mux only reads: the
/// conversion writes the extractions from the frames it makes
#[test]
fn a_converted_track_is_converted_and_not_only_read() {
    let probe = film();
    let probes = std::slice::from_ref(&probe);
    let mut spec = extracting(&probe, "in.mkv", "out.webm");
    spec.transforms.push(to_81(VIDEO));

    assert!(!reads_metadata_out_as_it_writes(&spec, probes, VIDEO));
    let converting = Kind::Mux(vec![(0, StreamFormat::Matroska, Some(1), true)]);
    assert_eq!(steps_of(&spec, probes), [converting]);
}

/// Two video tracks, numbered 1 and 2, and an audio track 3
fn two_videos() -> MediaInfo {
    matroska_info(vec![dolby_vision_7(0), hdr10(1), audio(2)])
}

/// The sync of the audio track `track`, 40 ms later
fn synced(track: TrackRef) -> TrackTransform {
    let sync = Some(TrackSync {
        shift_ms: 40,
        stretch: None,
    });

    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents { sync, encode: None }),
    }
}

/// A job into a new Matroska file that converts one video track, encodes
/// none, and extracts the metadata of a second video track kept as it is,
/// is one step of the mux. The mux converts the one track and reads the
/// metadata out of the other as it writes them. An encode beside is the
/// mux's too, and changes none of it
#[test]
fn the_mux_reads_one_track_out_beside_the_conversion_of_another() {
    let probe = two_videos();
    let probes = std::slice::from_ref(&probe);
    let second = TrackRef::input(1);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.transforms.push(to_81(VIDEO));
    spec.extracts = vec![Extraction::hdr10plus(second, "out.json")];

    assert!(reads_metadata_out_as_it_writes(&spec, probes, second));
    let both = Kind::Mux(vec![
        (0, StreamFormat::Matroska, Some(1), true),
        (1, StreamFormat::Matroska, Some(2), false),
    ]);
    assert_eq!(steps_of(&spec, probes), std::slice::from_ref(&both));

    spec.transforms.push(audio_to_flac(TrackRef::input(2)));
    assert!(reads_metadata_out_as_it_writes(&spec, probes, second));
    assert_eq!(steps_of(&spec, probes), [both]);
}

/// `spec`'s one step: its title and its kind
fn titled(spec: &RemuxSpec, probes: &[MediaInfo]) -> (String, StepKind) {
    let graph = planned(spec, probes);
    let [step] = graph.order().unwrap()[..] else {
        panic!("one step");
    };
    let info = graph[step].step.info();

    (info.title, info.kind)
}

/// A mux that changes no frame is titled and counted as a remux, whatever
/// it reads out. A mux that converts one track and only reads another is
/// titled by the track it converts: a conversion converts, and a pass that
/// only adds the HDR10+ a track lacks injects
#[test]
fn a_mux_is_titled_by_the_tracks_it_converts_and_not_by_those_it_reads() {
    let probe = two_videos();
    let probes = std::slice::from_ref(&probe);
    let second = TrackRef::input(1);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.transforms.push(synced(TrackRef::input(2)));
    spec.extracts = vec![Extraction::rpu(VIDEO, "out.rpu.bin")];
    assert_eq!(titled(&spec, probes), ("remux".to_owned(), StepKind::Remux));

    spec.extracts
        .push(Extraction::hdr10plus(second, "out.json"));
    assert_eq!(titled(&spec, probes), ("remux".to_owned(), StepKind::Remux));

    let mut converting = spec.clone();
    converting.extracts = vec![Extraction::rpu(VIDEO, "out.rpu.bin")];
    converting.transforms.push(to_81(second));
    let both = Kind::Mux(vec![
        (0, StreamFormat::Matroska, Some(1), false),
        (1, StreamFormat::Matroska, Some(2), true),
    ]);
    assert_eq!(steps_of(&converting, probes), [both]);
    let transform = ("convert".to_owned(), StepKind::Transform);
    assert_eq!(titled(&converting, probes), transform);

    let mut injecting = spec.clone();
    injecting.extracts = vec![Extraction::rpu(VIDEO, "out.rpu.bin")];
    injecting.transforms.push(TrackTransform {
        track: second,
        intents: Intents::Video(VideoIntents {
            hdr10plus: Some(Hdr10Plus::File(PathBuf::from("in.json"))),
            ..VideoIntents::default()
        }),
    });
    let inject = ("inject".to_owned(), StepKind::Transform);
    assert_eq!(titled(&injecting, probes), inject);
}
