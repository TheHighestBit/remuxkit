use std::io::{self, Write};

use super::DecodedFrame;
use super::text::{BOM, Clock, without_leading_marks, write_lines};

/// A cue waiting for its end
struct Cue {
    /// Nanoseconds
    start: i64,
    /// Nanoseconds
    duration: u64,
    text: String,
}

/// Writes text cues as SRT, numbered from 1. A cue without a duration
/// ends where the next one starts. The last one ends where it starts.
/// Cues without text are left out
pub(super) struct SrtWriter<W> {
    out: W,
    pending: Option<Cue>,
    written: u64,
}

impl<W: Write> SrtWriter<W> {
    pub(super) fn new(mut out: W) -> io::Result<SrtWriter<W>> {
        out.write_all(&BOM)?;

        Ok(SrtWriter {
            out,
            pending: None,
            written: 0,
        })
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        if let Some(mut cue) = self.pending.take() {
            cue.duration = frame.timestamp.abs_diff(cue.start);
            self.write(&cue)?;
        }

        // a byte order mark a cue starts with is no part of its text
        let text = String::from_utf8_lossy(frame.data);
        let text = without_leading_marks(&text, 1).replace('\r', "");
        if text.is_empty() {
            return Ok(());
        }

        let cue = Cue {
            start: frame.timestamp,
            duration: frame.duration,
            text,
        };
        match cue.duration {
            0 => self.pending = Some(cue),
            _ => self.write(&cue)?,
        }

        Ok(())
    }

    /// Writes the cue still waiting. Returns the output
    pub(super) fn finish(mut self) -> io::Result<W> {
        if let Some(cue) = self.pending.take() {
            self.write(&cue)?;
        }

        Ok(self.out)
    }

    fn write(&mut self, cue: &Cue) -> io::Result<()> {
        self.written += 1;
        let start = i128::from(cue.start / 1_000_000);
        let end = (i128::from(cue.start) + i128::from(cue.duration)) / 1_000_000;
        let entry = format!(
            "{}\n{} --> {}\n{}\n\n",
            self.written,
            time(start),
            time(end),
            cue.text
        );

        write_lines(&mut self.out, entry.as_bytes())
    }
}

/// `millis` as HH:MM:SS,mmm. The hours take as many digits as they need
fn time(millis: i128) -> String {
    let Clock {
        hours,
        minutes,
        seconds,
        millis,
    } = Clock::of_millis(millis);

    format!("{hours:02}:{minutes:02}:{seconds:02},{millis:03}")
}
