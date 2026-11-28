use std::io::{self, Write};

use super::DecodedFrame;
use super::text::{BOM, Clock, find, split_at_most, strip, strip_end, write_lines};

/// The byte order marks a CodecPrivate may start with: UTF-8, UTF-32 and
/// UTF-16, little-endian before big-endian
const BYTE_ORDER_MARKS: [&[u8]; 5] = [
    &BOM,
    &[0xFF, 0xFE, 0x00, 0x00],
    &[0xFF, 0xFE],
    &[0x00, 0x00, 0xFE, 0xFF],
    &[0xFE, 0xFF],
];

const EVENTS: &[u8] = b"[Events]";

const FORMAT: &[u8] = b"Format:";

/// The Events' fields when the CodecPrivate names none
const SSA_FORMAT: &str = "Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
const ASS_FORMAT: &str = "Layer, Start, End, Style, Actor, MarginL, MarginR, MarginV, Effect, Text";

/// A field of the Events' Format line
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Marked,
    Start,
    End,
    /// A field a frame holds as it is
    Other,
}

/// What the file takes from an SSA or ASS track's CodecPrivate
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SsaHeader {
    /// The script up to its Events' Format line, which names Text
    script: Vec<u8>,
    format: Vec<Field>,
    /// The sections after the Events, from the LF before the first
    after_events: Vec<u8>,
}

impl SsaHeader {
    /// The header of a track of `codec_id` whose decoded CodecPrivate is
    /// `codec_private`
    pub(super) fn parse(codec_id: &str, codec_private: &[u8]) -> SsaHeader {
        let mut script = with_events(codec_id, codec_private);
        let format = format_with_text(&mut script);
        let after_events = take_after_events(&mut script);

        SsaHeader {
            script,
            format,
            after_events,
        }
    }

    /// The fields a frame holds: its ReadOrder, then every field of the
    /// Format line but the start and the end
    fn frame_fields(&self) -> usize {
        let timed = |field: &&Field| matches!(field, Field::Start | Field::End);
        1 + self.format.iter().filter(|field| !timed(field)).count()
    }
}

/// `codec_private` without a byte order mark, with an Events section and
/// a Format line in it, and one LF at its end. Without them, a codec of
/// `S_TEXT/SSA` takes SSA's fields, and the others ASS's
fn with_events(codec_id: &str, codec_private: &[u8]) -> Vec<u8> {
    let without_mark = (BYTE_ORDER_MARKS.iter()).find_map(|mark| codec_private.strip_prefix(*mark));
    let mut script = without_mark.unwrap_or(codec_private).to_vec();
    let events = find(&script, EVENTS, 0);
    if events.is_none_or(|at| find(&script, FORMAT, at).is_none()) {
        let format = match codec_id {
            "S_TEXT/SSA" => SSA_FORMAT,
            _ => ASS_FORMAT,
        };
        script.extend(format!("\n[Events]\nFormat: {format}\n").as_bytes());
    }

    script.truncate(strip_end(&script).len());
    script.push(b'\n');

    script
}

/// The fields of the Events' Format line of `script`. A line without Text
/// gets ", Text" at its end
fn format_with_text(script: &mut Vec<u8>) -> Vec<Field> {
    let events = find(script, EVENTS, 0).unwrap_or(0);
    let at = find(script, FORMAT, events).unwrap_or(0) + FORMAT.len();
    let mut line_end = find(script, b"\n", at).unwrap_or(script.len());
    let mut fields = script[at..line_end].to_ascii_lowercase();
    if find(&fields, b"text", 0).is_none() {
        if fields.last() == Some(&b'\r') {
            fields.pop();
            line_end -= 1;
        }

        fields.extend(b",text");
        script.splice(line_end..line_end, *b", Text");
    }

    (split_at_most(&fields, b',', usize::MAX).into_iter())
        .map(|field| match strip(field) {
            b"marked" => Field::Marked,
            b"start" => Field::Start,
            b"end" => Field::End,
            _ => Field::Other,
        })
        .collect()
}

/// Takes the sections after the Events off `script`, from the LF before
/// the first. `script` keeps that LF
fn take_after_events(script: &mut Vec<u8>) -> Vec<u8> {
    let events = find(script, EVENTS, 0).unwrap_or(0);
    match find(script, b"\n[", events) {
        Some(at) => [b"\n".as_slice(), &script.split_off(at + 1)].concat(),
        None => Vec::new(),
    }
}

/// Writes SSA and ASS. Each frame becomes a Dialogue line in the order of
/// the Format line. The lines go out at the end, sorted by their
/// ReadOrder. A frame whose ReadOrder is no number is left out
pub(super) struct SsaWriter<W> {
    out: W,
    header: SsaHeader,
    /// Each line and its ReadOrder
    lines: Vec<(i32, Vec<u8>)>,
    /// The frames left out
    pub(super) unordered: u64,
}

impl<W: Write> SsaWriter<W> {
    pub(super) fn new(mut out: W, header: SsaHeader) -> io::Result<SsaWriter<W>> {
        out.write_all(&BOM)?;
        write_lines(&mut out, &header.script)?;

        Ok(SsaWriter {
            out,
            header,
            lines: Vec::new(),
            unordered: 0,
        })
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        let count = self.header.frame_fields();
        let mut fields = split_at_most(frame.data, b',', count);
        fields.resize(count, b"");
        let read_order = std::str::from_utf8(fields[0])
            .ok()
            .and_then(|n| n.parse().ok());
        let Some(read_order) = read_order else {
            self.unordered += 1;
            return Ok(());
        };

        let start = frame.timestamp / 1_000_000;
        let end = start.saturating_add((frame.duration / 1_000_000) as i64);
        let mut line = b"Dialogue: ".to_vec();
        let mut next = fields[1..].iter();
        for (index, field) in self.header.format.iter().enumerate() {
            if index > 0 {
                line.push(b',');
            }

            match field {
                Field::Marked => {
                    let marked = next.next().filter(|marked| !marked.is_empty());
                    line.extend(b"Marked=");
                    line.extend(marked.copied().unwrap_or(b"0"));
                }
                Field::Start => line.extend(time(start).as_bytes()),
                Field::End => line.extend(time(end).as_bytes()),
                Field::Other => line.extend(next.next().copied().unwrap_or_default()),
            }
        }

        line.push(b'\n');
        self.lines.push((read_order, line));

        Ok(())
    }

    /// Writes the lines and the sections after the Events. Returns the
    /// output
    pub(super) fn finish(mut self) -> io::Result<W> {
        self.lines.sort_by_key(|(read_order, _)| *read_order);
        for (_, line) in &self.lines {
            write_lines(&mut self.out, line)?;
        }

        write_lines(&mut self.out, &self.header.after_events)?;

        Ok(self.out)
    }
}

/// `millis` as H:MM:SS.cc, the hundredths cut off
fn time(millis: i64) -> String {
    let Clock {
        hours,
        minutes,
        seconds,
        millis,
    } = Clock::of_millis(millis.into());

    format!("{hours}:{minutes:02}:{seconds:02}.{:02}", millis / 10)
}
