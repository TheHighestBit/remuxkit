use std::io::{self, Write};

/// The UTF-8 byte order mark the text files start with
pub(super) const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// A time's parts. Each takes the sign of the time
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Clock {
    pub(super) hours: i128,
    pub(super) minutes: i128,
    pub(super) seconds: i128,
    pub(super) millis: i128,
}

impl Clock {
    pub(super) fn of_millis(millis: i128) -> Clock {
        Clock {
            hours: millis / 3_600_000,
            minutes: millis / 60_000 % 60,
            seconds: millis / 1000 % 60,
            millis: millis % 1000,
        }
    }
}

/// Writes `text` with the platform's line ends. On Windows each LF that
/// does not follow a CR becomes CRLF. Elsewhere each CRLF becomes LF
pub(super) fn write_lines(out: &mut impl Write, text: &[u8]) -> io::Result<()> {
    let mut written = Vec::with_capacity(text.len() + text.len() / 16);
    let mut previous = None;
    for (at, &byte) in text.iter().enumerate() {
        let before_lf = text.get(at + 1) == Some(&b'\n');
        match byte {
            b'\n' if cfg!(windows) && previous != Some(b'\r') => written.extend(b"\r\n"),
            b'\r' if !cfg!(windows) && before_lf => {}
            _ => written.push(byte),
        }
        previous = Some(byte);
    }

    out.write_all(&written)
}

/// `text` with each CRLF and each lone CR made LF
pub(super) fn normalize_line_ends(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// `text` without the CRs and LFs it ends with
pub(super) fn chomp(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

/// `text` without up to `most` byte order marks it starts with
pub(super) fn without_leading_marks(text: &str, most: usize) -> &str {
    let mut rest = text;
    for _ in 0..most {
        match rest.strip_prefix('\u{FEFF}') {
            Some(after) => rest = after,
            None => break,
        }
    }

    rest
}

/// Whether `byte` is a blank, a tab, a CR, an LF or a NUL
fn is_space(byte: &u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0)
}

/// `text` without the spaces around it, as `is_space` takes them
pub(super) fn strip(text: &[u8]) -> &[u8] {
    strip_end(&text[text.iter().position(|b| !is_space(b)).unwrap_or(text.len())..])
}

/// `text` without the spaces it ends with, as `is_space` takes them
pub(super) fn strip_end(text: &[u8]) -> &[u8] {
    &text[..text
        .iter()
        .rposition(|b| !is_space(b))
        .map_or(0, |at| at + 1)]
}

/// The first `pattern` in `text` at `from` or after
pub(super) fn find(text: &[u8], pattern: &[u8], from: usize) -> Option<usize> {
    (text.get(from..)?.windows(pattern.len()))
        .position(|window| window == pattern)
        .map(|at| from + at)
}

/// `text` split at `separator` into at most `most` parts, the last one
/// holding the rest
pub(super) fn split_at_most(text: &[u8], separator: u8, most: usize) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut rest = text;
    while parts.len() + 1 < most
        && let Some(at) = rest.iter().position(|&byte| byte == separator)
    {
        parts.push(&rest[..at]);
        rest = &rest[at + 1..];
    }

    parts.push(rest);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_end_as_the_platform_ends_them() {
        let mut out = Vec::new();
        write_lines(&mut out, b"\na\r\nb\nc\rd").unwrap();
        let expected: &[u8] = match cfg!(windows) {
            true => b"\r\na\r\nb\r\nc\rd",
            false => b"\na\nb\nc\rd",
        };
        assert_eq!(out, expected);
        assert_eq!(normalize_line_ends("a\r\nb\rc\n"), "a\nb\nc\n");
        assert_eq!(chomp("a\r\n\n"), "a");
    }

    #[test]
    fn a_split_holds_the_rest_in_its_last_part() {
        assert_eq!(
            split_at_most(b"a,b,c,d", b',', 3),
            [&b"a"[..], b"b", b"c,d"]
        );
        assert_eq!(split_at_most(b"a,b,", b',', 5), [&b"a"[..], b"b", b""]);
        assert_eq!(split_at_most(b"", b',', 5), [&b""[..]]);
        assert_eq!(split_at_most(b",x", b',', 5), [&b""[..], b"x"]);
    }

    #[test]
    fn spaces_and_marks_go_from_the_ends_they_are_taken_from() {
        assert_eq!(strip(b" \t\0a b\r\n"), b"a b");
        assert_eq!(strip(b" \n"), b"");
        assert_eq!(strip_end(b" a \n"), b" a");
        assert_eq!(
            without_leading_marks("\u{FEFF}\u{FEFF}\u{FEFF}a", 2),
            "\u{FEFF}a"
        );
        assert_eq!(find(b"abcabc", b"bc", 2), Some(4));
    }

    #[test]
    fn a_clock_cuts_a_time_into_its_parts() {
        let clock = Clock::of_millis(3_723_004);
        assert_eq!(
            [clock.hours, clock.minutes, clock.seconds, clock.millis],
            [1, 2, 3, 4]
        );
    }
}
