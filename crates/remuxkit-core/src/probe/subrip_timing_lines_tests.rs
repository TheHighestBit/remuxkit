//! Which lines of a SubRip file ffmpeg and mkvmerge take for timing lines,
//! and at which times. Each form below was measured: the bundle's ffmpeg
//! 8.1.3 (ffprobe's packets) and mkvmerge v100 (its blocks) read a file of
//! three cues whose second timing line has the form

use super::subrip_timing_lines::{
    CueTimes, ffmpegs_timing_line, irregular_subrip_line, mkvmerges_timing_line,
    subrip_nothing_written,
};
use super::{IrregularLine, WhyNothingIsWritten};

const fn ms(millis: i64) -> i64 {
    millis * 1_000_000
}

const fn read(start: i64, end: i64) -> Option<CueTimes> {
    Some((ms(start), ms(end)))
}

const JOINED: IrregularLine = IrregularLine::CueJoinedToTheOneBefore;

const AT_OTHER_TIMES: IrregularLine = IrregularLine::TimingLineAtOtherTimes;

const STARTS_BEFORE_0: IrregularLine = IrregularLine::CueStartsBefore0;

const ENDS_BEFORE_IT_STARTS: IrregularLine = IrregularLine::CueEndsBeforeItStarts;

const OUT_OF_PLACE: IrregularLine = IrregularLine::TimingLineOutOfPlace;

/// A form of a timing line, the times ffmpeg reads of it, the times
/// mkvmerge reads of it, and what the muxer's track makes of its cue
type Form = (
    &'static str,
    Option<CueTimes>,
    Option<CueTimes>,
    Option<IrregularLine>,
);

/// Each form of a timing line, with the times ffmpeg reads of it and the
/// times mkvmerge reads of it [measured: ffmpeg 8.1.3, mkvmerge v100].
/// `None` where the reader takes the line for no timing line. ffmpeg then
/// adds the line to the cue before. mkvmerge stops there, after the cue
/// before.
///
/// mkvmerge moves a cue that starts before 0 to 0, and keeps its length.
/// It leaves out a cue whose end is not after its start. Its file counts in
/// milliseconds, so a start of 3000.5 ms lies at 3001 ms there.
///
/// The last column is what the muxer's track, which holds what ffmpeg
/// reads, makes of the cue: joined to the cue before it, at ffmpeg's times
/// where they are not mkvmerge's, left out where it starts before 0, or
/// kept until the third cue where it ends before it starts
#[rustfmt::skip]
const FORMS: [Form; 38] = [
    ("00:00:03,000 --> 00:00:04,500",        read(3000, 4500),      read(3000, 4500), None),
    ("00:00:03,000 -> 00:00:04,500",         None,                  read(3000, 4500), Some(JOINED)),
    ("00:00:03,000 ---> 00:00:04,500",       None,                  read(3000, 4500), Some(JOINED)),
    ("00:00:03,000-->00:00:04,500",          read(3000, 4500),      read(3000, 4500), None),
    ("00:00:03,000\t-->\t00:00:04,500",      read(3000, 4500),      read(3000, 4500), None),
    ("00:00:03,000 > 00:00:04,500",          None,                  read(3000, 4500), Some(JOINED)),
    ("00:00:03,000 - -> 00:00:04,500",       None,                  read(3000, 4500), Some(JOINED)),
    ("00:00:03,000>00:00:04,500",            None,                  None, Some(JOINED)),
    ("00:00:03.000 --> 00:00:04.500",        read(3000, 4500),      read(3000, 4500), None),
    ("00:00:03:000 --> 00:00:04:500",        None,                  read(3000, 4500), Some(JOINED)),
    ("00:00:03,000 --> 00:00:04.500",        read(3000, 4500),      read(3000, 4500), None),
    ("00:00:03.-->00:00:04,500",             None,                  None, Some(JOINED)),
    ("0:00:03,000 --> 0:00:04,500",          read(3000, 4500),      read(3000, 4500), None),
    ("000:00:03,000 --> 000:00:04,500",      read(3000, 4500),      read(3000, 4500), None),
    ("00:03,000 --> 00:04,500",              None,                  None, Some(JOINED)),
    ("00:00:03 --> 00:00:04",                None,                  read(3000, 4000), Some(JOINED)),
    ("00:00:03,000 --> 00:00:04",            None,                  read(3000, 4000), Some(JOINED)),
    ("00:00:03,5 --> 00:00:04,5",            read(3005, 4005),      read(3500, 4500), Some(AT_OTHER_TIMES)),
    ("00:00:03,50 --> 00:00:04,50",          read(3050, 4050),      read(3500, 4500), Some(AT_OTHER_TIMES)),
    ("00:00:03,0005 --> 00:00:04,5000",      read(3005, 9000),      Some((ms(3000) + 500_000, ms(4500))), Some(AT_OTHER_TIMES)),
    ("00:00:03,0000000005 --> 00:00:04,500", read(3005, 4500),      read(3000, 4500), Some(AT_OTHER_TIMES)),
    ("-00:00:03,000 --> 00:00:04,500",       read(3000, 4500),      read(0, 7500), Some(AT_OTHER_TIMES)),
    ("00:00:-03,000 --> 00:00:04,500",       read(-3000, 4500),     read(0, 7500), Some(STARTS_BEFORE_0)),
    ("00:00:03,000 --> -00:00:04,500",       read(3000, 4500),      read(3000, -4500), Some(AT_OTHER_TIMES)),
    ("-00:00:05,000 --> -00:00:09,000",      read(5000, 9000),      read(0, 4000), Some(AT_OTHER_TIMES)),
    ("00:00:03,-500 --> 00:00:04,500",       read(2500, 4500),      read(0, 8000), Some(AT_OTHER_TIMES)),
    ("- 00:00:03,000 --> 00:00:04,500",      None,                  read(0, 7500), Some(JOINED)),
    ("+00:00:03,000 --> 00:00:04,500",       read(3000, 4500),      None, Some(AT_OTHER_TIMES)),
    ("00:00:03,000 --> 00:00:04,500 X1:100 X2:200 Y1:300 Y2:400",
                                             read(3000, 4500),      read(3000, 4500), None),
    ("00:00:03,000 --> 00:00:04,500 junk",   read(3000, 4500),      read(3000, 4500), None),
    ("  00:00:03,000 --> 00:00:04,500",      read(3000, 4500),      read(3000, 4500), None),
    ("\t00:00:03,000 --> 00:00:04,500",      read(3000, 4500),      read(3000, 4500), None),
    ("00: 00: 03, 000 --> 00: 00: 04, 500",  read(3000, 4500),      read(3000, 4500), None),
    ("00:00:03 ,000 --> 00:00:04 ,500",      None,                  None, Some(JOINED)),
    ("00:00:03,000 --> 00:00:04,500   ",     read(3000, 4500),      read(3000, 4500), None),
    ("\u{A0}00:00:03,000 --> 00:00:04,500",  None,                  None, Some(JOINED)),
    ("00:75:03,000 --> 00:75:04,500",        read(4_503_000, 4_504_500), read(4_503_000, 4_504_500), None),
    ("00:00:04,500 --> 00:00:03,000",        read(4500, 3000),      read(4500, 3000), Some(ENDS_BEFORE_IT_STARTS)),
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
    for (line, ffmpeg, _, _) in FORMS {
        assert_eq!(ffmpegs_timing_line(line.as_bytes()), ffmpeg, "{line:?}");
    }
}

#[test]
fn mkvmerge_reads_each_form_of_a_timing_line_as_measured() {
    for (line, _, mkvmerge, _) in FORMS {
        assert_eq!(mkvmerges_timing_line(line.as_bytes()), mkvmerge, "{line:?}");
    }
}

/// What the muxer's track makes of the cue of each form, by the line of the
/// form. A form that both readers take for a timing line at the same times
/// is read alike. The cue of a form that ffmpeg does not take for a timing
/// line is joined to the first cue, also where neither reader takes it:
/// mkvmerge stops there, and ffmpeg reads on
#[test]
fn the_cue_of_each_form_of_a_timing_line_comes_out_as_ffmpeg_reads_it() {
    for (line, _, _, outcome) in FORMS {
        let file = three_cues(line);
        let at = file.find(line).unwrap();

        let found = irregular_subrip_line(file.as_bytes());

        assert_eq!(found, outcome.map(|outcome| (at, outcome)), "{line:?}");
    }
}

/// mkvmerge takes for a timing line the line after a cue's number, and a
/// number after a blank line. It takes every other line of a cue for text.
/// ffmpeg takes each of these for a timing line, and starts a cue at it
/// [measured]
#[test]
fn a_timing_line_that_mkvmerge_takes_for_text_starts_a_cue() {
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
        let at = file.find(rest).unwrap();
        let found = irregular_subrip_line(file.as_bytes());
        assert_eq!(found, Some((at, OUT_OF_PLACE)), "{file:?}");
    }
}

/// mkvmerge stops where a number after a blank line has no timing line
/// after it. ffmpeg adds such a number to the cue before, and the lines
/// after it, and reads on [measured]. The line where the timing line
/// belongs is named, or the number where the file ends after it
#[test]
fn a_number_that_no_timing_line_follows_is_joined_to_the_cue_before() {
    let cue = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n";
    let in_the_middle = [
        cue,
        "\r\n42\r\nmore\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\nx\r\n",
    ]
    .concat();
    let at_the_end = [cue, "\r\n2\r\n"].concat();

    let more = in_the_middle.find("more").unwrap();
    let found = irregular_subrip_line(in_the_middle.as_bytes());
    assert_eq!(found, Some((more, JOINED)));
    let number = at_the_end.rfind('2').unwrap();
    let found = irregular_subrip_line(at_the_end.as_bytes());
    assert_eq!(found, Some((number, JOINED)));
}

/// ffmpeg leaves out every line ahead of the first line it takes for a
/// timing line. So the first cue of a file whose first timing line ffmpeg
/// does not take is left out [measured]
#[test]
fn a_first_cue_whose_timing_line_ffmpeg_does_not_take_is_left_out() {
    let file = three_cues("00:00:03,000 --> 00:00:04,500").replacen(" --> ", " -> ", 1);

    let found = irregular_subrip_line(file.as_bytes());

    let first = file.find("00:00:01,000").unwrap();
    assert_eq!(found, Some((first, IrregularLine::TextAheadOfTheFirstCue)));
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
        assert_eq!(irregular_subrip_line(file.as_bytes()), None, "{file:?}");
    }
}

/// mkvmerge leaves out a cue that ends before it starts. ffmpeg keeps it
/// until the next cue starts: of this file mkvmerge writes two cues, and
/// ffmpeg's stream holds three. ffmpeg gives no length to such a cue that
/// no cue starts after, and the muxer leaves it out. Both leave out a cue
/// that ends when it starts [measured]
#[test]
fn a_cue_that_ends_before_it_starts_lasts_until_the_next_cue() {
    let cues = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n\
                2\r\n00:00:05,000 --> 00:00:04,500\r\nsecond\r\n\r\n\
                3\r\n00:00:06,000 --> 00:00:07,000\r\nthird\r\n";
    let second = cues.find("00:00:05,000").unwrap();
    let found = irregular_subrip_line(cues.as_bytes());
    assert_eq!(found, Some((second, ENDS_BEFORE_IT_STARTS)));

    let only_the_last = cues
        .replace("00:00:04,500", "00:00:05,500")
        .replace("00:00:07,000", "00:00:05,500");
    let third = only_the_last.find("00:00:06,000").unwrap();
    let found = irregular_subrip_line(only_the_last.as_bytes());
    let left_out = IrregularLine::LastCueEndsBeforeItStarts;
    assert_eq!(found, Some((third, left_out)));

    let ends_when_it_starts = cues.replace("00:00:04,500", "00:00:05,000");
    assert_eq!(irregular_subrip_line(ends_when_it_starts.as_bytes()), None);
}

/// mkvmerge does not take a file whose first line is no number for SubRip.
/// ffmpeg reads its cues, and leaves the line out [measured]. A file that
/// starts with a timing line has its first cue read by ffmpeg
#[test]
fn a_file_whose_first_line_is_no_number_has_it_left_out() {
    let file = three_cues("00:00:03,000 --> 00:00:04,500").replacen("1\r\n", "1 x\r\n", 1);
    let found = irregular_subrip_line(file.as_bytes());
    assert_eq!(found, Some((0, IrregularLine::TextAheadOfTheFirstCue)));

    let without_number = three_cues("00:00:03,000 --> 00:00:04,500").replacen("1\r\n", "", 1);
    let found = irregular_subrip_line(without_number.as_bytes());
    assert_eq!(found, Some((0, OUT_OF_PLACE)));
}

/// mkvmerge reads a run of CRs by the file's first run of CRs and LFs. In a
/// file whose first line ends with CR LF, CR CR LF ends one line, and the
/// number after it is text of the cue. ffmpeg starts a cue at the timing
/// line after it. In a file of CRs alone, two CRs end two lines, and the
/// number after them starts a cue [measured]
#[test]
fn two_crs_end_one_line_where_the_first_line_end_holds_an_lf() {
    let with_lf = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n\
                   2\r\n00:00:03,000 --> 00:00:04,500\r\r\n\
                   3\r\n00:00:05,000 --> 00:00:06,000\r\nthird\r\n";
    let without_lf = "1\r00:00:01,000 --> 00:00:02,000\rfirst\r\r\
                      2\r00:00:03,000 --> 00:00:04,500\r\r\
                      3\r00:00:05,000 --> 00:00:06,000\rthird\r";

    let third = with_lf.find("00:00:05,000").unwrap();
    let found = irregular_subrip_line(with_lf.as_bytes());
    assert_eq!(found, Some((third, OUT_OF_PLACE)));
    assert_eq!(irregular_subrip_line(without_lf.as_bytes()), None);
}

/// A cue of `number` and `timing`, whose text is `text`, with the blank
/// line after it
fn cue(number: u32, timing: &str, text: &str) -> String {
    format!("{number}\r\n{timing}\r\n{text}\r\n\r\n")
}

/// The muxer writes a cue of ffmpeg's stream that starts at 0 or later,
/// lasts some time and holds text. Where it writes none, the first timing
/// line that ffmpeg reads is named, and why. A cue that ends before it
/// starts lasts until the next cue starts, and no time where none follows
/// (`ff_subtitles_queue_finalize`, `libavformat/subtitles.c`)
#[test]
fn a_subrip_file_of_which_the_muxer_writes_no_cue_is_found() {
    let before_0 = [
        cue(1, "00:00:-05,000 --> 00:00:01,000", "a"),
        cue(2, "00:00:-03,000 --> 00:00:02,000", "b"),
    ]
    .concat();
    let no_time = cue(1, "00:00:05,000 --> 00:00:04,000", "a");
    let no_text = [
        cue(1, "00:00:01,000 --> 00:00:02,000", "   "),
        cue(2, "00:00:03,000 --> 00:00:04,000", "\t"),
    ]
    .concat();
    let mixed = [
        cue(1, "00:00:-01,000 --> 00:00:02,000", "a"),
        cue(2, "00:00:05,000 --> 00:00:04,000", "b"),
    ]
    .concat();
    // two cues of one start, of which the first ends before it starts
    let one_start = [
        cue(1, "00:00:05,000 --> 00:00:04,000", "a"),
        cue(2, "00:00:05,000 --> 00:00:04,500", "b"),
    ]
    .concat();
    for (file, why) in [
        (before_0, WhyNothingIsWritten::EachStartsBefore0),
        (no_time, WhyNothingIsWritten::EachLastsNoTime),
        (no_text, WhyNothingIsWritten::EachHoldsNoText),
        (mixed, WhyNothingIsWritten::EachLeftOut),
        (one_start, WhyNothingIsWritten::EachLastsNoTime),
    ] {
        let found = subrip_nothing_written(file.as_bytes());
        assert_eq!(found, Some((3, why)), "{file:?}");
    }
}

/// One cue that the muxer writes is enough. A cue that ends before it
/// starts lasts until a cue that starts later
#[test]
fn a_subrip_file_of_which_the_muxer_writes_a_cue_is_not_found() {
    let good = cue(9, "00:00:09,000 --> 00:00:10,000", "good");
    for file in [
        [cue(1, "00:00:-05,000 --> 00:00:01,000", "a"), good.clone()].concat(),
        [cue(1, "00:00:05,000 --> 00:00:04,000", "a"), good.clone()].concat(),
        [cue(1, "00:00:01,000 --> 00:00:02,000", "  "), good.clone()].concat(),
        cue(1, "00:00:05,000 --> 00:00:04,000", "a")
            + &cue(2, "00:00:07,000 --> 00:00:06,000", "b"),
    ] {
        assert_eq!(subrip_nothing_written(file.as_bytes()), None, "{file:?}");
    }
}

/// ffmpeg holds back a line that starts with a number. Ahead of a timing
/// line it is the next cue's number, and goes into an empty text only where
/// it holds more than the number. ffmpeg keeps no cue of an empty text. At
/// the file's end the line goes into the text [measured]
#[test]
fn a_line_that_starts_with_a_number_is_text_as_ffmpeg_reads_it() {
    let number_alone = "1\r\n00:00:01,000 --> 00:00:02,000\r\n42\r\n\r\n\
                        00:00:-03,000 --> 00:00:02,000\r\nb\r\n";
    let found = subrip_nothing_written(number_alone.as_bytes());
    assert_eq!(found, Some((3, WhyNothingIsWritten::EachLeftOut)));

    let number_and_text = number_alone.replacen("42", "42 apples", 1);
    assert_eq!(subrip_nothing_written(number_and_text.as_bytes()), None);
    let at_the_end = "1\r\n00:00:01,000 --> 00:00:02,000\r\n42\r\n";
    assert_eq!(subrip_nothing_written(at_the_end.as_bytes()), None);
}

/// A file of no timing line that ffmpeg reads names the first that
/// mkvmerge reads, or its first line. ffprobe does not take such a file for
/// SubRip, so no job of it starts
#[test]
fn a_subrip_file_of_no_timing_line_that_ffmpeg_reads_writes_nothing() {
    let arrows = [
        cue(1, "00:00:01,000 -> 00:00:02,000", "a"),
        cue(2, "00:00:03,000 -> 00:00:04,000", "b"),
    ]
    .concat();
    let none_read = WhyNothingIsWritten::NoneReadByFfmpeg;
    assert_eq!(
        subrip_nothing_written(arrows.as_bytes()),
        Some((3, none_read))
    );

    let none = Some((0, WhyNothingIsWritten::NoneInTheFile));
    assert_eq!(subrip_nothing_written(b"1\r\nhello\r\n"), none);
    assert_eq!(subrip_nothing_written(b""), none);
}

/// ffmpeg passes over an empty line alone. A line of blanks after a cue's
/// number ends the number's wait for a timing line, and the number goes
/// into the text of the cue before. ffmpeg also takes a number with blanks
/// after it for text where the cue before has no line. mkvmerge reads each
/// as the cue's number [measured]. The number's line is named
#[test]
fn a_cue_number_that_ffmpeg_writes_into_the_cue_before_is_found() {
    let first = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n";
    let empty = "1\r\n00:00:01,000 --> 00:00:02,000\r\n\r\n";
    let rest = "00:00:03,000 --> 00:00:04,000\r\nsecond\r\n";
    for (ahead, number) in [
        // a line of a space between a number and its timing line
        (first, "2\r\n \r\n"),
        // a number with a space after it, after a cue without text
        (empty, "2 \r\n"),
        // and with a tab after it
        (empty, "2\t\r\n"),
    ] {
        let file = [ahead, number, rest].concat();

        let found = irregular_subrip_line(file.as_bytes());

        let in_the_cue_before = IrregularLine::NumberInTheCueBefore;
        assert_eq!(found, Some((ahead.len(), in_the_cue_before)), "{file:?}");
    }
}

/// A cue that starts at 0 is read alike and written. So is a file whose
/// only cue starts there [measured]
#[test]
fn a_cue_that_starts_at_0_is_read_alike() {
    let file = three_cues("00:00:00,000 --> 00:00:04,500");
    assert_eq!(irregular_subrip_line(file.as_bytes()), None);

    let only = "1\r\n00:00:00,000 --> 00:00:02,000\r\nonly\r\n";
    assert_eq!(irregular_subrip_line(only.as_bytes()), None);
    assert_eq!(subrip_nothing_written(only.as_bytes()), None);
}

/// ffmpeg gives a cue that ends before it starts the time until the next
/// cue in its order starts. A next cue of the same start gives it no time,
/// and the muxer leaves it out [measured]
#[test]
fn a_cue_that_ends_before_a_cue_of_its_start_is_left_out() {
    let cues = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n\
                2\r\n00:00:05,000 --> 00:00:04,000\r\nsecond\r\n\r\n\
                3\r\n00:00:05,000 --> 00:00:06,000\r\nthird\r\n";
    let second = cues.find("00:00:05,000").unwrap();

    let found = irregular_subrip_line(cues.as_bytes());

    let left_out = IrregularLine::LastCueEndsBeforeItStarts;
    assert_eq!(found, Some((second, left_out)));
}

/// The copy that ffmpeg reads leaves out a cue with a time past a C `int`.
/// A file whose every cue has one writes nothing, and its first timing line
/// is named
#[test]
fn a_subrip_file_whose_every_cue_has_a_time_past_an_int_writes_nothing() {
    let past = cue(1, "00:00:3000000000,000 --> 00:00:3000000001,000", "far");
    let found = subrip_nothing_written(past.as_bytes());
    assert_eq!(found, Some((3, WhyNothingIsWritten::EachTimeTooLarge)));

    let and_a_cue = [past.as_str(), &cue(2, "00:00:01,000 --> 00:00:02,000", "a")].concat();
    assert_eq!(subrip_nothing_written(and_a_cue.as_bytes()), None);
}
