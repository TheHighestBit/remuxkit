use std::ops::Range;

/// The face flag of a `styl` record that sets italics (3GPP TS 26.245)
const ITALIC: u8 = 2;

/// The bytes of a `styl` record: its first and last characters, a font, a
/// face, a size and a colour
const STYLE_RECORD_BYTES: usize = 12;

/// The bytes ahead of a ProRes frame in its sample: the size and the type
/// of its `icpf` atom. The Matroska codec mapping of `V_PRORES` leaves them
/// out, as ffmpeg's Matroska muxer does (`matroskaenc.c`)
const ICPF_HEADER_BYTES: usize = 8;

/// How a sample's bytes become a Matroska frame
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadChange {
    /// The frame is the sample's bytes
    Same,
    /// A `tx3g` sample becomes its text, as `timed_text_frame` writes it
    TimedText,
    /// A QuickTime `text` sample becomes its text, as
    /// `quicktime_text_frame` writes it
    QuickTimeText,
    /// The frame is the sample less the `icpf` header it starts with
    /// (`icpf_header_bytes`)
    IcpfHeaderDropped,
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
    let Some((text, modifiers)) = text_and_modifiers(sample) else {
        return false;
    };

    let text = match utf16_or_utf8(text) {
        Some(text) => text,
        None => {
            out.extend_from_slice(text);
            return true;
        }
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

/// A text sample's text and the boxes after it. The sample is a 16-bit
/// length, the text, then the boxes. A length past the sample takes what
/// is there. `None` for a sample of no text
fn text_and_modifiers(sample: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = sample.split_first_chunk::<2>()?;
    let length = usize::from(u16::from_be_bytes(*length)).min(rest.len());

    Some(rest.split_at(length)).filter(|(text, _)| !text.is_empty())
}

/// `text` as a string: UTF-16 behind its byte-order mark, or else UTF-8.
/// `None` for a text that is neither
fn utf16_or_utf8(text: &[u8]) -> Option<String> {
    match text {
        [0xFE, 0xFF, utf16 @ ..] => Some(utf16_text(utf16, u16::from_be_bytes)),
        [0xFF, 0xFE, utf16 @ ..] => Some(utf16_text(utf16, u16::from_le_bytes)),
        utf8 => std::str::from_utf8(utf8).ok().map(str::to_owned),
    }
}

/// A QuickTime `text` sample's text that `quicktime_text` does not read
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("holds text in an encoding remuxkit does not read")]
pub(crate) struct UnreadText;

/// The text of a QuickTime `text` sample as an `S_TEXT/UTF8` frame,
/// written to `out`. Returns false for a sample of no text, which makes no
/// frame. Fails for a text that `quicktime_text` does not read.
///
/// The sample is laid out as a `tx3g` sample is. Each line break of the
/// text ends its line with CR LF, as `timed_text_frame` ends it. A lone CR
/// breaks the line too. The line breaks the text ends with are dropped.
/// Every other character is written as it is, blanks at a line's edges
/// included. QuickTime's `styl` record differs from a `tx3g` sample's. No
/// style is read
pub(crate) fn quicktime_text_frame(sample: &[u8], out: &mut Vec<u8>) -> Result<bool, UnreadText> {
    out.clear();
    let Some((text, _)) = text_and_modifiers(sample) else {
        return Ok(false);
    };

    let text = quicktime_text(text).ok_or(UnreadText)?;
    let mut characters = text.trim_end_matches(['\r', '\n']).chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\r' | '\n' => {
                if character == '\r' {
                    characters.next_if_eq(&'\n');
                }

                out.extend_from_slice(b"\r\n");
            }
            other => {
                let mut bytes = [0; 4];
                out.extend_from_slice(other.encode_utf8(&mut bytes).as_bytes());
            }
        }
    }

    Ok(!out.is_empty())
}

/// `text`, the text of a QuickTime `text` sample, as a string. It is
/// UTF-16 behind its byte-order mark, or else UTF-8. A UTF-8 byte-order
/// mark is left out. `None` for a text that is neither, for UTF-16 of an
/// odd count of bytes or of a lone surrogate, and for a text that holds
/// U+0000. UTF-16 without a byte-order mark holds U+0000 beside each
/// character below U+0080 when it is read as UTF-8
fn quicktime_text(text: &[u8]) -> Option<String> {
    let text = match text {
        [0xFE, 0xFF, utf16 @ ..] => lossless_utf16_text(utf16, u16::from_be_bytes)?,
        [0xFF, 0xFE, utf16 @ ..] => lossless_utf16_text(utf16, u16::from_le_bytes)?,
        [0xEF, 0xBB, 0xBF, utf8 @ ..] => std::str::from_utf8(utf8).ok()?.to_owned(),
        utf8 => std::str::from_utf8(utf8).ok()?.to_owned(),
    };

    (!text.contains('\0')).then_some(text)
}

/// The text of UTF-16 code units in `bytes`, each read by `unit`. `None`
/// for an odd count of bytes, and for a surrogate that is not one of a
/// pair
fn lossless_utf16_text(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Option<String> {
    let (pairs, odd) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| unit(*pair)).collect();

    odd.is_empty().then(|| String::from_utf16(&units).ok())?
}

/// The bytes of the `icpf` header that `sample`, a ProRes sample, starts
/// with: its first 8 bytes where bytes 4 to 7 are `icpf`. 0 for any other
/// sample, which goes out whole, as mkvmerge writes it
/// (`p_prores.cpp:31`)
pub(crate) fn icpf_header_bytes(sample: &[u8]) -> usize {
    match sample.get(4..ICPF_HEADER_BYTES) {
        Some(b"icpf") => ICPF_HEADER_BYTES,
        _ => 0,
    }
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
    // the compiler swaps several values an instruction where it knows the width
    match width {
        2 => swap_values::<2>(sample),
        3 => swap_values::<3>(sample),
        4 => swap_values::<4>(sample),
        8 => swap_values::<8>(sample),
        _ => sample.chunks_exact_mut(width).for_each(<[u8]>::reverse),
    }
}

/// `swap_bytes` of values of `WIDTH` bytes
fn swap_values<const WIDTH: usize>(sample: &mut [u8]) {
    for value in sample.as_chunks_mut::<WIDTH>().0 {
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

    /// The frame of a QuickTime `text` sample, or why it has none
    fn quicktime_frame(sample: &[u8]) -> Result<Option<String>, UnreadText> {
        let mut out = Vec::new();
        let framed = quicktime_text_frame(sample, &mut out)?;

        Ok(framed.then(|| String::from_utf8(out).unwrap()))
    }

    #[test]
    fn a_quicktime_text_ends_each_line_with_cr_lf_and_keeps_every_other_character() {
        let framed = quicktime_frame(&sample(b"a\r\nb\rc\nd", &[]));
        assert_eq!(framed, Ok(Some("a\r\nb\r\nc\r\nd".to_owned())));
        let framed = quicktime_frame(&sample(b"  C:\\new\t \r\nend\r\n\r", &[]));
        assert_eq!(framed, Ok(Some("  C:\\new\t \r\nend".to_owned())));
        // QuickTime's `styl` record is not the layout of a `tx3g` sample's
        let framed = quicktime_frame(&sample(b"abc", &styl(&[(0, 2, ITALIC)])));
        assert_eq!(framed, Ok(Some("abc".to_owned())));
    }

    #[test]
    fn a_quicktime_text_behind_a_utf16_byte_order_mark_becomes_utf8() {
        let big = [0xFE, 0xFF, 0, b'h', 0, 0xE9, 0, b'\r', 0, b'x'];
        assert_eq!(
            quicktime_frame(&sample(&big, &[])),
            Ok(Some("hé\r\nx".to_owned()))
        );
        let little = [0xFF, 0xFE, b'h', 0, 0xE9, 0];
        assert_eq!(
            quicktime_frame(&sample(&little, &[])),
            Ok(Some("hé".to_owned()))
        );
    }

    #[test]
    fn a_quicktime_text_of_another_encoding_is_not_read() {
        // "café" in Mac OS Roman
        assert_eq!(quicktime_frame(&sample(b"caf\x8E", &[])), Err(UnreadText));
    }

    /// A text that holds U+0000 once it is read is not read. UTF-16 without
    /// a byte-order mark holds U+0000 beside each character below U+0080
    /// when it is read as UTF-8. A NUL inside a UTF-8 text is U+0000. A NUL
    /// of UTF-16 behind a byte-order mark is U+0000 too
    #[test]
    fn a_quicktime_text_that_holds_u_0000_is_not_read() {
        let unmarked = [
            &[0, b'h', 0, b'i'][..],
            &[b'h', 0, b'i', 0],
            b"one\0two",
            &[0xFE, 0xFF, 0, b'a', 0, 0],
        ];
        for text in unmarked {
            assert_eq!(
                quicktime_frame(&sample(text, &[])),
                Err(UnreadText),
                "{text:?}"
            );
        }
    }

    /// UTF-16 behind a byte-order mark is read whole. An odd count of bytes
    /// and a surrogate that is not one of a pair are not read. A `tx3g`
    /// sample keeps its own rule, which drops the odd byte
    #[test]
    fn a_quicktime_text_of_utf16_that_does_not_decode_is_not_read() {
        let broken = [
            &[0xFE, 0xFF, 0, b'h', 0][..],
            &[0xFF, 0xFE, b'h', 0, b'i'],
            // a high surrogate, then "x"
            &[0xFE, 0xFF, 0xD8, 0x3D, 0, b'x'],
            // a low surrogate alone
            &[0xFF, 0xFE, 0x00, 0xDC],
        ];
        for text in broken {
            assert_eq!(
                quicktime_frame(&sample(text, &[])),
                Err(UnreadText),
                "{text:?}"
            );
        }

        // U+1F600 as a pair of surrogates
        let paired = [0xFE, 0xFF, 0xD8, 0x3D, 0xDE, 0x00];
        assert_eq!(
            quicktime_frame(&sample(&paired, &[])),
            Ok(Some("\u{1F600}".to_owned()))
        );
        assert_eq!(frame(&sample(broken[0], &[])).as_deref(), Some("h"));
    }

    /// A UTF-8 byte-order mark ahead of a text is left out of its frame. A
    /// text of the mark alone makes no frame
    #[test]
    fn a_quicktime_texts_utf8_byte_order_mark_is_left_out() {
        let marked = sample(b"\xEF\xBB\xBFhello", &[]);
        assert_eq!(quicktime_frame(&marked), Ok(Some("hello".to_owned())));
        assert_eq!(quicktime_frame(&sample(b"\xEF\xBB\xBF", &[])), Ok(None));
    }

    /// A ProRes sample that starts with the size and the type of its `icpf`
    /// atom drops those 8 bytes. Any other sample goes out whole, as
    /// mkvmerge writes it (`p_prores.cpp:31`)
    #[test]
    fn a_prores_sample_drops_the_icpf_header_it_starts_with() {
        let framed = [&[0, 0, 0, 12][..], b"icpf", &[1, 2, 3, 4]].concat();
        assert_eq!(icpf_header_bytes(&framed), 8);
        assert_eq!(icpf_header_bytes(&framed[..8]), 8);
        // shorter than the header
        assert_eq!(icpf_header_bytes(&framed[..7]), 0);
        assert_eq!(icpf_header_bytes(&[]), 0);
        // of 8 bytes or more, without `icpf` in bytes 4 to 7
        assert_eq!(icpf_header_bytes(&[0, 0, 0, 12, b'i', b'c', b'p', b'x']), 0);
        assert_eq!(
            icpf_header_bytes(&[b'i', b'c', b'p', b'f', 0, 0, 0, 0, 9]),
            0
        );
    }

    #[test]
    fn a_quicktime_sample_of_no_text_makes_no_frame() {
        for empty in [&[][..], &[0, 0], &[0], &sample(b"\r\n\r", &[])] {
            assert_eq!(quicktime_frame(empty), Ok(None), "{empty:?}");
        }
    }

    #[test]
    fn swapped_values_turn_their_byte_order() {
        let mut floats = [1, 2, 3, 4, 5, 6, 7, 8, 9];
        swap_bytes(&mut floats, 4);
        assert_eq!(floats, [4, 3, 2, 1, 8, 7, 6, 5, 9]);
    }
}
