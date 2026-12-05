use super::mux::muxes;
use crate::mux::PipedSubtitles;
use crate::probe::{IrregularTextLine, MediaInfo, TextEncoding};
use crate::spec::{RemuxSpec, TrackRef, TrackSelection};
use crate::warnings::Warning;

/// The kind of the file of `probe`, where it is a file of subtitles whose
/// tracks the output takes as mkvmerge writes them. `None` for a file of
/// any other kind.
///
/// The text of a SubRip, SSA or ASS file is read as Windows-1252 where it
/// is neither UTF-16 behind its byte order mark nor valid UTF-8. The choice
/// is made once for the file
pub(super) fn piped_subtitles(probe: &MediaInfo) -> Option<PipedSubtitles> {
    let container = &probe.container;
    let windows_1252 = container.text_encoding == Some(TextEncoding::Windows1252);

    match container.format.as_deref()? {
        "srt" => Some(PipedSubtitles::SubRip { windows_1252 }),
        "ass" => Some(PipedSubtitles::Ssa { windows_1252 }),
        "vobsub" => Some(PipedSubtitles::VobSub),
        _ => None,
    }
}

/// A warning of each kept track whose file's text remuxkit's muxer reads as
/// Windows-1252. mkvmerge reads such a file by the system's code page. The
/// job warns of no rule of its own where mkvmerge writes the output
pub(crate) fn texts_read_as_windows_1252(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    if !muxes(spec, probes) {
        return Vec::new();
    }

    let read_as_windows_1252 = |source: usize| {
        let probe = probes.get(source);
        probe.is_some_and(|probe| probe.container.text_encoding == Some(TextEncoding::Windows1252))
    };
    let tracks = spec.tracks.iter().map(TrackSelection::track_ref);

    (tracks.filter(|track| !track.is_derived() && read_as_windows_1252(track.source)))
        .map(|track| Warning::TextReadAsWindows1252 { track })
        .collect()
}

/// Each kept track whose file has a line that ffmpeg's reader reads unlike
/// mkvmerge's, with that line, where remuxkit's muxer writes the output.
/// mkvmerge reads such a file its own way where it writes the output
pub(crate) fn irregular_text_lines(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
) -> Vec<(TrackRef, IrregularTextLine)> {
    if !muxes(spec, probes) {
        return Vec::new();
    }

    let line_of = |source: usize| probes.get(source)?.container.irregular_text_line;
    let tracks = spec.tracks.iter().map(TrackSelection::track_ref);
    let tracks = tracks.filter(|track| !track.is_derived());

    tracks
        .filter_map(|track| Some((track, line_of(track.source)?)))
        .collect()
}

/// A warning of each kept track whose file has a line that ffmpeg's reader
/// reads unlike mkvmerge's, where the muxer writes the track as ffmpeg reads
/// it. A line that breaks the track refuses the job instead
/// (`IrregularLine::breaks_the_track`)
pub(crate) fn texts_with_an_irregular_line(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Warning> {
    let lines = irregular_text_lines(spec, probes).into_iter();
    let written = lines.filter(|(_, line)| !line.kind.breaks_the_track());

    written
        .map(|(track, line)| {
            let path = spec.source_path(track.source);
            let name = path.and_then(|path| path.file_name());
            let file = name.map_or_else(String::new, |name| name.to_string_lossy().into_owned());

            Warning::IrregularTextLine { track, file, line }
        })
        .collect()
}
