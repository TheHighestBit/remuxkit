//! Which files of subtitles ffmpeg's pipe carries into the muxer, how the
//! plan reads their text, and where the output has them: held against the
//! table of docs/design/native-muxer.md, "Files that are not Matroska,
//! after the arc", and the rule of its question 18

use super::graph::anchor;
use super::mux::muxes;
use super::{Step, compile};
use crate::mux::{Mux, PipedSubtitles, Source};
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, TextEncoding, TrackKind};
use crate::spec::{Intents, RemuxSpec, TrackRef, TrackSelection, TrackSync, TrackTransform};
use crate::testing::{audio, info, matroska_info, plan_context, subtitle, video};
use crate::warnings::{Warning, warnings};

/// A file of `format`, as ffprobe names it, of `tracks` subtitle tracks of
/// `codec`, which start `start` seconds into the file. The probe read its
/// text as `text`
fn subtitle_file(
    format: &str,
    codec: &str,
    tracks: u32,
    start: f64,
    text: Option<TextEncoding>,
) -> MediaInfo {
    let tracks = (0..tracks).map(|index| {
        let mut track = subtitle(index);
        let common = track.common_mut().unwrap();
        common.codec = codec.to_owned();
        common.start_secs = Some(start);
        track
    });
    let mut file = info(tracks.collect());
    file.container.format = Some(format.to_owned());
    file.container.start_secs = Some(start);
    file.container.text_encoding = text;

    file
}

fn keeping_all(file: &MediaInfo) -> RemuxSpec {
    RemuxSpec::keeping_all(file, "in.sub", "out.mkv")
}

/// Whether remuxkit's muxer writes the output that keeps every track of
/// `file`
fn on_the_pipe(file: &MediaInfo) -> bool {
    muxes(&keeping_all(file), std::slice::from_ref(file))
}

/// The mux that the plan of `spec` over `probes` has
fn planned(spec: &RemuxSpec, probes: &[MediaInfo]) -> Mux {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec));
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

#[test]
fn subrip_ssa_ass_and_vobsub_files_go_to_the_muxer() {
    let kinds = [
        ("srt", "subrip", 1),
        ("ass", "ass", 1),
        ("vobsub", "dvd_subtitle", 2),
    ];
    for (format, codec, tracks) in kinds {
        assert!(
            on_the_pipe(&subtitle_file(format, codec, tracks, 1.0, None)),
            "{format}"
        );
    }

    // WebVTT is refused (question 7), and stays with mkvmerge here
    assert!(!on_the_pipe(&subtitle_file(
        "webvtt", "webvtt", 1, 1.0, None
    )));
}

/// ffmpeg's reader of SubRip cuts a character that starts a line of a file
/// in UTF-16 to its first byte [measured]. Its reader of scripts keeps it
/// whole
#[test]
fn a_subrip_file_in_utf16_keeps_mkvmerge() {
    let utf16 = Some(TextEncoding::Utf16);
    assert!(!on_the_pipe(&subtitle_file("srt", "subrip", 1, 1.0, utf16)));
    assert!(on_the_pipe(&subtitle_file("ass", "ass", 1, 1.0, utf16)));

    let windows_1252 = Some(TextEncoding::Windows1252);
    assert!(on_the_pipe(&subtitle_file(
        "srt",
        "subrip",
        1,
        1.0,
        windows_1252
    )));
}

/// The plan reads the text of a file that is neither UTF-16 behind its mark
/// nor valid UTF-8 as Windows-1252, and every other text as ffmpeg gives it
#[test]
fn the_plan_names_the_kind_of_a_subtitle_file_and_how_its_text_is_read() {
    let of = |format: &str, codec: &str, text: Option<TextEncoding>| {
        let file = subtitle_file(format, codec, 1, 1.0, text);
        match &planned(&keeping_all(&file), std::slice::from_ref(&file)).sources[0] {
            Source::Remuxed(remuxing) => remuxing.subtitles,
            other => panic!("{other:?}"),
        }
    };
    let windows_1252 = Some(TextEncoding::Windows1252);

    assert_eq!(
        of("srt", "subrip", None),
        Some(PipedSubtitles::SubRip {
            windows_1252: false
        })
    );
    assert_eq!(
        of("srt", "subrip", windows_1252),
        Some(PipedSubtitles::SubRip { windows_1252: true })
    );
    assert_eq!(
        of("ass", "ass", windows_1252),
        Some(PipedSubtitles::Ssa { windows_1252: true })
    );
    // ffmpeg reads UTF-16 itself
    assert_eq!(
        of("ass", "ass", Some(TextEncoding::Utf16)),
        Some(PipedSubtitles::Ssa {
            windows_1252: false
        })
    );
    assert_eq!(
        of("vobsub", "dvd_subtitle", None),
        Some(PipedSubtitles::VobSub)
    );
    assert_eq!(of("sup", "hdmv_pgs_subtitle", None), None);
}

/// A file of subtitles has no sound or picture to start the output, so it
/// keeps its times. A sync moves its track by itself, in the mux
#[test]
fn a_subtitle_file_beside_a_film_is_not_moved_with_or_without_a_sync() {
    let film = matroska_info(vec![video(0), audio(1)]);
    // its first cue is 5 s in
    let extra = subtitle_file("srt", "subrip", 1, 5.0, None);
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.extras.push("extra.srt".into());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap());
    let probes = [film, extra];
    let moved = |mux: &Mux| match &mux.sources[1] {
        Source::Remuxed(remuxing) => remuxing.moved_nanos,
        other => panic!("{other:?}"),
    };

    assert_eq!(moved(&planned(&spec, &probes)), 0);

    let shift = TrackSync {
        shift_ms: 500,
        stretch: None,
    };
    spec.transforms = vec![TrackTransform {
        track: TrackRef::new(1, 0),
        intents: Intents::of(TrackKind::Subtitle).with_sync(Some(shift)),
    }];
    let synced = planned(&spec, &probes);
    assert_eq!(moved(&synced), 0);
    assert_eq!(synced.tracks.last().unwrap().sync, Some(shift));
}

/// The job warns of each kept track whose file's text remuxkit's muxer
/// reads as Windows-1252, and names the track
#[test]
fn the_plan_warns_of_a_track_whose_text_is_read_as_windows_1252() {
    let read = |file: &MediaInfo| {
        let found = warnings(&keeping_all(file), &plan_context(file));
        let read = |warning: &&Warning| matches!(warning, Warning::TextReadAsWindows1252 { .. });
        let tracks = found.iter().filter(read).map(Warning::track);
        tracks.collect::<Vec<_>>()
    };
    let windows_1252 = Some(TextEncoding::Windows1252);

    let srt = subtitle_file("srt", "subrip", 1, 1.0, windows_1252);
    assert_eq!(read(&srt), [Some(TrackRef::new(0, 0))]);
    let ass = subtitle_file("ass", "ass", 1, 1.0, windows_1252);
    assert_eq!(read(&ass), [Some(TrackRef::new(0, 0))]);

    // text in UTF-8, or in UTF-16 behind its mark
    assert_eq!(read(&subtitle_file("srt", "subrip", 1, 1.0, None)), []);
    let utf16 = Some(TextEncoding::Utf16);
    assert_eq!(read(&subtitle_file("ass", "ass", 1, 1.0, utf16)), []);
}

/// mkvmerge reads a text that is not UTF-8 by the system's code page. The
/// job warns of remuxkit's own rule alone
#[test]
fn a_track_that_mkvmerge_writes_is_not_warned_of() {
    let mut film = info(vec![video(0), audio(1)]);
    film.container.format = Some("avi".to_owned());
    let extra = subtitle_file("srt", "subrip", 1, 1.0, Some(TextEncoding::Windows1252));
    let mut spec = RemuxSpec::keeping_all(&film, "in.avi", "out.mkv");
    spec.extras.push("extra.srt".into());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap());
    let context = PlanContext {
        sources: vec![film, extra],
        ..plan_context(&info(Vec::new()))
    };

    let found = warnings(&spec, &context);

    let read = |warning: &Warning| matches!(warning, Warning::TextReadAsWindows1252 { .. });
    assert!(!found.iter().any(read), "{found:?}");
}
