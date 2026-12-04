/// A cue's start and end, in nanoseconds
pub(super) type CueTimes = (i64, i64);

/// The nanoseconds of a millisecond
const NANOS_PER_MILLISECOND: i64 = 1_000_000;

/// The nanoseconds of a second
const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// The digits of a fraction of a second that mkvmerge reads. It reads the
/// fraction as nanoseconds
const FRACTION_DIGITS: usize = 9;

/// What mkvmerge's reader of SubRip expects of the next line that is not
/// blank (`parser_state_e`, `src/input/subtitles.cpp`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expected {
    /// The first cue's number
    FirstNumber,
    /// A timing line
    TimingLine,
    /// A line of a cue's text
    Text,
    /// A line of a cue's text, or the next cue's number. A blank line in a
    /// cue's text makes mkvmerge expect either
    TextOrNumber,
}

/// Whether ffmpeg and mkvmerge take other lines of `text`, the text of a
/// SubRip file, for timing lines, or read other times of one.
///
/// mkvmerge takes for a timing line the first line that is not blank after
/// a cue's number, and every other line for text. A cue's number is a line
/// of digits alone that starts the file or follows a blank line. mkvmerge
/// stops at a first line that is no number, and at a timing line it does
/// not read. ffmpeg takes for a timing line every line that scans as one
/// (`ffmpegs_timing_line`).
///
/// A number line that no timing line follows ends ffmpeg's last cue as
/// text. mkvmerge leaves it out of the cue.
///
/// A timing line whose end lies before its start counts too. mkvmerge
/// leaves such a cue out. ffmpeg keeps it until the next cue [measured]
pub(super) fn timing_lines_read_otherwise(text: &[u8]) -> bool {
    let mut expected = Expected::FirstNumber;
    for line in mkvmerge_lines(text) {
        let kept = without_blanks_at_its_end(line);
        if kept.is_empty() {
            if expected == Expected::Text {
                expected = Expected::TextOrNumber;
            }

            continue;
        }

        let number = kept.iter().all(u8::is_ascii_digit);
        let mkvmerge = match expected {
            Expected::FirstNumber if !number => return true,
            Expected::FirstNumber => {
                expected = Expected::TimingLine;
                None
            }
            Expected::TimingLine => {
                let Some(times) = mkvmerges_timing_line(kept) else {
                    return true;
                };
                expected = Expected::Text;
                Some(times)
            }
            Expected::Text => None,
            Expected::TextOrNumber => {
                if number {
                    expected = Expected::TimingLine;
                }

                None
            }
        };

        let ends_before_it_starts = mkvmerge.is_some_and(|(start, end)| end < start);
        if ends_before_it_starts || mkvmerge != ffmpegs_timing_line(line) {
            return true;
        }
    }

    expected == Expected::TimingLine
}

/// The lines of `text` as mkvmerge's reader of text cuts them
/// (`mm_text_io_c::getline`).
///
/// An LF ends a line. A CR that no LF follows ends a line, and so does a CR
/// LF. mkvmerge reads a run of CRs by the file's first run of CRs and LFs.
/// Where that run holds an LF, a run of CRs ends one line. Where it holds
/// none, each CR ends a line
fn mkvmerge_lines(text: &[u8]) -> Vec<&[u8]> {
    let line_end = |byte: &u8| matches!(byte, b'\r' | b'\n');
    let first_run = text.iter().skip_while(|byte| !line_end(byte));
    let lf_in_first_run = first_run
        .take_while(|byte| line_end(byte))
        .any(|byte| *byte == b'\n');
    let mut lines = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while at < text.len() {
        let end = at;
        match text[at] {
            b'\n' => at += 1,
            b'\r' => {
                at += 1;
                while lf_in_first_run && text.get(at) == Some(&b'\r') {
                    at += 1;
                }

                if text.get(at) == Some(&b'\n') {
                    at += 1;
                }
            }
            _ => {
                at += 1;
                continue;
            }
        }

        lines.push(&text[start..end]);
        start = at;
    }

    if start < text.len() {
        lines.push(&text[start..]);
    }

    lines
}

/// `line` without the NULs, spaces and tabs at its end. mkvmerge reads a
/// line of SubRip so (`strip_back`). A line that is then empty is blank
fn without_blanks_at_its_end(line: &[u8]) -> &[u8] {
    let last = line
        .iter()
        .rposition(|byte| !matches!(byte, b'\0' | b' ' | b'\t'));

    &line[..last.map_or(0, |last| last + 1)]
}

/// The times ffmpeg reads of `line`, a line of a SubRip file. `None` for a
/// line ffmpeg does not take for a timing line.
///
/// ffmpeg scans the line as `%d:%d:%d%*1[,.]%d --> %d:%d:%d%*1[,.]%d`, and
/// takes it for a timing line where all eight numbers scan
/// (`get_event_info`, `libavformat/srtdec.c`). Each number may have blanks
/// and a sign ahead of it. The blanks around the arrow may be none. The
/// number after the comma or the period counts milliseconds, whatever its
/// digits. The line may go on after the end time
pub(super) fn ffmpegs_timing_line(line: &[u8]) -> Option<CueTimes> {
    let mut scan = Scan(line);
    let start = scan.ffmpegs_time()?;
    scan.blanks();
    scan.literal(b"-->")?;
    let end = scan.ffmpegs_time()?;

    Some((start, end))
}

/// The times mkvmerge reads of `line`, a line of a SubRip file without the
/// blanks at its end. `None` for a line mkvmerge does not take for a timing
/// line.
///
/// mkvmerge matches the line to its expression of a timing line
/// (`SRT_RE_TIMESTAMP_LINE`, `src/input/subtitles.cpp`). Each number may
/// have blanks, a minus and blanks ahead of it. The fraction of a second is
/// optional, and follows a comma, a period or a colon. Hyphens and blanks,
/// at least one, lie ahead of the arrow's `>`. The line may go on after the
/// end time.
///
/// Each minus of a time turns its sign. The fraction is read as
/// nanoseconds, its digits cut or filled to nine. A cue that starts before
/// 0 is moved to start at 0, and keeps its length. An end that is then
/// before 0 is read without its sign
pub(super) fn mkvmerges_timing_line(line: &[u8]) -> Option<CueTimes> {
    let mut scan = Scan(line);
    let start = scan.mkvmerges_time()?;
    let arrow = scan.skipped(|byte| is_blank(byte) || byte == b'-');
    if arrow == 0 {
        return None;
    }

    scan.literal(b">")?;
    let end = scan.mkvmerges_time()?;
    if start >= 0 {
        return Some((start, end));
    }

    let end = end.checked_sub(start)?;

    Some((0, end.checked_abs()?))
}

/// Whether `byte` is a blank to C's `isspace` and to the `\s` of mkvmerge's
/// expressions: a space, a tab, an LF, a vertical tab, a form feed or a CR
pub(super) fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0B' | b'\x0C' | b'\r')
}

/// A scan of a line from its start
struct Scan<'l>(&'l [u8]);

impl<'l> Scan<'l> {
    /// Passes over the bytes `passed` takes. Returns how many it passed over
    fn skipped(&mut self, passed: impl Fn(u8) -> bool) -> usize {
        let count = self.0.iter().take_while(|byte| passed(**byte)).count();
        self.0 = &self.0[count..];

        count
    }

    fn blanks(&mut self) {
        self.skipped(is_blank);
    }

    fn literal(&mut self, expected: &[u8]) -> Option<()> {
        self.0 = self.0.strip_prefix(expected)?;

        Some(())
    }

    fn one_of(&mut self, expected: &[u8]) -> Option<()> {
        let (first, rest) = self.0.split_first()?;
        if !expected.contains(first) {
            return None;
        }

        self.0 = rest;

        Some(())
    }

    fn digits(&mut self) -> Option<&'l [u8]> {
        let line = self.0;
        let count = self.skipped(|byte| byte.is_ascii_digit());

        (count > 0).then(|| &line[..count])
    }

    /// The number C's `%d` scans: blanks, a sign, and digits. `None` for a
    /// number past an `int`
    fn ffmpegs_number(&mut self) -> Option<i64> {
        self.blanks();
        let negative = self.one_of(b"-").is_some();
        if !negative {
            let _ = self.one_of(b"+");
        }

        let number = i32::try_from(number_of(self.digits()?)?).ok()?;

        Some(if negative {
            -i64::from(number)
        } else {
            i64::from(number)
        })
    }

    /// A time as ffmpeg scans it, in nanoseconds
    fn ffmpegs_time(&mut self) -> Option<i64> {
        let hours = self.ffmpegs_number()?;
        self.literal(b":")?;
        let minutes = self.ffmpegs_number()?;
        self.literal(b":")?;
        let seconds = self.ffmpegs_number()?;
        self.one_of(b",.")?;
        let millis = self.ffmpegs_number()?;
        let seconds = hours * 3600 + minutes * 60 + seconds;

        (seconds * 1000 + millis).checked_mul(NANOS_PER_MILLISECOND)
    }

    /// A number of mkvmerge's expression: blanks, a minus or none, blanks,
    /// and digits. Whether it has the minus, and its digits
    fn mkvmerges_value(&mut self) -> Option<(bool, &'l [u8])> {
        self.blanks();
        let negative = self.one_of(b"-").is_some();
        self.blanks();

        Some((negative, self.digits()?))
    }

    /// A time as mkvmerge's expression reads it, in nanoseconds
    fn mkvmerges_time(&mut self) -> Option<i64> {
        let (minus_hours, hours) = self.mkvmerges_value()?;
        self.literal(b":")?;
        let (minus_minutes, minutes) = self.mkvmerges_value()?;
        self.literal(b":")?;
        let (minus_seconds, seconds) = self.mkvmerges_value()?;
        let mut negative = minus_hours ^ minus_minutes ^ minus_seconds;
        let mut nanos = 0;
        let ahead_of_the_fraction = self.0;
        let fraction = self.one_of(b",.:").and_then(|()| self.mkvmerges_value());
        match fraction {
            Some((minus, digits)) => {
                negative ^= minus;
                nanos = nanos_of_fraction(digits)?;
            }
            None => self.0 = ahead_of_the_fraction,
        }

        let seconds = number_of(hours)?
            .checked_mul(3600)?
            .checked_add(number_of(minutes)?.checked_mul(60)?)?
            .checked_add(number_of(seconds)?)?;
        let nanos = seconds.checked_mul(NANOS_PER_SECOND)?.checked_add(nanos)?;

        Some(if negative { -nanos } else { nanos })
    }
}

/// The number that `digits`, ASCII digits, write. `None` past an `i64`
fn number_of(digits: &[u8]) -> Option<i64> {
    digits.iter().try_fold(0i64, |number, digit| {
        number.checked_mul(10)?.checked_add(i64::from(digit - b'0'))
    })
}

/// The nanoseconds of a fraction of a second whose digits are `digits`, as
/// mkvmerge reads them: cut or filled with zeros to nine digits
fn nanos_of_fraction(digits: &[u8]) -> Option<i64> {
    let cut = &digits[..digits.len().min(FRACTION_DIGITS)];
    let filled = number_of(cut)?;

    filled.checked_mul(10i64.pow((FRACTION_DIGITS - cut.len()) as u32))
}
