use std::path::Path;

use super::{ContainerInfo, TextEncoding};
use crate::mux::first_event_field;

/// The formats, as ffprobe names them, of the files of text subtitles whose
/// encoding the probe reads: SubRip, and SSA and ASS
const TEXT_SUBTITLE_FORMATS: [&str; 2] = ["srt", "ass"];

/// The format, as ffprobe names it, of SSA and ASS scripts
const SSA_FORMAT: &str = "ass";

/// The byte order marks of UTF-16, little-endian and big-endian
const UTF16_MARKS: [[u8; 2]; 2] = [[0xFF, 0xFE], [0xFE, 0xFF]];

/// What the probe reads of the text of a file of text subtitles
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TextFacts {
    pub(super) encoding: Option<TextEncoding>,
    /// Whether the file is a script whose events are in an order that
    /// ffmpeg does not read them in
    pub(super) ssa_events_reordered: bool,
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

/// Whether `text`, the text of an SSA or ASS script, names its events'
/// fields in an order that ffmpeg does not read them in
/// (`first_event_field`). A text in UTF-16 is read as UTF-16
fn ssa_events_reordered_in(text: &[u8]) -> bool {
    if text_encoding_of(text) != Some(TextEncoding::Utf16) {
        return first_event_field(text).is_err();
    }

    // the text starts with its byte order mark
    let big_endian = text.starts_with(&UTF16_MARKS[1]);
    let (pairs, _) = text[2..].as_chunks::<2>();
    let units = pairs.iter().map(|pair| match big_endian {
        true => u16::from_be_bytes(*pair),
        false => u16::from_le_bytes(*pair),
    });
    let decoded: String = char::decode_utf16(units)
        .map(|read| read.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();

    first_event_field(decoded.as_bytes()).is_err()
}

/// What the probe reads of the text of the file `input`, where `container`
/// says it is a file of text subtitles: how its text is encoded
/// (`text_encoding_of`), and whether a script's events are in an order
/// that ffmpeg does not read them in. Nothing for a file of another kind,
/// and for a file that cannot be read.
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

    TextFacts {
        encoding: text_encoding_of(&text),
        ssa_events_reordered: format == SSA_FORMAT && ssa_events_reordered_in(&text),
    }
}
