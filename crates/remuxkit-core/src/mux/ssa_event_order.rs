use std::fmt;

use super::ssa::{
    EVENTS, FIELDS_AFTER_THE_FIRST, FirstEventField, KEPT_SECTIONS, LEFT_OUT_SECTIONS,
    first_event_field, first_field_in_ffmpegs_order, starts_with,
};
use super::subrip::without_spaces_and_tabs_at_its_ends;

/// How a `Format:` line of `[Events]` starts, in any case, as mkvmerge finds
/// it. The space is part of it
const FORMAT: &[u8] = b"Format: ";

/// How an event of `[Events]` starts, in any case, as mkvmerge finds it.
/// The space is part of it
const DIALOGUE: &[u8] = b"Dialogue: ";

/// The names of the fields that ffmpeg reads by their place: the layer and
/// the times. mkvmerge finds each field by its exact name
const LAYER: &[u8] = b"Layer";
const START: &[u8] = b"Start";
const END: &[u8] = b"End";

/// The name of the field that holds the text
const TEXT: &[u8] = b"Text";

/// The name of the field of the speaker's name
const NAME: &[u8] = b"Name";

/// The name mkvmerge reads the speaker's name by, where a `Format:` line
/// names a field `actor` in any case. mkvmerge keeps reading it by this
/// name once a line named it
const ACTOR: &[u8] = b"Actor";

/// The first field of each event of a script without a layer. The muxer
/// writes such a script's layers empty (`FirstEventField::Marked`)
const NO_LAYER: &[u8] = b"0";

/// A script with each event's fields in the order ffmpeg reads them in
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ScriptInFfmpegsOrder {
    pub(crate) script: Vec<u8>,
    /// The script's own `Format:` lines of `[Events]`, each without its line
    /// end, in their order. `script` has a line in ffmpeg's order in the
    /// place of each
    pub(crate) format_lines: Vec<Vec<u8>>,
}

/// The line of a script that keeps its events from ffmpeg's order, by the
/// offset of the line's start in the script
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnorderedScript {
    /// A `Format:` line of `[Events]`, and why ffmpeg cannot be given its
    /// order of fields
    FormatLine { at: usize, reason: String },
    /// An event ahead of every `Format:` line of `[Events]`
    EventAheadOfTheFormatLine { at: usize },
}

impl UnorderedScript {
    pub(crate) fn at(&self) -> usize {
        match self {
            UnorderedScript::FormatLine { at, .. }
            | UnorderedScript::EventAheadOfTheFormatLine { at } => *at,
        }
    }
}

impl fmt::Display for UnorderedScript {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnorderedScript::FormatLine { reason, .. } => f.write_str(reason),
            UnorderedScript::EventAheadOfTheFormatLine { .. } => {
                f.write_str("the script has an event ahead of the Format line of its events")
            }
        }
    }
}

/// A line of a script, where mkvmerge reads its events by the muxer's reads
/// of its sections (`Sections`)
pub(crate) struct ScriptLine<'s> {
    /// The offset of the line's start in the script
    pub(crate) at: usize,
    /// The line without its line end
    pub(crate) line: &'s [u8],
    /// Whether the line lies in `[Events]`, after a `Format:` line of it
    pub(crate) in_the_events: bool,
    /// Whether mkvmerge reads the line as an event: one that starts with
    /// `Dialogue: ` in any case, in `[Events]`, after a `Format:` line of it.
    /// The copy in ffmpeg's order rewrites each such line
    pub(crate) event: bool,
}

/// What a line of a script is to mkvmerge's reader of `[Events]`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineOfEvents {
    Format,
    Dialogue,
    Other,
}

/// The section that a read of a script's lines is in, as mkvmerge follows
/// the sections
#[derive(Default)]
struct Sections {
    in_events: bool,
}

impl Sections {
    /// What `line`, without its line end, is to mkvmerge.
    ///
    /// A line that starts one of the six sections mkvmerge knows starts
    /// that section. A section of another name does not end `[Events]`
    fn read(&mut self, line: &[u8]) -> LineOfEvents {
        let named = without_spaces_and_tabs_at_its_ends(line);
        let mut known = KEPT_SECTIONS.iter().chain(&LEFT_OUT_SECTIONS);
        if let Some(section) = known.find(|section| starts_with(named, section)) {
            self.in_events = *section == EVENTS;
            return LineOfEvents::Other;
        }

        match self.in_events {
            true if starts_with(line, FORMAT) => LineOfEvents::Format,
            true if starts_with(line, DIALOGUE) => LineOfEvents::Dialogue,
            _ => LineOfEvents::Other,
        }
    }
}

/// Each line of `script`, and its line end apart. A line end is the LF and
/// the CRs ahead of it. mkvmerge reads neither
fn lines_and_ends(script: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    script.split_inclusive(|byte| *byte == b'\n').map(|line| {
        let without_lf = line.strip_suffix(b"\n").unwrap_or(line);
        let crs = without_lf.iter().rev().take_while(|byte| **byte == b'\r');
        let at = without_lf.len() - crs.count();

        line.split_at(at)
    })
}

/// The names of the fields of a `Format:` line, as mkvmerge reads them.
/// mkvmerge cuts the text after `Format: ` at each comma. It takes the
/// spaces, tabs and NULs off the ends of each name
fn names_of(format_line: &[u8]) -> Vec<&[u8]> {
    let blank = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\0');
    let names = format_line[FORMAT.len()..].split(|byte| *byte == b',');

    names
        .map(|name| {
            let start = name
                .iter()
                .position(|byte| !blank(byte))
                .unwrap_or(name.len());
            let end = name
                .iter()
                .rposition(|byte| !blank(byte))
                .map_or(start, |last| last + 1);

            &name[start..end]
        })
        .collect()
}

/// The fields of a script's events, as a `Format:` line names them
struct EventFields<'s> {
    line: &'s [u8],
    names: Vec<&'s [u8]>,
}

impl EventFields<'_> {
    /// The place of the first field named `name` exactly. mkvmerge reads
    /// the first of two fields of one name
    fn place(&self, name: &[u8]) -> Option<usize> {
        self.names.iter().position(|named| *named == name)
    }

    /// Fails where ffmpeg would not read the layer and the times that
    /// mkvmerge reads. The failure gives the reason.
    ///
    /// mkvmerge leaves out every event of a line that names no Start or no
    /// End. ffmpeg reads the layer and the times as the first three fields.
    /// The last field takes the rest of an event, its commas too. Any field
    /// after the text takes a part of a text that holds a comma. The layer
    /// and the times are read alike only where each lies ahead of the text
    /// and is not the last field
    fn ffmpeg_reads_the_layer_and_the_times(&self) -> Result<(), String> {
        let last = self.place(TEXT).unwrap_or(self.names.len() - 1);
        let ahead = |name: &[u8]| self.place(name).is_some_and(|place| place < last);
        let layer = self.place(LAYER).is_none() || ahead(LAYER);
        if ahead(START) && ahead(END) && layer {
            return Ok(());
        }

        Err(format!(
            "ffmpeg cannot read the script's events as mkvmerge reads them by its line `{}`",
            String::from_utf8_lossy(self.line)
        ))
    }

    /// `event`, the text of a `Dialogue:` line after `Dialogue: `, as a
    /// `Dialogue:` line with mkvmerge's fields in ASS's order. The speaker's
    /// name is read from `Actor` where `by_actor` says so.
    ///
    /// The layer is kept as the script has it. ffmpeg reads the field as a
    /// number (`atoi`), and writes the number in decimal: `5` of `05`
    /// (`read_dialogue`, `libavformat/assdec.c`). mkvmerge writes the field
    /// as it is [measured]
    fn event_in_ffmpegs_order(&self, event: &[u8], by_actor: bool) -> Vec<u8> {
        let values: Vec<&[u8]> = event
            .splitn(self.names.len(), |byte| *byte == b',')
            .collect();
        let value = |name: &[u8]| {
            let place = self.place(name);
            place
                .and_then(|place| values.get(place).copied())
                .unwrap_or_default()
        };
        let first = match self.place(LAYER) {
            Some(_) => value(LAYER),
            None => NO_LAYER,
        };

        let speaker = if by_actor { ACTOR } else { NAME };
        let mut written = [DIALOGUE, first].concat();
        for name in FIELDS_AFTER_THE_FIRST {
            let field = match name.as_bytes() {
                NAME => value(speaker),
                name => value(name),
            };
            written.push(b',');
            written.extend_from_slice(field);
        }

        written
    }
}

/// The line that names the fields of events in the order ffmpeg reads them
/// in, with `first` as the first field
fn format_line_in_ffmpegs_order(first: FirstEventField) -> Vec<u8> {
    let first = match first {
        FirstEventField::Layer => "Layer",
        FirstEventField::Marked => "Marked",
    };
    let names = [first].into_iter().chain(FIELDS_AFTER_THE_FIRST);
    let names: Vec<&str> = names.collect();

    [FORMAT, names.join(", ").as_bytes()].concat()
}

/// `script` with each event of `[Events]` in the order of fields ffmpeg
/// reads, so that ffmpeg reads each field mkvmerge reads.
///
/// mkvmerge reads the fields of an event by the `Format:` line ahead of it,
/// and finds each field by its exact name. It cuts the event at as many
/// commas as the line names fields. A field the line does not name is
/// empty. Each event becomes a `Dialogue:` line with those fields in ASS's
/// order, and each `Format:` line names ASS's order. The script's lines
/// keep their line ends. Every other line is as it is.
///
/// A script without a layer field has `Marked` as the first field of its
/// `Format:` lines, and `0` as each event's first field. ffmpeg reads no
/// event whose first field is empty.
///
/// Fails for a script where ffmpeg would not read the layer and the times
/// that mkvmerge reads, and for a script whose `Format:` lines differ in
/// naming a layer. Fails for an event ahead of every `Format:` line, which
/// fails mkvmerge's read of the script
pub(crate) fn ssa_script_in_ffmpegs_order(
    script: &[u8],
) -> Result<ScriptInFfmpegsOrder, UnorderedScript> {
    let mut written = Vec::with_capacity(script.len() + script.len() / 8);
    let mut format_lines = Vec::new();
    let mut sections = Sections::default();
    let mut fields: Option<EventFields> = None;
    let mut by_actor = false;
    let mut at = 0;
    for (line, end) in lines_and_ends(script) {
        let line_at = at;
        at += line.len() + end.len();
        match sections.read(line) {
            LineOfEvents::Format => {
                let named = EventFields {
                    line,
                    names: names_of(line),
                };
                let unordered = |reason: String| UnorderedScript::FormatLine {
                    at: line_at,
                    reason,
                };
                named
                    .ffmpeg_reads_the_layer_and_the_times()
                    .map_err(unordered)?;
                let has_a_layer = named.place(LAYER).is_some();
                if let Some(before) = &fields
                    && before.place(LAYER).is_some() != has_a_layer
                {
                    let reason = "the script's Format lines differ in naming a layer";
                    return Err(unordered(reason.to_owned()));
                }

                by_actor |= (named.names.iter()).any(|name| name.eq_ignore_ascii_case(ACTOR));
                let first = match has_a_layer {
                    true => FirstEventField::Layer,
                    false => FirstEventField::Marked,
                };
                written.extend_from_slice(&format_line_in_ffmpegs_order(first));
                format_lines.push(line.to_vec());
                fields = Some(named);
            }
            LineOfEvents::Dialogue => {
                let Some(named) = &fields else {
                    return Err(UnorderedScript::EventAheadOfTheFormatLine { at: line_at });
                };
                let event = &line[DIALOGUE.len()..];
                written.extend_from_slice(&named.event_in_ffmpegs_order(event, by_actor));
            }
            LineOfEvents::Other => written.extend_from_slice(line),
        }

        written.extend_from_slice(end);
    }

    Ok(ScriptInFfmpegsOrder {
        script: written,
        format_lines,
    })
}

/// Whether ffmpeg reads the events of `script` in another order of fields
/// than mkvmerge does.
///
/// mkvmerge reads the fields of an event by the `Format:` line of
/// `[Events]` ahead of it. ffmpeg reads the fields of every event in ASS's
/// order. The muxer reads the first field as the layer or as SSA's Marked,
/// by the script's first `Format:` line (`first_event_field`). Each line
/// that mkvmerge reads must name the fields in that order, with that first
/// field
pub(crate) fn ssa_events_reordered(script: &[u8]) -> bool {
    let Ok(first) = first_event_field(script) else {
        return true;
    };
    let mut sections = Sections::default();
    let mut lines = lines_and_ends(script).map(|(line, _)| line);

    lines.any(|line| {
        let format = sections.read(line) == LineOfEvents::Format;
        format && first_field_in_ffmpegs_order(&line[FORMAT.len()..]) != Some(first)
    })
}

/// Each line of `script`, where mkvmerge reads its events by the muxer's
/// reads of its sections (`Sections`).
///
/// mkvmerge reads the events of `[Events]` alone, and fails on an event
/// ahead of every `Format:` line of `[Events]`. An event under a `Format:`
/// line of an earlier `[Events]` section is read by that line
pub(crate) fn ssa_script_lines(script: &[u8]) -> impl Iterator<Item = ScriptLine<'_>> {
    let mut sections = Sections::default();
    let mut format_read = false;
    let mut at = 0;

    lines_and_ends(script).map(move |(line, end)| {
        let read = sections.read(line);
        format_read |= read == LineOfEvents::Format;
        let line_at = at;
        at += line.len() + end.len();

        ScriptLine {
            at: line_at,
            line,
            in_the_events: sections.in_events && format_read,
            event: read == LineOfEvents::Dialogue && format_read,
        }
    })
}

/// `header`, the header of a script in ffmpeg's order as ffmpeg's stream
/// holds it, with the script's own `Format:` lines of `[Events]` back in
/// it. Each `Format:` line of `[Events]` takes the line of its place among
/// `format_lines`, and keeps its line end. A header without such lines is
/// as it is
pub(crate) fn with_the_scripts_format_lines(header: &[u8], format_lines: &[Vec<u8>]) -> Vec<u8> {
    let mut written = Vec::with_capacity(header.len());
    let mut sections = Sections::default();
    let mut own = format_lines.iter();
    for (line, end) in lines_and_ends(header) {
        let own_line = match sections.read(line) {
            LineOfEvents::Format => own.next(),
            LineOfEvents::Dialogue | LineOfEvents::Other => None,
        };
        written.extend_from_slice(own_line.map_or(line, Vec::as_slice));
        written.extend_from_slice(end);
    }

    written
}
