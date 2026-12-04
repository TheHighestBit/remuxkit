//! What the probe finds in a script that ffmpeg and mkvmerge read apart:
//! a CR that no LF follows, an event line of another form, a section that
//! mkvmerge finds alone, an event outside `[Events]`, and an event's times.
//! Each read below was measured: the bundle's ffmpeg 8.1.3 (ffprobe's
//! packets) and mkvmerge v100 (its blocks) read a script with the line

use super::ssa_event_lines::{
    has_a_dialogue_line_of_another_form, has_a_lone_carriage_return,
    has_a_section_line_mkvmerge_reads_alone, has_an_event_whose_times_read_otherwise,
};
use crate::mux::ssa_event_outside_the_events;

/// The lines of a script ahead of its events
const HEAD: &str = "[Script Info]\r\nScriptType: v4.00+\r\n\r\n\
                    [V4+ Styles]\r\nFormat: Name, Fontname, Fontsize\r\nStyle: Default,Arial,20\r\n\r\n";

const EVENTS: &str = "[Events]\r\n";

/// The `Format:` line of ASS's order
const FORMAT: &str =
    "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n";

const FIRST: &str = "Dialogue: 0,0:00:01.00,0:00:02.00,Default,Bob,0,0,0,,first\r\n";

const SECOND: &str = "Dialogue: 0,0:00:03.00,0:00:04.00,Default,Ann,0,0,0,,second\r\n";

/// A script of three events whose second is `line`
fn with_second_event(line: &str) -> String {
    let third = "Dialogue: 0,0:00:07.00,0:00:08.00,Default,,0,0,0,,third\r\n";

    [HEAD, EVENTS, FORMAT, FIRST, line, "\r\n", third].concat()
}

/// An event's Start and End in centiseconds, as a reader reads them
type EventTimes = Option<(i64, i64)>;

const fn read(start: i64, end: i64) -> EventTimes {
    Some((start, end))
}

/// Each Start and End of an event, with the times in centiseconds that
/// ffmpeg reads of the event and the times mkvmerge reads of it [measured:
/// ffmpeg 8.1.3, mkvmerge v100]. `None` for ffmpeg where it keeps the line
/// in the script's header. `None` for mkvmerge where it leaves the event
/// out with a warning: a time that does not read, a time before 0, or an
/// End before the Start. ffmpeg 8.1.3 on Windows scans a number past an
/// `int` as the number less 2^32
#[rustfmt::skip]
const TIMES: [(&str, &str, EventTimes, EventTimes); 21] = [
    ("0:00:03.00",         "0:00:04.50",         read(300, 450),           read(300, 450)),
    ("0:00:03.5",          "0:00:04.5",          read(305, 405),           read(305, 405)),
    ("0:00:03.500",        "0:00:04.500",        read(800, 900),           read(800, 900)),
    ("0:00:03",            "0:00:04",            None,                     None),
    ("00:00:03.00",        "00:00:04.50",        read(300, 450),           read(300, 450)),
    ("00:03.00",           "00:04.50",           None,                     None),
    ("0:00:03:00",         "0:00:04:50",         read(300, 450),           None),
    ("-0:00:03.00",        "0:00:04.50",         read(300, 450),           read(300, 450)),
    ("0:00:-03.00",        "0:00:04.50",         read(-300, 450),          None),
    ("-1:00:03.00",        "0:00:04.50",         read(-359_700, 450),      None),
    ("0:00:03.-50",        "0:00:04.50",         read(250, 450),           read(250, 450)),
    ("+0:00:03.00",        "0:00:04.50",         read(300, 450),           read(300, 450)),
    (" 0:00:03.00",        "0:00:04.50",         read(300, 450),           None),
    ("0:00:03.00 ",        "0:00:04.50",         None,                     None),
    ("0: 00:03.00",        "0:00:04.50",         read(300, 450),           None),
    ("0:00:03.00",         "0:00:03.00",         read(300, 300),           read(300, 300)),
    ("0:00:04.50",         "0:00:03.00",         read(450, 300),           None),
    ("x",                  "0:00:04.50",         None,                     None),
    ("",                   "0:00:04.50",         None,                     None),
    ("0:75:03.00",         "0:75:04.50",         read(450_300, 450_450),   read(450_300, 450_450)),
    ("0:00:3000000000.00", "0:00:3000000001.00", read(-129_496_729_600, -129_496_729_500),
                                                                           read(300_000_000_000, 300_000_000_100)),
];

/// An event whose times both read alike, and that mkvmerge keeps, is read
/// alike. An End equal to the Start is kept by both. Every other event is
/// read otherwise, also one that neither reads: ffmpeg keeps its line in
/// the script's header, and mkvmerge leaves it out
#[test]
fn an_event_whose_times_the_readers_read_otherwise_is_found() {
    for (start, end, ffmpeg, mkvmerge) in TIMES {
        let line = format!("Dialogue: 0,{start},{end},Default,,0,0,0,,second");
        let alike = ffmpeg.is_some() && ffmpeg == mkvmerge;
        let script = with_second_event(&line);

        let found = has_an_event_whose_times_read_otherwise(script.as_bytes());

        assert_eq!(found, !alike, "{start:?} {end:?}");
    }
}

/// ffmpeg reads no event whose layer is empty or blank, nor one without a
/// comma after its End, and keeps the line in the header. mkvmerge reads
/// each as an event [measured]. An indented line is an event to neither.
/// The script's lines end with an LF alone, so that the End is the last
/// text of its line
#[test]
fn an_event_that_ffmpeg_does_not_read_for_its_layer_or_its_end_is_found() {
    let lines = [
        "Dialogue: ,0:00:03.00,0:00:04.50,Default,,0,0,0,,empty layer",
        "Dialogue:  ,0:00:03.00,0:00:04.50,Default,,0,0,0,,blank layer",
        "Dialogue: 0,0:00:03.00,0:00:04.50",
    ];
    for line in lines {
        let script = with_second_event(line).replace("\r\n", "\n");
        assert!(
            has_an_event_whose_times_read_otherwise(script.as_bytes()),
            "{line:?}"
        );
    }

    let indented = "  Dialogue: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,indented";
    let script = with_second_event(indented);
    assert!(!has_an_event_whose_times_read_otherwise(script.as_bytes()));
}

/// Each line, whether ffmpeg reads it as an event, and whether mkvmerge
/// does [measured: ffmpeg 8.1.3, mkvmerge v100]. Each reader keeps a line
/// that is no event in the header
const EVENT_LINES: [(&str, bool, bool); 10] = [
    (
        "Dialogue: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        true,
        true,
    ),
    (
        "Dialogue:  0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        true,
        true,
    ),
    (
        "Dialogue:\t0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        true,
        false,
    ),
    (
        "Dialogue:0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        true,
        false,
    ),
    (
        "dialogue: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        false,
        true,
    ),
    (
        "DIALOGUE: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        false,
        true,
    ),
    (
        "Comment: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        false,
        false,
    ),
    (
        "comment: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        false,
        false,
    ),
    (
        "Comment:\t0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        false,
        false,
    ),
    (
        "Comment:0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",
        false,
        false,
    ),
];

/// A line that one reader reads as an event and the other does not is a
/// `Dialogue:` line of another form. The `Comment:` lines are read alike
#[test]
fn a_dialogue_line_that_one_reader_reads_as_an_event_alone_is_found() {
    for (line, ffmpeg, mkvmerge) in EVENT_LINES {
        let script = with_second_event(line);

        let found = has_a_dialogue_line_of_another_form(script.as_bytes());

        assert_eq!(found, ffmpeg != mkvmerge, "{line:?}");
    }
}

/// Scripts whose second event follows a line, and whether mkvmerge reads
/// that event, where ffmpeg reads both events [measured: ffmpeg 8.1.3,
/// mkvmerge v100]. mkvmerge reads `[Events]` and the other five sections it
/// knows after blanks, a vertical tab and a form feed among them, with
/// blanks between a name's words. It does not take a no-break space for a
/// blank. A name whose words have no blank between them is no section's.
/// A section of another name does not end `[Events]`
const SECTION_LINES: [(&str, bool); 10] = [
    ("\r\n[Fonts]\r\n", false),
    ("\x0B[V4+ Styles]\r\n", false),
    ("\x0C[Fonts]\r\n", false),
    ("[V4+  Styles]\r\n", false),
    ("[Script\tInfo]\r\n", false),
    ("  [V4+ Styles]\r\n", false),
    ("\u{A0}[V4+ Styles]\r\n", true),
    ("\r\n[Aegisub Project Garbage]\r\n", true),
    ("\r\n[Events]\r\n", true),
    ("[ScriptInfo]\r\n", true),
];

/// mkvmerge leaves out an event after a line that ends `[Events]` for it.
/// ffmpeg reads every event. The probe finds the event outside `[Events]`
/// where the muxer's reads find the section, and the line itself where they
/// do not
#[test]
fn an_event_after_a_section_line_mkvmerge_reads_is_found() {
    for (section, read_by_mkvmerge) in SECTION_LINES {
        let script = [HEAD, EVENTS, FORMAT, FIRST, section, SECOND].concat();

        let found = ssa_event_outside_the_events(script.as_bytes())
            || has_a_section_line_mkvmerge_reads_alone(script.as_bytes());

        assert_eq!(found, !read_by_mkvmerge, "{section:?}");
    }
}

/// mkvmerge reads the events of a script whose `[Events]` line has a
/// vertical tab or a form feed ahead of it. The muxer's reads do not find
/// that section, so the probe finds the line. mkvmerge reads no event of a
/// script whose `[Events]` line has a no-break space ahead of it, and the
/// probe finds each event outside `[Events]` [measured]
#[test]
fn an_events_line_with_another_blank_ahead_of_it_is_found() {
    for blank in ["\x0B", "\x0C"] {
        let script = [HEAD, blank, EVENTS, FORMAT, FIRST, SECOND].concat();
        assert!(has_a_section_line_mkvmerge_reads_alone(script.as_bytes()));
    }

    let script = [HEAD, "\u{A0}", EVENTS, FORMAT, FIRST, SECOND].concat();
    assert!(ssa_event_outside_the_events(script.as_bytes()));
    assert!(!has_a_section_line_mkvmerge_reads_alone(script.as_bytes()));
}

/// ffmpeg reads an event wherever it lies. mkvmerge reads the events of
/// `[Events]` alone, and fails on an event ahead of the `Format:` line of
/// `[Events]` [measured]. An event under a `Format:` line of an earlier
/// `[Events]` section is read by both
#[test]
fn an_event_outside_the_events_or_ahead_of_their_format_line_is_found() {
    let in_script_info = [
        "[Script Info]\r\nScriptType: v4.00+\r\n",
        FIRST,
        "\r\n[V4+ Styles]\r\nFormat: Name, Fontname, Fontsize\r\nStyle: Default,Arial,20\r\n\r\n",
        EVENTS,
        FORMAT,
        SECOND,
    ];
    let ahead_of_format = [HEAD, EVENTS, FIRST, FORMAT, SECOND];
    let after_fonts = [HEAD, EVENTS, FORMAT, FIRST, "\r\n[Fonts]\r\n", SECOND];
    for script in [&in_script_info[..], &ahead_of_format, &after_fonts] {
        assert!(ssa_event_outside_the_events(script.concat().as_bytes()));
    }

    let two_sections = [HEAD, EVENTS, FORMAT, FIRST, "\r\n", EVENTS, SECOND].concat();
    assert!(!ssa_event_outside_the_events(two_sections.as_bytes()));
    let plain = [HEAD, EVENTS, FORMAT, FIRST, SECOND].concat();
    assert!(!ssa_event_outside_the_events(plain.as_bytes()));
    assert!(!has_a_section_line_mkvmerge_reads_alone(plain.as_bytes()));
}

/// A CR that no LF follows: alone in a line, ahead of another CR, and at the
/// text's end. A CR LF and an LF alone are line ends
#[test]
fn a_carriage_return_that_no_line_feed_follows_is_found() {
    for text in ["a\rb\r\n", "a\r\r\nb\r\n", "a\r\nb\r"] {
        assert!(has_a_lone_carriage_return(text.as_bytes()), "{text:?}");
    }

    for text in ["a\r\nb\r\n", "a\nb\n", "a\r\nb"] {
        assert!(!has_a_lone_carriage_return(text.as_bytes()), "{text:?}");
    }
}
