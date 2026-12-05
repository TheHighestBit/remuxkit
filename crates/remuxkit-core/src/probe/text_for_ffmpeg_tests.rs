//! The copy of a SubRip file or a script that ffmpeg reads in place of the
//! file: what it changes of the text, and the line it names for that

use super::text_for_ffmpeg::text_for_ffmpeg;
use super::{IrregularLine, IrregularTextLine, SubtitleText};

const SUBRIP: SubtitleText = SubtitleText::SubRip;

const SCRIPT: SubtitleText = SubtitleText::Script;

/// A script of two events, each line ending with LF
const SCRIPT_TEXT: &str = "[Script Info]\nScriptType: v4.00+\n\n[Events]\n\
                           Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                           Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,one\n\
                           Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,two\n";

/// Three cues, each line ending with CR LF
const CUES: &str = "1\r\n00:00:01,000 --> 00:00:02,000\r\none\r\n\r\n\
                    2\r\n00:00:03,000 --> 00:00:04,000\r\ntwo\r\n\r\n\
                    3\r\n00:00:05,000 --> 00:00:06,000\r\nthree\r\n";

/// The text ffmpeg reads of `file`, a file of `of`, whether it reads a copy,
/// and the line the copy changes
fn read(file: &[u8], of: SubtitleText) -> (String, bool, Option<IrregularTextLine>) {
    let read = text_for_ffmpeg(file, of).unwrap();
    let text = [read.mark, &read.text].concat();

    (String::from_utf8(text).unwrap(), read.copied, read.changed)
}

fn line(number: u64, kind: IrregularLine) -> Option<IrregularTextLine> {
    Some(IrregularTextLine { number, kind })
}

/// A text that ffmpeg reads as mkvmerge does is read as it is, behind its
/// UTF-8 mark too
#[test]
fn a_text_read_alike_is_read_without_a_copy() {
    for (text, of) in [(CUES, SUBRIP), (SCRIPT_TEXT, SCRIPT)] {
        assert_eq!(read(text.as_bytes(), of), (text.to_owned(), false, None));
        let marked = format!("\u{FEFF}{text}");
        assert_eq!(read(marked.as_bytes(), of), (marked, false, None));
    }
}

/// mkvmerge ends a line at a CR that no LF follows. Where the script's
/// first line end holds an LF, a run of CRs ends one line. Where it holds
/// none, each CR ends a line. A CR at the script's end ends its last line.
/// The copy has an LF after each CR at which mkvmerge ends a line, and
/// changes no line
#[test]
fn a_script_with_a_carriage_return_alone_has_an_lf_after_it_in_the_copy() {
    let cr_inside = SCRIPT_TEXT.replace(",one", ",o\rne");
    let run_inside = SCRIPT_TEXT.replace(",one", ",o\r\rne");
    let of_crs = SCRIPT_TEXT.replace('\n', "\r");
    let crlf_in_crs = of_crs.replacen("\r\r", "\r\r\n", 1);
    // the CR that ends the script takes no LF
    let copy_of_crs = SCRIPT_TEXT.replace('\n', "\r\n");
    let copy_of_crs = copy_of_crs.strip_suffix('\n').unwrap();
    for (file, copy) in [
        (cr_inside, SCRIPT_TEXT.replace(",one", ",o\r\nne")),
        (run_inside, SCRIPT_TEXT.replace(",one", ",o\r\r\nne")),
        (of_crs, copy_of_crs.to_owned()),
        (crlf_in_crs, copy_of_crs.to_owned()),
    ] {
        assert_eq!(
            read(file.as_bytes(), SCRIPT),
            (copy, true, None),
            "{file:?}"
        );
    }

    let cr_at_the_end = format!("{SCRIPT_TEXT}\r");
    assert_eq!(
        read(cr_at_the_end.as_bytes(), SCRIPT),
        (cr_at_the_end, false, None)
    );
    // a SubRip file of CRs is read alike
    let cues_of_crs = CUES.replace("\r\n", "\r");
    assert_eq!(
        read(cues_of_crs.as_bytes(), SUBRIP),
        (cues_of_crs, false, None)
    );
}

/// The copy leaves out each NUL, and names the line of the first
#[test]
fn the_copy_leaves_out_each_nul() {
    let with = CUES.replace("two", "t\0wo").replace("three", "th\0ree");
    assert_eq!(
        read(with.as_bytes(), SUBRIP),
        (CUES.to_owned(), true, line(7, IrregularLine::Nul))
    );

    let with = SCRIPT_TEXT.replace("ScriptType", "\0ScriptType");
    assert_eq!(
        read(with.as_bytes(), SCRIPT),
        (SCRIPT_TEXT.to_owned(), true, line(2, IrregularLine::Nul))
    );
}

/// Letters in UTF-16 without a mark have a NUL beside each, after it in
/// little-endian and ahead of it in big-endian. No copy is made of a text
/// with four such letters in a row. Three such letters are three letters
/// with NULs, which the copy leaves out
#[test]
fn a_text_in_utf16_without_its_mark_has_no_copy() {
    let ahead = &CUES.as_bytes()[..CUES.find("two").unwrap()];
    for word in [&b"T\0w\0o\0s\0"[..], &b"\0T\0w\0o\0s\0x"[..]] {
        let file = [ahead, word, b"\r\n"].concat();

        let refused = text_for_ffmpeg(&file, SUBRIP).unwrap_err();

        let utf16 = IrregularTextLine {
            number: 7,
            kind: IrregularLine::Utf16WithoutItsMark,
        };
        assert_eq!(refused, utf16);
    }

    let three = CUES.replace("two", "t\0w\0o\0");
    assert_eq!(read(three.as_bytes(), SUBRIP).0, CUES);
}

/// The copy leaves out a cue whose times have a number past a C `int`, and
/// one that starts more than 32.768 s before 0: from its number to the
/// next cue's number, and the blank lines between. A cue without a number
/// goes from its timing line. The line named is the cue's timing line
#[test]
fn the_copy_leaves_out_a_cue_that_ffmpeg_would_write_at_another_time() {
    let second = "2\r\n00:00:03,000 --> 00:00:04,000\r\ntwo\r\n\r\n";
    let without_the_second = CUES.replace(second, "");
    let past = IrregularLine::TimePastAnInt { of: SUBRIP };
    for (timing, kind) in [
        ("00:00:3000000000,000 --> 00:00:3000000001,000", past),
        (
            "00:00:-33,231 --> 00:00:04,000",
            IrregularLine::CueStartsBefore0,
        ),
    ] {
        let with = CUES.replace("00:00:03,000 --> 00:00:04,000", timing);
        let copy = (without_the_second.clone(), true, line(6, kind));
        assert_eq!(read(with.as_bytes(), SUBRIP), copy, "{timing}");
    }

    let far = "00:00:3000000000,000 --> 00:00:01,000\r\nfar\r\n";
    let joined = CUES.replace("two\r\n", &format!("two\r\n{far}"));
    let copy = CUES.replace("two\r\n\r\n", "two\r\n");
    assert_eq!(read(joined.as_bytes(), SUBRIP), (copy, true, line(8, past)));
    // a start of -32.768 s is written at its time
    let within = CUES.replace("00:00:03,000", "00:00:-33,232");
    assert_eq!(read(within.as_bytes(), SUBRIP), (within, false, None));
}

/// The copy leaves out the line of an event whose times have a number past
/// a C `int`, and of one that starts more than 32.768 s before 0
#[test]
fn the_copy_leaves_out_an_event_that_ffmpeg_would_write_at_another_time() {
    let second = "Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,two\n";
    let without_the_second = SCRIPT_TEXT.replace(second, "");
    let past = IrregularLine::TimePastAnInt { of: SCRIPT };
    for (times, kind) in [
        ("0:00:3000000000.00,0:00:3000000001.00", past),
        ("0:00:-33.23,0:00:04.00", IrregularLine::EventStartsBefore0),
    ] {
        let with = SCRIPT_TEXT.replace("0:00:03.00,0:00:04.00", times);
        let copy = (without_the_second.clone(), true, line(7, kind));
        assert_eq!(read(with.as_bytes(), SCRIPT), copy, "{times}");
    }

    // a start of -32.76 s is written at its time
    let within = SCRIPT_TEXT.replace("0:00:03.00", "0:00:-33.24");
    assert_eq!(read(within.as_bytes(), SCRIPT), (within, false, None));
}

/// The copy cuts a cue of 2^31 ms or longer to 2^31 - 1 ms, and an event of
/// 2^31 cs or longer to 2^31 - 1 cs. It keeps what follows the end time
#[test]
fn the_copy_cuts_a_cue_too_long_for_ffmpeg() {
    let long = CUES.replace("00:00:04,000", "596:31:26,648 X1:10");
    let cut = CUES.replace("00:00:04,000", "596:31:26,647 X1:10");
    let kind = IrregularLine::LengthPastAnInt { of: SUBRIP };
    assert_eq!(read(long.as_bytes(), SUBRIP), (cut, true, line(6, kind)));
    let longest = CUES.replace("00:00:04,000", "596:31:26,647");
    assert_eq!(read(longest.as_bytes(), SUBRIP), (longest, false, None));

    let long = SCRIPT_TEXT.replace("0:00:04.00", "9999:00:00.00");
    let cut = SCRIPT_TEXT.replace("0:00:04.00", "5965:13:59.47");
    let kind = IrregularLine::LengthPastAnInt { of: SCRIPT };
    assert_eq!(read(long.as_bytes(), SCRIPT), (cut, true, line(7, kind)));
    let longest = SCRIPT_TEXT.replace("0:00:04.00", "5965:13:59.47");
    assert_eq!(read(longest.as_bytes(), SCRIPT), (longest, false, None));
}
