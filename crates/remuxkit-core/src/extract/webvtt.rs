use std::io::{self, Write};
use std::sync::LazyLock;

use regex_lite::{Captures, Regex};

use super::DecodedFrame;
use super::text::{
    BOM, Clock, chomp, normalize_line_ends, split_at_most, strip, without_leading_marks,
};

/// A timestamp inside a cue's text. Matroska stores it from the cue's
/// start
static EMBEDDED_TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<(?:(\d+):)?(\d{2}):(\d{2})\.(\d{3})>").expect("a valid pattern")
});

/// Writes WebVTT. The CodecPrivate is the file's header. Each cue takes
/// its comment blocks, its identifier and its settings from its
/// BlockAdditional. Lines end in LF on every platform. Up to 2 byte order
/// marks are dropped from the start of the header and of an addition, and
/// up to 3 from a cue's text
pub(super) struct WebVttWriter<W> {
    pub(super) out: W,
}

impl<W: Write> WebVttWriter<W> {
    pub(super) fn new(mut out: W, codec_private: &[u8]) -> io::Result<WebVttWriter<W>> {
        let header = String::from_utf8_lossy(codec_private);
        let header = normalize_line_ends(without_leading_marks(&header, 2));
        out.write_all(&BOM)?;
        out.write_all(chomp(&header).as_bytes())?;
        out.write_all(b"\n")?;

        Ok(WebVttWriter { out })
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        let [settings, identifier, blocks] = frame.additions.map(cue_extras).unwrap_or_default();
        let content = String::from_utf8_lossy(frame.data);
        let content = normalize_line_ends(without_leading_marks(&content, 3));
        let content = absolute_timestamps(chomp(&content), frame.timestamp);
        let end = i128::from(frame.timestamp) + i128::from(frame.duration);
        let cue = format!(
            "\n{blocks}{identifier}{} --> {}{settings}\n{content}\n",
            time(frame.timestamp.into()),
            time(end),
        );

        self.out.write_all(cue.as_bytes())
    }
}

/// The settings, the identifier and the comment blocks of a cue's
/// BlockAdditional, each as the cue writes it. One that is missing is
/// empty
fn cue_extras(addition: &[u8]) -> [String; 3] {
    let addition = String::from_utf8_lossy(addition);
    let addition = normalize_line_ends(without_leading_marks(&addition, 2));
    let lines = split_at_most(chomp(&addition).as_bytes(), b'\n', 3);
    let line = |index: usize, write: fn(&str) -> String| {
        (lines.get(index))
            .filter(|line| !line.is_empty())
            .map_or_else(String::new, |line| write(&String::from_utf8_lossy(line)))
    };

    [
        line(0, |line| format!(" {}", stripped(line))),
        line(1, |line| format!("{}\n", stripped(line))),
        line(2, |line| {
            format!("{}\n\n", chomp(without_leading_marks(line, 1)))
        }),
    ]
}

fn stripped(line: &str) -> String {
    String::from_utf8_lossy(strip(line.as_bytes())).into_owned()
}

/// `content` with each embedded timestamp moved by `offset` nanoseconds.
/// One of more than 59 minutes or seconds, or of more hours than a time
/// holds, is left as it is
fn absolute_timestamps(content: &str, offset: i64) -> String {
    let moved = |captures: &Captures| {
        let field = |index| {
            captures
                .get(index)
                .map_or(Some(0), |m| m.as_str().parse().ok())
        };
        let parts = [field(1), field(2), field(3), field(4)];
        let nanos = match parts {
            [Some(hours), Some(minutes), Some(seconds), Some(millis)]
                if minutes <= 59 && seconds <= 59 =>
            {
                nanos_of(hours, minutes, seconds, millis)
            }
            _ => None,
        };

        match nanos.and_then(|nanos| nanos.checked_add(offset.into())) {
            Some(nanos) => format!("<{}>", time(nanos)),
            None => captures[0].to_owned(),
        }
    };

    EMBEDDED_TIMESTAMP.replace_all(content, moved).into_owned()
}

/// The nanoseconds of a time of `hours`, `minutes`, `seconds` and
/// `millis`. `None` past what an i128 holds
fn nanos_of(hours: i128, minutes: i128, seconds: i128, millis: i128) -> Option<i128> {
    let seconds = hours
        .checked_mul(3600)?
        .checked_add(minutes * 60 + seconds)?;

    seconds
        .checked_mul(1_000_000_000)?
        .checked_add(millis * 1_000_000)
}

/// `nanos` as HH:MM:SS.mmm, rounded to the millisecond. The hours take as
/// many digits as they need
fn time(nanos: i128) -> String {
    let sign = if nanos < 0 { "-" } else { "" };
    let Clock {
        hours,
        minutes,
        seconds,
        millis,
    } = Clock::of_millis((nanos.unsigned_abs().saturating_add(500_000) / 1_000_000) as i128);

    format!("{sign}{hours:02}:{minutes:02}:{seconds:02}.{millis:03}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_embedded_timestamp_moves_by_the_cue_s_start() {
        let moved = absolute_timestamps("a<00:01.500>b<01:00:00.000>", 2_000_000_000);
        assert_eq!(moved, "a<00:00:03.500>b<01:00:02.000>");
    }

    #[test]
    fn an_embedded_timestamp_out_of_range_is_left_as_it_is() {
        let hours = "9".repeat(39);
        for content in [
            "<00:60.000>".to_owned(),
            "<00:00:60.000>".to_owned(),
            format!("<{hours}:00:00.000>"),
            format!("<{}:00:00.000>", "1".repeat(27)),
        ] {
            assert_eq!(absolute_timestamps(&content, 1_000_000), content);
        }
    }
}
