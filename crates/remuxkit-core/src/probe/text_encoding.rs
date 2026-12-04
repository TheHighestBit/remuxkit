use std::path::Path;

use super::ssa_event_lines::{
    has_a_dialogue_line_of_another_form, has_a_lone_carriage_return,
    has_a_section_line_mkvmerge_reads_alone, has_an_event_whose_times_read_otherwise,
};
use super::subrip_timing_lines::timing_lines_read_otherwise;
use super::{ContainerInfo, TextEncoding, TextReadUnlikeMkvmerge};
use crate::mux::{
    ssa_event_outside_the_events, ssa_events_reordered, ssa_script_in_ffmpegs_order, utf8_of_utf16,
};

/// The formats, as ffprobe names them, of the files of text subtitles whose
/// encoding the probe reads: SubRip, and SSA and ASS
const TEXT_SUBTITLE_FORMATS: [&str; 2] = ["srt", "ass"];

/// The format, as ffprobe names it, of SubRip files
const SUBRIP_FORMAT: &str = "srt";

/// The format, as ffprobe names it, of SSA and ASS scripts
const SSA_FORMAT: &str = "ass";

/// The byte order marks of UTF-16, little-endian and big-endian
const UTF16_MARKS: [[u8; 2]; 2] = [[0xFF, 0xFE], [0xFE, 0xFF]];

/// The byte order mark of UTF-8. ffmpeg and mkvmerge read the text after it
const UTF8_MARK: &[u8] = b"\xEF\xBB\xBF";

/// What the probe reads of the text of a file of text subtitles
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TextFacts {
    pub(super) encoding: Option<TextEncoding>,
    /// Whether the file is a script whose events are in an order that
    /// ffmpeg does not read them in
    pub(super) ssa_events_reordered: bool,
    /// Whether the muxer can put the events of such a script into the
    /// order ffmpeg reads them in
    pub(super) ssa_events_rewritable: bool,
    pub(super) read_unlike_mkvmerge: Option<TextReadUnlikeMkvmerge>,
}

/// How the text of `text`, a file of text subtitles, is encoded. `None`
/// for text that is valid UTF-8 from end to end, behind a UTF-8 byte order
/// mark or not.
///
/// ffmpeg's readers of these files take a text behind a mark of UTF-16 as
/// UTF-16, and every other text byte for byte (`libavformat/subtitles.c`)
pub(super) fn text_encoding_of(text: &[u8]) -> Option<TextEncoding> {
    if UTF16_MARKS.iter().any(|mark| text.starts_with(mark)) {
        return Some(TextEncoding::Utf16);
    }

    std::str::from_utf8(text)
        .is_err()
        .then_some(TextEncoding::Windows1252)
}

/// What the probe reads of the text of the file `input`, where `container`
/// says it is a file of text subtitles (`TextFacts`). Nothing for a file of
/// another kind, and for a file that cannot be read.
///
/// A text in UTF-16 is read as mkvmerge reads it (`utf8_of_utf16`).
///
/// Must be called from within a tokio runtime
pub(super) async fn read_text_facts(input: &Path, container: &ContainerInfo) -> TextFacts {
    let Some(format) = container.format.as_deref() else {
        return TextFacts::default();
    };
    if !TEXT_SUBTITLE_FORMATS.contains(&format) {
        return TextFacts::default();
    }

    let Ok(text) = tokio::fs::read(input).await else {
        return TextFacts::default();
    };
    let encoding = text_encoding_of(&text);
    let decoded = match encoding {
        Some(TextEncoding::Utf16) => utf8_of_utf16(&text),
        Some(TextEncoding::Windows1252) | None => None,
    };
    let read = decoded.as_deref().unwrap_or(&text);
    let script = (format == SSA_FORMAT).then_some(read);
    let reordered = script.is_some_and(ssa_events_reordered);
    let in_ffmpegs_order = (script.filter(|_| reordered)).map(ssa_script_in_ffmpegs_order);
    let rewritten = in_ffmpegs_order
        .as_ref()
        .and_then(|copy| copy.as_ref().ok());
    let read_by_ffmpeg = rewritten.map_or(read, |copy| copy.script.as_slice());

    TextFacts {
        encoding,
        ssa_events_reordered: reordered,
        ssa_events_rewritable: rewritten.is_some(),
        read_unlike_mkvmerge: text_read_unlike_mkvmerge(format, read, read_by_ffmpeg),
    }
}

/// What the probe finds in `text`, the text of a file of `format`, that
/// ffmpeg's reader reads unlike mkvmerge's. `in_ffmpegs_order` is the text
/// that ffmpeg reads: a reordered script's copy, or `text` itself. Both are
/// UTF-8 or Windows-1252
fn text_read_unlike_mkvmerge(
    format: &str,
    text: &[u8],
    in_ffmpegs_order: &[u8],
) -> Option<TextReadUnlikeMkvmerge> {
    let text = text.strip_prefix(UTF8_MARK).unwrap_or(text);
    let in_ffmpegs_order = (in_ffmpegs_order.strip_prefix(UTF8_MARK)).unwrap_or(in_ffmpegs_order);
    if text.contains(&0) {
        return Some(TextReadUnlikeMkvmerge::Nul);
    }

    if format == SUBRIP_FORMAT {
        return timing_lines_read_otherwise(text)
            .then_some(TextReadUnlikeMkvmerge::SubripTimingLine);
    }

    if has_a_lone_carriage_return(text) {
        Some(TextReadUnlikeMkvmerge::LoneCarriageReturn)
    } else if has_a_dialogue_line_of_another_form(text) {
        Some(TextReadUnlikeMkvmerge::DialogueLineForm)
    } else if ssa_event_outside_the_events(text) {
        Some(TextReadUnlikeMkvmerge::EventOutsideTheEvents)
    } else if has_a_section_line_mkvmerge_reads_alone(text) {
        Some(TextReadUnlikeMkvmerge::SectionLine)
    } else if has_an_event_whose_times_read_otherwise(in_ffmpegs_order) {
        Some(TextReadUnlikeMkvmerge::EventTimes)
    } else {
        None
    }
}
