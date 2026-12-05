//! Which jobs with an IVF file of AV1 remuxkit's muxer writes, reading the
//! file itself, and which keep today's route: mkvmerge's mux of the file
//! into scratch Matroska, a pass, and mkvmerge's remux. The muxer takes a
//! job that keeps the file's track as it is, beside a sync of another
//! track, or converted by a pass. A job that encodes the track keeps
//! today's route

use std::path::{Path, PathBuf};

use super::graph::anchor;
use super::{Step, compile};
use crate::mux::Source;
use crate::plan::PlanContext;
use crate::probe::{CodedHeaders, MediaInfo, Track};
use crate::spec::{
    ActiveArea, AudioIntents, DolbyVision, DvTarget, Extraction, Hdr10Plus, Intents, RemuxSpec,
    RpuSource, TrackRef, TrackSelection, TrackSync, TrackTransform, VideoIntents,
};
use crate::testing::{audio, green_mile_in_ivf, matroska_info, plan_context, svt_av1_encode};

const VIDEO: TrackRef = TrackRef::input(0);

/// What a step of a plan is, as the steps of these jobs differ
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    /// remuxkit's muxer, with the files it reads
    Mux(Vec<Source>),
    /// mkvmerge
    Mkvmerge,
    /// A pass over a track, which reads the file and writes a stream or
    /// only metadata files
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
            Step::Mux(mux) => Kind::Mux(mux.sources.clone()),
            Step::Remux { .. } => Kind::Mkvmerge,
            Step::Convert(pass) => Kind::Pass {
                writes_a_stream: pass.output.is_some(),
            },
            _ => Kind::Other,
        })
        .collect()
}

/// The IVF file's probe. The probe read a sequence header in its first
/// frame. ffprobe states no disposition of an IVF file's track, and so
/// none of a default track [measured]
fn ivf_probe() -> MediaInfo {
    let mut probe = green_mile_in_ivf();
    if let Track::Video(video) = &mut probe.tracks[0] {
        video.coded = Some(CodedHeaders::default());
        video.common.default = false;
    }

    probe
}

/// The IVF file's probe without the Dolby Vision RPU of its first frame
fn ivf_without_rpus() -> MediaInfo {
    let mut probe = ivf_probe();
    if let Track::Video(video) = &mut probe.tracks[0] {
        video.rpu = None;
    }

    probe
}

/// The plain remux of `probe`, the input `in.ivf`, into `output`
fn plain(probe: &MediaInfo, output: &str) -> RemuxSpec {
    RemuxSpec::keeping_all(probe, "in.ivf", output)
}

/// `spec` with `set` asked of the IVF file's track
fn with_intents(spec: &RemuxSpec, set: VideoIntents) -> RemuxSpec {
    let mut spec = spec.clone();
    spec.transforms.push(TrackTransform {
        track: VIDEO,
        intents: Intents::Video(set),
    });

    spec
}

/// The files the mux reads, where the plan is one step of the muxer
fn muxed_sources(steps: &[Kind]) -> Option<&[Source]> {
    match steps {
        [Kind::Mux(sources)] => Some(sources),
        _ => None,
    }
}

/// A plain remux of an IVF file, into Matroska or WebM, is one step: the
/// muxer reads the file at the track's frame rate. A track whose first
/// frame holds an RPU gets the record of profile 10 a pass writes on
/// today's route: its BlockAddIDType is `dvvC`, and its profile 10 lies
/// in the 7 bits ahead of the level
#[test]
fn a_plain_remux_of_an_ivf_file_is_one_step_of_the_muxer() {
    let probe = ivf_probe();
    let steps = steps_of(&plain(&probe, "out.mkv"), std::slice::from_ref(&probe));
    let Some([Source::Ivf(ivf)]) = muxed_sources(&steps) else {
        panic!("{steps:?}");
    };
    assert_eq!(ivf.path, Path::new("in.ivf"));
    assert_eq!(ivf.frame_rate, Some((24000, 1001)));
    let [record] = &ivf.mappings[..] else {
        panic!("{:?}", ivf.mappings);
    };
    assert_eq!(record.id_type, u64::from(u32::from_be_bytes(*b"dvvC")));
    assert_eq!(record.extra_data[2] >> 1, 10);

    let probe = ivf_without_rpus();
    let steps = steps_of(&plain(&probe, "out.webm"), std::slice::from_ref(&probe));
    let Some([Source::Ivf(ivf)]) = muxed_sources(&steps) else {
        panic!("{steps:?}");
    };
    assert_eq!(ivf.mappings, []);
}

/// The mux reads the file and converts its track's frames as it writes
/// them, whatever the pass changes: the RPUs, the HDR10+, or both
/// dropped. The steps that make a metadata file for the pass come ahead of
/// it. A job with an encode of the file is mkvmerge's: mkvmerge muxes the
/// file into scratch Matroska, and mkvmerge writes the output
#[test]
fn a_job_whose_pass_changes_the_frames_is_the_muxers() {
    let probe = ivf_probe();
    let spec = plain(&probe, "out.mkv");
    let dolby_vision = |dolby_vision: DolbyVision| VideoIntents {
        dolby_vision: Some(dolby_vision),
        ..VideoIntents::default()
    };
    let hdr10plus = |hdr10plus: Hdr10Plus| VideoIntents {
        hdr10plus: Some(hdr10plus),
        ..VideoIntents::default()
    };
    let converted = [
        (
            "an edit of the RPUs",
            dolby_vision(DolbyVision {
                active_area: Some(ActiveArea::Crop),
                ..DolbyVision::default()
            }),
        ),
        (
            "the RPUs removed",
            dolby_vision(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
        ),
        (
            "RPUs of a file",
            dolby_vision(DolbyVision {
                source: RpuSource::File(PathBuf::from("in.bin")),
                ..DolbyVision::default()
            }),
        ),
        (
            "RPUs generated of the HDR10+",
            dolby_vision(DolbyVision {
                source: RpuSource::Hdr10Plus {
                    peak: Default::default(),
                    file: None,
                },
                ..DolbyVision::default()
            }),
        ),
        ("the HDR10+ dropped", hdr10plus(Hdr10Plus::Drop)),
        (
            "HDR10+ of a JSON",
            hdr10plus(Hdr10Plus::File(PathBuf::from("in.json"))),
        ),
        ("HDR10+ measured", hdr10plus(Hdr10Plus::Measured)),
    ];
    for (case, set) in converted {
        let steps = steps_of(&with_intents(&spec, set), std::slice::from_ref(&probe));
        let Some(Kind::Mux(sources)) = steps.last() else {
            panic!("{case}: {steps:?}");
        };
        assert!(
            matches!(sources[..], [Source::Ivf(_)]),
            "{case}: {sources:?}"
        );
        assert!(!steps.contains(&Kind::Mkvmerge), "{case}: {steps:?}");
        let writes_a_stream = Kind::Pass {
            writes_a_stream: true,
        };
        assert!(!steps.contains(&writes_a_stream), "{case}: {steps:?}");
    }

    let encoded = VideoIntents {
        encode: Some(svt_av1_encode()),
        ..VideoIntents::default()
    };
    let steps = steps_of(&with_intents(&spec, encoded), std::slice::from_ref(&probe));
    assert_eq!(steps.last(), Some(&Kind::Mkvmerge), "{steps:?}");
    assert!(!steps.iter().any(|step| matches!(step, Kind::Mux(_))));
}

/// The track's entry is made of the sequence header of the file's first
/// frame. A file whose first frame holds none, as the probe reads it,
/// keeps today's route. So does an IVF file of VP9, which mkvmerge muxes
/// alone
#[test]
fn an_ivf_file_the_reader_does_not_read_keeps_mkvmerge() {
    let mut headless = ivf_probe();
    if let Track::Video(video) = &mut headless.tracks[0] {
        video.coded = None;
    }
    let steps = steps_of(
        &plain(&headless, "out.mkv"),
        std::slice::from_ref(&headless),
    );
    let route = [
        Kind::Mkvmerge,
        Kind::Pass {
            writes_a_stream: true,
        },
        Kind::Mkvmerge,
    ];
    assert_eq!(steps, route);

    let mut vp9 = ivf_probe();
    vp9.tracks[0].common_mut().unwrap().codec = "vp9".to_owned();
    let steps = steps_of(&plain(&vp9, "out.mkv"), std::slice::from_ref(&vp9));
    assert_eq!(steps, [Kind::Mkvmerge]);
}

/// The sync of an audio track `track`, 40 ms later
fn synced(track: TrackRef) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            sync: Some(TrackSync {
                shift_ms: 40,
                stretch: None,
            }),
            encode: None,
        }),
    }
}

/// An IVF file as an extra beside a Matroska input, and a Matroska file as
/// an extra beside an IVF input, each with an audio track synced: the
/// muxer reads both files, each with its own reader
#[test]
fn an_ivf_file_beside_a_matroska_file_and_a_sync_go_to_the_muxer() {
    let (ivf, matroska) = (ivf_probe(), matroska_info(vec![audio(0)]));

    let mut ivf_extra = RemuxSpec::keeping_all(&matroska, "in.mkv", "out.mkv");
    ivf_extra.extras.push("extra.ivf".into());
    let kept = TrackSelection::keeping_from(1, &ivf.tracks[0]).unwrap();
    ivf_extra.tracks.push(kept);
    ivf_extra.transforms.push(synced(TrackRef::input(0)));
    let steps = steps_of(&ivf_extra, &[matroska.clone(), ivf.clone()]);
    let Some([Source::Matroska(input), Source::Ivf(extra)]) = muxed_sources(&steps) else {
        panic!("{steps:?}");
    };
    assert_eq!(
        (input.as_path(), extra.path.as_path()),
        (Path::new("in.mkv"), Path::new("extra.ivf"))
    );

    let mut audio_extra = plain(&ivf, "out.mkv");
    audio_extra.extras.push("extra.mka".into());
    let kept = TrackSelection::keeping_from(1, &matroska.tracks[0]).unwrap();
    audio_extra.tracks.push(kept);
    audio_extra.transforms.push(synced(TrackRef::new(1, 0)));
    let steps = steps_of(&audio_extra, &[ivf, matroska]);
    let Some([Source::Ivf(input), Source::Matroska(_)]) = muxed_sources(&steps) else {
        panic!("{steps:?}");
    };
    assert_eq!(input.path, Path::new("in.ivf"));
}

/// The RPUs of a track the muxer writes as it is are a read of the file:
/// a pass reads the IVF file and writes the RPU file alone, beside the mux
#[test]
fn the_rpus_of_a_track_the_muxer_writes_are_a_read_of_the_file() {
    let probe = ivf_probe();
    let mut spec = plain(&probe, "out.mkv");
    spec.extracts.push(Extraction::rpu(VIDEO, "out.bin"));

    let steps = steps_of(&spec, std::slice::from_ref(&probe));
    assert_eq!(steps.len(), 2, "{steps:?}");
    let read_alone = Kind::Pass {
        writes_a_stream: false,
    };
    assert!(steps.contains(&read_alone), "{steps:?}");
    assert!(steps.iter().any(|step| matches!(step, Kind::Mux(_))));
}

/// An IVF file says of its track neither that it is a default track nor
/// anything else, and mkvmerge writes it as a default track. The plan
/// sets each flag the job asks for otherwise
#[test]
fn the_ivf_files_track_is_a_default_track_unless_the_job_says_otherwise() {
    let probe = ivf_probe();
    let flags_of = |spec: &RemuxSpec| {
        let graph = compile(spec, &plan_context(&probe), anchor(spec));
        let mut order = graph.order().unwrap().into_iter();
        let mux = order.find_map(|ix| match &graph[ix].step {
            Step::Mux(mux) => Some(mux.tracks[0].entry.flags.clone()),
            _ => None,
        });
        let flags = mux.expect("a mux");
        flags.into_iter().collect::<Vec<_>>()
    };

    assert_eq!(flags_of(&plain(&probe, "out.mkv")), []);
    let mut no_default = plain(&probe, "out.mkv");
    no_default.tracks[0].default = Some(false);
    assert_eq!(flags_of(&no_default), [(muxkit::TrackFlag::Default, false)]);
}
