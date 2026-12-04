//! Which lines of a SubRip file ffmpeg and mkvmerge take for timing lines,
//! and at which times. Each form below was measured: the bundle's ffmpeg
//! 8.1.3 (ffprobe's packets) and mkvmerge v100 (its blocks) read a file of
//! three cues whose second timing line has the form

use super::subrip_timing_lines::{
    CueTimes, ffmpegs_timing_line, mkvmerges_timing_line, timing_lines_read_otherwise,
};

const fn ms(millis: i64) -> i64 {
    millis * 1_000_000
}

const fn read(start: i64, end: i64) -> Option<CueTimes> {
    Some((ms(start), ms(end)))
}

/// Each form of a timing line, with the times ffmpeg reads of it and the
/// times mkvmerge reads of it [measured: ffmpeg 8.1.3, mkvmerge v100].
/// `None` where the reader takes the line for no timing line. ffmpeg then
/// adds the line to the cue before. mkvmerge stops there, after the cue
/// before.
///
/// mkvmerge moves a cue that starts before 0 to 0, and keeps its length.
/// It leaves out a cue whose end is not after its start. Its file counts in
/// milliseconds, so a start of 3000.5 ms lies at 3001 ms there
#[rustfmt::skip]
const FORMS: [(&str, Option<CueTimes>, Option<CueTimes>); 38] = [
    ("00:00:03,000 --> 00:00:04,500",        read(3000, 4500),      read(3000, 4500)),
    ("00:00:03,000 -> 00:00:04,500",         None,                  read(3000, 4500)),
    ("00:00:03,000 ---> 00:00:04,500",       None,                  read(3000, 4500)),
    ("00:00:03,000-->00:00:04,500",          read(3000, 4500),      read(3000, 4500)),
    ("00:00:03,000\t-->\t00:00:04,500",      read(3000, 4500),      read(3000, 4500)),
    ("00:00:03,000 > 00:00:04,500",          None,                  read(3000, 4500)),
    ("00:00:03,000 - -> 00:00:04,500",       None,                  read(3000, 4500)),
    ("00:00:03,000>00:00:04,500",            None,                  None),
    ("00:00:03.000 --> 00:00:04.500",        read(3000, 4500),      read(3000, 4500)),
    ("00:00:03:000 --> 00:00:04:500",        None,                  read(3000, 4500)),
    ("00:00:03,000 --> 00:00:04.500",        read(3000, 4500),      read(3000, 4500)),
    ("00:00:03.-->00:00:04,500",             None,                  None),
    ("0:00:03,000 --> 0:00:04,500",          read(3000, 4500),      read(3000, 4500)),
    ("000:00:03,000 --> 000:00:04,500",      read(3000, 4500),      read(3000, 4500)),
    ("00:03,000 --> 00:04,500",              None,                  None),
    ("00:00:03 --> 00:00:04",                None,                  read(3000, 4000)),
    ("00:00:03,000 --> 00:00:04",            None,                  read(3000, 4000)),
    ("00:00:03,5 --> 00:00:04,5",            read(3005, 4005),      read(3500, 4500)),
    ("00:00:03,50 --> 00:00:04,50",          read(3050, 4050),      read(3500, 4500)),
    ("00:00:03,0005 --> 00:00:04,5000",      read(3005, 9000),      Some((ms(3000) + 500_000, ms(4500)))),
    ("00:00:03,0000000005 --> 00:00:04,500", read(3005, 4500),      read(3000, 4500)),
    ("-00:00:03,000 --> 00:00:04,500",       read(3000, 4500),      read(0, 7500)),
    ("00:00:-03,000 --> 00:00:04,500",       read(-3000, 4500),     read(0, 7500)),
    ("00:00:03,000 --> -00:00:04,500",       read(3000, 4500),      read(3000, -4500)),
    ("-00:00:05,000 --> -00:00:09,000",      read(5000, 9000),      read(0, 4000)),
    ("00:00:03,-500 --> 00:00:04,500",       read(2500, 4500),      read(0, 8000)),
    ("- 00:00:03,000 --> 00:00:04,500",      None,                  read(0, 7500)),
    ("+00:00:03,000 --> 00:00:04,500",       read(3000, 4500),      None),
    ("00:00:03,000 --> 00:00:04,500 X1:100 X2:200 Y1:300 Y2:400",
                                             read(3000, 4500),      read(3000, 4500)),
    ("00:00:03,000 --> 00:00:04,500 junk",   read(3000, 4500),      read(3000, 4500)),
    ("  00:00:03,000 --> 00:00:04,500",      read(3000, 4500),      read(3000, 4500)),
    ("\t00:00:03,000 --> 00:00:04,500",      read(3000, 4500),      read(3000, 4500)),
    ("00: 00: 03, 000 --> 00: 00: 04, 500",  read(3000, 4500),      read(3000, 4500)),
    ("00:00:03 ,000 --> 00:00:04 ,500",      None,                  None),
    ("00:00:03,000 --> 00:00:04,500   ",     read(3000, 4500),      read(3000, 4500)),
    ("\u{A0}00:00:03,000 --> 00:00:04,500",  None,                  None),
    ("00:75:03,000 --> 00:75:04,500",        read(4_503_000, 4_504_500), read(4_503_000, 4_504_500)),
    ("00:00:04,500 --> 00:00:03,000",        read(4500, 3000),      read(4500, 3000)),
];

/// A file of three cues whose second timing line is `line`
fn three_cues(line: &str) -> String {
    format!(
        "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n2\r\n{line}\r\nsecond\r\n\r\n\
         3\r\n00:00:05,000 --> 00:00:06,000\r\nthird\r\n"
    )
}

#[test]
fn ffmpeg_reads_each_form_of_a_timing_line_as_measured() {
    for (line, ffmpeg, _) in FORMS {
        assert_eq!(ffmpegs_timing_line(line.as_bytes()), ffmpeg, "{line:?}");
    }
}

#[test]
fn mkvmerge_reads_each_form_of_a_timing_line_as_measured() {
    for (line, _, mkvmerge) in FORMS {
        assert_eq!(mkvmerges_timing_line(line.as_bytes()), mkvmerge, "{line:?}");
    }
}

/// A form that both readers take for a timing line at the same times is
/// read alike, but for a cue that ends before it starts: ffmpeg keeps it
/// until the next cue, and mkvmerge leaves it out. Every other form is read
/// otherwise, also one that neither takes for a timing line: mkvmerge stops
/// at it, and ffmpeg reads on
#[test]
fn a_file_whose_timing_line_the_readers_take_otherwise_is_read_otherwise() {
    for (line, ffmpeg, mkvmerge) in FORMS {
        let ends_before_it_starts = mkvmerge.is_some_and(|(start, end)| end < start);
        let alike = ffmpeg.is_some() && ffmpeg == mkvmerge && !ends_before_it_starts;
        let file = three_cues(line);

        assert_eq!(
            timing_lines_read_otherwise(file.as_bytes()),
            !alike,
            "{line:?}"
        );
    }
}

/// mkvmerge takes for a timing line the line after a cue's number, and a
/// number after a blank line. It takes every other line of a cue for text.
/// ffmpeg takes each of these for a timing line [measured]
#[test]
fn a_timing_line_that_mkvmerge_takes_for_text_is_read_otherwise() {
    let first = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n";
    let rest = "00:00:03,000 --> 00:00:04,500\r\nsecond\r\n";
    let files = [
        // no number line
        [first, "\r\n", rest].concat(),
        // no blank line ahead of the number
        [first, "2\r\n", rest].concat(),
        // a space ahead of the number
        [first, "\r\n 2\r\n", rest].concat(),
        // a letter after the number
        [first, "\r\n2a\r\n", rest].concat(),
        // a line of a vertical tab, which mkvmerge does not take for blank
        [first, "\x0B\r\n2\r\n", rest].concat(),
    ];

    for file in files {
        assert!(timing_lines_read_otherwise(file.as_bytes()), "{file:?}");
    }
}

/// mkvmerge stops where a number after a blank line has no timing line
/// after it. ffmpeg adds such a number to the cue before, and the lines
/// after it, and reads on [measured]
#[test]
fn a_number_that_no_timing_line_follows_is_read_otherwise() {
    let cue = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n";
    let in_the_middle = [
        cue,
        "\r\n42\r\nmore\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\nx\r\n",
    ];
    let at_the_end = [cue, "\r\n2\r\n"];

    assert!(timing_lines_read_otherwise(
        in_the_middle.concat().as_bytes()
    ));
    assert!(timing_lines_read_otherwise(at_the_end.concat().as_bytes()));
}

/// Files whose cues both readers start at the same lines [measured]. A
/// blank line inside a cue is left out by ffmpeg and kept by mkvmerge, as
/// step 8b names. That is no timing line
#[test]
fn a_file_whose_timing_lines_both_readers_take_alike_is_read_alike() {
    let cues = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n\
                2\r\n00:00:03,000 --> 00:00:04,500\r\nsecond\r\n\r\n\
                3\r\n00:00:05,000 --> 00:00:06,000\r\nthird\r\n";
    let files = [
        cues.to_owned(),
        cues.replace("\r\n", "\n"),
        cues.replace("\r\n", "\r"),
        cues.replace("\r\n", "\r\r\n"),
        // a blank line between the number and the timing line
        cues.replace("2\r\n", "2\r\n\r\n"),
        // spaces after the number
        cues.replace("2\r\n", "2 \r\n"),
        cues.replace("2\r\n", "02\r\n"),
        // a cue without text
        cues.replace("second\r\n", ""),
        // a blank line inside a cue, and a line of spaces
        cues.replace("second\r\n", "second\r\n\r\nmore\r\n"),
        cues.replace("second\r\n\r\n", "second\r\n   \r\n"),
    ];

    for file in files {
        assert!(!timing_lines_read_otherwise(file.as_bytes()), "{file:?}");
    }
}

/// mkvmerge leaves out a cue that ends before it starts. ffmpeg keeps it
/// until the next cue: of this file mkvmerge writes two cues, and ffmpeg's
/// stream holds three. Both leave out a cue that ends when it starts
/// [measured]
#[test]
fn a_cue_that_ends_before_it_starts_is_read_otherwise() {
    let cues = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n\
                2\r\n00:00:05,000 --> 00:00:04,500\r\nsecond\r\n\r\n\
                3\r\n00:00:06,000 --> 00:00:07,000\r\nthird\r\n";
    let ends_when_it_starts = cues.replace("00:00:04,500", "00:00:05,000");

    assert!(timing_lines_read_otherwise(cues.as_bytes()));
    assert!(!timing_lines_read_otherwise(ends_when_it_starts.as_bytes()));
}

/// ffmpeg 8.1.3 on Windows scans a number past an `int` as the number less
/// 2^32: a second of 3000000000 lies at -1294967296 s. mkvmerge reads it as
/// 3000000000 s [measured]
#[test]
fn a_timing_line_with_a_number_past_an_int_is_read_otherwise() {
    let file = three_cues("00:00:3000000000,000 --> 00:00:3000000001,000");

    assert!(timing_lines_read_otherwise(file.as_bytes()));
}

/// mkvmerge does not take a file whose first line is no number for SubRip.
/// ffmpeg reads its cues [measured]
#[test]
fn a_file_whose_first_line_is_no_number_is_read_otherwise() {
    let file = three_cues("00:00:03,000 --> 00:00:04,500").replacen("1\r\n", "1 x\r\n", 1);

    assert!(timing_lines_read_otherwise(file.as_bytes()));
}

/// mkvmerge reads a run of CRs by the file's first run of CRs and LFs. In a
/// file whose first line ends with CR LF, CR CR LF ends one line, and the
/// number after it is text of the cue. In a file of CRs alone, two CRs end
/// two lines, and the number after them starts a cue [measured]
#[test]
fn two_crs_end_one_line_where_the_first_line_end_holds_an_lf() {
    let with_lf = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n\
                   2\r\n00:00:03,000 --> 00:00:04,500\r\r\n\
                   3\r\n00:00:05,000 --> 00:00:06,000\r\nthird\r\n";
    let without_lf = "1\r00:00:01,000 --> 00:00:02,000\rfirst\r\r\
                      2\r00:00:03,000 --> 00:00:04,500\r\r\
                      3\r00:00:05,000 --> 00:00:06,000\rthird\r";

    assert!(timing_lines_read_otherwise(with_lf.as_bytes()));
    assert!(!timing_lines_read_otherwise(without_lf.as_bytes()));
}
