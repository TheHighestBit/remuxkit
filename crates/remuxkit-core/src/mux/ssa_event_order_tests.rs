//! A script whose events name their fields in another order than ffmpeg
//! reads them in, rewritten so that ffmpeg reads each field mkvmerge reads.
//! mkvmerge v100 reads each event by the `Format:` line of `[Events]` ahead
//! of it, finds each field by its exact name, and cuts the event at as many
//! commas as the line names fields [measured]. ffmpeg reads the first three
//! fields as the layer and the times, and the rest of the line as it is
//! (`read_dialogue`, `libavformat/assdec.c`). Each expected script is worked
//! out by hand from these rules

use super::ssa_event_order::{
    ScriptInFfmpegsOrder, UnorderedScript, ssa_events_reordered, ssa_script_in_ffmpegs_order,
    ssa_script_lines, with_the_scripts_format_lines,
};

/// Every line of a script ahead of the `Format:` line of its events. The
/// styles have a `Format:` line of their own
const HEAD: &str = concat!(
    "[Script Info]\r\nScriptType: v4.00+\r\n\r\n",
    "[V4+ Styles]\r\nFormat: Name, Fontname\r\nStyle: Default,Arial\r\n\r\n",
    "[Events]\r\n",
);

/// The `Format:` line of ASS's order
const ASS_ORDER: &str =
    "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";

fn in_ffmpegs_order(script: &str) -> (String, Vec<String>) {
    let ScriptInFfmpegsOrder {
        script,
        format_lines,
    } = ssa_script_in_ffmpegs_order(script.as_bytes()).unwrap();
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();

    (text(script), format_lines.into_iter().map(text).collect())
}

/// Two fields swapped. Each event takes ASS's order. A comment line is no
/// event to mkvmerge or to ffmpeg, and stays as it is. So does the
/// `Format:` line of the styles. The text keeps its commas
#[test]
fn an_event_whose_line_swaps_two_fields_takes_asss_order() {
    let format = "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text";
    let script = [
        HEAD,
        format,
        "\r\nDialogue: 0,0:00:01.00,0:00:02.50,Bob,Default,0,0,0,,One, two\r\n",
        "Comment: 0,0:00:02.00,0:00:03.00,,Default,0,0,0,,a comment\r\n",
    ]
    .concat();

    let (copy, own) = in_ffmpegs_order(&script);

    let expected = [
        HEAD,
        ASS_ORDER,
        "\r\nDialogue: 0,0:00:01.00,0:00:02.50,Default,Bob,0,0,0,,One, two\r\n",
        "Comment: 0,0:00:02.00,0:00:03.00,,Default,0,0,0,,a comment\r\n",
    ]
    .concat();
    assert_eq!(copy, expected);
    assert_eq!(own, [format]);
}

/// The times after the other fields, in a script whose lines end with LF.
/// ffmpeg reads the times as the second and the third field
#[test]
fn an_events_times_go_ahead_of_its_other_fields() {
    let script = concat!(
        "[Events]\n",
        "Format: Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Start, End, Text\n",
        "Dialogue: 2,Other,Al,10,20,30,fx,0:00:03.00,0:00:04.00,{\\i1}Text, with, commas\n",
    );

    let (copy, _) = in_ffmpegs_order(script);

    let expected = [
        "[Events]\n",
        ASS_ORDER,
        "\nDialogue: 2,0:00:03.00,0:00:04.00,Other,Al,10,20,30,fx,{\\i1}Text, with, commas\n",
    ]
    .concat();
    assert_eq!(copy, expected);
}

/// mkvmerge cuts the text at its first comma where the text is not the last
/// field, and the last field takes the rest [measured]. Here the effect
/// takes ` world,fx`
#[test]
fn a_text_ahead_of_the_last_field_is_cut_as_mkvmerge_cuts_it() {
    let script = concat!(
        "[Events]\r\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Text, Effect\r\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,Hello, world,fx\r\n",
    );

    let (copy, _) = in_ffmpegs_order(script);

    assert!(
        copy.ends_with("\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0, world,fx,Hello\r\n"),
        "{copy:?}"
    );
}

/// mkvmerge reads the first of two fields of one name [measured]
#[test]
fn of_two_fields_of_one_name_the_first_is_read() {
    let script = concat!(
        "[Events]\r\n",
        "Format: Layer, Start, End, Style, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,First,Second,N,1,2,3,fx,Text, here\r\n",
    );

    let (copy, _) = in_ffmpegs_order(script);

    assert!(
        copy.ends_with("\r\nDialogue: 0,0:00:01.00,0:00:02.00,First,N,1,2,3,fx,Text, here\r\n"),
        "{copy:?}"
    );
}

/// A field the line does not name is empty to mkvmerge, and so is a field
/// the event has no comma for [measured]. A field of a name ASS does not
/// have is not read
#[test]
fn a_field_the_line_does_not_name_is_empty() {
    let script = concat!(
        "[Events]\r\n",
        "Format: Layer, Start, End, Style, MarginB, Text\r\n",
        "Dialogue: 1,0:00:01.00,0:00:02.00,Default,7,Hi, there\r\n",
        "Dialogue: 2,0:00:03.00,0:00:04.00\r\n",
    );

    let (copy, _) = in_ffmpegs_order(script);

    let events = concat!(
        "Dialogue: 1,0:00:01.00,0:00:02.00,Default,,,,,,Hi, there\r\n",
        "Dialogue: 2,0:00:03.00,0:00:04.00,,,,,,,\r\n",
    );
    assert!(copy.ends_with(events), "{copy:?}");
}

/// mkvmerge writes the layer of a script that names none empty [measured],
/// SSA's `Marked` among them. The copy names `Marked` first, whose layer the
/// muxer writes empty (`FirstEventField::Marked`). ffmpeg reads no event
/// whose first field is empty, so each event's first field is 0
#[test]
fn a_script_without_a_layer_names_marked_first() {
    let script = concat!(
        "[Events]\r\n",
        "Format: Start, End, Marked, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue: 0:00:01.00,0:00:02.00,Marked=0,Default,,0000,0000,0000,,Hi\r\n",
    );

    let (copy, _) = in_ffmpegs_order(script);

    let expected = concat!(
        "[Events]\r\n",
        "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0000,0000,0000,,Hi\r\n",
    );
    assert_eq!(copy, expected);
}

/// mkvmerge reads the speaker's name from a field `Actor` where a line
/// names a field `actor` in any case, and from `Name` otherwise. It finds
/// `Actor` by that exact name [measured]
#[test]
fn the_speakers_name_is_read_from_actor_where_a_line_names_it() {
    let script = concat!(
        "[Events]\r\n",
        "Format: Start, End, Layer, Style, Actor, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue: 0:00:01.00,0:00:02.00,0,Default,Ann,0,0,0,,Hi\r\n",
    );
    let (copy, _) = in_ffmpegs_order(script);
    assert!(
        copy.ends_with("\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,Ann,0,0,0,,Hi\r\n"),
        "{copy:?}"
    );

    let lowercase = concat!(
        "[Events]\r\n",
        "Format: Start, End, Layer, Style, actor, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue: 0:00:01.00,0:00:02.00,0,Default,A,N,1,2,3,fx,Text\r\n",
    );
    let (copy, _) = in_ffmpegs_order(lowercase);
    assert!(
        copy.ends_with("\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,1,2,3,fx,Text\r\n"),
        "{copy:?}"
    );
}

/// mkvmerge reads an event by the `Format:` line ahead of it. It takes a
/// line that starts `dialogue: ` in any case for an event, which the copy
/// writes as ffmpeg reads one
#[test]
fn each_event_is_read_by_the_format_line_ahead_of_it() {
    let swapped = "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text";
    let script = [
        "[Events]\r\n",
        ASS_ORDER,
        "\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,A,0,0,0,,One\r\n",
        swapped,
        "\r\ndialogue: 0,0:00:03.00,0:00:04.00,B,Default,0,0,0,,Two\r\n",
    ]
    .concat();

    let (copy, own) = in_ffmpegs_order(&script);

    let expected = [
        "[Events]\r\n",
        ASS_ORDER,
        "\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,A,0,0,0,,One\r\n",
        ASS_ORDER,
        "\r\nDialogue: 0,0:00:03.00,0:00:04.00,Default,B,0,0,0,,Two\r\n",
    ]
    .concat();
    assert_eq!(copy, expected);
    assert_eq!(own, [ASS_ORDER, swapped]);
}

/// mkvmerge's sections end only at a section it knows. A section of
/// another name inside `[Events]` leaves its events events. Its `[Fonts]`
/// ends them. The CRs ahead of an LF belong to the line end
#[test]
fn only_a_section_mkvmerge_knows_ends_the_events() {
    let script = concat!(
        "[Events]\r\n",
        "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text\r\r\n",
        "[Extradata]\r\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,A,Default,0,0,0,,One\r\r\n",
        "[Fonts]\r\n",
        "Dialogue: 0,0:00:03.00,0:00:04.00,B,Default,0,0,0,,Two\r\n",
    );

    let (copy, _) = in_ffmpegs_order(script);

    let expected = [
        "[Events]\r\n",
        ASS_ORDER,
        "\r\r\n[Extradata]\r\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,A,0,0,0,,One\r\r\n",
        "[Fonts]\r\n",
        "Dialogue: 0,0:00:03.00,0:00:04.00,B,Default,0,0,0,,Two\r\n",
    ]
    .concat();
    assert_eq!(copy, expected);
}

/// ffmpeg reads the layer and the times as the first three fields of the
/// event as the line holds it. mkvmerge reads them by their names. Each
/// lies at one place for both only where it lies ahead of the text and is
/// not the last field. A text with a comma moves every field after it.
/// mkvmerge leaves out each event of a line that names no Start or no End
/// [measured], and fails on an event ahead of every `Format:` line. The
/// failure names the line by its offset
#[test]
fn a_script_whose_layer_or_times_ffmpeg_would_not_read_fails() {
    for format in [
        "Format: Layer, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        "Format: Layer, Start, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        "Format: Text, Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect",
        "Format: Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text, Start, End",
        "Format: Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text, Layer",
        "Format: Style, Start, End",
        "format: layer, start, end, style, name, marginl, marginr, marginv, effect, text",
    ] {
        let script = format!("[Events]\r\n{format}\r\nDialogue: 0,0:00:01.00,0:00:02.00,x\r\n");
        let failure = ssa_script_in_ffmpegs_order(script.as_bytes()).unwrap_err();
        assert!(
            matches!(failure, UnorderedScript::FormatLine { at: 10, .. }),
            "{failure:?}"
        );
        assert!(failure.to_string().contains(format), "{failure}");
    }

    let ahead = "[Events]\r\nDialogue: 0,0:00:01.00,0:00:02.00,x\r\nFormat: Start, End, Layer\r\n";
    let failure = ssa_script_in_ffmpegs_order(ahead.as_bytes()).unwrap_err();
    assert_eq!(
        failure,
        UnorderedScript::EventAheadOfTheFormatLine { at: 10 }
    );
    // `Format:` without its space is no `Format:` line to mkvmerge
    let tight = "[Events]\r\nFormat:Start,End,Text\r\nDialogue: 0:00:01.00,0:00:02.00,x\r\n";
    assert!(ssa_script_in_ffmpegs_order(tight.as_bytes()).is_err());
}

/// The copy keeps each layer as the script has it. ffmpeg reads the layer
/// as a number and writes it in decimal (`read_dialogue`,
/// `libavformat/assdec.c`): `5` where mkvmerge writes `05` [measured].
/// ffmpeg reads no event whose first field is empty
#[test]
fn the_copy_keeps_each_layer_as_the_script_has_it() {
    let format = "Format: Start, End, Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let with_layer = |layer: &str| {
        let event = format!("Dialogue: 0:00:01.00,0:00:02.00,{layer},Default,,0,0,0,,Hi\r\n");
        ["[Events]\r\n", format, "\r\n", &event].concat()
    };

    for layer in [
        "0",
        "12",
        "-1",
        "05",
        "",
        " 5",
        "+5",
        "5x",
        "Marked=0",
        "2147483648",
    ] {
        let (copy, _) = in_ffmpegs_order(&with_layer(layer));
        let event = format!("\r\nDialogue: {layer},0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\r\n");
        assert!(copy.ends_with(&event), "{copy:?}");
    }
}

/// The muxer reads the first field of every event as the layer or as
/// `Marked`, by one line (`first_event_field`). The failure names the line
/// that differs
#[test]
fn a_script_whose_format_lines_differ_in_naming_a_layer_fails() {
    let first =
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n";
    let script = [
        "[Events]\r\n",
        first,
        "Format: Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
    ]
    .concat();

    let failure = ssa_script_in_ffmpegs_order(script.as_bytes()).unwrap_err();
    let second = "[Events]\r\n".len() + first.len();
    assert!(matches!(failure, UnorderedScript::FormatLine { at, .. } if at == second));
}

/// mkvmerge reads the events of `[Events]` after its `Format:` line, each a
/// line that starts with `Dialogue: ` in any case. A section it does not
/// know does not end `[Events]`. Each line is named by its offset
#[test]
fn each_line_of_a_script_says_whether_mkvmerge_reads_it_as_an_event() {
    let script = concat!(
        "[Script Info]\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,info\n",
        "[Events]\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,ahead\r\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,lower\n",
        "Dialogue:\t0,0:00:01.00,0:00:02.00,,,0,0,0,,tab\n",
        "[Other]\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,other\n",
        "[Fonts]\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,fonts\n",
    );

    let lines: Vec<(usize, bool, bool)> = ssa_script_lines(script.as_bytes())
        .map(|line| (line.at, line.in_the_events, line.event))
        .collect();

    let at = |text: &str| script.find(text).unwrap();
    assert_eq!(
        lines,
        [
            (0, false, false),
            (
                at("Dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,info"),
                false,
                false
            ),
            (at("[Events]"), false, false),
            (
                at("Dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,ahead"),
                false,
                false
            ),
            (at("Format:"), true, false),
            (at("dialogue:"), true, true),
            (at("Dialogue:\t"), true, false),
            (at("[Other]"), true, false),
            (
                at("Dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,other"),
                true,
                true
            ),
            (at("[Fonts]"), false, false),
            (
                at("Dialogue: 0,0:00:01.00,0:00:02.00,,,0,0,0,,fonts"),
                false,
                false
            ),
        ]
    );
}

/// ffmpeg reads the fields of every event in ASS's order, or in SSA's with
/// `Marked` first, in any case. Each `Format:` line of the events must name
/// that order, with the first field of the first such line
#[test]
fn a_script_is_reordered_where_a_format_line_names_another_order() {
    let ssa = "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let lowercase = ASS_ORDER.to_lowercase();
    let lowercase = lowercase.as_str();
    let swapped = "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text";
    let events = |lines: &[&str]| [&[HEAD][..], lines].concat().join("\r\n");

    for lines in [
        &[ASS_ORDER][..],
        &[ssa],
        &[lowercase],
        &[ASS_ORDER, ASS_ORDER],
        &[],
    ] {
        assert!(!ssa_events_reordered(events(lines).as_bytes()), "{lines:?}");
    }
    for lines in [&[swapped][..], &[ASS_ORDER, swapped], &[ASS_ORDER, ssa]] {
        assert!(ssa_events_reordered(events(lines).as_bytes()), "{lines:?}");
    }
}

/// The header ffmpeg's stream holds of a copy: every line but the events,
/// each as the copy has it. Each `Format:` line of the events takes the
/// script's own line back, with the copy's line end. The `Format:` line of
/// the styles stays
#[test]
fn the_scripts_own_format_lines_go_back_into_the_header() {
    let swapped = "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text";
    let header = [
        HEAD,
        ASS_ORDER,
        "\r\nComment: 0,0:00:02.00,0:00:03.00,,Default,0,0,0,,a\r\n",
        ASS_ORDER,
        "\n",
    ]
    .concat();
    let own = [ASS_ORDER.as_bytes().to_vec(), swapped.as_bytes().to_vec()];

    let written = with_the_scripts_format_lines(header.as_bytes(), &own);

    let expected = [
        HEAD,
        ASS_ORDER,
        "\r\nComment: 0,0:00:02.00,0:00:03.00,,Default,0,0,0,,a\r\n",
        swapped,
        "\n",
    ]
    .concat();
    assert_eq!(String::from_utf8(written).unwrap(), expected);
    // no own lines, no change
    assert_eq!(
        with_the_scripts_format_lines(header.as_bytes(), &[]),
        header.as_bytes()
    );
}
