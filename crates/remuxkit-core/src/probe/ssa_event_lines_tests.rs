//! What the probe finds in a script that ffmpeg and mkvmerge read apart,
//! and what the muxer's track, which holds what ffmpeg reads, makes of it:
//! an event line of another form, a section that mkvmerge finds alone, an
//! event outside `[Events]`, an event's times, an event read in another
//! order of fields, and a script of which ffmpeg reads no event. Each read below was measured: the bundle's ffmpeg 9.1
//! (ffprobe's packets) and mkvmerge v100 (its blocks) read a script with
//! the line

use super::ssa_event_lines::{
    irregular_script_line, ssa_event_fields_exchanged, ssa_nothing_written,
};
use super::{IrregularLine, WhyNothingIsWritten};

/// The lines of a script ahead of its events
const HEAD: &str = "[Script Info]\r\nScriptType: v4.00+\r\n\r\n\
                    [V4+ Styles]\r\nFormat: Name, Fontname, Fontsize\r\nStyle: Default,Arial,20\r\n\r\n";

const EVENTS: &str = "[Events]\r\n";

/// The `Format:` line of ASS's order
const FORMAT: &str =
    "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n";

/// A `Format:` line that names Name ahead of Style
const SWAPPED: &str =
    "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text\r\n";

const FIRST: &str = "Dialogue: 0,0:00:01.00,0:00:02.00,Default,Bob,0,0,0,,first\r\n";

const SECOND: &str = "Dialogue: 0,0:00:03.00,0:00:04.00,Default,Ann,0,0,0,,second\r\n";

const READ_BY_FFMPEG_ALONE: Option<IrregularLine> = Some(IrregularLine::EventReadByFfmpegAlone);

const NOT_READ_BY_FFMPEG: Option<IrregularLine> = Some(IrregularLine::EventNotReadByFfmpeg);

const STARTS_BEFORE_0: Option<IrregularLine> = Some(IrregularLine::EventStartsBefore0);

const LASTS_NO_TIME: Option<IrregularLine> = Some(IrregularLine::EventLastsNoTime);

const OUTSIDE: IrregularLine = IrregularLine::EventOutsideTheEvents;

const SECTION: IrregularLine = IrregularLine::SectionLineOfAnotherForm;

/// A script of three events whose second is `line`
fn with_second_event(line: &str) -> String {
    let third = "Dialogue: 0,0:00:07.00,0:00:08.00,Default,,0,0,0,,third\r\n";

    [HEAD, EVENTS, FORMAT, FIRST, line, "\r\n", third].concat()
}

/// What `irregular_script_line` finds in `script`, by the text that the
/// found line starts with
fn found_in(script: &str) -> Option<(&str, IrregularLine)> {
    let (at, irregular) = irregular_script_line(script.as_bytes())?;

    Some((&script[at..], irregular))
}

/// An event's Start and End in centiseconds, as a reader reads them
type EventTimes = Option<(i64, i64)>;

const fn read(start: i64, end: i64) -> EventTimes {
    Some((start, end))
}

/// Each Start and End of an event, with the times in centiseconds that
/// ffmpeg reads of the event and the times mkvmerge reads of it [measured:
/// ffmpeg 9.1, mkvmerge v100]. `None` for ffmpeg where it keeps the line
/// in the script's header: a time that does not read, or an End at or
/// before the Start. `None` for mkvmerge where it leaves the event out with
/// a warning: a time that does not read, a time before 0, or an End before
/// the Start. ffmpeg 9.1 on Windows scans a number past an `int` as the
/// number less 2^32.
///
/// The last column is what the muxer's track makes of the event: left out
/// where ffmpeg does not read it, written at ffmpeg's times where mkvmerge
/// does not read them, and left out where it starts before 0. A number past
/// an `int` is found on its own (`a_time_past_an_int_is_found`)
#[rustfmt::skip]
const TIMES: [(&str, &str, EventTimes, EventTimes, Option<IrregularLine>); 21] = [
    ("0:00:03.00",         "0:00:04.50",         read(300, 450),           read(300, 450),       None),
    ("0:00:03.5",          "0:00:04.5",          read(305, 405),           read(305, 405),       None),
    ("0:00:03.500",        "0:00:04.500",        read(800, 900),           read(800, 900),       None),
    ("0:00:03",            "0:00:04",            None,                     None,                 NOT_READ_BY_FFMPEG),
    ("00:00:03.00",        "00:00:04.50",        read(300, 450),           read(300, 450),       None),
    ("00:03.00",           "00:04.50",           None,                     None,                 NOT_READ_BY_FFMPEG),
    ("0:00:03:00",         "0:00:04:50",         read(300, 450),           None,                 READ_BY_FFMPEG_ALONE),
    ("-0:00:03.00",        "0:00:04.50",         read(300, 450),           read(300, 450),       None),
    ("0:00:-03.00",        "0:00:04.50",         read(-300, 450),          None,                 STARTS_BEFORE_0),
    ("-1:00:03.00",        "0:00:04.50",         read(-359_700, 450),      None,                 STARTS_BEFORE_0),
    ("0:00:03.-50",        "0:00:04.50",         read(250, 450),           read(250, 450),       None),
    ("+0:00:03.00",        "0:00:04.50",         read(300, 450),           read(300, 450),       None),
    (" 0:00:03.00",        "0:00:04.50",         read(300, 450),           None,                 READ_BY_FFMPEG_ALONE),
    ("0:00:03.00 ",        "0:00:04.50",         None,                     None,                 NOT_READ_BY_FFMPEG),
    ("0: 00:03.00",        "0:00:04.50",         read(300, 450),           None,                 READ_BY_FFMPEG_ALONE),
    ("0:00:03.00",         "0:00:03.00",         None,                     read(300, 300),       LASTS_NO_TIME),
    ("0:00:04.50",         "0:00:03.00",         None,                     None,                 LASTS_NO_TIME),
    ("x",                  "0:00:04.50",         None,                     None,                 NOT_READ_BY_FFMPEG),
    ("",                   "0:00:04.50",         None,                     None,                 NOT_READ_BY_FFMPEG),
    ("0:75:03.00",         "0:75:04.50",         read(450_300, 450_450),   read(450_300, 450_450), None),
    ("0:00:3000000000.00", "0:00:3000000001.00", read(-129_496_729_600, -129_496_729_500),
                                                                           read(300_000_000_000, 300_000_000_100), None),
];

/// An event whose times both read alike, and that both keep, is read alike.
/// Every other event comes out as ffmpeg reads it. ffmpeg keeps the line of
/// an event it does not read in the script's header: one whose times do not
/// read, and one whose End lies at or before its Start. mkvmerge writes an
/// event whose End equals its Start. ffmpeg keeps an event that mkvmerge
/// leaves out for its times' form or its Start before 0
#[test]
fn an_event_whose_times_the_readers_read_otherwise_comes_out_as_ffmpeg_reads_it() {
    for (start, end, _, _, outcome) in TIMES {
        let line = format!("Dialogue: 0,{start},{end},Default,,0,0,0,,second");
        let script = with_second_event(&line);

        let found = found_in(&script);

        let expected = outcome.map(|outcome| (&script[script.find(&line).unwrap()..], outcome));
        assert_eq!(found, expected, "{start:?} {end:?}");
    }
}

/// ffmpeg reads no event whose layer is empty or blank, nor one without a
/// comma after its End, and keeps the line in the header. mkvmerge reads
/// each as an event [measured]. The event is left out. An indented line is
/// an event to neither. The script's lines end with an LF alone, so that
/// the End is the last text of its line
#[test]
fn an_event_that_ffmpeg_does_not_read_for_its_layer_or_its_end_is_left_out() {
    let lines = [
        "Dialogue: ,0:00:03.00,0:00:04.50,Default,,0,0,0,,empty layer",
        "Dialogue:  ,0:00:03.00,0:00:04.50,Default,,0,0,0,,blank layer",
        "Dialogue: 0,0:00:03.00,0:00:04.50",
    ];
    for line in lines {
        let script = with_second_event(line).replace("\r\n", "\n");
        let expected = Some((
            &script[script.find(line).unwrap()..],
            IrregularLine::EventNotReadByFfmpeg,
        ));
        assert_eq!(found_in(&script), expected, "{line:?}");
    }

    let indented = "  Dialogue: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,indented";
    assert_eq!(found_in(&with_second_event(indented)), None);
}

/// Each line, whether ffmpeg reads it as an event, whether mkvmerge does
/// [measured: ffmpeg 9.1, mkvmerge v100], and what the muxer's track
/// makes of it. Each reader keeps a line that is no event in the header
#[rustfmt::skip]
const EVENT_LINES: [(&str, bool, bool, Option<IrregularLine>); 10] = [
    ("Dialogue: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",  true,  true,  None),
    ("Dialogue:  0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x", true,  true,  None),
    ("Dialogue:\t0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x", true,  false, READ_BY_FFMPEG_ALONE),
    ("Dialogue:0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",   true,  false, READ_BY_FFMPEG_ALONE),
    ("dialogue: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",  false, true,  NOT_READ_BY_FFMPEG),
    ("DIALOGUE: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",  false, true,  NOT_READ_BY_FFMPEG),
    ("Comment: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",   false, false, None),
    ("comment: 0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",   false, false, None),
    ("Comment:\t0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",  false, false, None),
    ("Comment:0,0:00:03.00,0:00:04.50,Default,,0,0,0,,x",    false, false, None),
];

/// A line that ffmpeg alone reads as an event is written as one. A line
/// that mkvmerge alone reads as an event is left out. The `Comment:` lines
/// are read alike
#[test]
fn a_dialogue_line_that_one_reader_reads_as_an_event_alone_comes_out_as_ffmpeg_reads_it() {
    for (line, _, _, outcome) in EVENT_LINES {
        let script = with_second_event(line);

        let found = found_in(&script);

        let expected = outcome.map(|outcome| (&script[script.find(line).unwrap()..], outcome));
        assert_eq!(found, expected, "{line:?}");
    }
}

/// A line ahead of a script's second event, whether mkvmerge reads that
/// event, and the text of the line the probe finds, with what it is
type SectionLine = (&'static str, bool, Option<(&'static str, IrregularLine)>);

/// Scripts whose second event follows a line, whether mkvmerge reads that
/// event, where ffmpeg reads both events [measured: ffmpeg 9.1, mkvmerge
/// v100], and what the probe finds: the line, or the second event. mkvmerge
/// reads `[Events]` and the other five sections it knows after blanks, a
/// vertical tab and a form feed among them, with blanks between a name's
/// words. It does not take a no-break space for a blank. A name whose words
/// have no blank between them is no section's. A section of another name
/// does not end `[Events]`. The muxer's reads of a script take spaces and
/// tabs alone ahead of a name, and one space between its words
#[rustfmt::skip]
const SECTION_LINES: [SectionLine; 10] = [
    ("\r\n[Fonts]\r\n",                       false, Some((SECOND, OUTSIDE))),
    ("\x0B[V4+ Styles]\r\n",                  false, Some(("\x0B[V4+ Styles]", SECTION))),
    ("\x0C[Fonts]\r\n",                       false, Some(("\x0C[Fonts]", SECTION))),
    ("[V4+  Styles]\r\n",                     false, Some(("[V4+  Styles]", SECTION))),
    ("[Script\tInfo]\r\n",                    false, Some(("[Script\tInfo]", SECTION))),
    ("  [V4+ Styles]\r\n",                    false, Some((SECOND, OUTSIDE))),
    ("\u{A0}[V4+ Styles]\r\n",                true,  None),
    ("\r\n[Aegisub Project Garbage]\r\n",     true,  None),
    ("\r\n[Events]\r\n",                      true,  None),
    ("[ScriptInfo]\r\n",                      true,  None),
];

/// mkvmerge leaves out an event after a line that ends `[Events]` for it.
/// ffmpeg reads every event, and the muxer writes it. The probe finds the
/// event outside `[Events]` where the muxer's reads find the section, and
/// the line itself where they do not
#[test]
fn an_event_after_a_section_line_mkvmerge_reads_is_found() {
    for (section, _, outcome) in SECTION_LINES {
        let script = [HEAD, EVENTS, FORMAT, FIRST, section, SECOND].concat();

        let found = found_in(&script);

        let expected =
            outcome.map(|(line, outcome)| (&script[script.rfind(line).unwrap()..], outcome));
        assert_eq!(found, expected, "{section:?}");
    }
}

/// mkvmerge reads the events of a script whose `[Events]` line has a
/// vertical tab or a form feed ahead of it. The muxer's reads do not find
/// that section, so the probe finds the line. mkvmerge reads no event of a
/// script whose `[Events]` line has a no-break space ahead of it, and the
/// probe finds the first event outside `[Events]` [measured]
#[test]
fn an_events_line_with_another_blank_ahead_of_it_is_found() {
    for blank in ["\x0B", "\x0C"] {
        let script = [HEAD, blank, EVENTS, FORMAT, FIRST, SECOND].concat();
        let line = &script[script.find(blank).unwrap()..];
        assert_eq!(found_in(&script), Some((line, SECTION)));
    }

    let script = [HEAD, "\u{A0}", EVENTS, FORMAT, FIRST, SECOND].concat();
    let first = &script[script.find(FIRST).unwrap()..];
    assert_eq!(found_in(&script), Some((first, OUTSIDE)));
}

/// ffmpeg reads an event wherever it lies, and the muxer writes it.
/// mkvmerge reads the events of `[Events]` alone, and fails on an event
/// ahead of the `Format:` line of `[Events]` [measured]. An event under a
/// `Format:` line of an earlier `[Events]` section is read by both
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
    for (script, event) in [
        (&in_script_info[..], FIRST),
        (&ahead_of_format, FIRST),
        (&after_fonts, SECOND),
    ] {
        let script = script.concat();
        let line = &script[script.find(event).unwrap()..];
        assert_eq!(found_in(&script), Some((line, OUTSIDE)));
    }

    let two_sections = [HEAD, EVENTS, FORMAT, FIRST, "\r\n", EVENTS, SECOND].concat();
    assert_eq!(found_in(&two_sections), None);
    let plain = [HEAD, EVENTS, FORMAT, FIRST, SECOND].concat();
    assert_eq!(found_in(&plain), None);
}

/// ffmpeg reads no event of a line whose End lies at or before its Start
/// (`read_dialogue`, `libavformat/assdec.c`). Such a line that mkvmerge
/// reads as no event either is read alike: one with a tab after
/// `Dialogue:`, and one after `[Fonts]` [measured]
#[test]
fn a_line_that_lasts_no_time_and_that_mkvmerge_reads_as_no_event_is_read_alike() {
    let tab = "Dialogue:\t0,0:00:03.00,0:00:02.50,Default,,0,0,0,,second";
    assert_eq!(found_in(&with_second_event(tab)), None);

    let no_length = "Dialogue: 0,0:00:03.00,0:00:03.00,Default,,0,0,0,,second\r\n";
    let after_fonts = [HEAD, EVENTS, FORMAT, FIRST, "\r\n[Fonts]\r\n", no_length].concat();
    assert_eq!(found_in(&after_fonts), None);
}

/// ffmpeg reads every event's fields in ASS's order. An event that the copy
/// in ffmpeg's order does not rewrite, under a `Format:` line of another
/// order, comes out with its fields exchanged [measured]: one that starts
/// `Dialogue:` without its space, one outside `[Events]` to the muxer's
/// reads, and every event of a script whose `[Events]` line the muxer's
/// reads do not find
#[test]
fn an_event_that_ffmpeg_reads_in_another_order_than_its_format_line_is_found() {
    let tab = "Dialogue:\t0,0:00:03.00,0:00:04.00,Ann,Default,0,0,0,,second";
    let tabbed = [HEAD, EVENTS, SWAPPED, FIRST, tab, "\r\n"].concat();
    assert_eq!(
        ssa_event_fields_exchanged(tabbed.as_bytes()),
        tabbed.find(tab)
    );

    let after_fonts = [HEAD, EVENTS, SWAPPED, FIRST, "[Fonts]\r\n", SECOND].concat();
    let found = ssa_event_fields_exchanged(after_fonts.as_bytes());
    assert_eq!(found, after_fonts.find(SECOND));

    for blank in ["\x0B", "\x0C", "\u{A0}"] {
        let script = [HEAD, blank, EVENTS, SWAPPED, FIRST, SECOND].concat();
        let found = ssa_event_fields_exchanged(script.as_bytes());
        assert_eq!(found, script.find(FIRST), "{blank:?}");
    }

    // the copy rewrites each event of `[Events]`
    let rewritten = [HEAD, EVENTS, SWAPPED, FIRST, SECOND].concat();
    assert_eq!(ssa_event_fields_exchanged(rewritten.as_bytes()), None);
    // a Format line in ASS's order ahead of the event
    let ordered = [HEAD, EVENTS, FORMAT, FIRST, tab, "\r\n"].concat();
    assert_eq!(ssa_event_fields_exchanged(ordered.as_bytes()), None);
    // ffmpeg reads no event of a line that ends where it starts
    let no_length = tab.replace("0:00:04.00", "0:00:03.00");
    let unread = [HEAD, EVENTS, SWAPPED, FIRST, &no_length, "\r\n"].concat();
    assert_eq!(ssa_event_fields_exchanged(unread.as_bytes()), None);
    // no Format line of events ahead of the event
    let in_script_info = ["[Script Info]\r\n", FIRST, "\r\n", EVENTS, SWAPPED, SECOND].concat();
    assert_eq!(ssa_event_fields_exchanged(in_script_info.as_bytes()), None);
}

/// mkvmerge reads the fields of an event of `[Events]` by the `Format:`
/// line of `[Events]` (`ssa_parser_c::parse`, `src/input/subtitles.cpp`). A
/// `Format:` line of another order in another section does not change its
/// read. Where every `Format:` line of `[Events]` is in ASS's order, the
/// event is read alike [measured]
#[test]
fn an_event_under_a_format_line_of_another_section_is_read_by_its_events_format_line() {
    let styles = "[V4+ Styles]\r\n";
    let script = [HEAD, EVENTS, FORMAT, FIRST, styles, SWAPPED, EVENTS, SECOND].concat();

    assert_eq!(ssa_event_fields_exchanged(script.as_bytes()), None);
}

/// ffmpeg reads `Dialogue:` in this case alone. mkvmerge reads it in any
/// case [measured]. Nothing of a script of such events would be written.
/// The first line that mkvmerge reads as an event is named
#[test]
fn a_script_of_which_ffmpeg_reads_no_event_writes_nothing() {
    let script = [HEAD, EVENTS, FORMAT, FIRST, SECOND].concat();
    let none_read = WhyNothingIsWritten::NoneReadByFfmpeg;
    let lower = script.replace("Dialogue: ", "dialogue: ");
    let found = ssa_nothing_written(lower.as_bytes());
    assert_eq!(found, Some((lower.find("dialogue").unwrap(), none_read)));

    assert_eq!(ssa_nothing_written(script.as_bytes()), None);
}

/// A script without an event writes nothing. Its first line is named
#[test]
fn a_script_without_an_event_writes_nothing() {
    let none = Some((0, WhyNothingIsWritten::NoneInTheFile));
    let without_events = [HEAD, EVENTS, FORMAT].concat();
    assert_eq!(ssa_nothing_written(without_events.as_bytes()), none);
    let comment = "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,a comment\r\n";
    let commented = [HEAD, EVENTS, FORMAT, comment].concat();
    assert_eq!(ssa_nothing_written(commented.as_bytes()), none);
}

/// The muxer leaves out an event that starts before 0. A script whose every
/// event does writes nothing, and its first event is named. One event that
/// starts at 0 or later is written
#[test]
fn a_script_whose_every_event_starts_before_0_writes_nothing() {
    let early = "Dialogue: 0,0:00:-03.00,0:00:02.00,Default,,0,0,0,,early\r\n";
    let earlier = "Dialogue: 0,0:00:-05.00,0:00:01.00,Default,,0,0,0,,earlier\r\n";
    let script = [HEAD, EVENTS, FORMAT, early, earlier].concat();
    let before_0 = WhyNothingIsWritten::EachStartsBefore0;
    let found = ssa_nothing_written(script.as_bytes());
    assert_eq!(found, Some((script.find(early).unwrap(), before_0)));

    let one_written = [HEAD, EVENTS, FORMAT, early, earlier, SECOND].concat();
    assert_eq!(ssa_nothing_written(one_written.as_bytes()), None);
}

/// ffmpeg reads no event that ends where or before it starts. A script
/// whose every event does writes nothing, and its first event is named. One
/// event that lasts is written
#[test]
fn a_script_whose_every_event_lasts_no_time_writes_nothing() {
    let backwards = "Dialogue: 0,0:00:05.00,0:00:04.00,Default,,0,0,0,,backwards\r\n";
    let no_length = "Dialogue: 0,0:00:07.00,0:00:07.00,Default,,0,0,0,,no length\r\n";
    let script = [HEAD, EVENTS, FORMAT, backwards, no_length].concat();
    let no_time = WhyNothingIsWritten::EachLastsNoTime;
    let found = ssa_nothing_written(script.as_bytes());
    assert_eq!(found, Some((script.find(backwards).unwrap(), no_time)));

    let one_written = [HEAD, EVENTS, FORMAT, backwards, no_length, SECOND].concat();
    assert_eq!(ssa_nothing_written(one_written.as_bytes()), None);
}

/// An event at 0 is written. So is a script whose every event starts there
#[test]
fn a_script_whose_every_event_starts_at_0_is_written() {
    let at_0 = "Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,first\r\n";
    let also_at_0 = "Dialogue: 0,0:00:00.00,0:00:03.00,Default,,0,0,0,,second\r\n";
    let script = [HEAD, EVENTS, FORMAT, at_0, also_at_0].concat();

    assert_eq!(ssa_nothing_written(script.as_bytes()), None);
}

/// The copy that ffmpeg reads leaves out an event with a time past a C
/// `int`. A script whose every event has one writes nothing. A script whose
/// events are left out for two reasons names neither
#[test]
fn a_script_whose_every_event_has_a_time_past_an_int_writes_nothing() {
    let past = "Dialogue: 0,0:00:3000000000.00,0:00:3000000001.00,Default,,0,0,0,,far\r\n";
    let early = "Dialogue: 0,0:00:-03.00,0:00:02.00,Default,,0,0,0,,early\r\n";
    let script = [HEAD, EVENTS, FORMAT, past].concat();
    let too_large = WhyNothingIsWritten::EachTimeTooLarge;
    let found = ssa_nothing_written(script.as_bytes());
    assert_eq!(found, Some((script.find(past).unwrap(), too_large)));

    let both = [HEAD, EVENTS, FORMAT, early, past].concat();
    let left_out = WhyNothingIsWritten::EachLeftOut;
    let found = ssa_nothing_written(both.as_bytes());
    assert_eq!(found, Some((both.find(early).unwrap(), left_out)));
}
