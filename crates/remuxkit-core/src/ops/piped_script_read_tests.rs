//! SSA and ASS scripts with a line that ffmpeg's reader reads unlike
//! mkvmerge's, taken through the probe, the plan and the mux, in ASS's
//! order of fields and in another order, which ffmpeg reads through a copy
//! in its order. remuxkit's muxer writes what ffmpeg reads, with a warning
//! that names the line. A line that would break the track refuses the job
//! before it starts. What each reader makes of each line was measured with
//! ffmpeg 9.1 and mkvmerge v100, and each expected event is worked out
//! from the script by ffmpeg's reading (`IrregularLine`). A script that the
//! copy changes is written as the same script fixed by hand
//! (`assert_written_as_fixed`)

use super::piped_text_read_tests::{
    Block, assert_refused, assert_written, assert_written_as_fixed, block, each_encoding, line,
    outcome_of,
};
use crate::probe::{IrregularLine, SubtitleText, WhyNothingIsWritten};

/// The lines of a script ahead of its events
const HEAD: &str = "[Script Info]\r\nScriptType: v4.00+\r\n\r\n\
                    [V4+ Styles]\r\nFormat: Name, Fontname, Fontsize\r\nStyle: Default,Arial,20\r\n\r\n";

/// How the fields of a script's events are ordered
#[derive(Clone, Copy)]
enum Order {
    /// ASS's order
    Ass,
    /// Name ahead of Style, which ffmpeg reads through a copy in its order
    NameFirst,
}

const BOTH_ORDERS: [Order; 2] = [Order::Ass, Order::NameFirst];

/// An event line of `order` with this layer, these times, this speaker's
/// name and this text, in the style `Default`
fn event(order: Order, layer: &str, times: (&str, &str), name: &str, text: &str) -> String {
    let (start, end) = times;
    match order {
        Order::Ass => format!("Dialogue: {layer},{start},{end},Default,{name},0,0,0,,{text}"),
        Order::NameFirst => format!("Dialogue: {layer},{start},{end},{name},Default,0,0,0,,{text}"),
    }
}

/// The three events of the tests' scripts, in `order`. The third holds a
/// letter beyond ASCII
fn events(order: Order) -> [String; 3] {
    [
        event(
            order,
            "0",
            ("0:00:01.00", "0:00:02.00"),
            "Bob",
            "hello, world",
        ),
        event(order, "0", ("0:00:03.00", "0:00:04.00"), "Ann", "second"),
        event(order, "0", ("0:00:05.00", "0:00:06.00"), "Cy", "caf\u{E9}"),
    ]
}

/// The `Format:` line of the events of `order`
fn format_line(order: Order) -> &'static str {
    match order {
        Order::Ass => {
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text"
        }
        Order::NameFirst => {
            "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text"
        }
    }
}

/// A script of `lines` after `HEAD`, each ending with CR LF. `[Events]` is
/// line 8 of such a script, its `Format:` line 9, and its events lines 10,
/// 11 and 12
fn script(lines: &[&str]) -> String {
    let lines: String = lines.iter().map(|line| format!("{line}\r\n")).collect();

    format!("{HEAD}{lines}")
}

/// The script of `order` whose event `which`, from 0, is `with`
fn script_with(order: Order, which: usize, with: &str) -> String {
    let mut events = events(order);
    events[which] = with.to_owned();

    script(&[
        "[Events]",
        format_line(order),
        &events[0],
        &events[1],
        &events[2],
    ])
}

/// That nothing of a script would be written, for `why`
fn nothing_written(why: WhyNothingIsWritten) -> IrregularLine {
    IrregularLine::NothingWritten {
        of: SubtitleText::Script,
        why,
    }
}

/// The events of the scripts as mkvmerge writes them, each by its read
/// order
fn written(read_order: u32, which: usize) -> Block {
    let (at, name, text) = [
        (1000, "Bob", "hello, world"),
        (3000, "Ann", "second"),
        (5000, "Cy", "caf\u{E9}"),
    ][which];

    block(
        at,
        1000,
        &format!("{read_order},0,Default,{name},0,0,0,,{text}"),
    )
}

/// The three events as mkvmerge writes them
fn all_written() -> [Block; 3] {
    [written(0, 0), written(1, 1), written(2, 2)]
}

/// The first and the third event as mkvmerge writes them, where ffmpeg
/// reads no second event
fn second_left_out() -> [Block; 2] {
    [written(0, 0), written(1, 2)]
}

/// A script that both readers read alike goes to the muxer without a
/// warning, in either order and in each encoding
#[test]
fn a_script_read_alike_is_written_without_a_warning() {
    for order in BOTH_ORDERS {
        let script = script_with(order, 0, &events(order)[0]);
        for bytes in each_encoding(&script) {
            let outcome = outcome_of("in.ass", &bytes);
            assert_eq!(outcome.found, None);
            assert_eq!(outcome.warned, []);
            assert_eq!(outcome.written.unwrap().0, all_written());
        }
    }
}

/// ffmpeg's reader of scripts ends a line at a NUL, and stops at one that
/// starts a line [measured]. The copy that ffmpeg reads leaves out each
/// NUL, and the script is written as the script without them
#[test]
fn a_nul_in_a_script_is_left_out() {
    for order in BOTH_ORDERS {
        let fixed = script_with(order, 0, &events(order)[0]);
        let with = fixed.replace("hello", "hel\0lo");
        let found = line(10, IrregularLine::Nul);
        assert_written_as_fixed("in.ass", &with, &fixed, found, &all_written());
    }

    let fixed = script_with(Order::Ass, 1, &events(Order::Ass)[1]);
    let at_a_line_start = fixed.replace("Dialogue: 0,0:00:03", "\0Dialogue: 0,0:00:03");
    let found = line(11, IrregularLine::Nul);
    assert_written_as_fixed("in.ass", &at_a_line_start, &fixed, found, &all_written());
}

/// ffmpeg's reader of scripts ends a line at an LF alone. mkvmerge ends a
/// line at a CR that no LF follows too. The copy that ffmpeg reads has an
/// LF after such a CR, and a script whose lines end with a CR alone is
/// written as mkvmerge writes it, without a warning [measured]
#[test]
fn a_script_whose_lines_end_with_a_carriage_return_alone_is_written_as_mkvmerge_writes_it() {
    for order in BOTH_ORDERS {
        let script = script_with(order, 0, &events(order)[0]).replace("\r\n", "\r");
        for bytes in each_encoding(&script) {
            let outcome = outcome_of("in.ass", &bytes);
            assert_eq!(outcome.found, None);
            assert_eq!(outcome.warned, []);
            assert_eq!(outcome.written.unwrap().0, all_written());
        }
    }
}

/// mkvmerge ends a line at a CR inside it, and at a run of CRs in a script
/// whose first line end holds an LF. A CR at the script's end ends its last
/// line. The copy that ffmpeg reads ends each line there too, and the
/// script is written as mkvmerge writes it, without a warning [measured]
#[test]
fn a_carriage_return_inside_a_line_ends_the_line_as_mkvmerge_ends_it() {
    let events = events(Order::Ass);
    let format = format_line(Order::Ass);
    let cut = script_with(Order::Ass, 0, &events[0].replace("hello", "hel\rlo"));
    let blocks = [
        block(1000, 1000, "0,0,Default,Bob,0,0,0,,hel"),
        written(1, 1),
        written(2, 2),
    ];
    let outcome = outcome_of("in.ass", cut.as_bytes());
    assert_eq!((outcome.found, outcome.warned), (None, vec![]));
    assert_eq!(outcome.written.unwrap().0, blocks);

    let joined = format!("{}\r{}", events[0], events[1]);
    let crs = format!("{}\r\r{}", events[0], events[1]);
    let scripts = [
        script(&["[Events]", format, &joined, &events[2]]),
        script(&["[Events]", format, &crs, &events[2]]),
        format!("{}\r", script_with(Order::Ass, 0, &events[0])),
        script_with(Order::Ass, 0, &events[0]).replace("\r\n", "\r\r\n"),
        script_with(Order::Ass, 0, &events[0]).replace("v4.00+\r\n", "v4.00+\rPlayResX: 640\r\n"),
    ];
    for script in scripts {
        for bytes in each_encoding(&script) {
            let outcome = outcome_of("in.ass", &bytes);
            assert_eq!(
                (outcome.found, outcome.warned),
                (None, vec![]),
                "{script:?}"
            );
            assert_eq!(outcome.written.unwrap().0, all_written(), "{script:?}");
        }
    }
}

/// ffmpeg reads `Dialogue:` with a tab or no blank after it as an event.
/// mkvmerge keeps the line in the header [measured]. In ASS's order the
/// event is written. In another order the copy does not rewrite the line,
/// and ffmpeg would read its Style and Name exchanged: the job is refused
#[test]
fn a_dialogue_line_without_its_space_is_written_or_refused_by_its_order() {
    for (after, encodings) in [("\t", 3), ("", 1)] {
        let second = events(Order::Ass)[1].replace("Dialogue: ", &format!("Dialogue:{after}"));
        let script = script_with(Order::Ass, 1, &second);
        let files = &each_encoding(&script)[..encodings];
        let found = line(11, IrregularLine::EventReadByFfmpegAlone);
        assert_written("in.ass", files, found, (&all_written(), 0));

        let second =
            events(Order::NameFirst)[1].replace("Dialogue: ", &format!("Dialogue:{after}"));
        let script = script_with(Order::NameFirst, 1, &second);
        let files = &each_encoding(&script)[..encodings];
        let found = line(11, IrregularLine::EventFieldsExchanged);
        assert_refused("in.ass", files, found);
    }
}

/// mkvmerge reads `dialogue: ` in any case as an event. ffmpeg keeps the
/// line in the header [measured]: in ASS's order the event is left out. The
/// copy in ffmpeg's order writes the line as `Dialogue: `, and the event is
/// written as mkvmerge writes it
#[test]
fn a_dialogue_line_in_another_case_is_left_out_or_read_through_the_copy() {
    let second = events(Order::Ass)[1].replace("Dialogue: ", "dialogue: ");
    let script = script_with(Order::Ass, 1, &second);
    let found = line(11, IrregularLine::EventNotReadByFfmpeg);
    assert_written(
        "in.ass",
        &each_encoding(&script),
        found,
        (&second_left_out(), 0),
    );

    let second = events(Order::NameFirst)[1].replace("Dialogue: ", "dialogue: ");
    let script = script_with(Order::NameFirst, 1, &second);
    for bytes in each_encoding(&script) {
        let outcome = outcome_of("in.ass", &bytes);
        assert_eq!(outcome.found, None);
        assert_eq!(outcome.written.unwrap().0, all_written());
    }
}

/// ffmpeg reads an event wherever it lies. mkvmerge keeps an event of
/// `[Script Info]` in the header, and fails on an event ahead of the
/// `Format:` line of `[Events]` [measured]. Both are written as events
#[test]
fn an_event_outside_the_events_is_written_as_an_event() {
    let found = line(3, IrregularLine::EventOutsideTheEvents);
    for order in BOTH_ORDERS {
        let info = event(order, "0", ("0:00:00.50", "0:00:00.80"), "Dee", "in info");
        let with = script_with(order, 0, &events(order)[0])
            .replace("v4.00+\r\n", &format!("v4.00+\r\n{info}\r\n"));
        // ffmpeg reads the event's fields in ASS's order
        let style_and_name = match order {
            Order::Ass => "Default,Dee",
            Order::NameFirst => "Dee,Default",
        };
        let first = block(500, 300, &format!("0,0,{style_and_name},0,0,0,,in info"));
        let [one, two, three] = all_written();
        let renumbered = |(at, lasts, text): Block, read_order: &str| {
            (at, lasts, format!("{read_order}{}", &text[1..]))
        };
        let blocks = [
            first,
            renumbered(one, "1"),
            renumbered(two, "2"),
            renumbered(three, "3"),
        ];
        let files = &each_encoding(&with)[..];
        assert_written("in.ass", files, found, (&blocks, 0));
    }

    let events = events(Order::Ass);
    let ahead = script(&[
        "[Events]",
        &events[0],
        format_line(Order::Ass),
        &events[1],
        &events[2],
    ]);
    let found = line(9, IrregularLine::EventOutsideTheEvents);
    assert_written("in.ass", &[ahead.into_bytes()], found, (&all_written(), 0));
}

/// The copy in ffmpeg's order rewrites the events of `[Events]` alone. An
/// event after `[Fonts]`, every event of a script whose `[Events]` line
/// has a no-break space ahead of it, and an event ahead of the `Format:`
/// line refuse a script in another order: ffmpeg would read their fields
/// exchanged [measured]. In ASS's order each is written
#[test]
fn an_event_outside_the_events_of_a_script_in_another_order_is_refused() {
    for order in BOTH_ORDERS {
        let events = events(order);
        let after_fonts = script(&[
            "[Events]",
            format_line(order),
            &events[0],
            &events[1],
            "[Fonts]",
            &events[2],
        ]);
        let no_break = script(&[
            "\u{A0}[Events]",
            format_line(order),
            &events[0],
            &events[1],
            &events[2],
        ]);
        match order {
            Order::Ass => {
                let found = line(13, IrregularLine::EventOutsideTheEvents);
                assert_written(
                    "in.ass",
                    &[after_fonts.into_bytes()],
                    found,
                    (&all_written(), 0),
                );
                let found = line(10, IrregularLine::EventOutsideTheEvents);
                let files = &each_encoding(&no_break)[..2];
                assert_written("in.ass", files, found, (&all_written(), 0));
            }
            Order::NameFirst => {
                let found = line(13, IrregularLine::EventFieldsExchanged);
                assert_refused("in.ass", &[after_fonts.into_bytes()], found);
                let found = line(10, IrregularLine::EventFieldsExchanged);
                assert_refused("in.ass", &each_encoding(&no_break)[..2], found);
            }
        }
    }

    let events = events(Order::NameFirst);
    let ahead = script(&[
        "[Events]",
        &events[0],
        format_line(Order::NameFirst),
        &events[1],
        &events[2],
    ]);
    let found = line(9, IrregularLine::EventAheadOfTheFormatLine);
    assert_refused("in.ass", &[ahead.into_bytes()], found);
}

/// mkvmerge takes a section's name after a vertical tab or a form feed for
/// a section. The muxer's reads of a script do not [measured]. A section
/// line inside `[Events]` leaves the events after it to the muxer, where
/// mkvmerge leaves them out. An `[Events]` line of such a form leaves every
/// event of a script in another order without its copy, and its fields
/// exchanged: the job is refused
#[test]
fn a_section_line_of_another_form_is_written_or_refused_by_its_place() {
    let found = line(11, IrregularLine::SectionLineOfAnotherForm);
    for order in BOTH_ORDERS {
        let events = events(order);
        let inside = script(&[
            "[Events]",
            format_line(order),
            &events[0],
            "\x0B[V4+ Styles]",
            &events[1],
            &events[2],
        ]);
        let blocks = [written(0, 0), written(1, 1), written(2, 2)];
        assert_written("in.ass", &each_encoding(&inside), found, (&blocks, 0));
    }

    for blank in ["\x0B", "\x0C"] {
        let events_line = format!("{blank}[Events]");
        let ass = events(Order::Ass);
        let ordered = script(&[
            &events_line,
            format_line(Order::Ass),
            &ass[0],
            &ass[1],
            &ass[2],
        ]);
        let found = line(8, IrregularLine::SectionLineOfAnotherForm);
        assert_written(
            "in.ass",
            &[ordered.into_bytes()],
            found,
            (&all_written(), 0),
        );

        let swapped = events(Order::NameFirst);
        let lines = [
            &events_line,
            format_line(Order::NameFirst),
            &swapped[0],
            &swapped[1],
            &swapped[2],
        ];
        let found = line(10, IrregularLine::EventFieldsExchanged);
        assert_refused("in.ass", &each_encoding(&script(&lines)), found);
    }
}

/// ffmpeg reads no event that ends where or before it starts, and keeps the
/// line in the header. The event is left out. mkvmerge leaves out one that
/// ends before it starts. It writes one that ends where it starts, with a
/// length of 0 [measured]
#[test]
fn an_event_that_ends_where_or_before_it_starts_is_left_out() {
    let found = line(11, IrregularLine::EventLastsNoTime);
    for order in BOTH_ORDERS {
        for end in ["0:00:02.50", "0:00:03.00"] {
            let second = event(order, "0", ("0:00:03.00", end), "Ann", "second");
            let script = script_with(order, 1, &second);
            let files = &each_encoding(&script)[..];
            assert_written("in.ass", files, found, (&second_left_out(), 0));
        }
    }
}

/// ffmpeg reads no event of a script whose every event ends where or before
/// it starts. The track would be empty. The job is refused before it
/// starts, by the script's first event. With one event that lasts, that
/// event is written, and the job warns of the first event that does not
#[test]
fn a_script_whose_every_event_lasts_no_time_is_refused() {
    let found = line(10, nothing_written(WhyNothingIsWritten::EachLastsNoTime));
    let warned = line(10, IrregularLine::EventLastsNoTime);
    for order in BOTH_ORDERS {
        let backwards = event(order, "0", ("0:00:03.00", "0:00:02.50"), "Ann", "backwards");
        let no_length = event(order, "0", ("0:00:04.00", "0:00:04.00"), "Bob", "no length");
        let format = format_line(order);
        let every = script(&["[Events]", format, &backwards, &no_length]);
        assert_refused("in.ass", &each_encoding(&every), found);

        let third = &events(order)[2];
        let with_one = script(&["[Events]", format, &backwards, &no_length, third]);
        let blocks = [written(0, 2)];
        assert_written("in.ass", &[with_one.into_bytes()], warned, (&blocks, 0));
    }
}

/// ffmpeg's stream has an event that starts before 0 there, and the muxer
/// leaves it out. mkvmerge leaves it out too [measured]
#[test]
fn an_event_that_starts_before_0_is_left_out() {
    for order in BOTH_ORDERS {
        let second = event(order, "0", ("0:00:-03.00", "0:00:04.00"), "Ann", "second");
        let script = script_with(order, 1, &second);
        let found = line(11, IrregularLine::EventStartsBefore0);
        let blocks = [written(0, 0), written(2, 2)];
        assert_written("in.ass", &each_encoding(&script), found, (&blocks, 1));
    }
}

/// ffmpeg keeps in the header an event whose Start it does not read, one of
/// an empty layer, and one without a comma after its End. The event is left
/// out. mkvmerge leaves out the first, and writes the others [measured]
#[test]
fn an_event_line_that_ffmpeg_does_not_read_is_left_out() {
    let found = line(11, IrregularLine::EventNotReadByFfmpeg);
    for order in BOTH_ORDERS {
        let unread = event(order, "0", ("x", "0:00:04.00"), "Ann", "second");
        let empty_layer = event(order, "", ("0:00:03.00", "0:00:04.00"), "Ann", "second");
        for second in [unread, empty_layer] {
            let script = script_with(order, 1, &second);
            let files = &each_encoding(&script)[..];
            assert_written("in.ass", files, found, (&second_left_out(), 0));
        }
    }

    let no_comma = script_with(Order::Ass, 1, "Dialogue: 0,0:00:03.00,0:00:04.00");
    assert_written(
        "in.ass",
        &[no_comma.into_bytes()],
        found,
        (&second_left_out(), 0),
    );
}

/// The copy in ffmpeg's order fills each field an event does not have, so
/// ffmpeg reads an event of a script in another order without a comma after
/// its End as mkvmerge reads it [measured]
#[test]
fn an_event_without_a_comma_after_its_end_is_read_through_the_copy() {
    let script = script_with(Order::NameFirst, 1, "Dialogue: 0,0:00:03.00,0:00:04.00");

    let outcome = outcome_of("in.ass", script.as_bytes());

    assert_eq!(outcome.found, None);
    let blocks = [
        written(0, 0),
        block(3000, 1000, "1,0,,,,,,,"),
        written(2, 2),
    ];
    assert_eq!(outcome.written.unwrap().0, blocks);
}

/// ffmpeg reads a time with a colon ahead of its centiseconds, or a blank
/// ahead of its hours. mkvmerge leaves such an event out [measured]. The
/// event is written at ffmpeg's times
#[test]
fn an_event_whose_times_mkvmerge_does_not_read_is_written_at_ffmpegs_times() {
    let found = line(11, IrregularLine::EventReadByFfmpegAlone);
    for order in BOTH_ORDERS {
        for times in [("0:00:03:00", "0:00:04:00"), (" 0:00:03.00", "0:00:04.00")] {
            let second = event(order, "0", times, "Ann", "second");
            let script = script_with(order, 1, &second);
            assert_written("in.ass", &[script.into_bytes()], found, (&all_written(), 0));
        }
    }
}

/// ffmpeg 9.1 on Windows scans a number past an `int` as the number less
/// 2^32, and writes the event out of its place [measured]. Another C
/// library reads it otherwise. The copy that ffmpeg reads leaves the event
/// out, and the script is written as the script without it
#[test]
fn an_event_with_a_time_past_an_int_is_left_out() {
    for order in BOTH_ORDERS {
        let times = ("0:00:3000000000.00", "0:00:3000000001.00");
        let past = event(order, "0", times, "Ann", "second");
        let with = script_with(order, 1, &past);
        let events = events(order);
        let fixed = script(&["[Events]", format_line(order), &events[0], &events[2]]);
        let found = line(
            11,
            IrregularLine::TimePastAnInt {
                of: SubtitleText::Script,
            },
        );
        assert_written_as_fixed("in.ass", &with, &fixed, found, &second_left_out());
    }
}

/// ffmpeg holds an event's length in a C `int` of centiseconds. A length of
/// 2^31 cs or more passes it. ffmpeg takes such an event to end before it
/// starts, and reads no event of it [measured]. The copy that ffmpeg reads
/// cuts the length to 2^31 - 1 cs, and the script is written as the script
/// with that End
#[test]
fn an_event_too_long_for_ffmpeg_is_cut_to_the_longest_length_it_reads() {
    for order in BOTH_ORDERS {
        let long = event(order, "0", ("0:00:03.00", "9999:00:00.00"), "Ann", "second");
        let cut = event(order, "0", ("0:00:03.00", "5965:13:59.47"), "Ann", "second");
        let with = script_with(order, 1, &long);
        let fixed = script_with(order, 1, &cut);
        let found = line(
            11,
            IrregularLine::LengthPastAnInt {
                of: SubtitleText::Script,
            },
        );
        let blocks = [
            written(0, 0),
            block(3000, 21_474_836_470, "1,0,Default,Ann,0,0,0,,second"),
            written(2, 2),
        ];
        assert_written_as_fixed("in.ass", &with, &fixed, found, &blocks);
    }
}

/// An event at 0 is written without a warning. So is a script whose every
/// event starts there [measured]
#[test]
fn a_script_whose_every_event_starts_at_0_is_written() {
    let first = event(Order::Ass, "0", ("0:00:00.00", "0:00:01.00"), "Bob", "a");
    let second = event(Order::Ass, "0", ("0:00:00.00", "0:00:02.00"), "Ann", "b");
    let script = script(&["[Events]", format_line(Order::Ass), &first, &second]);

    let outcome = outcome_of("in.ass", script.as_bytes());

    assert_eq!((outcome.found, outcome.warned), (None, vec![]));
    let blocks = [
        block(0, 1000, "0,0,Default,Bob,0,0,0,,a"),
        block(0, 2000, "1,0,Default,Ann,0,0,0,,b"),
    ];
    assert_eq!(outcome.written.unwrap().0, blocks);
}

/// ffmpeg writes the layer it reads as a number: `5` of `05`, `+5`, ` 5` and
/// `5x`, and `0` of `Marked=0` [measured]. The copy in ffmpeg's order keeps
/// the layer as the script has it, and the event is written without a
/// warning. mkvmerge writes the layer as it is
#[test]
fn a_layer_that_ffmpeg_writes_as_a_number_is_written_without_a_warning() {
    for (layer, number) in [("05", 5), ("+5", 5), (" 5", 5), ("5x", 5), ("Marked=0", 0)] {
        for order in BOTH_ORDERS {
            let second = event(order, layer, ("0:00:03.00", "0:00:04.00"), "Ann", "second");
            let script = script_with(order, 1, &second);

            let outcome = outcome_of("in.ass", script.as_bytes());

            assert_eq!(outcome.found, None, "{layer:?}");
            assert_eq!(outcome.warned, [], "{layer:?}");
            let text = format!("1,{number},Default,Ann,0,0,0,,second");
            let blocks = [written(0, 0), block(3000, 1000, &text), written(2, 2)];
            assert_eq!(outcome.written.unwrap().0, blocks, "{layer:?}");
        }
    }
}

/// The copy in ffmpeg's order cannot be made of a script whose `Format:`
/// line names no Start or no End, puts the times after the text or last,
/// puts the layer last, or that differs from the `Format:` line before it
/// in naming a layer. mkvmerge writes such a script's events, or none of
/// them where it names no Start or End [measured]. The job is refused, by
/// the line
#[test]
fn a_script_whose_events_cannot_be_put_in_ffmpegs_order_is_refused() {
    let found = line(9, IrregularLine::FormatLineFfmpegCannotRead);
    for names in [
        "Layer, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        "Layer, Start, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        "Text, Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect",
        "Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text, Start, End",
        "Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text, Layer",
        "Style, Start, End",
    ] {
        let format = format!("Format: {names}");
        let script = script(&["[Events]", &format, "Dialogue: 0,0:00:01.00,0:00:02.00,x"]);
        assert_refused("in.ass", &each_encoding(&script)[..2], found);
    }

    let events = events(Order::Ass);
    let without_layer = "Format: Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let differing = script(&[
        "[Events]",
        format_line(Order::Ass),
        &events[0],
        without_layer,
        "Dialogue: 0:00:03.00,0:00:04.00,Default,Ann,0,0,0,,second",
    ]);
    let found = line(11, IrregularLine::FormatLineFfmpegCannotRead);
    assert_refused("in.ass", &[differing.into_bytes()], found);
}

/// A script without an event would give an empty track, which verify
/// fails [measured]. The job is refused before it starts, and names the
/// script's first line. With one event the script is written
#[test]
fn a_script_without_an_event_is_refused() {
    let format = format_line(Order::Ass);
    let without = script(&["[Events]", format]);
    let found = line(1, nothing_written(WhyNothingIsWritten::NoneInTheFile));
    assert_refused("in.ass", &each_encoding(&without)[..2], found);

    let events = events(Order::Ass);
    let with_one = script(&["[Events]", format, &events[2]]);
    let outcome = outcome_of("in.ass", with_one.as_bytes());
    assert_eq!(outcome.found, None);
    assert_eq!(outcome.written.unwrap().0, [written(0, 2)]);
}

/// The muxer leaves out each event that starts before 0. A script whose
/// every event does is refused before the job, by its first event. With
/// one event that starts later, that event is written, and the job warns
/// of the first event before 0
#[test]
fn a_script_whose_every_event_starts_before_0_is_refused() {
    let found = line(10, nothing_written(WhyNothingIsWritten::EachStartsBefore0));
    let warned = line(10, IrregularLine::EventStartsBefore0);
    for order in BOTH_ORDERS {
        let early = event(order, "0", ("0:00:-03.00", "0:00:01.00"), "Ann", "early");
        let earlier = event(order, "0", ("0:00:-01.00", "0:00:02.00"), "Bob", "earlier");
        let format = format_line(order);
        let every = script(&["[Events]", format, &early, &earlier]);
        assert_refused("in.ass", &each_encoding(&every), found);

        let third = &events(order)[2];
        let with_one = script(&["[Events]", format, &early, &earlier, third]);
        let blocks = [written(2, 2)];
        assert_written("in.ass", &[with_one.into_bytes()], warned, (&blocks, 2));
    }
}

/// ffmpeg's Matroska muxer writes a block's time in 16 bits after its
/// cluster's, which it holds at 0 or later. An event that starts more than
/// 32.768 s before 0 comes out at another time: one at -3600 s came out at
/// 4.48 s, an hour long [measured]. The copy that ffmpeg reads leaves the
/// event out, and the script is written as the script without it
#[test]
fn an_event_far_before_0_is_left_out() {
    let found = line(10, IrregularLine::EventStartsBefore0);
    for order in BOTH_ORDERS {
        let far = event(order, "0", ("-1:00:00.00", "0:00:02.00"), "Ann", "far");
        let events = events(order);
        let with = script(&["[Events]", format_line(order), &far, &events[1], &events[2]]);
        let fixed = script(&["[Events]", format_line(order), &events[1], &events[2]]);
        let blocks = [written(0, 1), written(1, 2)];
        assert_written_as_fixed("in.ass", &with, &fixed, found, &blocks);
    }
}
