use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

/// The first line of a times file
const HEADER: &str = "# timestamp format v2";

const NANOS_PER_MILLI: u64 = 1_000_000;

/// The digits of a millisecond's fraction that count whole nanoseconds
const NANO_DIGITS: usize = 6;

/// Why a times file does not read
#[derive(Debug, thiserror::Error)]
pub(crate) enum FrameTimesError {
    #[error("the times file cannot be read: {0}")]
    Unread(#[from] io::Error),
    /// `line` counts from 1
    #[error("line {line} of the times file {fault}")]
    Line { line: usize, fault: LineFault },
}

/// Why a line of a times file does not read
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum LineFault {
    #[error("is not the file's header")]
    NoHeader,
    #[error("holds no time")]
    NoTime,
    #[error("holds a time below 0")]
    BelowZero,
    #[error("holds a time past the latest that 64 bits of nanoseconds count")]
    TooLate,
    #[error("holds a time no later than the time ahead of it")]
    NotRising,
}

/// Writes `times` as a times file: its header, then a millisecond value per
/// frame, to the nanosecond. `times` are in nanoseconds, the earliest
/// first
pub(crate) fn write_frame_times(path: &Path, times: &[u64]) -> io::Result<()> {
    let mut out = BufWriter::new(File::create(path)?);
    writeln!(out, "{HEADER}")?;
    for time in times {
        writeln!(out, "{}", millis_text(*time))?;
    }

    out.flush()?;

    Ok(())
}

/// The times that the times file at `path` lists, in nanoseconds, in the
/// file's order. The whole file is read.
///
/// The first line is the file's header. Each later line holds a time in
/// milliseconds, with a decimal fraction or without one. The fraction's
/// digits past the sixth round the time to the nearest nanosecond, and a
/// half rounds up. White space around a line is passed over. A line of
/// white space alone holds no time, and neither does a line that starts
/// with `#`.
///
/// Fails on a file that cannot be read. Fails at the first line that is no
/// time, that holds a time below 0 or past what 64 bits of nanoseconds
/// count, or that holds a time no later than the time ahead of it
pub(crate) fn read_frame_times(path: &Path) -> Result<Vec<u64>, FrameTimesError> {
    let bytes = fs::read(path)?;
    let at = |index: usize, fault| FrameTimesError::Line {
        line: index + 1,
        fault,
    };
    let mut times: Vec<u64> = Vec::new();
    for (index, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        let line = line.trim_ascii();
        if index == 0 {
            if !is_header(line) {
                return Err(at(index, LineFault::NoHeader));
            }

            continue;
        }

        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }

        let time = time_of_line(line).map_err(|fault| at(index, fault))?;
        if times.last().is_some_and(|ahead| time <= *ahead) {
            return Err(at(index, LineFault::NotRising));
        }

        times.push(time);
    }

    Ok(times)
}

/// Whether `line` is the header of a times file. Its older form names
/// `timecode` in place of `timestamp`. Spaces may follow the `#` and come
/// before `format`
fn is_header(line: &[u8]) -> bool {
    let Some(named) = line.strip_prefix(b"#").map(<[u8]>::trim_ascii_start) else {
        return false;
    };
    let kind = named.strip_prefix(b"timestamp");
    let Some(kind) = kind.or_else(|| named.strip_prefix(b"timecode")) else {
        return false;
    };
    let Some(after) = kind.trim_ascii_start().strip_prefix(b"format v2") else {
        return false;
    };

    // `format v20` names another format
    !after.first().is_some_and(u8::is_ascii_digit)
}

/// The time in nanoseconds of `line`, a count of milliseconds with a
/// decimal fraction or without one. A minus sign ahead of a time above 0
/// puts it below 0
fn time_of_line(line: &[u8]) -> Result<u64, LineFault> {
    let (negative, magnitude) = match line.strip_prefix(b"-") {
        Some(magnitude) => (true, magnitude),
        None => (false, line),
    };
    let (whole, fraction) = match magnitude.iter().position(|byte| *byte == b'.') {
        Some(point) => (&magnitude[..point], Some(&magnitude[point + 1..])),
        None => (magnitude, None),
    };
    let digits = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    if !digits(whole) || fraction.is_some_and(|fraction| !digits(fraction)) {
        return Err(LineFault::NoTime);
    }

    let nanos = nanos_of(whole, fraction.unwrap_or_default()).ok_or(LineFault::TooLate)?;
    if negative && nanos > 0 {
        return Err(LineFault::BelowZero);
    }

    Ok(nanos)
}

/// The nanoseconds of `whole` milliseconds and of the `fraction` of one,
/// each a run of decimal digits. The fraction's digits past the sixth round
/// to the nearest nanosecond, and a half rounds up. `None` past what 64
/// bits count
fn nanos_of(whole: &[u8], fraction: &[u8]) -> Option<u64> {
    let millis: u64 = std::str::from_utf8(whole).ok()?.parse().ok()?;
    let (counted, past) = fraction.split_at(fraction.len().min(NANO_DIGITS));
    let digit = |place: usize| {
        counted
            .get(place)
            .map_or(0, |digit| u64::from(digit - b'0'))
    };
    let nanos = (0..NANO_DIGITS).fold(0, |nanos, place| nanos * 10 + digit(place));
    let rounds_up = past.first().is_some_and(|digit| *digit >= b'5');

    millis
        .checked_mul(NANOS_PER_MILLI)?
        .checked_add(nanos)?
        .checked_add(u64::from(rounds_up))
}

/// `time` nanoseconds in milliseconds: `41.708333`, and `42` for a whole
/// millisecond
fn millis_text(time: u64) -> String {
    let (whole, fraction) = (time / NANOS_PER_MILLI, time % NANOS_PER_MILLI);
    if fraction == 0 {
        return whole.to_string();
    }

    let text = format!("{whole}.{fraction:06}");
    text.trim_end_matches('0').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_written_in_milliseconds_to_the_nanosecond() {
        assert_eq!(millis_text(42_000_000), "42");
        assert_eq!(millis_text(41_708_333), "41.708333");
        assert_eq!(millis_text(83_400_000), "83.4");
        assert_eq!(millis_text(0), "0");
    }
}
