use std::time::Duration;

use muxkit::{ChapterRow, PlainChapter};

use super::ChapterFileError;
use super::text::{rows_of, text_of};

fn row(nanos: u64, name: &str) -> ChapterRow {
    ChapterRow {
        uid: None,
        start: Duration::from_nanos(nanos),
        name: name.to_owned(),
    }
}

fn chapter(nanos: u64, name: &str) -> PlainChapter {
    PlainChapter {
        uid: 1,
        start: Duration::from_nanos(nanos),
        name: name.to_owned(),
    }
}

/// The three chapters of the text mkvextract wrote of a file made for this
/// test [measured, MKVToolNix 100.0]
const WRITTEN_BY_MKVEXTRACT: &str = "CHAPTER01=00:00:00.000\r\n\
     CHAPTER01NAME=Start\r\n\
     CHAPTER02=00:00:01.500\r\n\
     CHAPTER02NAME=Chapter 02\r\n\
     CHAPTER03=01:02:03.123\r\n\
     CHAPTER03NAME=Caf\u{e9} & <end>\r\n";

#[test]
fn a_chapter_is_a_time_line_and_the_name_line_below_it() {
    let rows = rows_of(WRITTEN_BY_MKVEXTRACT).unwrap();

    let expected = [
        row(0, "Start"),
        row(1_500_000_000, "Chapter 02"),
        row(3_723_123_000_000, "Caf\u{e9} & <end>"),
    ];
    assert_eq!(rows, expected);
}

/// mkvmerge read the second and the third time of these as 1.5 s and as
/// 1:02:03.123456789 [measured, MKVToolNix 100.0]
#[test]
fn a_time_has_hours_of_any_count_of_digits_and_a_fraction_of_one_to_nine() {
    let times = [
        ("00:00:00.000", 0),
        ("0:0:1,5", 1_500_000_000),
        ("01:02:03.123456789", 3_723_123_456_789),
        ("100:00:00.25", 360_000_250_000_000),
        ("00:01:40", 100_000_000_000),
        (" 0 : 00 : 02 . 5 ", 2_500_000_000),
    ];

    for (time, nanos) in times {
        let rows = rows_of(&format!("CHAPTER01={time}\nCHAPTER01NAME=a")).unwrap();
        assert_eq!(rows, [row(nanos, "a")], "{time}");
    }
}

#[test]
fn a_time_line_without_a_name_line_is_a_chapter_without_a_name() {
    let text = "CHAPTER01=00:00:00.000\nCHAPTER02=00:00:05.000\nCHAPTER02NAME=Second\nCHAPTER03=00:00:09.000\n";

    let rows = rows_of(text).unwrap();

    let expected = [
        row(0, ""),
        row(5_000_000_000, "Second"),
        row(9_000_000_000, ""),
    ];
    assert_eq!(rows, expected);
}

#[test]
fn empty_lines_and_the_letters_case_do_not_matter() {
    let text = "\n\nchapter01 = 00:00:04.000\n\n  Chapter01Name = Two words \n\n";

    assert_eq!(rows_of(text).unwrap(), [row(4_000_000_000, "Two words")]);
}

#[test]
fn chapters_of_one_number_are_chapters_of_their_own() {
    let text = "CHAPTER01=00:00:00.000\nCHAPTER01NAME=a\nCHAPTER01=00:00:07.000\nCHAPTER01NAME=b\n";

    let rows = rows_of(text).unwrap();

    assert_eq!(rows, [row(0, "a"), row(7_000_000_000, "b")]);
}

#[test]
fn a_name_keeps_what_follows_its_first_equals_sign() {
    let text = "CHAPTER01=00:00:00.000\nCHAPTER01NAME=a = b\n";

    assert_eq!(rows_of(text).unwrap(), [row(0, "a = b")]);
}

#[test]
fn a_name_line_without_its_time_line_is_refused_with_its_line_number() {
    let texts = [
        // no time line at all
        ("CHAPTER01NAME=a\n", 1),
        // the time line of another chapter
        ("CHAPTER01=00:00:00.000\n\nCHAPTER02NAME=a\n", 3),
        // a second name for one chapter
        (
            "CHAPTER01=00:00:00.000\nCHAPTER01NAME=a\nCHAPTER01NAME=b\n",
            3,
        ),
    ];

    for (text, expected) in texts {
        let refused = rows_of(text).unwrap_err();
        assert!(
            matches!(refused, ChapterFileError::NameWithoutTime { line } if line == expected),
            "{text:?}: {refused:?}"
        );
    }
}

#[test]
fn a_time_that_does_not_read_is_refused_with_its_line_number() {
    let times = [
        "",
        "5",
        "00:05",
        "00:00:00:00",
        "00:60:00.000",
        "00:00:60.000",
        "00:00:00.",
        "00:00:00.1234567890",
        "-1:00:00.000",
        "00:00:0x.000",
        // past the 584 years a count of nanoseconds in 64 bits holds
        "5124096:00:00.000",
        "99999999999999999999:00:00.000",
    ];

    for time in times {
        let text = format!("CHAPTER01=00:00:00.000\nCHAPTER01NAME=a\nCHAPTER02={time}\n");
        let refused = rows_of(&text).unwrap_err();
        assert!(
            matches!(refused, ChapterFileError::Time { line: 3 }),
            "{time:?}: {refused:?}"
        );
    }
}

#[test]
fn a_line_that_is_no_line_of_a_chapter_is_refused_with_its_line_number() {
    let lines = [
        "Start at 00:00:00",
        "CHAPTER=00:00:00.000",
        "CHAPTER01",
        "CHAPTER01TITLE=a",
        "CHAPTERS01=00:00:00.000",
        "<Chapters>",
    ];

    for line in lines {
        let text = format!("CHAPTER01=00:00:00.000\nCHAPTER01NAME=a\n\n{line}\n");
        let refused = rows_of(&text).unwrap_err();
        assert!(
            matches!(refused, ChapterFileError::NoChapterLine { line: 4 }),
            "{line:?}: {refused:?}"
        );
    }
}

#[test]
fn a_name_with_a_zero_byte_is_refused_with_its_line_number() {
    let refused = rows_of("CHAPTER01=00:00:00.000\nCHAPTER01NAME=a\0b\n").unwrap_err();

    assert!(
        matches!(refused, ChapterFileError::NameHoldsZero { line: 2 }),
        "{refused:?}"
    );
}

#[test]
fn a_text_without_a_chapter_is_refused() {
    for text in ["", "\n \n"] {
        let refused = rows_of(text).unwrap_err();
        assert!(matches!(refused, ChapterFileError::NoChapter), "{text:?}");
    }
}

/// The text is what mkvextract wrote of the same three chapters, which
/// ends its lines as Windows does [measured, MKVToolNix 100.0]
#[test]
fn a_list_is_written_as_numbered_pairs_of_lines_with_two_digits_for_the_hours() {
    let chapters = [
        chapter(0, "Start"),
        chapter(1_500_000_000, "Chapter 02"),
        chapter(3_723_123_456_789, "Caf\u{e9} & <end>"),
    ];

    let text = text_of(&chapters);

    assert_eq!(text, WRITTEN_BY_MKVEXTRACT.replace("\r\n", "\n"));
}

/// mkvextract wrote 0.9996 s as `00:00:00.999` [measured, MKVToolNix
/// 100.0]
#[test]
fn a_written_time_is_cut_to_its_millisecond() {
    let text = text_of(&[chapter(999_600_000, ""), chapter(1_000_499_900, "")]);

    assert_eq!(
        text,
        "CHAPTER01=00:00:00.999\nCHAPTER01NAME=\nCHAPTER02=00:00:01.000\nCHAPTER02NAME=\n"
    );
}

/// mkvextract numbered the hundredth chapter of a list `CHAPTER100`
/// [measured, MKVToolNix 100.0]
#[test]
fn the_hundredth_chapter_is_numbered_in_three_digits_and_hours_past_99_in_three() {
    let chapters: Vec<PlainChapter> = (0..100)
        .map(|place| chapter(place * 3_600_000_000_000, "n"))
        .collect();

    let text = text_of(&chapters);

    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 200);
    assert_eq!(
        lines[196..198],
        ["CHAPTER99=98:00:00.000", "CHAPTER99NAME=n"]
    );
    assert_eq!(
        lines[198..],
        ["CHAPTER100=99:00:00.000", "CHAPTER100NAME=n"]
    );
    assert_eq!(
        text_of(&[chapter(100 * 3_600_000_000_000, "")]),
        "CHAPTER01=100:00:00.000\nCHAPTER01NAME=\n"
    );
}

#[test]
fn a_line_break_in_a_name_is_written_as_a_space() {
    let text = text_of(&[chapter(0, "Two\nlines"), chapter(1_000_000_000, "a\r\nb")]);

    assert_eq!(
        text,
        "CHAPTER01=00:00:00.000\nCHAPTER01NAME=Two lines\n\
         CHAPTER02=00:00:01.000\nCHAPTER02NAME=a  b\n"
    );
}

#[test]
fn a_written_list_reads_back_with_its_times_to_the_millisecond_and_its_names() {
    let chapters = [
        chapter(0, ""),
        chapter(61_001_000_000, "a = b"),
        chapter(7_322_000_999_999, "Name with spaces"),
    ];

    let rows = rows_of(&text_of(&chapters)).unwrap();

    let expected = [
        row(0, ""),
        row(61_001_000_000, "a = b"),
        row(7_322_000_000_000, "Name with spaces"),
    ];
    assert_eq!(rows, expected);
}
