/// The characters of the bytes 0x80 to 0x9F in Windows-1252. Every other
/// byte is the character of its own number, as in ISO 8859-1.
///
/// The Unicode Consortium's mapping of code page 1252 leaves 0x81, 0x8D,
/// 0x8F, 0x90 and 0x9D undefined. The WHATWG Encoding Standard's index
/// windows-1252 gives each of them the C1 control of its own number. So
/// does mkvmerge v100 on Windows
const FROM_0X80: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// `text`, read as Windows-1252, in UTF-8
pub(super) fn utf8_of_windows_1252(text: &[u8]) -> Vec<u8> {
    let of_byte = |byte: u8| match byte {
        0x80..=0x9F => FROM_0X80[usize::from(byte - 0x80)],
        _ => char::from(byte),
    };
    let text: String = text.iter().map(|byte| of_byte(*byte)).collect();

    text.into_bytes()
}
