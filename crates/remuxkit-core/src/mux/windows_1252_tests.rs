//! Text in Windows-1252 read as UTF-8: held against the Unicode
//! Consortium's mapping of code page 1252 and the WHATWG Encoding Standard's
//! index windows-1252

use super::windows_1252::utf8_of_windows_1252;

/// The character of `byte` as the conversion gives it
fn character_of(byte: u8) -> char {
    let text = String::from_utf8(utf8_of_windows_1252(&[byte])).unwrap();
    let mut characters = text.chars();
    let character = characters.next().unwrap();
    assert_eq!(characters.next(), None, "{byte:#04X} gave {text:?}");

    character
}

/// The 32 bytes from 0x80 to 0x9F, each with its code point and name as
/// the Unicode Consortium's CP1252.TXT lists them. The five bytes that
/// CP1252.TXT leaves undefined take the code point the WHATWG index gives
/// them: the C1 control of the same number
#[test]
fn the_bytes_0x80_to_0x9f_are_the_characters_both_specifications_give_them() {
    let rows: [(u8, u32, &str); 32] = [
        (0x80, 0x20AC, "EURO SIGN"),
        (0x81, 0x0081, "undefined, a C1 control by WHATWG"),
        (0x82, 0x201A, "SINGLE LOW-9 QUOTATION MARK"),
        (0x83, 0x0192, "LATIN SMALL LETTER F WITH HOOK"),
        (0x84, 0x201E, "DOUBLE LOW-9 QUOTATION MARK"),
        (0x85, 0x2026, "HORIZONTAL ELLIPSIS"),
        (0x86, 0x2020, "DAGGER"),
        (0x87, 0x2021, "DOUBLE DAGGER"),
        (0x88, 0x02C6, "MODIFIER LETTER CIRCUMFLEX ACCENT"),
        (0x89, 0x2030, "PER MILLE SIGN"),
        (0x8A, 0x0160, "LATIN CAPITAL LETTER S WITH CARON"),
        (0x8B, 0x2039, "SINGLE LEFT-POINTING ANGLE QUOTATION MARK"),
        (0x8C, 0x0152, "LATIN CAPITAL LIGATURE OE"),
        (0x8D, 0x008D, "undefined, a C1 control by WHATWG"),
        (0x8E, 0x017D, "LATIN CAPITAL LETTER Z WITH CARON"),
        (0x8F, 0x008F, "undefined, a C1 control by WHATWG"),
        (0x90, 0x0090, "undefined, a C1 control by WHATWG"),
        (0x91, 0x2018, "LEFT SINGLE QUOTATION MARK"),
        (0x92, 0x2019, "RIGHT SINGLE QUOTATION MARK"),
        (0x93, 0x201C, "LEFT DOUBLE QUOTATION MARK"),
        (0x94, 0x201D, "RIGHT DOUBLE QUOTATION MARK"),
        (0x95, 0x2022, "BULLET"),
        (0x96, 0x2013, "EN DASH"),
        (0x97, 0x2014, "EM DASH"),
        (0x98, 0x02DC, "SMALL TILDE"),
        (0x99, 0x2122, "TRADE MARK SIGN"),
        (0x9A, 0x0161, "LATIN SMALL LETTER S WITH CARON"),
        (0x9B, 0x203A, "SINGLE RIGHT-POINTING ANGLE QUOTATION MARK"),
        (0x9C, 0x0153, "LATIN SMALL LIGATURE OE"),
        (0x9D, 0x009D, "undefined, a C1 control by WHATWG"),
        (0x9E, 0x017E, "LATIN SMALL LETTER Z WITH CARON"),
        (0x9F, 0x0178, "LATIN CAPITAL LETTER Y WITH DIAERESIS"),
    ];

    for (byte, code_point, name) in rows {
        assert_eq!(
            u32::from(character_of(byte)),
            code_point,
            "{byte:#04X} {name}"
        );
    }
}

/// Both specifications give every other byte the code point of its own
/// number: ASCII below 0x80, and ISO 8859-1 from 0xA0
#[test]
fn every_other_byte_is_the_code_point_of_its_own_number() {
    for byte in (0x00..0x80).chain(0xA0..=0xFF) {
        assert_eq!(
            u32::from(character_of(byte)),
            u32::from(byte),
            "{byte:#04X}"
        );
    }
}

#[test]
fn a_text_keeps_its_order_and_its_ascii() {
    // "Ça coûte 5 €" as Windows-1252 writes it
    let text = b"\xC7a co\xFBte 5 \x80";

    assert_eq!(utf8_of_windows_1252(text), "Ça coûte 5 €".as_bytes());
}
