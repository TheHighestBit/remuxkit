use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// When the Segment's blocks start and end, as mkvmerge counts them for the
/// Duration
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct BlockSpan {
    /// The earliest block time
    start: Option<Duration>,
    /// The latest block time plus its duration
    end: Duration,
}

impl BlockSpan {
    /// A block at `time`, lasting `lasts`. A block of unknown duration
    /// lasts zero
    pub(super) fn add(&mut self, time: Duration, lasts: Duration) {
        let Some(end) = time.checked_add(lasts) else {
            return;
        };

        self.start = Some(self.start.map_or(time, |start| start.min(time)));
        self.end = self.end.max(end);
    }

    /// Holds the Segment to last until `end` at the least, once a block is
    /// added
    pub(super) fn reach(&mut self, end: Duration) {
        if self.start.is_some() {
            self.end = self.end.max(end);
        }
    }

    /// From the earliest block's time to the latest block's end. `None`
    /// before a block is added
    pub(super) fn lasts(&self) -> Option<Duration> {
        Some(self.end.saturating_sub(self.start?))
    }

    /// From the earliest block's time to the latest block's end, in ticks
    /// of `timestamp_scale` nanoseconds, rounded. `None` before a block is
    /// added
    pub(super) fn ticks(&self, timestamp_scale: u64) -> Option<f64> {
        let lasts = self.end.saturating_sub(self.start?);

        Some((lasts.as_nanos() as f64 / timestamp_scale.max(1) as f64).round())
    }
}

/// `date` as DateUTC holds it: nanoseconds from 2001-01-01, Matroska's
/// epoch
pub(super) fn date_utc(date: SystemTime) -> i64 {
    let epoch = UNIX_EPOCH + Duration::from_secs(978_307_200);
    match date.duration_since(epoch) {
        Ok(since) => since.as_nanos() as i64,
        Err(before) => -(before.duration().as_nanos() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_without_a_duration_ends_at_its_own_time() {
        let mut span = BlockSpan::default();
        assert_eq!(span.ticks(1_000_000), None);

        span.add(Duration::from_millis(500), Duration::ZERO);
        span.add(Duration::from_millis(5900), Duration::ZERO);
        span.add(Duration::from_millis(1000), Duration::from_millis(2000));
        assert_eq!(span.ticks(1_000_000), Some(5400.0));

        // a duration past the end of time is left out
        span.add(Duration::from_millis(6000), Duration::MAX);
        assert_eq!(span.ticks(1_000_000), Some(5400.0));
    }
}
