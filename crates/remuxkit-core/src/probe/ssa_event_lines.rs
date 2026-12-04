use super::subrip_timing_lines::is_blank;
use crate::mux::starts_a_named_section;

/// How an event line starts that both ffmpeg and mkvmerge read as an event
const DIALOGUE: &[u8] = b"Dialogue: ";

/// How a line starts that mkvmerge or ffmpeg may read as an event, in any
/// case
const DIALOGUE_IN_ANY_CASE: &[u8] = b"dialogue:";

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

/// Whether `text` holds a CR that no LF follows. ffmpeg's reader of
/// scripts ends a line at an LF alone (`get_line`, `libavformat/assdec.c`).
/// mkvmerge ends a line at a CR too
pub(super) fn has_a_lone_carriage_return(text: &[u8]) -> bool {
    let mut crs = text.iter().enumerate().filter(|(_, byte)| **byte == b'\r');

    crs.any(|(at, _)| text.get(at + 1) != Some(&b'\n'))
}

/// Whether a line of `script` starts with `Dialogue:` in any case, and not
/// with `Dialogue: `.
///
/// mkvmerge reads a line that starts with `Dialogue: ` in any case as an
/// event. ffmpeg reads a line that starts with `Dialogue:` in this case as
/// one, with blanks or none after the colon (`read_dialogue`,
/// `libavformat/assdec.c`)
pub(super) fn has_a_dialogue_line_of_another_form(script: &[u8]) -> bool {
    lines_of(script).any(|line| {
        let dialogue = line.get(..DIALOGUE_IN_ANY_CASE.len());
        let in_any_case =
            dialogue.is_some_and(|start| start.eq_ignore_ascii_case(DIALOGUE_IN_ANY_CASE));

        in_any_case && !line.starts_with(DIALOGUE)
    })
}

/// Whether a line of `script` starts a section to mkvmerge, and to the
/// muxer's reads of a script does not (`starts_a_named_section`).
///
/// mkvmerge finds a section where a line starts with blanks or none and the
/// section's name in any case. The words of the name have blanks between
/// them, at least one. A blank is one that `is_blank` names. The muxer
/// takes spaces and tabs alone ahead of the name, and one space between its
/// words
pub(super) fn has_a_section_line_mkvmerge_reads_alone(script: &[u8]) -> bool {
    lines_of(script).any(|line| starts_a_section_to_mkvmerge(line) && !starts_a_named_section(line))
}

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

/// Whether an event of `script`, a script in the order of fields ffmpeg
/// reads, has times that ffmpeg and mkvmerge do not read alike
/// (`event_times_of`), or a Start before 0, or an End before its Start.
/// mkvmerge leaves such an event out. ffmpeg keeps it, or keeps the line in
/// the script's header. An event's line starts with `Dialogue: `
pub(super) fn has_an_event_whose_times_read_otherwise(script: &[u8]) -> bool {
    let mut events = lines_of(script).filter_map(|line| line.strip_prefix(DIALOGUE));

    events.any(|event| event_times_of(event).is_none_or(|(start, end)| start < 0 || end < start))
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

/// The lines of `script`, each without its LF
fn lines_of(script: &[u8]) -> impl Iterator<Item = &[u8]> {
    script.split(|byte| *byte == b'\n')
}
