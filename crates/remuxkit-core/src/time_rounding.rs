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

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
