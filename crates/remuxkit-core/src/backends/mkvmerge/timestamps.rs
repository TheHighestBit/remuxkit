use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

/// Writes `times` as a timestamps file of mkvmerge's format v2: a
/// millisecond value per frame, the earliest first. `times` are in
/// nanoseconds, the earliest first. They are written on frame grids of
/// `frame_duration`
pub(crate) fn write_timestamps(
    path: &Path,
    times: &[u64],
    frame_duration: Option<u64>,
) -> io::Result<()> {
    let frame_duration = frame_duration.filter(|duration| *duration > 0);
    let on_grids = frame_duration.map(|duration| on_frame_grids(times, duration));
    let mut out = BufWriter::new(File::create(path)?);
    writeln!(out, "# timestamp format v2")?;
    for time in on_grids.as_deref().unwrap_or(times) {
        writeln!(out, "{}", millis_text(*time))?;
    }

    out.flush()?;

    Ok(())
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
    let millisecond = nearest_millis(time) * 1_000_000;
    let apart = millisecond as i64 - point as i64;

    (apart - 500_000, apart + 499_999)
}

/// `time` nanoseconds as milliseconds, rounded to the nearest. ffmpeg
/// rounds a time to the nearest millisecond when it writes Matroska
pub(crate) fn nearest_millis(time: u64) -> u64 {
    (time + 500_000) / 1_000_000
}

/// `time` nanoseconds in whole units of `unit` nanoseconds, rounded to the
/// nearest. A half goes away from 0, as ffmpeg rounds a time below 0 too
/// (`av_rescale_rnd`). `unit` is above 0
pub(crate) fn nearest_signed(time: i64, unit: i64) -> i64 {
    let unit = unit.max(1).unsigned_abs();
    let whole = (time.unsigned_abs() + unit / 2) / unit;
    let whole = i64::try_from(whole).unwrap_or(i64::MAX);

    if time < 0 { -whole } else { whole }
}

/// `time` nanoseconds as milliseconds, rounded to the nearest. A half goes
/// away from 0
pub(crate) fn nearest_signed_millis(time: i64) -> i64 {
    nearest_signed(time, 1_000_000)
}

/// `time` nanoseconds in milliseconds: `41.708333`, and `42` for a whole
/// millisecond
fn millis_text(time: u64) -> String {
    let (whole, fraction) = (time / 1_000_000, time % 1_000_000);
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
        write_timestamps(&file, &times[..2], Some(frame)).unwrap();
        let written = fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines[0], "# timestamp format v2");
        let values = [lines[1], lines[2]].map(|line| line.parse::<f64>().unwrap());
        assert!(
            (values[1] - values[0] - 41.708333).abs() < 1e-9,
            "{values:?}"
        );
        write_timestamps(&file, &variable, Some(frame)).unwrap();
        let written = fs::read_to_string(&file).unwrap();
        assert_eq!(written, "# timestamp format v2\n0\n40\n100\n133\n");
        write_timestamps(&file, &variable, Some(0)).unwrap();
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
    fn a_timestamp_reads_as_milliseconds() {
        assert_eq!(nearest_millis(41_708_333), 42);
        assert_eq!(nearest_millis(83_400_000), 83);
        assert_eq!(
            nearest_millis(41_500_000),
            42,
            "a half rounds up, as ffmpeg's does"
        );
        assert_eq!(nearest_signed_millis(41_500_000), 42);
        assert_eq!(nearest_signed_millis(-41_500_000), -42);
        assert_eq!(nearest_signed_millis(-41_499_999), -41);
        assert_eq!(nearest_signed(21_333_500, 1_000), 21_334);
        assert_eq!(nearest_signed(-83_416_500, 1_000), -83_417);
        assert_eq!(nearest_signed(-83_416_499, 1_000), -83_416);
        assert_eq!(millis_text(42_000_000), "42");
        assert_eq!(millis_text(41_708_333), "41.708333");
        assert_eq!(millis_text(83_400_000), "83.4");
        assert_eq!(millis_text(0), "0");
    }
}
