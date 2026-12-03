//! A SubRip cue as ffmpeg's stream holds it, written as mkvmerge v100
//! writes it. Each input is a cue as ffmpeg n8.1 gave it on the pipe, and
//! each expected text is the block mkvmerge wrote of the same file
//! [measured]

use std::time::Duration;

use super::subrip::subrip_cue_as_mkvmerge_writes_it;

const A_SECOND: Option<Duration> = Some(Duration::from_secs(1));

fn written(text: &str) -> Option<String> {
    let cue = subrip_cue_as_mkvmerge_writes_it(text.as_bytes(), A_SECOND)?;

    Some(String::from_utf8(cue).unwrap())
}

/// ffmpeg ends each line of a cue with LF, whether the file has LF, CR LF
/// or CR. mkvmerge ends each with CR LF. Neither ends the last line
#[test]
fn each_line_of_a_cue_ends_with_cr_lf_but_the_last() {
    assert_eq!(
        written("One line\nTwo line").as_deref(),
        Some("One line\r\nTwo line")
    );
    assert_eq!(written("Third").as_deref(), Some("Third"));
    // markup is text to both
    assert_eq!(
        written("<i>Italic</i>\n<font color=\"#ff0000\">Red</font> {\\an8}top").as_deref(),
        Some("<i>Italic</i>\r\n<font color=\"#ff0000\">Red</font> {\\an8}top")
    );
}

/// mkvmerge takes spaces and tabs off both ends of each line, and keeps
/// the blanks inside a line
#[test]
fn spaces_and_tabs_at_the_ends_of_a_line_are_taken_off() {
    assert_eq!(
        written("Text with spaces   \n  Indented  ").as_deref(),
        Some("Text with spaces\r\nIndented")
    );
    assert_eq!(
        written(" \t lead and trail \t ").as_deref(),
        Some("lead and trail")
    );
    assert_eq!(
        written("two  spaces\tand tab").as_deref(),
        Some("two  spaces\tand tab")
    );
}

/// A vertical tab, a form feed, a no-break space and an ideographic space
/// stay where they are
#[test]
fn other_blanks_at_the_ends_of_a_line_stay() {
    assert_eq!(written("\u{B}vt\u{B}").as_deref(), Some("\u{B}vt\u{B}"));
    assert_eq!(written("\u{C}ff\u{C}").as_deref(), Some("\u{C}ff\u{C}"));
    assert_eq!(
        written("\u{A0}nbsp\u{A0}").as_deref(),
        Some("\u{A0}nbsp\u{A0}")
    );
    assert_eq!(
        written("\u{3000}ideo\u{3000}").as_deref(),
        Some("\u{3000}ideo\u{3000}")
    );
}

/// ffmpeg keeps a line of blanks and leaves out an empty line. mkvmerge
/// keeps a line inside the cue that its blanks leave empty, and leaves out
/// such lines at the cue's start and its end
#[test]
fn lines_of_blanks_stay_inside_a_cue_and_go_at_its_ends() {
    assert_eq!(written("A\n   \nB").as_deref(), Some("A\r\n\r\nB"));
    assert_eq!(written("A\n\t\nB").as_deref(), Some("A\r\n\r\nB"));
    assert_eq!(written("   \nAfter").as_deref(), Some("After"));
    assert_eq!(written("Third\n   ").as_deref(), Some("Third"));
}

/// mkvmerge leaves out a cue of blanks alone. ffmpeg leaves out a cue
/// without text itself
#[test]
fn a_cue_of_blanks_alone_is_left_out() {
    assert_eq!(written("   "), None);
    assert_eq!(written(" \n\t"), None);
}

/// ffmpeg gives no duration to a cue that ends where it starts, nor to a
/// last cue that ends before it starts. mkvmerge leaves both out
#[test]
fn a_cue_that_lasts_no_time_is_left_out() {
    assert_eq!(subrip_cue_as_mkvmerge_writes_it(b"Zero", None), None);
    let zero = Some(Duration::ZERO);
    assert_eq!(subrip_cue_as_mkvmerge_writes_it(b"Zero", zero), None);

    let a_millisecond = Some(Duration::from_millis(1));
    let kept = subrip_cue_as_mkvmerge_writes_it(b"Short", a_millisecond);
    assert_eq!(kept.as_deref(), Some(&b"Short"[..]));
}
