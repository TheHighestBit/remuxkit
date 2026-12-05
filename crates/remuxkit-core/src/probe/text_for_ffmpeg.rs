use std::ops::Range;

use super::ssa_event_lines::{ssa_edits, ssa_event_fields_exchanged, ssa_nothing_written};
use super::subrip_timing_lines::{lf_in_the_first_line_end, subrip_edits, subrip_nothing_written};
use super::{IrregularLine, IrregularTextLine, SubtitleText};
use crate::mux::{
    UnorderedScript, ssa_events_reordered, ssa_script_in_ffmpegs_order, utf8_of_utf16,
};

/// The byte order mark of UTF-8. ffmpeg and mkvmerge read the text after it
const UTF8_MARK: &[u8] = b"\xEF\xBB\xBF";

/// A change that the copy makes to a text: the bytes at `place` give way to
/// `with`. `at` is the offset of the line that `kind` names
pub(super) struct TextEdit {
    pub(super) place: Range<usize>,
    pub(super) with: Vec<u8>,
    pub(super) at: usize,
    pub(super) kind: IrregularLine,
}

impl TextEdit {
    /// An edit that leaves out the bytes at `place`
    pub(super) fn left_out(place: Range<usize>, at: usize, kind: IrregularLine) -> TextEdit {
        TextEdit {
            place,
            with: Vec::new(),
            at,
            kind,
        }
    }
}

/// The text that ffmpeg reads of a file of text subtitles (`text_for_ffmpeg`)
#[derive(Debug)]
pub(crate) struct TextForFfmpeg {
    /// The text, without the file's byte order mark
    pub(crate) text: Vec<u8>,
    /// The file's UTF-8 byte order mark, or nothing
    pub(crate) mark: &'static [u8],
    /// A reordered script's own `Format:` lines of `[Events]`
    /// (`ssa_script_in_ffmpegs_order`). Empty for every other text
    pub(crate) format_lines: Vec<Vec<u8>>,
    /// Whether the text is another than the file's, so that ffmpeg reads a
    /// copy in place of the file
    pub(crate) copied: bool,
    /// The first line of the file that the copy changes, and why. A copy
    /// that changes no line has each line of the file at its number
    pub(super) changed: Option<IrregularTextLine>,
}

/// What ffmpeg reads of `file`, a file of `of`: the file's text, or the
/// copy that it reads in place of the file.
///
/// The copy is UTF-8 (`utf8_of_utf16`). It leaves out the file's NULs. A
/// script's copy ends a line wherever mkvmerge ends one
/// (`with_mkvmerges_line_ends`), and has its events in ffmpeg's order
/// (`ssa_script_in_ffmpegs_order`). The copy leaves out each cue and event
/// that ffmpeg would write at another time, and cuts each that is too long
/// for ffmpeg to read (`subrip_edits`, `ssa_edits`).
///
/// `Err` names the line of a file whose track would be broken
/// (`IrregularLine::breaks_the_track`)
pub(crate) fn text_for_ffmpeg(
    file: &[u8],
    of: SubtitleText,
) -> Result<TextForFfmpeg, IrregularTextLine> {
    let decoded = utf8_of_utf16(file);
    let mut copied = decoded.is_some();
    let text = decoded.as_deref().unwrap_or(file);
    let (mark, text) = match text.strip_prefix(UTF8_MARK) {
        Some(text) => (UTF8_MARK, text),
        None => (&[][..], text),
    };
    if let Some(at) = utf16_without_its_mark(text) {
        return Err(line_of(text, at, IrregularLine::Utf16WithoutItsMark));
    }

    let nul = text.iter().position(|byte| *byte == 0);
    let changed = nul.map(|at| line_of(text, at, IrregularLine::Nul));
    let mut text: Vec<u8> = text.iter().copied().filter(|byte| *byte != 0).collect();
    copied |= nul.is_some();
    let mut format_lines = Vec::new();
    if of == SubtitleText::Script {
        if let Some(ended) = with_mkvmerges_line_ends(&text) {
            text = ended;
            copied = true;
        }

        let in_order = (ssa_events_reordered(&text).then(|| ssa_script_in_ffmpegs_order(&text)))
            .transpose()
            .map_err(|unordered| unordered_line(&text, &unordered))?;
        if let Some(at) = ssa_event_fields_exchanged(&text) {
            return Err(line_of(&text, at, IrregularLine::EventFieldsExchanged));
        }

        if let Some(in_order) = in_order {
            text = in_order.script;
            format_lines = in_order.format_lines;
            copied = true;
        }
    }

    let (nothing_written, edits) = match of {
        SubtitleText::SubRip => (subrip_nothing_written(&text), subrip_edits(&text)),
        SubtitleText::Script => (ssa_nothing_written(&text), ssa_edits(&text)),
    };
    if let Some((at, why)) = nothing_written {
        return Err(line_of(
            &text,
            at,
            IrregularLine::NothingWritten { of, why },
        ));
    }

    let changed = changed.or_else(|| {
        let first = edits.first()?;
        Some(line_of(&text, first.at, first.kind))
    });

    Ok(TextForFfmpeg {
        text: with_edits(&text, &edits),
        mark,
        format_lines,
        copied: copied || !edits.is_empty(),
        changed,
    })
}

/// The offset of text in `text` that is UTF-16 without its byte order
/// mark: four bytes in a row that are no NUL, each with a NUL after it.
/// Latin letters in UTF-16 have a NUL beside each. A big-endian text has
/// such four bytes from its second byte on
fn utf16_without_its_mark(text: &[u8]) -> Option<usize> {
    let letter_and_nul = |pair: &[u8]| pair[0] != 0 && pair[1] == 0;

    (text.windows(8)).position(|bytes| bytes.chunks(2).all(letter_and_nul))
}

/// `script` with an LF after each CR at which mkvmerge ends a line and
/// ffmpeg does not. `None` for a script without such a CR.
///
/// ffmpeg's reader of scripts ends a line at an LF alone (`get_line`,
/// `libavformat/assdec.c`). mkvmerge ends a line at a CR that no LF follows
/// too (`mkvmerge_lines`). Where the script's first line end holds an LF,
/// a run of CRs ends one line, and the LF goes after the run. A CR that
/// ends the script takes no LF: mkvmerge reads no line after it
/// (`mm_text_io_c::getline`). The copy is read alike [measured]
fn with_mkvmerges_line_ends(script: &[u8]) -> Option<Vec<u8>> {
    let lf_in_first_run = lf_in_the_first_line_end(script);
    let takes_an_lf = |(at, byte): (usize, &u8)| {
        *byte == b'\r'
            && match script.get(at + 1) {
                None | Some(b'\n') => false,
                Some(b'\r') => !lf_in_first_run,
                Some(_) => true,
            }
    };
    if !script.iter().enumerate().any(takes_an_lf) {
        return None;
    }

    let mut ended = Vec::with_capacity(script.len() + script.len() / 32);
    for (at, byte) in script.iter().enumerate() {
        ended.push(*byte);
        if takes_an_lf((at, byte)) {
            ended.push(b'\n');
        }
    }

    Some(ended)
}

/// The line of `script` by which its copy in ffmpeg's order cannot be made
fn unordered_line(script: &[u8], unordered: &UnorderedScript) -> IrregularTextLine {
    let kind = match unordered {
        UnorderedScript::FormatLine { .. } => IrregularLine::FormatLineFfmpegCannotRead,
        UnorderedScript::EventAheadOfTheFormatLine { .. } => {
            IrregularLine::EventAheadOfTheFormatLine
        }
    };

    line_of(script, unordered.at(), kind)
}

/// `text` with `edits` made
fn with_edits(text: &[u8], edits: &[TextEdit]) -> Vec<u8> {
    let mut edited = Vec::with_capacity(text.len());
    let mut from = 0;
    for edit in edits {
        edited.extend_from_slice(&text[from..edit.place.start]);
        edited.extend_from_slice(&edit.with);
        from = edit.place.end;
    }

    edited.extend_from_slice(&text[from..]);

    edited
}

/// The line of `text` that `at`, an offset of it, lies in, by its number,
/// and what it is. An LF, a CR LF and a CR alone each end a line, as a
/// text editor counts lines. A script's copy keeps them so
/// (`with_mkvmerges_line_ends`)
pub(super) fn line_of(text: &[u8], at: usize, kind: IrregularLine) -> IrregularTextLine {
    let ahead = &text[..at.min(text.len())];
    let ends = ahead.iter().enumerate().filter(|(place, byte)| match byte {
        b'\n' => true,
        b'\r' => ahead.get(place + 1) != Some(&b'\n'),
        _ => false,
    });

    IrregularTextLine {
        number: ends.count() as u64 + 1,
        kind,
    }
}
