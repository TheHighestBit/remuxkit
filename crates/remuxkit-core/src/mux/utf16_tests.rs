//! A text in UTF-16 behind its byte order mark, read into UTF-8 as mkvmerge
//! v100 reads it [measured]. The Unicode Standard, 3.9 and 3.10, has the
//! forms of each character in UTF-16 and in UTF-8

use super::utf16::utf8_of_utf16;

/// `text` in UTF-16 behind its byte order mark, in the byte order
/// `big_endian` names
fn utf16(text: &str, big_endian: bool) -> Vec<u8> {
    let mark = match big_endian {
        true => [0xFE, 0xFF],
        false => [0xFF, 0xFE],
    };
    let units = text.encode_utf16().flat_map(|unit| match big_endian {
        true => unit.to_be_bytes(),
        false => unit.to_le_bytes(),
    });

    mark.into_iter().chain(units).collect()
}

/// A SubRip cue with coordinates on its time line, CR LF after its number,
/// LF after its time line, and characters that start a line beyond ASCII
const CUE: &str = "1\r\n00:00:01,000 --> 00:00:02,500 X1:100 X2:200 Y1:300 Y2:400\n\
                   \u{E4}rger \u{20AC}\r\n\u{65E5}\u{672C} line\r\n";

/// Each character of the text in UTF-8, in either byte order. The mark is
/// left out. Every other byte stays, the line ends and the coordinates too
#[test]
fn a_text_in_either_byte_order_is_the_same_text_in_utf8_without_its_mark() {
    for big_endian in [false, true] {
        let read = utf8_of_utf16(&utf16(CUE, big_endian)).unwrap();

        assert_eq!(read, CUE.as_bytes(), "big endian: {big_endian}");
    }

    // a mark alone is an empty text
    assert_eq!(utf8_of_utf16(&[0xFF, 0xFE]), Some(Vec::new()));
}

/// U+1F600 is the pair D83D DE00 in UTF-16, and F0 9F 98 80 in UTF-8
#[test]
fn a_surrogate_pair_is_the_character_beyond_the_bmp_it_codes() {
    let little = [0xFF, 0xFE, 0x3D, 0xD8, 0x00, 0xDE, b'a', 0x00];
    let big = [0xFE, 0xFF, 0xD8, 0x3D, 0xDE, 0x00, 0x00, b'a'];

    for text in [&little[..], &big[..]] {
        assert_eq!(
            utf8_of_utf16(text),
            Some(vec![0xF0, 0x9F, 0x98, 0x80, b'a'])
        );
    }
}

/// mkvmerge writes a surrogate without its pair as U+FFFD, EF BF BD in
/// UTF-8, and keeps the character after it [measured]
#[test]
fn a_surrogate_without_its_pair_is_the_replacement_character() {
    // A, the high surrogate D83D, B
    let high = [0xFF, 0xFE, b'A', 0x00, 0x3D, 0xD8, b'B', 0x00];
    assert_eq!(utf8_of_utf16(&high), Some(b"A\xEF\xBF\xBDB".to_vec()));
    // the low surrogate DE00 alone, C
    let low = [0xFE, 0xFF, 0xDE, 0x00, 0x00, b'C'];
    assert_eq!(utf8_of_utf16(&low), Some(b"\xEF\xBF\xBDC".to_vec()));
    // D, then the high surrogate D83D at the text's end
    let at_the_end = [0xFF, 0xFE, b'D', 0x00, 0x3D, 0xD8];
    assert_eq!(utf8_of_utf16(&at_the_end), Some(b"D\xEF\xBF\xBD".to_vec()));
}

/// mkvmerge reads a text of an odd number of bytes to its last whole unit,
/// and leaves out the byte after it [measured]
#[test]
fn a_byte_after_the_last_whole_unit_is_left_out() {
    let little = [0xFF, 0xFE, b'O', 0x00, b'k', 0x00, b'\n'];
    let big = [0xFE, 0xFF, 0x00, b'O', 0x00, b'k', b'A'];

    assert_eq!(utf8_of_utf16(&little), Some(b"Ok".to_vec()));
    assert_eq!(utf8_of_utf16(&big), Some(b"Ok".to_vec()));
}

#[test]
fn a_text_without_a_mark_of_utf16_is_not_read() {
    assert_eq!(utf8_of_utf16(b"1\n00:00:01,000"), None);
    assert_eq!(utf8_of_utf16(&[0xEF, 0xBB, 0xBF, b'1']), None);
    assert_eq!(utf8_of_utf16(&[0xFF]), None);
}
