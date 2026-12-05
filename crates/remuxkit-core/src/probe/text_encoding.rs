use std::path::Path;

use super::ssa_event_lines::irregular_script_line;
use super::subrip_timing_lines::irregular_subrip_line;
use super::text_for_ffmpeg::{line_of, text_for_ffmpeg};
use super::{ContainerInfo, IrregularTextLine, SubtitleText, TextEncoding};

/// The format, as ffprobe names it, of SubRip files
const SUBRIP_FORMAT: &str = "srt";

/// The format, as ffprobe names it, of SSA and ASS scripts
const SSA_FORMAT: &str = "ass";

/// The byte order marks of UTF-16, little-endian and big-endian
const UTF16_MARKS: [[u8; 2]; 2] = [[0xFF, 0xFE], [0xFE, 0xFF]];

/// What the probe reads of the text of a file of text subtitles
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TextFacts {
    pub(super) encoding: Option<TextEncoding>,
    /// Whether ffmpeg reads a copy of the text in place of the file
    /// (`text_for_ffmpeg`)
    pub(super) read_from_a_copy: bool,
    pub(super) irregular_line: Option<IrregularTextLine>,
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

/// What `format`, as ffprobe names a format, is of text subtitles. `None`
/// for a format of another kind
pub(crate) fn subtitle_text_of(format: &str) -> Option<SubtitleText> {
    match format {
        SUBRIP_FORMAT => Some(SubtitleText::SubRip),
        SSA_FORMAT => Some(SubtitleText::Script),
        _ => None,
    }
}

/// What the probe reads of the text of the file `input`, where `container`
/// says it is a file of text subtitles (`TextFacts`). Nothing for a file of
/// another kind, and for a file that cannot be read.
///
/// The irregular line is the first that breaks the track, or the first
/// that the copy which ffmpeg reads changes, or the first other that
/// ffmpeg reads unlike mkvmerge.
///
/// Must be called from within a tokio runtime
pub(super) async fn read_text_facts(input: &Path, container: &ContainerInfo) -> TextFacts {
    let Some(of) = container.format.as_deref().and_then(subtitle_text_of) else {
        return TextFacts::default();
    };
    let Ok(file) = tokio::fs::read(input).await else {
        return TextFacts::default();
    };
    let encoding = text_encoding_of(&file);
    let read = match text_for_ffmpeg(&file, of) {
        Ok(read) => read,
        Err(line) => {
            return TextFacts {
                encoding,
                read_from_a_copy: false,
                irregular_line: Some(line),
            };
        }
    };
    let irregular_line = read.changed.or_else(|| {
        let (at, kind) = match of {
            SubtitleText::SubRip => irregular_subrip_line(&read.text)?,
            SubtitleText::Script => irregular_script_line(&read.text)?,
        };
        Some(line_of(&read.text, at, kind))
    });

    TextFacts {
        encoding,
        read_from_a_copy: read.copied,
        irregular_line,
    }
}
