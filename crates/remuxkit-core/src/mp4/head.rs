use super::boxes::{ChildBox, checked_children};

/// The largest text sample of a chapter track that is read as a chapter's
/// name. `chpl` holds a name in 255 bytes at the most
pub(super) const MOST_CHAPTER_NAME_BYTES: u64 = 64 << 10;

/// The nanoseconds of a tick of `chpl`, which counts in 100 ns
const CHAPTER_LIST_TICK_NANOS: u64 = 100;

/// The nanoseconds of a millisecond. mkvmerge passes an MP4's chapters
/// through its simple chapter format, whose times end at the millisecond
/// (`r_qtmp4.cpp:1250-1258`)
const NANOS_PER_MILLISECOND: u64 = 1_000_000;

/// `©nam`, `©too` and `©cmt`: the title, the encoder and the comment
const TITLE: [u8; 4] = [0xA9, b'n', b'a', b'm'];
const ENCODER: [u8; 4] = [0xA9, b't', b'o', b'o'];
const COMMENT: [u8; 4] = [0xA9, b'c', b'm', b't'];

const CHAPTER_LIST: [u8; 4] = *b"chpl";
const META: [u8; 4] = *b"meta";
const FREE_FORM: [u8; 4] = *b"----";

/// A chapter of an MP4 file
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Chapter {
    /// Where it starts, in nanoseconds, on a millisecond
    pub(crate) nanos: u64,
    /// Never empty: a chapter the file gives no name is `Chapter 01`, by
    /// its place from 1, as mkvmerge names it
    pub(crate) name: String,
}

/// What a file's `moov/udta` says of the whole file, as mkvmerge reads it
/// (`r_qtmp4.cpp:962-1188`)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MovieHead {
    /// `©nam`, in `udta` or in `udta/meta/ilst`. The later one of the file
    /// stands
    pub(crate) title: Option<String>,
    /// `©cmt` of `udta/meta/ilst`
    pub(crate) comment: Option<String>,
    /// `©too` of `udta/meta/ilst`
    pub(crate) encoder: Option<String>,
    /// The samples an encoder put ahead of the audio, from `iTunSMPB`
    pub(crate) encoder_delay_samples: Option<u64>,
    /// The chapters of `chpl`, as the file has them: neither sorted nor
    /// named where they have no name
    chapter_list: Vec<(u64, Vec<u8>)>,
}

impl MovieHead {
    /// The head the body of a `moov/udta` gives. A box that does not fit
    /// ends the read of the boxes beside it, and what was read stands
    pub(super) fn read(udta: &[u8]) -> MovieHead {
        let mut head = MovieHead::default();
        for atom in checked_children(udta) {
            match atom.kind.0 {
                // one list is read, as mkvmerge reads the first
                // (`r_qtmp4.cpp:1009`)
                CHAPTER_LIST if head.chapter_list.is_empty() => {
                    head.chapter_list = chapter_list(atom.body);
                }
                META => head.read_meta(atom.body),
                // a QuickTime string: its length and its language in four
                // bytes, then its text
                TITLE if atom.body.len() > 4 => head.title = Some(stripped(&atom.body[4..])),
                _ => {}
            }
        }
        head.title = head.title.filter(|title| !title.is_empty());

        head
    }

    /// Takes what the body of a `meta` holds in its `ilst`
    fn read_meta(&mut self, meta: &[u8]) {
        // its version and flags
        let Some(boxes) = meta.get(4..) else {
            return;
        };
        let lists = checked_children(boxes).filter(|atom| &atom.kind.0 == b"ilst");
        for item in lists.flat_map(|list| checked_children(list.body)) {
            match item.kind.0 {
                FREE_FORM => self.read_free_form(item),
                TITLE => self.title = value_of(item).or(self.title.take()),
                ENCODER => self.encoder = value_of(item).or(self.encoder.take()),
                COMMENT => self.comment = value_of(item).or(self.comment.take()),
                _ => {}
            }
        }
    }

    /// Takes the encoder delay of a `----` item named `iTunSMPB`. Its data
    /// is text of hexadecimal numbers, of which the second is the delay
    /// (`r_qtmp4.cpp:1177-1188`)
    fn read_free_form(&mut self, item: ChildBox) {
        let part = |kind: &[u8; 4], skipped: usize| {
            let found = checked_children(item.body).find(|atom| atom.kind.0 == *kind);
            found.and_then(|atom| atom.body.get(skipped..))
        };
        if part(b"name", 4) != Some(b"iTunSMPB") {
            return;
        }

        let data = part(b"data", 8).unwrap_or_default();
        let digits: Vec<u8> = (data.iter().copied())
            .filter(u8::is_ascii_hexdigit)
            .collect();
        let delay = digits.get(8..16).and_then(|delay| {
            let text = std::str::from_utf8(delay).ok()?;
            u64::from_str_radix(text, 16).ok()
        });
        self.encoder_delay_samples = delay.or(self.encoder_delay_samples);
    }

    /// The chapters of `chpl`, in the order of their times
    pub(super) fn chapter_list(&self) -> Vec<Chapter> {
        let entries = self.chapter_list.iter().map(|(ticks, name)| {
            let nanos = ticks.saturating_mul(CHAPTER_LIST_TICK_NANOS);
            (nanos, name.as_slice())
        });

        chapters(entries)
    }
}

/// The text of an item of an `ilst`: what its `data` holds past its type
/// and its locale, without the white space around it. A `data` that holds
/// no more than those eight bytes says nothing, and of several the last
/// one stands (`r_qtmp4.cpp:1149-1157`). `None` for an item without one
/// that says something
fn value_of(item: ChildBox) -> Option<String> {
    let values =
        checked_children(item.body).filter(|atom| &atom.kind.0 == b"data" && atom.body.len() > 8);

    values.last().map(|data| stripped(&data.body[8..]))
}

/// The entries of the body of a `chpl`: each chapter's time in ticks of
/// 100 ns, and its name. A list that is cut short gives its whole entries.
///
/// A list of version 1 has four bytes ahead of its count, which one of
/// version 0 lacks, as ffmpeg reads both (`libavformat/mov.c:612-616`).
/// mkvmerge passes over the four in either (`r_qtmp4.cpp:1012`)
fn chapter_list(body: &[u8]) -> Vec<(u64, Vec<u8>)> {
    let Some(version) = body.first() else {
        return Vec::new();
    };
    let count_at = if *version == 0 { 4 } else { 8 };
    let Some(count) = body.get(count_at) else {
        return Vec::new();
    };

    let mut entries = Vec::with_capacity(usize::from(*count));
    let mut rest = &body[count_at + 1..];
    for _ in 0..*count {
        let Some((ticks, after)) = rest.split_first_chunk::<8>() else {
            break;
        };
        let Some((length, after)) = after.split_first() else {
            break;
        };
        let Some((name, after)) = after.split_at_checked(usize::from(*length)) else {
            break;
        };
        entries.push((u64::from_be_bytes(*ticks), name.to_vec()));
        rest = after;
    }

    entries
}

/// Chapters of `entries`, each a time in nanoseconds and a name as the
/// file holds it. They come in the order of their times, and those at one
/// time in the order of the file. A time is cut to its millisecond, and a
/// chapter without a name is named by its place, as mkvmerge writes both
/// (`r_qtmp4.cpp:1239-1258`, `src/common/chapters/chapters.cpp:333-335`)
pub(super) fn chapters<'a>(entries: impl Iterator<Item = (u64, &'a [u8])>) -> Vec<Chapter> {
    let mut entries: Vec<(u64, &[u8])> = entries.collect();
    entries.sort_by_key(|(nanos, _)| *nanos);
    let named = entries.iter().enumerate().map(|(place, (nanos, name))| {
        let name = match stripped(name) {
            name if name.is_empty() => format!("Chapter {:02}", place + 1),
            name => name,
        };
        Chapter {
            nanos: nanos / NANOS_PER_MILLISECOND * NANOS_PER_MILLISECOND,
            name,
        }
    });

    named.collect()
}

/// `bytes` as text, without the white space around it. Text that starts
/// with a byte order mark of UTF-16 is read as that. Any other is UTF-8,
/// with or without its mark. It ends at its first zero
fn stripped(bytes: &[u8]) -> String {
    let utf_16 = |of: fn([u8; 2]) -> u16| {
        let units = bytes[2..].as_chunks::<2>().0.iter().map(|pair| of(*pair));
        let units: Vec<u16> = units.take_while(|unit| *unit != 0).collect();
        String::from_utf16_lossy(&units)
    };
    let text = match bytes {
        [0xFE, 0xFF, ..] => utf_16(u16::from_be_bytes),
        [0xFF, 0xFE, ..] => utf_16(u16::from_le_bytes),
        _ => {
            let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let end = bytes.iter().position(|byte| *byte == 0);
            String::from_utf8_lossy(&bytes[..end.unwrap_or(bytes.len())]).into_owned()
        }
    };

    text.trim().to_owned()
}
