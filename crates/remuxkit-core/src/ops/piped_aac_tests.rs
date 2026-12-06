//! Which files of AAC go to remuxkit's ADTS reader, which through a
//! scratch file, which through ffmpeg's pipe, and which are refused: held
//! against docs/design/native-muxer.md, "Files that are not Matroska,
//! after the arc"

use std::path::PathBuf;

use muxkit::TrackFlag as EntryFlag;

use super::graph::{anchor, mux_lines};
use super::mux::muxes;
use super::remux_refusals_tests::{file_refused, piped_track_refused};
use super::{FileRefusal, PipedTrackRefusal, Step, compile};
use crate::mux::{Mux, PipedStart, Source};
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, Track};
use crate::spec::{
    Intents, RemuxSpec, TrackFlag, TrackRef, TrackSelection, TrackSync, TrackTransform,
};
use crate::testing::{audio, info, matroska_info, plan_context, video};

/// `track` of `codec`
fn of_codec(mut track: Track, codec: &str) -> Track {
    track.common_mut().unwrap().codec = codec.to_owned();

    track
}

/// A file of one track of AAC, which ffprobe names `format`
fn bare_aac(format: &str) -> MediaInfo {
    let mut file = info(vec![of_codec(audio(0), "aac")]);
    file.container.format = Some(format.to_owned());

    file
}

/// The mux that the plan of `spec` over `probes` has
fn planned(spec: &RemuxSpec, probes: &[MediaInfo]) -> Mux {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

#[test]
fn a_bare_adts_file_is_read_by_remuxkits_adts_reader() {
    let file = bare_aac("aac");
    let spec = RemuxSpec::keeping_all(&file, "in.aac", "out.mka");

    let mux = planned(&spec, std::slice::from_ref(&file));

    assert_eq!(mux.sources, [Source::Adts("in.aac".into())]);
    // the stream's index, which the reader numbers the track by
    assert_eq!(mux.tracks[0].number, 0);
    assert!(mux.tracks[0].drawn());
}

/// A file of AAC in LATM is a file that no reader takes, under ffprobe's
/// name of LATM and under that of ADTS alike
#[test]
fn a_file_of_aac_in_latm_or_of_another_codec_is_refused() {
    let taken = |file: &MediaInfo| {
        let spec = RemuxSpec::keeping_all(file, "in", "out.mka");
        muxes(&spec, std::slice::from_ref(file))
    };
    assert!(taken(&bare_aac("aac")));

    let no_reader =
        |file: &MediaInfo| matches!(file_refused(file), Some(FileRefusal::NoReader { .. }));
    assert!(no_reader(&bare_aac("loas")));
    let mut latm = bare_aac("aac");
    latm.tracks[0] = of_codec(audio(0), "aac_latm");
    assert!(no_reader(&latm));
}

/// The entry of the reader's track states no flag, and a bare file of
/// sound says of no track that it is a default one. mkvmerge writes such a
/// track as a default track
#[test]
fn an_adts_track_is_a_default_track_unless_the_spec_says_otherwise() {
    let file = bare_aac("aac");
    let mut spec = RemuxSpec::keeping_all(&file, "in.aac", "out.mka");
    let mux = planned(&spec, std::slice::from_ref(&file));
    assert!(mux.tracks[0].entry.flags.is_empty());

    *spec.tracks[0].flag_mut(TrackFlag::Default) = Some(false);
    let mux = planned(&spec, std::slice::from_ref(&file));
    let flags: Vec<_> = mux.tracks[0].entry.flags.iter().collect();
    assert_eq!(flags, [(&EntryFlag::Default, &false)]);
}

/// A bare file of sound is never moved. A sync applies to its track as to
/// any other
#[test]
fn an_adts_extra_beside_a_matroska_input_is_read_by_the_reader_and_takes_a_sync() {
    let film = matroska_info(vec![video(0)]);
    let dub = bare_aac("aac");
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.extras.push("dub.aac".into());
    let track = TrackSelection::keeping_from(1, &dub.tracks[0]).unwrap();
    spec.tracks.push(track);
    let sync = TrackSync {
        shift_ms: 120,
        stretch: None,
    };
    spec.transforms.push(TrackTransform {
        track: TrackRef::new(1, 0),
        intents: Intents::of(dub.tracks[0].kind().unwrap()).with_sync(Some(sync)),
    });

    let mux = planned(&spec, &[film, dub]);

    assert_eq!(mux.sources[1], Source::Adts("dub.aac".into()));
    let of_dub = &mux.tracks[1];
    assert_eq!((of_dub.source, of_dub.number), (1, 0));
    assert_eq!(of_dub.sync, Some(sync));
}

/// A transport stream of a picture, AAC and AC-3, from 10 s into its clock
fn ts_with_aac() -> MediaInfo {
    let starting = |track: Track, codec: &str| {
        let mut track = of_codec(track, codec);
        track.common_mut().unwrap().start_secs = Some(10.0);
        track
    };
    let mut film = info(vec![
        starting(video(0), "h264"),
        starting(audio(1), "aac"),
        starting(audio(2), "ac3"),
    ]);
    film.container.format = Some("mpegts".to_owned());
    film.container.start_secs = Some(10.0);

    film
}

/// The plan of `tracks` of `film`: its mux, and the files the mux writes
fn planned_with_writes(film: &MediaInfo, tracks: &[usize]) -> (Mux, Vec<PathBuf>) {
    let mut spec = RemuxSpec::keeping_all(film, "in.ts", "out.mkv");
    let all = std::mem::take(&mut spec.tracks);
    spec.tracks = tracks.iter().map(|place| all[*place].clone()).collect();
    let graph = compile(&spec, &plan_context(film), anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some((mux.as_ref().clone(), graph[ix].writes.clone())),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// ffmpeg's Matroska muxer writes AAC in ADTS only to an output it can
/// seek back in. The scratch file is one of the job's: it sits beside the
/// output under the job's scratch name, and the mux writes it
#[test]
fn a_transport_stream_whose_aac_is_kept_goes_through_a_scratch_file() {
    let film = ts_with_aac();

    let (mux, writes) = planned_with_writes(&film, &[0, 1, 2]);

    let Source::Remuxed(remuxing) = &mux.sources[0] else {
        panic!("{:?}", mux.sources[0]);
    };
    let scratch = PathBuf::from("out.mkv.remuxkit-tmp.0.0.mkv");
    assert_eq!(remuxing.scratch, Some(scratch.clone()));
    assert_eq!(writes, [PathBuf::from("out.mkv"), scratch]);
    let lines = mux_lines(&mux);
    let read = "the input read by ffmpeg, moved by -10000 ms, through a scratch file";
    assert!(lines.iter().any(|line| line == read), "{lines:?}");
}

#[test]
fn a_transport_stream_whose_aac_is_dropped_keeps_the_pipe() {
    let film = ts_with_aac();

    let (mux, writes) = planned_with_writes(&film, &[0, 2]);

    let Source::Remuxed(remuxing) = &mux.sources[0] else {
        panic!("{:?}", mux.sources[0]);
    };
    assert_eq!(remuxing.scratch, None);
    assert_eq!(writes, [PathBuf::from("out.mkv")]);
}

/// Each transport stream of a job writes a scratch file of its own
#[test]
fn an_extras_aac_goes_through_a_scratch_file_of_its_own() {
    let film = ts_with_aac();
    let mut spec = RemuxSpec::keeping_all(&film, "in.ts", "out.mkv");
    spec.extras.push("dub.ts".into());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &film.tracks[1]).unwrap());

    let mux = planned(&spec, &[film.clone(), film]);

    let scratch_of = |source: &Source| match source {
        Source::Remuxed(remuxing) => remuxing.scratch.clone(),
        other => panic!("{other:?}"),
    };
    let scratches: Vec<Option<PathBuf>> = mux.sources.iter().map(scratch_of).collect();
    assert_eq!(
        scratches,
        [
            Some(PathBuf::from("out.mkv.remuxkit-tmp.0.0.mkv")),
            Some(PathBuf::from("out.mkv.remuxkit-tmp.0.1.mkv")),
        ]
    );
}

/// ffmpeg's Matroska muxer writes AAC in LATM as A_MS/ACM, where mkvmerge
/// writes A_AAC. Such a track is refused
#[test]
fn a_transport_stream_whose_aac_is_in_latm_is_refused() {
    let mut film = ts_with_aac();
    film.tracks[1] = of_codec(audio(1), "aac_latm");

    let latm = PipedTrackRefusal::CodecNotCarried {
        codec: "aac_latm".to_owned(),
        kind: "a transport stream",
    };
    assert_eq!(piped_track_refused(&film), Some(latm));
}

/// A transport stream whose AAC starts inside an ADTS frame goes through
/// the scratch file, with a filter that drops that stream's first packet.
/// ffmpeg's Matroska muxer reads the configuration from the first packet,
/// which holds no whole frame there, and fails [measured]. The mux learns
/// that the packet is dropped, and that ffmpeg's stream has the frames
/// after it a frame late [measured]. AAC that starts with a frame takes no
/// filter
#[test]
fn a_transport_streams_aac_that_starts_inside_a_frame_drops_its_first_packet() {
    for (starts_with_a_frame, dropped) in [(Some(false), true), (Some(true), false), (None, false)]
    {
        let mut film = ts_with_aac();
        let Track::Audio(sound) = &mut film.tracks[1] else {
            unreachable!();
        };
        sound.starts_with_a_frame = starts_with_a_frame;
        let spec = RemuxSpec::keeping_all(&film, "in.ts", "out.mkv");
        assert!(muxes(&spec, std::slice::from_ref(&film)));

        let mux = planned(&spec, std::slice::from_ref(&film));

        let Source::Remuxed(remuxing) = &mux.sources[0] else {
            panic!("{:?}", mux.sources[0]);
        };
        assert!(remuxing.scratch.is_some());
        let filters: &[(u64, &str)] = match dropped {
            true => &[(1, r"noise=drop=eq(n\,0)")],
            false => &[],
        };
        assert_eq!(remuxing.filters, filters, "{starts_with_a_frame:?}");
        let start = match dropped {
            true => PipedStart::InsideAFrame {
                first_packet_dropped: true,
            },
            false => PipedStart::AsTheFile,
        };
        let aac = remuxing.sound.iter().find(|sound| sound.stream == 1);
        assert_eq!(aac.map(|sound| sound.start), Some(start));
    }
}
