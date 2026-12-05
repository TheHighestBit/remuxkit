use std::ops::Range;

use super::text_for_ffmpeg::TextEdit;
use super::{IrregularLine, SubtitleText, WhyNothingIsWritten};

/// A cue's start and end, in nanoseconds
pub(super) type CueTimes = (i64, i64);

/// The nanoseconds of a millisecond
const NANOS_PER_MILLISECOND: i64 = 1_000_000;

/// The nanoseconds of a second
const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// The digits of a fraction of a second that mkvmerge reads. It reads the
/// fraction as nanoseconds
const FRACTION_DIGITS: usize = 9;

/// The earliest start, in nanoseconds, that ffmpeg's Matroska muxer writes
/// at its time: -32.768 s (`IrregularLine::CueStartsBefore0`)
const EARLIEST_START_WRITTEN: i64 = -32_768 * NANOS_PER_MILLISECOND;

/// The longest length of a cue that ffmpeg reads, in nanoseconds: a C
/// `int` of milliseconds (`IrregularLine::LengthPastAnInt`)
const LONGEST_LENGTH_READ: i64 = i32::MAX as i64 * NANOS_PER_MILLISECOND;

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

/// The first line of `text`, the text of a SubRip file, that ffmpeg reads
/// unlike mkvmerge, by the offset of its start in `text`, and what it is.
///
/// mkvmerge takes for a timing line the first line that is not blank after
/// a cue's number, and every other line for text. A cue's number is a line
/// of digits alone that starts the file or follows a blank line. mkvmerge
/// stops at a first line that is no number, and at a timing line it does
/// not read. ffmpeg takes for a timing line every line that scans as one
/// (`ffmpegs_timing_line`), and leaves out every line ahead of the first.
///
/// A number line that no timing line follows ends ffmpeg's cue before it
/// as text. mkvmerge leaves it out of the cue. So does a number line that
/// a line of blanks alone follows. ffmpeg passes over an empty line alone.
/// It adds a number with blanks after it to a cue before it that has no
/// line (`ffmpegs_cues`).
///
/// mkvmerge leaves out a cue that ends before it starts. ffmpeg keeps it
/// until the next cue [measured]
pub(super) fn irregular_subrip_line(text: &[u8]) -> Option<(usize, IrregularLine)> {
    let mut expected = Expected::FirstNumber;
    let mut cue_ahead = false;
    // whether ffmpeg reads a line after the timing line of the cue ahead
    let mut lines_in_the_cue = false;
    let mut number_at = 0;
    for (at, line) in mkvmerge_lines(text) {
        let kept = without_blanks_at_its_end(line);
        if kept.is_empty() {
            if expected == Expected::TimingLine && cue_ahead && !line.is_empty() {
                return Some((number_at, IrregularLine::NumberInTheCueBefore));
            }

            lines_in_the_cue |= !line.is_empty();
            if expected == Expected::Text {
                expected = Expected::TextOrNumber;
            }

            continue;
        }

        let number = kept.iter().all(u8::is_ascii_digit);
        let ffmpeg = ffmpegs_timing_line(line);
        let irregular = match expected {
            Expected::FirstNumber | Expected::TextOrNumber if number => {
                expected = Expected::TimingLine;
                number_at = at;
                let more_than_the_number =
                    after_a_number(line).is_some_and(|rest| !rest.is_empty());
                let into_the_cue = cue_ahead && !lines_in_the_cue && more_than_the_number;
                into_the_cue.then_some(IrregularLine::NumberInTheCueBefore)
            }
            Expected::FirstNumber if ffmpeg.is_some() => Some(IrregularLine::TimingLineOutOfPlace),
            Expected::FirstNumber => Some(IrregularLine::TextAheadOfTheFirstCue),
            Expected::TimingLine => {
                expected = Expected::Text;
                lines_in_the_cue = false;
                match ffmpeg {
                    Some(times) => irregular_cue(text, at, times, mkvmerges_timing_line(kept)),
                    None => Some(joined_or_left_out(cue_ahead)),
                }
            }
            Expected::Text | Expected::TextOrNumber => {
                lines_in_the_cue = true;
                ffmpeg.map(|_| IrregularLine::TimingLineOutOfPlace)
            }
        };
        if let Some(irregular) = irregular {
            return Some((at, irregular));
        }

        cue_ahead |= ffmpeg.is_some();
    }

    // the file ends with a cue's number
    (expected == Expected::TimingLine).then(|| (number_at, joined_or_left_out(cue_ahead)))
}

/// What comes of a cue whose timing line ffmpeg does not read. ffmpeg adds
/// its lines to the cue before it, and leaves them out where `cue_ahead`
/// says that no cue lies before it
fn joined_or_left_out(cue_ahead: bool) -> IrregularLine {
    match cue_ahead {
        true => IrregularLine::CueJoinedToTheOneBefore,
        false => IrregularLine::TextAheadOfTheFirstCue,
    }
}

/// What is irregular of the cue of the timing line at `at` in `text`, of
/// whose times ffmpeg reads `ffmpeg` and mkvmerge reads `mkvmerge`. `None`
/// for a cue that both read alike, and that starts at 0 or later and ends
/// at its start or later
fn irregular_cue(
    text: &[u8],
    at: usize,
    ffmpeg: CueTimes,
    mkvmerge: Option<CueTimes>,
) -> Option<IrregularLine> {
    let (start, end) = ffmpeg;
    if start < 0 {
        Some(IrregularLine::CueStartsBefore0)
    } else if end < start && a_later_cue_follows(text, at, start) {
        Some(IrregularLine::CueEndsBeforeItStarts)
    } else if end < start {
        Some(IrregularLine::LastCueEndsBeforeItStarts)
    } else if mkvmerge != Some(ffmpeg) {
        Some(IrregularLine::TimingLineAtOtherTimes)
    } else {
        None
    }
}

/// Whether the cue next after ffmpeg's cue of the timing line at `at` in
/// `text`, which starts at `start`, starts later. ffmpeg orders its cues by
/// their starts, and cues of one start by their places in the file. A cue
/// that ends before it starts lasts until the next cue starts
/// (`ff_subtitles_queue_finalize`, `libavformat/subtitles.c`)
fn a_later_cue_follows(text: &[u8], at: usize, start: i64) -> bool {
    let cues = mkvmerge_lines(text).filter_map(|(cue_at, line)| {
        let (cue_start, _) = ffmpegs_timing_line(line)?;
        Some((cue_start, cue_at))
    });
    let next = cues.filter(|cue| *cue > (start, at)).min();

    next.is_some_and(|(next_start, _)| next_start > start)
}

/// The edits of the copy of `text`, the text of a SubRip file, that ffmpeg
/// reads in place of the file, in the order of their places.
///
/// The copy leaves out a cue with a number past a C `int` in its times,
/// and a cue that starts more than 32.768 s before 0. It leaves out the
/// cue's lines from its number, where ffmpeg takes the line ahead of its
/// timing line for one, to the next cue's (`FfmpegsCue::from`). It cuts a
/// cue that lasts 2^31 ms or longer to 2^31 - 1 ms
pub(super) fn subrip_edits(text: &[u8]) -> Vec<TextEdit> {
    let cues: Vec<FfmpegsCue> = ffmpegs_cues(text).collect();
    let mut edits = Vec::new();
    for (place, cue) in cues.iter().enumerate() {
        let left_out = if cue.past_an_int {
            Some(IrregularLine::TimePastAnInt {
                of: SubtitleText::SubRip,
            })
        } else if cue.start < EARLIEST_START_WRITTEN {
            Some(IrregularLine::CueStartsBefore0)
        } else {
            None
        };
        if let Some(kind) = left_out {
            let to = cues.get(place + 1).map_or(text.len(), |next| next.from);
            edits.push(TextEdit::left_out(cue.from..to, cue.at, kind));
        } else if cue.end - cue.start > LONGEST_LENGTH_READ {
            let end = (cue.start + LONGEST_LENGTH_READ) / NANOS_PER_MILLISECOND;
            let (hours, minutes) = (end / 3_600_000, end / 60_000 % 60);
            let (seconds, millis) = (end / 1000 % 60, end % 1000);
            let written = format!(" {hours:02}:{minutes:02}:{seconds:02},{millis:03}");
            edits.push(TextEdit {
                place: cue.end_place.clone(),
                with: written.into_bytes(),
                at: cue.at,
                kind: IrregularLine::LengthPastAnInt {
                    of: SubtitleText::SubRip,
                },
            });
        }
    }

    edits
}

/// A cue as ffmpeg's reader of SubRip reads it
#[derive(Debug, Clone)]
struct FfmpegsCue {
    /// The offset of the cue's timing line
    at: usize,
    /// The offset of the cue's first line: its number, where ffmpeg takes
    /// the line ahead of the timing line for one, or its timing line
    from: usize,
    start: i64,
    end: i64,
    /// Whether a number of the cue's times lies past a C `int`
    past_an_int: bool,
    /// The place of the end time in the file, with the blanks ahead of it
    end_place: Range<usize>,
    /// Whether ffmpeg keeps the cue: a cue without text is no packet
    kept: bool,
    /// Whether the cue's text holds a byte that is no space or tab
    has_text: bool,
}

impl FfmpegsCue {
    /// Adds `line` to the cue's text
    fn add_text(&mut self, line: &[u8]) {
        self.kept = true;
        self.has_text |= line.iter().any(|byte| !matches!(byte, b' ' | b'\t'));
    }

    /// Why the muxer leaves the cue out, where it lasts `lasts` nanoseconds
    /// in ffmpeg's stream. `None` for a cue it writes
    fn left_out(&self, lasts: i64) -> Option<WhyNothingIsWritten> {
        if self.past_an_int {
            Some(WhyNothingIsWritten::EachTimeTooLarge)
        } else if self.start < 0 {
            Some(WhyNothingIsWritten::EachStartsBefore0)
        } else if !self.has_text {
            Some(WhyNothingIsWritten::EachHoldsNoText)
        } else if lasts <= 0 {
            Some(WhyNothingIsWritten::EachLastsNoTime)
        } else {
            None
        }
    }
}

/// Why the muxer would write no cue of `text`, the text of a SubRip file,
/// with the offset of the line it names. `None` for a file of which a cue
/// is written.
///
/// The muxer writes each cue of ffmpeg's stream that starts at 0 or later,
/// lasts some time and holds text that is no spaces or tabs
/// (`subrip_cue_as_mkvmerge_writes_it`). A cue that ends before it starts
/// lasts until the next cue in ffmpeg's order starts, or no time where
/// none follows (`ff_subtitles_queue_finalize`, `libavformat/subtitles.c`).
///
/// The copy that ffmpeg reads leaves out some cues (`subrip_edits`). Such
/// a cue is no next cue of another.
///
/// The line named is the first timing line that ffmpeg reads. Where ffmpeg
/// reads none, it is the first that mkvmerge reads, or the file's first
/// line
pub(super) fn subrip_nothing_written(text: &[u8]) -> Option<(usize, WhyNothingIsWritten)> {
    let mut cues = Vec::new();
    for mut cue in ffmpegs_cues(text) {
        // most files have their first cue written
        if cue.kept && cue.left_out(cue.end - cue.start).is_none() {
            return None;
        }

        cue.kept &= !cue.past_an_int && cue.start >= EARLIEST_START_WRITTEN;
        cues.push(cue);
    }

    let Some(first) = cues.first().map(|cue| cue.at) else {
        let mut timing_lines = mkvmerge_lines(text).filter(|(_, line)| {
            let kept = without_blanks_at_its_end(line);
            mkvmerges_timing_line(kept).is_some()
        });
        return match timing_lines.next() {
            Some((at, _)) => Some((at, WhyNothingIsWritten::NoneReadByFfmpeg)),
            None => Some((0, WhyNothingIsWritten::NoneInTheFile)),
        };
    };

    let mut kept: Vec<&FfmpegsCue> = cues.iter().filter(|cue| cue.kept).collect();
    kept.sort_by_key(|cue| (cue.start, cue.at));
    let unkept = cues.iter().filter(|cue| !cue.kept);
    let mut reasons: Vec<WhyNothingIsWritten> = unkept.filter_map(|cue| cue.left_out(0)).collect();
    for (place, cue) in kept.iter().enumerate() {
        let mut lasts = cue.end - cue.start;
        if let Some(next) = kept.get(place + 1).filter(|_| lasts < 0) {
            lasts = next.start - cue.start;
        }

        // a cue that the muxer does not leave out is written
        reasons.push(cue.left_out(lasts)?);
    }

    let one_reason = reasons.windows(2).all(|pair| pair[0] == pair[1]);
    let reason = match (one_reason, reasons.first()) {
        (true, Some(reason)) => *reason,
        _ => WhyNothingIsWritten::EachLeftOut,
    };

    Some((first, reason))
}

/// The cues of `text`, the text of a SubRip file, as ffmpeg's reader of
/// SubRip reads them, in the file's order (`srt_read_header`,
/// `libavformat/srtdec.c`).
///
/// ffmpeg ends a line at a CR or an LF, and passes over an empty line. Each
/// line that it takes for a timing line starts a cue, and the lines after
/// it are the cue's text. It leaves out every line ahead of the first.
///
/// A line that starts with a number of 0 or more is held back. It goes into
/// the text where another line follows it. Ahead of a timing line it is the
/// next cue's number: it goes into the text only where the text is empty
/// and the line holds more than the number. At the file's end it goes into
/// the text. ffmpeg keeps no cue of an empty text.
///
/// A line with a number past a C `int` in its times starts a cue too
fn ffmpegs_cues(text: &[u8]) -> impl Iterator<Item = FfmpegsCue> + '_ {
    let mut lines = ffmpegs_lines(text);
    let mut open: Option<FfmpegsCue> = None;
    let mut held: Option<(usize, &[u8])> = None;

    std::iter::from_fn(move || {
        loop {
            let Some((at, line)) = lines.next() else {
                let mut cue = open.take()?;
                if let Some((_, held)) = held.take() {
                    cue.add_text(held);
                }

                return Some(cue);
            };
            if let Some(scanned) = ffmpegs_scan_of_a_timing_line(line) {
                let number_alone = |line: &[u8]| after_a_number(line).is_some_and(<[u8]>::is_empty);
                let goes_into_the_text = |(_, line): &(usize, &[u8])| {
                    open.as_ref()
                        .is_some_and(|cue| !cue.kept && !number_alone(line))
                };
                let held = held.take();
                let into_the_text = held.filter(goes_into_the_text);
                let next = FfmpegsCue {
                    at,
                    from: held
                        .filter(|_| into_the_text.is_none())
                        .map_or(at, |(from, _)| from),
                    start: scanned.times.0,
                    end: scanned.times.1,
                    past_an_int: scanned.past_an_int,
                    end_place: at + scanned.end_place.start..at + scanned.end_place.end,
                    kept: false,
                    has_text: false,
                };
                let Some(mut cue) = open.replace(next) else {
                    continue;
                };
                if let Some((_, held)) = into_the_text {
                    cue.add_text(held);
                }

                return Some(cue);
            }

            let Some(cue) = open.as_mut() else {
                // the first cue's number, where it lies right ahead of it
                held = after_a_number(line).map(|_| (at, line));
                continue;
            };
            if let Some((_, held)) = held.take() {
                cue.add_text(held);
            }

            match after_a_number(line) {
                Some(_) => held = Some((at, line)),
                None => cue.add_text(line),
            }
        }
    })
}

/// The rest of `line` after a number of 0 or more that it starts with, as
/// C's `strtol` reads one: blanks, a sign or none, and digits. `None` for a
/// line that starts with no such number
fn after_a_number(line: &[u8]) -> Option<&[u8]> {
    let mut scan = Scan::of(line);
    scan.blanks();
    let negative = scan.one_of(b"-").is_some();
    if !negative {
        let _ = scan.one_of(b"+");
    }

    let digits = scan.digits()?;
    let zero = digits.iter().all(|digit| *digit == b'0');

    (!negative || zero).then_some(scan.rest)
}

/// The lines of `text` as ffmpeg's reader of SubRip reads them, each by
/// the offset of its start: a CR or an LF ends a line, and an empty line
/// is passed over (`ff_subtitles_read_line`, `libavformat/subtitles.c`)
fn ffmpegs_lines(text: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    let mut at = 0;
    let lines = text
        .split(|byte| matches!(byte, b'\r' | b'\n'))
        .map(move |line| {
            let line_at = at;
            at += line.len() + 1;
            (line_at, line)
        });

    lines.filter(|(_, line)| !line.is_empty())
}

/// The lines of `text` as mkvmerge's reader of text cuts them
/// (`mm_text_io_c::getline`), each by the offset of its start.
///
/// An LF ends a line. A CR that no LF follows ends a line, and so does a CR
/// LF. mkvmerge reads a run of CRs by the file's first run of CRs and LFs.
/// Where that run holds an LF, a run of CRs ends one line. Where it holds
/// none, each CR ends a line
fn mkvmerge_lines(text: &[u8]) -> impl Iterator<Item = (usize, &[u8])> {
    let lf_in_first_run = lf_in_the_first_line_end(text);
    let mut start = 0;

    std::iter::from_fn(move || {
        if start >= text.len() {
            return None;
        }

        let mut at = start;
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

            let line = (start, &text[start..end]);
            start = at;
            return Some(line);
        }

        let line = (start, &text[start..]);
        start = text.len();
        Some(line)
    })
}

/// Whether the first run of CRs and LFs of `text` holds an LF. mkvmerge
/// reads the text's runs of CRs by it (`mkvmerge_lines`)
pub(super) fn lf_in_the_first_line_end(text: &[u8]) -> bool {
    let line_end = |byte: &u8| matches!(byte, b'\r' | b'\n');
    let first_run = text.iter().skip_while(|byte| !line_end(byte));

    first_run
        .take_while(|byte| line_end(byte))
        .any(|byte| *byte == b'\n')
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
/// digits. The line may go on after the end time.
///
/// A line with a number past a C `int` is `None` too. The copy that ffmpeg
/// reads leaves out its cue (`subrip_edits`)
pub(super) fn ffmpegs_timing_line(line: &[u8]) -> Option<CueTimes> {
    let scanned = ffmpegs_scan_of_a_timing_line(line)?;

    (!scanned.past_an_int).then_some(scanned.times)
}

/// A timing line as ffmpeg scans it (`ffmpegs_timing_line`)
struct ScannedTimingLine {
    times: CueTimes,
    /// Whether a number of the times lies past a C `int`. Such a number
    /// reads as 0 here
    past_an_int: bool,
    /// The place of the end time in the line, with the blanks ahead of it
    end_place: Range<usize>,
}

fn ffmpegs_scan_of_a_timing_line(line: &[u8]) -> Option<ScannedTimingLine> {
    let mut scan = Scan::of(line);
    let start = scan.ffmpegs_time()?;
    scan.blanks();
    scan.literal(b"-->")?;
    let end_from = line.len() - scan.rest.len();
    let end = scan.ffmpegs_time()?;

    Some(ScannedTimingLine {
        times: (start, end),
        past_an_int: scan.past_an_int,
        end_place: end_from..line.len() - scan.rest.len(),
    })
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
    let mut scan = Scan::of(line);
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
pub(super) struct Scan<'l> {
    rest: &'l [u8],
    /// Whether a number that C's `%d` scanned lies past an `int`
    pub(super) past_an_int: bool,
}

impl<'l> Scan<'l> {
    pub(super) fn of(line: &'l [u8]) -> Scan<'l> {
        Scan {
            rest: line,
            past_an_int: false,
        }
    }

    /// Passes over the bytes `passed` takes. Returns how many it passed over
    pub(super) fn skipped(&mut self, passed: impl Fn(u8) -> bool) -> usize {
        let count = self.rest.iter().take_while(|byte| passed(**byte)).count();
        self.rest = &self.rest[count..];

        count
    }

    pub(super) fn blanks(&mut self) {
        self.skipped(is_blank);
    }

    /// How many bytes of the line are left to scan
    pub(super) fn left(&self) -> usize {
        self.rest.len()
    }

    pub(super) fn literal(&mut self, expected: &[u8]) -> Option<()> {
        self.rest = self.rest.strip_prefix(expected)?;

        Some(())
    }

    fn one_of(&mut self, expected: &[u8]) -> Option<()> {
        let (first, rest) = self.rest.split_first()?;
        if !expected.contains(first) {
            return None;
        }

        self.rest = rest;

        Some(())
    }

    fn any_byte(&mut self) -> Option<()> {
        let (_, rest) = self.rest.split_first()?;
        self.rest = rest;

        Some(())
    }

    fn digits(&mut self) -> Option<&'l [u8]> {
        let line = self.rest;
        let count = self.skipped(|byte| byte.is_ascii_digit());

        (count > 0).then(|| &line[..count])
    }

    /// The number C's `%d` scans: blanks, a sign, and digits. A number past
    /// an `int` reads as 0, and the scan marks it (`past_an_int`)
    fn ffmpegs_number(&mut self) -> Option<i64> {
        self.blanks();
        let negative = self.one_of(b"-").is_some();
        if !negative {
            let _ = self.one_of(b"+");
        }

        let number = number_of(self.digits()?).and_then(|number| i32::try_from(number).ok());
        self.past_an_int |= number.is_none();
        let number = i64::from(number.unwrap_or(0));

        Some(if negative { -number } else { number })
    }

    /// A time as ffmpeg's reader of SubRip scans it, in nanoseconds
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

    /// A time as ffmpeg's reader of scripts scans it, `%d:%d:%d%*c%d`, in
    /// centiseconds. Any one byte may lie ahead of the centiseconds
    /// (`read_dialogue`, `libavformat/assdec.c`)
    pub(super) fn ffmpegs_script_time(&mut self) -> Option<i64> {
        let hours = self.ffmpegs_number()?;
        self.literal(b":")?;
        let minutes = self.ffmpegs_number()?;
        self.literal(b":")?;
        let seconds = self.ffmpegs_number()?;
        self.any_byte()?;
        let centis = self.ffmpegs_number()?;

        Some((hours * 3600 + minutes * 60 + seconds) * 100 + centis)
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
        let ahead_of_the_fraction = self.rest;
        let fraction = self.one_of(b",.:").and_then(|()| self.mkvmerges_value());
        match fraction {
            Some((minus, digits)) => {
                negative ^= minus;
                nanos = nanos_of_fraction(digits)?;
            }
            None => self.rest = ahead_of_the_fraction,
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
