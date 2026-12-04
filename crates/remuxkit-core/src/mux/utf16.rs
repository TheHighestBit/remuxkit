/// The byte order mark of UTF-16 in little-endian order
const LITTLE_ENDIAN_MARK: [u8; 2] = [0xFF, 0xFE];

/// The byte order mark of UTF-16 in big-endian order
const BIG_ENDIAN_MARK: [u8; 2] = [0xFE, 0xFF];

/// The code units of `text`, UTF-16 behind its byte order mark, in the
/// mark's byte order. `None` for a text without a mark of UTF-16. A byte
/// after the last whole unit is no unit
fn units_of(text: &[u8]) -> Option<impl Iterator<Item = u16>> {
    let big_endian = match text.get(..2)? {
        mark if mark == BIG_ENDIAN_MARK => true,
        mark if mark == LITTLE_ENDIAN_MARK => false,
        _ => return None,
    };
    let (units, _) = text[2..].as_chunks::<2>();

    Some(units.iter().map(move |unit| match big_endian {
        true => u16::from_be_bytes(*unit),
        false => u16::from_le_bytes(*unit),
    }))
}

/// `text`, UTF-16 behind its byte order mark, in UTF-8 without the mark.
/// `None` for a text without a mark of UTF-16.
///
/// A surrogate without its pair is U+FFFD, as mkvmerge writes it. A byte
/// after the last whole unit is left out, as mkvmerge leaves it out
/// [measured]. A surrogate pair is the character it codes. mkvmerge writes
/// each surrogate of a pair as U+FFFD [measured]
pub(crate) fn utf8_of_utf16(text: &[u8]) -> Option<Vec<u8>> {
    let units = units_of(text)?;
    let read = char::decode_utf16(units).map(|read| read.unwrap_or(char::REPLACEMENT_CHARACTER));

    Some(read.collect::<String>().into_bytes())
}
