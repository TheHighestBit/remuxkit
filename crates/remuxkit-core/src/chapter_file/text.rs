use std::fmt::Write;
use std::time::Duration;

use muxkit::{ChapterRow, PlainChapter};

use super::ChapterFileError;

/// The rows of `text`, a chapter file in the simple text format, in the
/// file's order. No row has a UID.
///
/// A chapter is a time line, `CHAPTER01=00:01:02.345`, and a name line
/// below it, `CHAPTER01NAME=A name`, with the same number. A time line
/// without its name line is a chapter without a name. An empty line is
/// passed over. Two chapters may have one number, so a list edited by
/// hand reads without its numbers set right.
///
/// A time is hours, minutes and seconds. It may have a fraction of one to
/// nine digits behind a point or a comma
pub(super) fn rows_of(text: &str) -> Result<Vec<ChapterRow>, ChapterFileError> {
    let mut rows: Vec<ChapterRow> = Vec::new();
    // the number of the last row while it waits for its name line
    let mut unnamed = None;
    for (place, line) in text.lines().enumerate() {
        let line_number = place + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        match stated_by(line) {
            None => return Err(ChapterFileError::NoChapterLine { line: line_number }),
            Some((number, Stated::Time(start))) => {
                let start = start.ok_or(ChapterFileError::Time { line: line_number })?;
                rows.push(ChapterRow {
                    uid: None,
                    start,
                    name: String::new(),
                });
                unnamed = Some(number);
            }
            Some((number, Stated::Name(name))) => {
                let row = rows.last_mut().filter(|_| unnamed == Some(number));
                let row = row.ok_or(ChapterFileError::NameWithoutTime { line: line_number })?;
                if name.contains('\0') {
                    return Err(ChapterFileError::NameHoldsZero { line: line_number });
                }

                row.name = name.to_owned();
                unnamed = None;
            }
        }
    }

    match rows.is_empty() {
        true => Err(ChapterFileError::NoChapter),
        false => Ok(rows),
    }
}

/// What a line of a chapter file states of a chapter
enum Stated<'t> {
    /// `None` for a time that does not read
    Time(Option<Duration>),
    Name(&'t str),
}

/// The number of the chapter `line` is about, and what the line states of
/// it. `None` for a line that is neither a time line nor a name line
fn stated_by(line: &str) -> Option<(u64, Stated<'_>)> {
    const KEY: &str = "CHAPTER";

    let (key, value) = line.split_once('=')?;
    let (key, value) = (key.trim_end(), value.trim_start());
    let word = key.get(..KEY.len())?;
    if !word.eq_ignore_ascii_case(KEY) {
        return None;
    }

    let rest = &key[KEY.len()..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let number = rest[..digits].parse().ok()?;
    match &rest[digits..] {
        "" => Some((number, Stated::Time(start_of(value)))),
        kind if kind.eq_ignore_ascii_case("NAME") => Some((number, Stated::Name(value))),
        _ => None,
    }
}

/// The time `text` states as `H:MM:SS`, with or without a fraction of a
/// second behind a point or a comma
fn start_of(text: &str) -> Option<Duration> {
    nanos_of_time(text, &['.', ','], false).map(Duration::from_nanos)
}

/// The time a person typed, as `1:02:03.456` or without its hours as
/// `2:03`, with or without the fraction. `None` for a text that states no
/// such time
pub fn start_as_typed(typed: &str) -> Option<Duration> {
    nanos_of_time(typed, &['.', ','], true).map(Duration::from_nanos)
}

/// The count of nanoseconds `text` states as hours, minutes and seconds,
/// `1:02:03`, with or without a fraction of one to nine digits behind one
/// of `points`. The hours may be left out where `without_hours` says so.
/// `None` for a text that states no such time, and for a time past the
/// 584 years a ChapterTimeStart counts
pub(super) fn nanos_of_time(text: &str, points: &[char], without_hours: bool) -> Option<u64> {
    let (clock, fraction) = match text.split_once(points) {
        Some((clock, fraction)) => (clock, Some(fraction.trim())),
        None => (text, None),
    };
    let parts: Vec<Option<u64>> = clock.split(':').map(number_of).collect();
    let (hours, minutes, seconds) = match parts[..] {
        [hours, minutes, seconds] => (hours?, minutes?, seconds?),
        [minutes, seconds] if without_hours => (0, minutes?, seconds?),
        _ => return None,
    };
    if minutes > 59 || seconds > 59 {
        return None;
    }

    let nanos = match fraction {
        None => 0,
        Some(fraction) if fraction.len() > 9 => return None,
        Some(fraction) => number_of(fraction)? * 10u64.pow(9 - fraction.len() as u32),
    };
    let seconds = hours
        .checked_mul(3600)?
        .checked_add(minutes * 60 + seconds)?;

    seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
}

/// The number `digits` states. `None` for a text of anything but digits
pub(super) fn number_of(digits: &str) -> Option<u64> {
    let digits = digits.trim();
    let all_digits = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());

    digits.parse().ok().filter(|_| all_digits)
}

/// `chapters` as a chapter file in the simple text format, in their order.
/// The chapters are numbered from 1, in two digits or as many as the
/// number takes. Every chapter has its name line, an empty one too:
/// mkvmerge refuses a time line without one. A time is cut to its
/// millisecond, which is as fine as the format is written. A line break
/// in a name is written as a space, since a name is one line
pub fn text_of(chapters: &[PlainChapter]) -> String {
    let mut text = String::new();
    for (place, chapter) in chapters.iter().enumerate() {
        let number = place + 1;
        let millis = chapter.start.as_millis();
        let seconds = millis / 1000;
        let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
        let (seconds, millis) = (seconds % 60, millis % 1000);
        let _ = writeln!(
            text,
            "CHAPTER{number:02}={hours:02}:{minutes:02}:{seconds:02}.{millis:03}"
        );
        let name = chapter.name.replace(['\r', '\n'], " ");
        let _ = writeln!(text, "CHAPTER{number:02}NAME={name}");
    }

    text
}
