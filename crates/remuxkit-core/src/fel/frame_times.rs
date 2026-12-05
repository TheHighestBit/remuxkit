use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use crate::backends::mkvmerge::nearest_millis;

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
/// frame, the earliest first. `times` are in nanoseconds, the earliest
/// first. With `frame_duration` they are written on frame grids of it
/// (`on_frame_grids`). Without it they are written as they are
pub(crate) fn write_frame_times(
    path: &Path,
    times: &[u64],
    frame_duration: Option<u64>,
) -> io::Result<()> {
    let frame_duration = frame_duration.filter(|duration| *duration > 0);
    let on_grids = frame_duration.map(|duration| on_frame_grids(times, duration));
    let mut out = BufWriter::new(File::create(path)?);
    writeln!(out, "{HEADER}")?;
    for time in on_grids.as_deref().unwrap_or(times) {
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

/// `times` moved onto grids of `frame_duration` nanoseconds. Each new
/// time rounds to the millisecond its old time rounds to, so mkvmerge
/// writes each frame at the time it had. `times` are in nanoseconds, the
/// earliest first.
///
/// Frames in a row share one grid while each of them fits it. A frame
/// that fits no point of that grid starts a grid of its own: after a jump
/// in the times, and at each frame of a variable frame rate.
///
/// mkvmerge sets a track's DefaultDuration to the most common gap in its
/// timestamps file. Times in whole milliseconds give 42 ms for a frame of
/// 41.708 ms, which reads as 23.81 frames a second. On a grid every gap
/// is the frame's own duration
fn on_frame_grids(times: &[u64], frame_duration: u64) -> Vec<u64> {
    let mut on_grids = Vec::with_capacity(times.len());
    let mut run = GridRun::default();
    for &time in times {
        if !run.take(time, frame_duration) {
            run.write_into(&mut on_grids);
            run = GridRun::starting_at(time);
        }
    }

    run.write_into(&mut on_grids);

    on_grids
}

/// Frames in a row whose times lie on one grid
#[derive(Default)]
struct GridRun {
    /// A grid point per frame, counted from the first frame's own time
    points: Vec<u64>,
    /// The least the grid may move, in nanoseconds, with every point
    /// still in the millisecond of its frame
    earliest_shift: i64,
    /// The most the grid may move
    latest_shift: i64,
}

impl GridRun {
    fn starting_at(time: u64) -> GridRun {
        let (earliest_shift, latest_shift) = shifts_within_millisecond(time, time);

        GridRun {
            points: vec![time],
            earliest_shift,
            latest_shift,
        }
    }

    /// Adds the frame at `time` when it lies on the run's grid, and says
    /// whether it does
    fn take(&mut self, time: u64, frame_duration: u64) -> bool {
        let Some((&first, &last)) = self.points.first().zip(self.points.last()) else {
            return false;
        };

        let frames = (time.saturating_sub(first) + frame_duration / 2) / frame_duration;
        let point = first + frames * frame_duration;
        let (earliest, latest) = shifts_within_millisecond(time, point);
        let earliest = self.earliest_shift.max(earliest);
        let latest = self.latest_shift.min(latest);
        if point <= last || earliest > latest {
            return false;
        }

        self.points.push(point);
        (self.earliest_shift, self.latest_shift) = (earliest, latest);

        true
    }

    /// Writes the run's times. A frame alone has no gap to keep, so it is
    /// written at its own time. No time goes below 0
    fn write_into(&self, times: &mut Vec<u64>) {
        let (first, earliest) = match self.points[..] {
            [] => return,
            [alone] => {
                times.push(alone);
                return;
            }
            [first, ..] => (first, self.earliest_shift),
        };

        // a grid that can stay at or above 0 does, so its first gap is
        // the frame's too
        let above_zero = -(first.min(500_000) as i64);
        let earliest = match above_zero <= self.latest_shift {
            true => earliest.max(above_zero),
            false => earliest,
        };
        let shift = (earliest + self.latest_shift) / 2;
        times.extend(
            self.points
                .iter()
                .map(|point| point.saturating_add_signed(shift)),
        );
    }
}

/// How far the grid point `point` may move, in nanoseconds, and still
/// round to the millisecond that `time` rounds to: the least and the most
fn shifts_within_millisecond(time: u64, point: u64) -> (i64, i64) {
    let millisecond = nearest_millis(time) * NANOS_PER_MILLI;
    let apart = millisecond as i64 - point as i64;

    (apart - 500_000, apart + 499_999)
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
    use std::fs;

    use super::*;

    #[test]
    fn the_times_are_written_on_the_frame_grid_when_they_lie_on_one() {
        // 23.976 frames a second, from 83 ms on, as whole milliseconds
        let frame = 41_708_333;
        let times = [83, 125, 167, 209, 250, 292].map(|ms| ms * 1_000_000);
        let rounded =
            |grid: &[u64]| -> Vec<u64> { grid.iter().copied().map(nearest_millis).collect() };
        let grid = on_frame_grids(&times, frame);
        assert_eq!(rounded(&grid), times.map(nearest_millis));
        let gaps: Vec<u64> = grid.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(gaps, [frame; 5], "every gap is the frame's duration");

        // a frame left out keeps the grid, and so do finer times
        let with_a_gap = [0, 42, 125, 167].map(|ms| ms * 1_000_000);
        let grid = on_frame_grids(&with_a_gap, frame);
        assert_eq!(grid[2] - grid[1], 2 * frame);
        assert_eq!(rounded(&grid), [0, 42, 125, 167]);
        let finer = [0, 41_700_000, 83_400_000, 125_100_000];
        let grid = on_frame_grids(&finer, frame);
        assert_eq!(rounded(&grid), [0, 42, 83, 125]);

        // each frame of a variable frame rate is a grid of its own, at its
        // own time
        let variable = [0, 40, 100, 133].map(|ms| ms * 1_000_000);
        assert_eq!(on_frame_grids(&variable, frame), variable);
        assert!(on_frame_grids(&[], frame).is_empty());

        // the file holds the grid, or the times as they are
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("times.txt");
        write_frame_times(&file, &times[..2], Some(frame)).unwrap();
        let written = fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines[0], "# timestamp format v2");
        let values = [lines[1], lines[2]].map(|line| line.parse::<f64>().unwrap());
        assert!(
            (values[1] - values[0] - 41.708333).abs() < 1e-9,
            "{values:?}"
        );
        write_frame_times(&file, &variable, Some(frame)).unwrap();
        let written = fs::read_to_string(&file).unwrap();
        assert_eq!(written, "# timestamp format v2\n0\n40\n100\n133\n");
        write_frame_times(&file, &variable, Some(0)).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), written);
    }

    #[test]
    fn a_grid_may_start_before_the_first_time_and_a_jump_starts_a_new_grid() {
        let frame = 41_708_333;
        let rounded =
            |grid: &[u64]| -> Vec<u64> { grid.iter().copied().map(nearest_millis).collect() };
        let gaps =
            |grid: &[u64]| -> Vec<u64> { grid.windows(2).map(|pair| pair[1] - pair[0]).collect() };

        // these times fit a grid only when it starts 0.2 ms before 0: the
        // frames at 208 and 333 ms sit below their grid points
        let early = [0, 42, 83, 125, 167, 208, 250, 292, 333].map(|ms| ms * 1_000_000);
        let grid = on_frame_grids(&early, frame);
        assert_eq!(rounded(&grid), early.map(nearest_millis));
        assert_eq!(grid[0], 0, "no time goes below 0");
        assert_eq!(gaps(&grid)[1..], [frame; 7]);

        // a jump of 10 ms after the fourth frame: the frames after it lie on
        // a second grid, and one gap alone is not the frame's
        let jumped = [0, 42, 83, 125, 177, 219, 260, 302].map(|ms| ms * 1_000_000);
        let grid = on_frame_grids(&jumped, frame);
        assert_eq!(rounded(&grid), jumped.map(nearest_millis));
        let odd_gaps = gaps(&grid).into_iter().filter(|gap| *gap != frame);
        assert_eq!(odd_gaps.count(), 1);
    }

    #[test]
    fn a_time_is_written_in_milliseconds_to_the_nanosecond() {
        assert_eq!(millis_text(42_000_000), "42");
        assert_eq!(millis_text(41_708_333), "41.708333");
        assert_eq!(millis_text(83_400_000), "83.4");
        assert_eq!(millis_text(0), "0");
    }
}
