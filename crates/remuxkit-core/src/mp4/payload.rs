use std::ops::Range;

/// The face flag of a `styl` record that sets italics (3GPP TS 26.245)
const ITALIC: u8 = 2;

/// The bytes of a `styl` record: its first and last characters, a font, a
/// face, a size and a colour
const STYLE_RECORD_BYTES: usize = 12;

/// How a sample's bytes become a Matroska frame
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadChange {
    /// The frame is the sample's bytes
    Same,
    /// A `tx3g` sample becomes its text, as `timed_text_frame` writes it
    TimedText,
    /// Each value of `width` bytes is turned to little-endian
    ByteSwapped { width: usize },
    /// Each byte, a signed 8-bit sample, has its top bit flipped. It is
    /// then the unsigned sample of the same value that Matroska's 8-bit PCM
    /// holds
    SignFlipped,
}

/// The text of a `tx3g` sample as an `S_TEXT/UTF8` frame, written to
/// `out`. Returns false for a sample of no text, which makes no frame, as
/// mkvmerge drops it (`timed_text_to_text_utf8_converter.cpp:28-37`).
/// Returns false too for a text that `written_characters` leaves empty.
///
/// The sample is a 16-bit length, the text, then modifier boxes. A text
/// behind a UTF-16 byte-order mark becomes UTF-8. Characters a `styl`
/// record sets in italics go between `<i>` and `</i>`. A line of the
/// frame ends with CR LF, as mkvmerge's text packetizer ends it unless a
/// reader asks otherwise (`p_textsubs.h:28`, `p_textsubs.cpp:90`). A UTF-8
/// text that does not decode keeps its bytes and loses its styles
pub(crate) fn timed_text_frame(sample: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    let Some((length, rest)) = sample.split_first_chunk::<2>() else {
        return false;
    };
    let length = usize::from(u16::from_be_bytes(*length)).min(rest.len());
    let (text, modifiers) = rest.split_at(length);
    if text.is_empty() {
        return false;
    }

    let text = match text {
        [0xFE, 0xFF, utf16 @ ..] => utf16_text(utf16, u16::from_be_bytes),
        [0xFF, 0xFE, utf16 @ ..] => utf16_text(utf16, u16::from_le_bytes),
        utf8 => match std::str::from_utf8(utf8) {
            Ok(text) => text.to_owned(),
            Err(_) => {
                out.extend_from_slice(utf8);
                return true;
            }
        },
    };
    let characters: Vec<char> = text.chars().collect();
    let written = written_characters(&characters);
    if written.iter().all(Option::is_none) {
        return false;
    }

    let italics = italic_spans(modifiers);
    let mut italic = false;
    let mut span = 0;
    for (at, &character) in written.iter().enumerate() {
        let Some(character) = character else {
            continue;
        };

        while italics.get(span).is_some_and(|range| range.end <= at) {
            span += 1;
        }

        let inside = italics.get(span).is_some_and(|range| range.contains(&at));
        if inside != italic {
            out.extend_from_slice(if inside { b"<i>" } else { b"</i>" });
            italic = inside;
        }

        if character == '\n' {
            out.push(b'\r');
        }

        let mut bytes = [0; 4];
        out.extend_from_slice(character.encode_utf8(&mut bytes).as_bytes());
    }

    if italic {
        out.extend_from_slice(b"</i>");
    }

    true
}

/// What the frame writes of each of `characters`, as mkvmerge's text
/// packetizer writes it (`p_textsubs.cpp:89-105`). `None` for a character
/// it drops. Each line break is one LF here: a lone CR becomes one, and
/// the CR of a CR LF is dropped. The spaces and tabs at the edges of each
/// line are dropped. So are the line breaks the text ends with
fn written_characters(characters: &[char]) -> Vec<Option<char>> {
    let mut written: Vec<Option<char>> = (characters.iter().enumerate())
        .map(|(at, &character)| match character {
            '\r' if characters.get(at + 1) == Some(&'\n') => None,
            '\r' => Some('\n'),
            other => Some(other),
        })
        .collect();

    // a line's start, then its end
    let mut at_edge = true;
    for character in written.iter_mut() {
        drop_line_edge_blank(character, &mut at_edge);
    }

    at_edge = true;
    for character in written.iter_mut().rev() {
        drop_line_edge_blank(character, &mut at_edge);
    }

    // the blanks of the text's last lines are gone, so a run of line
    // breaks ends it
    for character in written.iter_mut().rev() {
        match character {
            Some('\n') | None => *character = None,
            Some(_) => break,
        }
    }

    written
}

/// Drops `character` when it is a space or a tab at a line's edge.
/// `at_edge` says whether only blanks lie between the character and the
/// edge. It is set for the next character of the walk
fn drop_line_edge_blank(character: &mut Option<char>, at_edge: &mut bool) {
    match character {
        Some('\n') => *at_edge = true,
        Some(' ' | '\t') if *at_edge => *character = None,
        Some(' ' | '\t') | None => {}
        Some(_) => *at_edge = false,
    }
}

/// The text of UTF-16 code units in `bytes`, each read by `unit`. A unit
/// that does not decode becomes U+FFFD
fn utf16_text(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| unit(*pair))
        .collect();

    String::from_utf16_lossy(&units)
}

/// The characters, from 0, that the `styl` records among `modifiers` set
/// in italics, as spans in order that neither overlap nor touch. A record
/// runs from its first character up to its last, which it leaves out
fn italic_spans(modifiers: &[u8]) -> Vec<Range<usize>> {
    let mut ranges = italic_records(modifiers);
    ranges.sort_unstable_by_key(|range| range.start);
    let mut spans: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match spans.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => spans.push(range),
        }
    }

    spans
}

/// The characters each `styl` record among `modifiers` sets in italics
fn italic_records(modifiers: &[u8]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut rest = modifiers;
    while let Some((size, after)) = rest.split_first_chunk::<4>() {
        let size = u32::from_be_bytes(*size) as usize;
        let Some(kind) = after.first_chunk::<4>() else {
            break;
        };
        let Some(body) = (rest.get(8..size)).filter(|_| size >= 8) else {
            break;
        };
        if kind == b"styl"
            && let Some((count, records)) = body.split_first_chunk::<2>()
        {
            let count = usize::from(u16::from_be_bytes(*count));
            let records = records.as_chunks::<STYLE_RECORD_BYTES>().0;
            for record in records.iter().take(count) {
                let first = usize::from(u16::from_be_bytes([record[0], record[1]]));
                let last = usize::from(u16::from_be_bytes([record[2], record[3]]));
                if record[6] & ITALIC != 0 && first < last {
                    ranges.push(first..last);
                }
            }
        }

        rest = &rest[size..];
    }

    ranges
}

/// Turns each value of `width` bytes in `sample` to the other byte order.
/// A part of a value at the end is left as it is
pub(crate) fn swap_bytes(sample: &mut [u8], width: usize) {
    for value in sample.chunks_exact_mut(width) {
        value.reverse();
    }
}

/// Turns each signed 8-bit sample of `sample` into the unsigned sample of
/// the same value: -128 becomes 0, and 0 becomes 128
pub(crate) fn flip_signs(sample: &mut [u8]) {
    for value in sample {
        *value ^= 0x80;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `tx3g` sample of `text`, then `boxes`
    fn sample(text: &[u8], boxes: &[u8]) -> Vec<u8> {
        let length = (text.len() as u16).to_be_bytes();
        [&length[..], text, boxes].concat()
    }

    /// A `styl` box of records, each its first and last character and its
    /// face flags
    fn styl(records: &[(u16, u16, u8)]) -> Vec<u8> {
        let mut body = (records.len() as u16).to_be_bytes().to_vec();
        for &(first, last, face) in records {
            body.extend(first.to_be_bytes());
            body.extend(last.to_be_bytes());
            // the font, the face, the size and the colour
            body.extend([0, 1, face, 18, 0xFF, 0xFF, 0xFF, 0xFF]);
        }

        crate::testing::mp4_box(b"styl", &body)
    }

    fn frame(sample: &[u8]) -> Option<String> {
        let mut out = Vec::new();
        timed_text_frame(sample, &mut out).then(|| String::from_utf8_lossy(&out).into_owned())
    }

    #[test]
    fn a_timed_text_sample_keeps_its_text_and_drops_its_boxes() {
        let hclr = crate::testing::mp4_box(b"hclr", &[0; 4]);
        assert_eq!(
            frame(&sample(b"One\nTwo", &hclr)).as_deref(),
            Some("One\r\nTwo")
        );
        // a length past the sample takes what is there
        assert_eq!(frame(&[0, 9, b'a', b'b']).as_deref(), Some("ab"));
    }

    #[test]
    fn a_timed_text_sample_of_no_text_makes_no_frame() {
        assert_eq!(frame(&[0, 0]), None);
        assert_eq!(frame(&sample(b"", &styl(&[(0, 3, ITALIC)]))), None);
        assert_eq!(frame(&[0]), None);
        assert_eq!(frame(&[]), None);
    }

    #[test]
    fn italic_characters_go_between_tags() {
        // characters, not bytes: "é" takes two bytes
        let text = "Je l'ai vu é";
        let italics = styl(&[(3, 6, ITALIC), (11, 12, ITALIC | 1), (0, 2, 1)]);
        let framed = frame(&sample(text.as_bytes(), &italics));
        assert_eq!(framed.as_deref(), Some("Je <i>l'a</i>i vu <i>é</i>"));

        // overlapping and touching records make one span. A record past
        // the text and an empty one are passed over
        let italics = styl(&[
            (0, 2, ITALIC),
            (1, 4, ITALIC),
            (4, 5, ITALIC),
            (40, 50, 2),
            (3, 3, 2),
        ]);
        let framed = frame(&sample(b"abcdefg", &italics));
        assert_eq!(framed.as_deref(), Some("<i>abcde</i>fg"));

        // a record count past the records reads those there
        let mut short = styl(&[(0, 1, ITALIC)]);
        short[9] = 5;
        assert_eq!(frame(&sample(b"ab", &short)).as_deref(), Some("<i>a</i>b"));
    }

    #[test]
    fn the_blanks_at_the_edges_of_a_line_are_dropped() {
        let italics = styl(&[(0, 4, ITALIC), (11, 13, ITALIC)]);
        let framed = frame(&sample(b"One \t\n two\n- \nlast ", &italics));
        assert_eq!(
            framed.as_deref(),
            Some("<i>One</i>\r\ntwo\r\n<i>-</i>\r\nlast")
        );
        // a blank inside a line stays
        let italics = styl(&[(0, 2, ITALIC)]);
        let framed = frame(&sample(b"- [GASPS]", &italics));
        assert_eq!(framed.as_deref(), Some("<i>- </i>[GASPS]"));
    }

    #[test]
    fn line_breaks_become_cr_lf_and_the_text_ends_on_its_last_line() {
        // a lone CR breaks the line, and a CR LF is one break
        assert_eq!(frame(&sample(b"a \rb", &[])).as_deref(), Some("a\r\nb"));
        assert_eq!(frame(&sample(b"a\r\n b", &[])).as_deref(), Some("a\r\nb"));
        assert_eq!(
            frame(&sample(b"\r\r\nx", &[])).as_deref(),
            Some("\r\n\r\nx"),
            "the breaks a text starts with stay"
        );

        // the italics keep their characters
        let italics = styl(&[(0, 6, ITALIC)]);
        assert_eq!(
            frame(&sample(b"Hello\n", &italics)).as_deref(),
            Some("<i>Hello</i>")
        );
        assert_eq!(frame(&sample(b"end\r\n", &[])).as_deref(), Some("end"));
        assert_eq!(
            frame(&sample(b"x \n\n y", &[])).as_deref(),
            Some("x\r\n\r\ny")
        );
        assert_eq!(frame(&sample(b"x\n \t\n  ", &[])).as_deref(), Some("x"));

        // a text left empty makes no frame
        for empty in [&b" \n "[..], b"\n\n", b"   ", b"\r"] {
            assert_eq!(frame(&sample(empty, &[])), None, "{empty:?}");
        }
    }

    #[test]
    fn a_utf16_text_behind_its_byte_order_mark_becomes_utf8() {
        let big: Vec<u8> = [&[0xFE, 0xFF][..], &[0, b'h', 0, 0xE9]].concat();
        assert_eq!(frame(&sample(&big, &[])).as_deref(), Some("hé"));
        let little: Vec<u8> = [&[0xFF, 0xFE][..], &[b'h', 0, 0xE9, 0]].concat();
        let italics = styl(&[(1, 2, ITALIC)]);
        assert_eq!(
            frame(&sample(&little, &italics)).as_deref(),
            Some("h<i>é</i>")
        );
    }

    #[test]
    fn a_text_that_is_no_utf8_keeps_its_bytes() {
        let mut out = Vec::new();
        assert!(timed_text_frame(
            &sample(&[b'a', 0xFF], &styl(&[(0, 1, ITALIC)])),
            &mut out
        ));
        assert_eq!(out, [b'a', 0xFF]);
    }

    #[test]
    fn a_broken_box_after_the_text_ends_the_styles_read() {
        let italics = styl(&[(0, 1, ITALIC)]);
        let broken = [&italics[..], &[0, 0, 0, 4, b'x']].concat();
        assert_eq!(frame(&sample(b"ab", &broken)).as_deref(), Some("<i>a</i>b"));
        let mut oversized = italics.clone();
        oversized[3] = 200;
        assert_eq!(frame(&sample(b"ab", &oversized)).as_deref(), Some("ab"));
    }

    #[test]
    fn swapped_values_turn_their_byte_order() {
        let mut floats = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        swap_bytes(&mut floats, 4);
        assert_eq!(floats, [4, 3, 2, 1, 8, 7, 6, 5, 9]);
    }
}
