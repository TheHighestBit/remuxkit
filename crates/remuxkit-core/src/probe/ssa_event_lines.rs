use super::subrip_timing_lines::{Scan, is_blank};
use super::text_for_ffmpeg::TextEdit;
use super::{IrregularLine, SubtitleText, WhyNothingIsWritten};
use crate::mux::{
    ScriptLine, first_field_in_ffmpegs_order, ssa_script_lines, starts_a_named_section,
};

/// How an event line starts that both ffmpeg and mkvmerge read as an event
const DIALOGUE: &[u8] = b"Dialogue: ";

/// How a line starts that ffmpeg may read as an event, in this case
const FFMPEGS_DIALOGUE: &[u8] = b"Dialogue:";

/// How a line starts that mkvmerge reads as an event, in any case
const MKVMERGES_DIALOGUE: &[u8] = b"dialogue: ";

/// How a `Format:` line starts, in any case
const FORMAT: &[u8] = b"format:";

/// The name of the field of an event's Start
const START: &[u8] = b"start";

/// The names of the sections whose start mkvmerge finds, each as its words,
/// in lower case (`ssa_parser_c::parse`, `src/input/subtitles.cpp`)
const MKVMERGE_SECTIONS: [&[&[u8]]; 6] = [
    &[b"[script", b"info]"],
    &[b"[v4", b"styles]"],
    &[b"[v4+", b"styles]"],
    &[b"[events]"],
    &[b"[graphics]"],
    &[b"[fonts]"],
];

/// A time of an event in centiseconds
type Centis = i64;

/// The earliest start, in centiseconds, that ffmpeg's Matroska muxer writes
/// at its time: -32.768 s (`IrregularLine::CueStartsBefore0`)
const EARLIEST_START_WRITTEN: Centis = -3276;

/// The longest length of an event that ffmpeg reads, in centiseconds: a C
/// `int` (`IrregularLine::LengthPastAnInt`)
const LONGEST_LENGTH_READ: Centis = i32::MAX as Centis;

/// What ffmpeg reads of a line of a script
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FfmpegsEvent {
    /// No event. ffmpeg keeps the line in the script's header
    NoEvent,
    /// An event of this Start and this End, whose End lies at this place of
    /// the line
    Times(Centis, Centis, (usize, usize)),
    /// An event with a number past a C `int` in its times
    PastAnInt,
}

/// What ffmpeg reads of `line`, a line of a script without its line end.
///
/// ffmpeg scans the line as `Dialogue: %*[^,],%d:%d:%d%*c%d,%d:%d:%d%*c%d,`
/// (`read_dialogue`, `libavformat/assdec.c`). The space after the colon
/// takes blanks or none. The layer is at least one byte that is no comma.
/// A comma follows the End
fn ffmpegs_event(line: &[u8]) -> FfmpegsEvent {
    let Some(event) = line.strip_prefix(FFMPEGS_DIALOGUE) else {
        return FfmpegsEvent::NoEvent;
    };
    let mut scan = Scan::of(event);

    match scanned_event_times(&mut scan) {
        None => FfmpegsEvent::NoEvent,
        Some(_) if scan.past_an_int => FfmpegsEvent::PastAnInt,
        Some((start, end, (from, to))) => {
            FfmpegsEvent::Times(start, end, (line.len() - from, line.len() - to))
        }
    }
}

/// The Start and the End that `scan` of an event line after its `Dialogue:`
/// reads as ffmpeg scans them (`ffmpegs_event`). The End's place is how
/// many bytes are left to scan at its start and at its end
fn scanned_event_times(scan: &mut Scan<'_>) -> Option<(Centis, Centis, (usize, usize))> {
    scan.blanks();
    if scan.skipped(|byte| byte != b',') == 0 {
        return None;
    }

    scan.literal(b",")?;
    let start = scan.ffmpegs_script_time()?;
    scan.literal(b",")?;
    let end_from = scan.left();
    let end = scan.ffmpegs_script_time()?;
    let end_to = scan.left();
    scan.literal(b",")?;

    Some((start, end, (end_from, end_to)))
}

/// The edits of the copy of `script` that ffmpeg reads in place of the
/// file, in the order of their places.
///
/// The copy leaves out the line of an event with a number past a C `int`
/// in its times, and of an event that starts more than 32.768 s before 0.
/// It cuts an event that lasts 2^31 cs or longer to 2^31 - 1 cs
pub(super) fn ssa_edits(script: &[u8]) -> Vec<TextEdit> {
    let mut edits = Vec::new();
    for (at, line) in lines_of(script) {
        let place = at..(at + line.len() + 1).min(script.len());
        let edit = match ffmpegs_event(line) {
            FfmpegsEvent::PastAnInt => {
                let of = SubtitleText::Script;
                TextEdit::left_out(place, at, IrregularLine::TimePastAnInt { of })
            }
            FfmpegsEvent::Times(start, ..) if start < EARLIEST_START_WRITTEN => {
                TextEdit::left_out(place, at, IrregularLine::EventStartsBefore0)
            }
            FfmpegsEvent::Times(start, end, (from, to)) if end - start > LONGEST_LENGTH_READ => {
                let end = start + LONGEST_LENGTH_READ;
                let (hours, minutes) = (end / 360_000, end / 6000 % 60);
                let (seconds, centis) = (end / 100 % 60, end % 100);
                let written = format!("{hours}:{minutes:02}:{seconds:02}.{centis:02}");
                TextEdit {
                    place: at + from..at + to,
                    with: written.into_bytes(),
                    at,
                    kind: IrregularLine::LengthPastAnInt {
                        of: SubtitleText::Script,
                    },
                }
            }
            FfmpegsEvent::Times(..) | FfmpegsEvent::NoEvent => continue,
        };
        edits.push(edit);
    }

    edits
}

/// Why the muxer would write no event of `script`, a script as ffmpeg reads
/// it but for the edits (`ssa_edits`), with the offset of the line it
/// names. `None` for a script of which an event is written.
///
/// The muxer writes each event that ffmpeg reads, but one that starts
/// before 0. The copy that ffmpeg reads leaves out an event with a time
/// past a C `int` (`ssa_edits`). The line named is the first event that
/// ffmpeg reads. Where ffmpeg reads none, it is the first line that
/// mkvmerge reads as an event, or the script's first line. mkvmerge reads
/// `Dialogue: ` in any case, and ffmpeg in this case alone
pub(super) fn ssa_nothing_written(script: &[u8]) -> Option<(usize, WhyNothingIsWritten)> {
    let mut first = None;
    for (at, line) in lines_of(script) {
        let why = match ffmpegs_event(line) {
            FfmpegsEvent::Times(start, ..) if start >= 0 => return None,
            FfmpegsEvent::Times(..) => WhyNothingIsWritten::EachStartsBefore0,
            FfmpegsEvent::PastAnInt => WhyNothingIsWritten::EachTimeTooLarge,
            FfmpegsEvent::NoEvent => continue,
        };
        first = match first {
            Some((first_at, first_why)) if first_why != why => {
                Some((first_at, WhyNothingIsWritten::EachLeftOut))
            }
            Some(first) => Some(first),
            None => Some((at, why)),
        };
    }

    if let Some(first) = first {
        return Some(first);
    }

    let mut at = 0;
    let mut lines = script
        .split(|byte| matches!(byte, b'\r' | b'\n'))
        .map(|line| {
            let line_at = at;
            at += line.len() + 1;
            (line_at, line)
        });
    let event = lines.find(|(_, line)| starts_with_in_any_case(line, MKVMERGES_DIALOGUE));

    match event {
        Some((at, _)) => Some((at, WhyNothingIsWritten::NoneReadByFfmpeg)),
        None => Some((0, WhyNothingIsWritten::NoneInTheFile)),
    }
}

/// The offset of the first line of `script` that ffmpeg reads as an event
/// in another order of fields than the `Format:` line of events ahead of it
/// names, and that mkvmerge does not read as an event.
///
/// ffmpeg reads every event's fields in ASS's order, or in SSA's with
/// Marked first. The `Format:` line of events ahead of a line is the latest
/// that names a Start field, in any section. An event ahead of every such
/// line counts as one in ASS's order.
///
/// mkvmerge reads an event by the muxer's reads of the sections
/// (`ssa_script_lines`). An event that it reads is in ffmpeg's order where
/// every `Format:` line of `[Events]` is. The copy in ffmpeg's order
/// rewrites it where one is not (`ssa_events_reordered`)
pub(super) fn ssa_event_fields_exchanged(script: &[u8]) -> Option<usize> {
    let mut another_order = false;
    for line in ssa_script_lines(script) {
        if let Some(names) = names_of_event_fields(line.line) {
            another_order = first_field_in_ffmpegs_order(names).is_none();
            continue;
        }

        if another_order && !line.event && ffmpegs_event(line.line) != FfmpegsEvent::NoEvent {
            return Some(line.at);
        }
    }

    None
}

/// The text after the colon of `line` where it is a `Format:` line, in any
/// case, that names a Start field. A `Format:` line of styles names none
fn names_of_event_fields(line: &[u8]) -> Option<&[u8]> {
    let head = line.get(..FORMAT.len())?;
    if !head.eq_ignore_ascii_case(FORMAT) {
        return None;
    }

    let names = &line[FORMAT.len()..];
    let mut fields = names.split(|byte| *byte == b',');
    let trimmed = |name: &[u8]| -> bool {
        let start = name.iter().position(|byte| !is_blank(*byte));
        let end = name.iter().rposition(|byte| !is_blank(*byte));
        let name = start
            .zip(end)
            .map_or(&[][..], |(start, end)| &name[start..=end]);
        name.eq_ignore_ascii_case(START)
    };

    fields.any(trimmed).then_some(names)
}

/// The first line of `script`, a script as ffmpeg reads it
/// (`text_for_ffmpeg`), that ffmpeg reads unlike mkvmerge, by the offset
/// of its start, and what it is (`irregular_line`).
///
/// An event that ends before it starts lasts until the next event that
/// ffmpeg reads starts. ffmpeg orders its events by their starts, and
/// events of one start by their places in the script
/// (`ff_subtitles_queue_finalize`, `libavformat/subtitles.c`). The last
/// event has no length
pub(super) fn irregular_script_line(script: &[u8]) -> Option<(usize, IrregularLine)> {
    let mut lines = ssa_script_lines(script);
    let (line, irregular) = lines.find_map(|line| {
        let irregular = irregular_line(&line)?;
        Some((line, irregular))
    })?;
    let start = match ffmpegs_event(line.line) {
        FfmpegsEvent::Times(start, ..) if irregular == IrregularLine::EventEndsBeforeItStarts => {
            start
        }
        _ => return Some((line.at, irregular)),
    };
    let events = ssa_script_lines(script).filter_map(|line| match ffmpegs_event(line.line) {
        FfmpegsEvent::Times(start, ..) => Some((start, line.at)),
        FfmpegsEvent::NoEvent | FfmpegsEvent::PastAnInt => None,
    });
    let next = events.filter(|event| *event > (start, line.at)).min();
    let later = next.is_some_and(|(next_start, _)| next_start > start);

    match later {
        true => Some((line.at, irregular)),
        false => Some((line.at, IrregularLine::LastEventEndsBeforeItStarts)),
    }
}

/// What `line` of a script is that ffmpeg reads unlike mkvmerge. `None`
/// for a line that both read alike.
///
/// mkvmerge reads a line that starts with `Dialogue: ` in any case as an
/// event, where it reads events. ffmpeg reads a line that starts with
/// `Dialogue:` in this case as one, with blanks or none after the colon,
/// wherever it lies (`ffmpegs_event`). mkvmerge leaves out an event whose
/// times do not read (`event_times_of`), that starts before 0, or that ends
/// before it starts. ffmpeg keeps such an event
fn irregular_line(line: &ScriptLine<'_>) -> Option<IrregularLine> {
    if starts_a_section_to_mkvmerge(line.line) && !starts_a_named_section(line.line) {
        return Some(IrregularLine::SectionLineOfAnotherForm);
    }

    let (start, end) = match ffmpegs_event(line.line) {
        FfmpegsEvent::Times(start, end, _) => (start, end),
        FfmpegsEvent::NoEvent if line.event => return Some(IrregularLine::EventNotReadByFfmpeg),
        FfmpegsEvent::NoEvent | FfmpegsEvent::PastAnInt => return None,
    };
    let mkvmerges = (line.line.strip_prefix(DIALOGUE)).and_then(event_times_of);
    if !line.in_the_events {
        Some(IrregularLine::EventOutsideTheEvents)
    } else if !line.event || mkvmerges != Some((start, end)) {
        Some(IrregularLine::EventReadByFfmpegAlone)
    } else if start < 0 {
        Some(IrregularLine::EventStartsBefore0)
    } else if end < start {
        Some(IrregularLine::EventEndsBeforeItStarts)
    } else {
        None
    }
}

/// Whether `line` of a script starts a section to mkvmerge.
///
/// mkvmerge finds a section where a line starts with blanks or none and the
/// section's name in any case. The words of the name have blanks between
/// them, at least one. A blank is one that `is_blank` names. The muxer
/// takes spaces and tabs alone ahead of the name, and one space between its
/// words (`starts_a_named_section`)
fn starts_a_section_to_mkvmerge(line: &[u8]) -> bool {
    let named = without_blanks_at_its_start(line);

    MKVMERGE_SECTIONS.iter().any(|words| {
        let Some((first, others)) = words.split_first() else {
            return false;
        };
        let Some(mut rest) = without_start_in_any_case(named, first) else {
            return false;
        };
        for word in others {
            let after_blanks = without_blanks_at_its_start(rest);
            if after_blanks.len() == rest.len() {
                return false;
            }

            let Some(after_word) = without_start_in_any_case(after_blanks, word) else {
                return false;
            };
            rest = after_word;
        }

        true
    })
}

fn without_blanks_at_its_start(text: &[u8]) -> &[u8] {
    let blanks = text.iter().take_while(|byte| is_blank(**byte)).count();

    &text[blanks..]
}

/// `text` without `start`, where `text` starts with it in any case
fn without_start_in_any_case<'t>(text: &'t [u8], start: &[u8]) -> Option<&'t [u8]> {
    let head = text.get(..start.len())?;

    head.eq_ignore_ascii_case(start)
        .then(|| &text[start.len()..])
}

fn starts_with_in_any_case(text: &[u8], start: &[u8]) -> bool {
    without_start_in_any_case(text, start).is_some()
}

/// The Start and the End of `event`, the text of an event's line after
/// `Dialogue: `, where ffmpeg and mkvmerge read them alike.
///
/// ffmpeg reads the layer, the Start and the End as the line's first three
/// fields, and a comma after them (`read_dialogue`, `libavformat/assdec.c`).
/// It reads no event whose layer is empty or blank. mkvmerge reads each
/// field by the script's `Format:` line. A script in ffmpeg's order has
/// the Start and the End there too
fn event_times_of(event: &[u8]) -> Option<(Centis, Centis)> {
    let mut fields = event.splitn(4, |byte| *byte == b',');
    let layer = fields.next()?;
    let start = fields.next()?;
    let end = fields.next()?;
    fields.next()?;
    if layer.iter().all(|byte| is_blank(*byte)) {
        return None;
    }

    Some((time_of(start)?, time_of(end)?))
}

/// The time `field` writes, in centiseconds, where ffmpeg and mkvmerge read
/// it alike.
///
/// ffmpeg scans the field as `%d:%d:%d%*c%d`. Each number may have blanks
/// and a sign ahead of it. Any one byte may lie ahead of the centiseconds.
/// mkvmerge cuts the field at its first two colons and at the period after
/// them. It reads each part as a whole number of a sign or none and digits
/// (`ssa_parser_c::parse_time`). Both read the last number as centiseconds,
/// whatever its digits.
///
/// The two read alike a field of four such numbers, with two colons and a
/// period between them
fn time_of(field: &[u8]) -> Option<Centis> {
    let (hours, rest) = split_once(field, b':')?;
    let (minutes, rest) = split_once(rest, b':')?;
    let (seconds, centis) = split_once(rest, b'.')?;
    let seconds = number_of(hours)? * 3600 + number_of(minutes)? * 60 + number_of(seconds)?;

    Some(seconds * 100 + number_of(centis)?)
}

/// `text` cut at its first `separator`, without it
fn split_once(text: &[u8], separator: u8) -> Option<(&[u8], &[u8])> {
    let at = text.iter().position(|byte| *byte == separator)?;

    Some((&text[..at], &text[at + 1..]))
}

/// The number `text` writes as a sign or none and digits alone. `None` for
/// other text, and for a number past ffmpeg's `int`
fn number_of(text: &[u8]) -> Option<i64> {
    let (negative, digits) = match text.split_first()? {
        (b'-', digits) => (true, digits),
        (b'+', digits) => (false, digits),
        _ => (false, text),
    };

    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }

    let number: i32 = std::str::from_utf8(digits).ok()?.parse().ok()?;

    Some(if negative {
        -i64::from(number)
    } else {
        i64::from(number)
    })
}

/// The lines of `script`, each by the offset of its start and without its
/// LF
fn lines_of(script: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    let mut at = 0;

    script.split(|byte| *byte == b'\n').map(move |line| {
        let line_at = at;
        at += line.len() + 1;
        (line_at, line)
    })
}
