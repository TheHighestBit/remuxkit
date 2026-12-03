//! An SSA or ASS script as ffmpeg's stream holds it, written as mkvmerge
//! v100 writes it: the CodecID, the CodecPrivate and the blocks. Each
//! input is what ffmpeg n8.1 gave on the pipe, and each expected value is
//! what mkvmerge wrote of the same script [measured]. The Matroska codec
//! specifications name `S_TEXT/SSA` and `S_TEXT/ASS`, and a block of
//! either holds `ReadOrder, Layer, Style, Name, MarginL, MarginR, MarginV,
//! Effect, Text`

use super::ssa::{
    FirstEventField, first_event_field, ssa_codec_id, ssa_event_as_mkvmerge_writes_it,
    ssa_header_as_mkvmerge_writes_it,
};

/// A script's header with `script_type` in its `[Script Info]` and
/// `styles` as its styles section's name
fn header(script_type: Option<&str>, styles: &str) -> String {
    let script_type = script_type
        .map(|line| format!("{line}\n"))
        .unwrap_or_default();

    format!(
        "[Script Info]\nTitle: Kind\n{script_type}\n{styles}\nFormat: Name, Fontname\nStyle: Default,Arial\n\n\
         [Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    )
}

#[test]
fn a_script_is_ass_by_its_script_type_or_its_styles_and_ssa_otherwise() {
    let codec_id = |script_type, styles| ssa_codec_id(header(script_type, styles).as_bytes());

    assert_eq!(
        codec_id(Some("ScriptType: v4.00"), "[V4 Styles]"),
        "S_TEXT/SSA"
    );
    assert_eq!(
        codec_id(Some("ScriptType: v4.00+"), "[V4 Styles]"),
        "S_TEXT/ASS"
    );
    assert_eq!(
        codec_id(Some("ScriptType: v4.00"), "[V4+ Styles]"),
        "S_TEXT/ASS"
    );
    // a script that says neither is SSA
    assert_eq!(codec_id(None, "[V4 Styles]"), "S_TEXT/SSA");
    assert_eq!(codec_id(None, "[Other]"), "S_TEXT/SSA");
}

/// The ScriptType line counts in any case, and with nothing around it. The
/// styles section's line counts in any case, where it starts the line
/// without its blanks
#[test]
fn the_lines_that_make_a_script_ass_are_read_as_mkvmerge_reads_them() {
    let codec_id = |script_type, styles| ssa_codec_id(header(Some(script_type), styles).as_bytes());

    assert_eq!(codec_id("ScriptType: V4.00+", "[V4 Styles]"), "S_TEXT/ASS");
    assert_eq!(codec_id("scripttype: v4.00+", "[V4 Styles]"), "S_TEXT/ASS");
    assert_eq!(
        codec_id("ScriptType: v4.00+\r", "[V4 Styles]"),
        "S_TEXT/ASS"
    );
    for other in [
        "ScriptType: v4.00+ ",
        "  ScriptType: v4.00+",
        "ScriptType:v4.00+",
        "ScriptType:  v4.00+",
        "ScriptType: v4.00++",
    ] {
        assert_eq!(codec_id(other, "[V4 Styles]"), "S_TEXT/SSA", "{other:?}");
    }

    let plain = "ScriptType: v4.00";
    for styles in ["[v4+ styles]", " [V4+ Styles] ", "[V4+ Styles]x"] {
        assert_eq!(codec_id(plain, styles), "S_TEXT/ASS", "{styles:?}");
    }
    for styles in ["x[V4+ Styles]", "[V4++ Styles]"] {
        assert_eq!(codec_id(plain, styles), "S_TEXT/SSA", "{styles:?}");
    }
}

fn written_header(header: &str) -> String {
    String::from_utf8(ssa_header_as_mkvmerge_writes_it(header.as_bytes())).unwrap()
}

/// mkvmerge ends each line of the header with CR LF. It reads an empty
/// line after the script's last line end, which ffmpeg's header ends with
/// where the script's last line is not an event
#[test]
fn each_line_of_the_header_ends_with_cr_lf_and_a_last_line_end_adds_an_empty_line() {
    let lf = "[Script Info]\n; a comment line\nTitle: Test\n\n[Events]\nFormat: Layer, Text\n";
    let crlf = lf.replace('\n', "\r\n");
    let written = "[Script Info]\r\n; a comment line\r\nTitle: Test\r\n\r\n[Events]\r\n\
                   Format: Layer, Text\r\n\r\n";
    assert_eq!(written_header(lf), written);
    assert_eq!(written_header(&crlf), written);

    // the script's last line, after its events, has no line end
    let unended = "[Script Info]\n\n[Events]\nFormat: Layer, Text\n\n[Extradata]\nData: 1,a,b";
    assert_eq!(
        written_header(unended),
        "[Script Info]\r\n\r\n[Events]\r\nFormat: Layer, Text\r\n\r\n[Extradata]\r\nData: 1,a,b\r\n"
    );
}

/// The `Comment:` lines of the events are no events to either tool. Both
/// keep them in the header
#[test]
fn comment_lines_stay_in_the_header() {
    let commented =
        "[Events]\nFormat: Layer, Text\nComment: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,a\n";

    assert_eq!(
        written_header(commented),
        "[Events]\r\nFormat: Layer, Text\r\nComment: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,a\r\n\r\n"
    );
}

/// mkvmerge leaves the sections `[Fonts]` and `[Graphics]` out of the
/// CodecPrivate, ahead of `[Events]` and after it. A section of another
/// name that follows one goes with it. The next of the sections mkvmerge
/// knows is kept. mkvmerge attaches the fonts of a `[Fonts]` section ahead
/// of `[Events]`, where remuxkit's muxer attaches none (`LEFT_OUT_SECTIONS`)
#[test]
fn the_fonts_and_the_graphics_are_left_out_of_the_header() {
    let font = "fontname: f_0.ttf\n!!%#!Q1&\"A=)\n";
    let events = "[Events]\nFormat: Layer, Text\n";

    let after = format!("{events}\n[Fonts]\n{font}\n[Other]\nKey: v\n");
    assert_eq!(
        written_header(&after),
        "[Events]\r\nFormat: Layer, Text\r\n\r\n"
    );
    let graphics = format!("{events}\n [graphics] \n{font}");
    assert_eq!(
        written_header(&graphics),
        "[Events]\r\nFormat: Layer, Text\r\n\r\n"
    );

    let before = format!("[Script Info]\nTitle: T\n\n[fonts]\n{font}\n{events}");
    assert_eq!(
        written_header(&before),
        "[Script Info]\r\nTitle: T\r\n\r\n[Events]\r\nFormat: Layer, Text\r\n\r\n"
    );
}

fn first_field(format_line: &str) -> Result<FirstEventField, String> {
    let header = format!(
        "[V4+ Styles]\nFormat: Name, Fontname\n\n[Events]\n{format_line}\n\n[Extradata]\nFormat: x\n"
    );

    first_event_field(header.as_bytes())
}

/// ffmpeg reads the fields of every script's events in ASS's order, with
/// the layer first. mkvmerge reads them by the Format line of the events,
/// so only a script whose line names that order is written the same
#[test]
fn the_events_format_line_names_the_first_field() {
    let ass = "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let ssa = "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    assert_eq!(first_field(ass), Ok(FirstEventField::Layer));
    assert_eq!(first_field(ssa), Ok(FirstEventField::Marked));

    // blanks and case are not read
    let tight = "Format: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text";
    let lower = "format: layer, start, end, style, name, marginl, marginr, marginv, effect, text";
    assert_eq!(first_field(tight), Ok(FirstEventField::Layer));
    assert_eq!(first_field(lower), Ok(FirstEventField::Layer));

    // a script without the line is read in ASS's order. The Format line of
    // another section does not count
    let without = "[V4+ Styles]\nFormat: Name, Fontname\n\n[Events]\nDialogue: 0,0:00:01.00\n";
    assert_eq!(
        first_event_field(without.as_bytes()),
        Ok(FirstEventField::Layer)
    );
}

#[test]
fn a_script_whose_events_name_their_fields_in_another_order_fails() {
    for line in [
        "Format: Start, End, Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        "Format: Layer, Start, End, Style, Text",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, MarginB, Effect, Text",
        "Format: Layer, Start, End, Style, Actor, MarginL, MarginR, MarginV, Effect, Text",
    ] {
        let failure = first_field(line).unwrap_err();
        assert!(failure.contains(line), "{failure}");
    }
}

fn written_event(event: &str, first: FirstEventField) -> String {
    String::from_utf8(ssa_event_as_mkvmerge_writes_it(event.as_bytes(), first)).unwrap()
}

/// mkvmerge takes the spaces and the tabs off an event's end, and keeps
/// every other blank
#[test]
fn spaces_and_tabs_at_an_events_end_are_taken_off() {
    let layer = FirstEventField::Layer;

    assert_eq!(
        written_event("0,0,Default,,0,0,0,,tab end\t", layer),
        "0,0,Default,,0,0,0,,tab end"
    );
    assert_eq!(
        written_event("1,0,Default,,0,0,0,,trailing \\N  ", layer),
        "1,0,Default,,0,0,0,,trailing \\N"
    );
    assert_eq!(
        written_event("1,0,Default,,0,0,0,,   ", layer),
        "1,0,Default,,0,0,0,,"
    );
    assert_eq!(
        written_event("0,0,Default,,0,0,0,,vt end\u{B}", layer),
        "0,0,Default,,0,0,0,,vt end\u{B}"
    );
    assert_eq!(
        written_event("2,0,Default,,0,0,0,,{\\an8}  lead spaces", layer),
        "2,0,Default,,0,0,0,,{\\an8}  lead spaces"
    );
}

/// A script whose first field is Marked, as SSA's is, has no layer.
/// mkvmerge writes the field empty. ffmpeg writes the number the field
/// starts with: 0 for `Marked=0`, 5 for `5`
#[test]
fn the_layer_of_a_script_whose_first_field_is_marked_is_empty() {
    let marked = FirstEventField::Marked;

    assert_eq!(
        written_event("0,0,*Default,,0000,0000 ,0000,,Text, with, commas", marked),
        "0,,*Default,,0000,0000 ,0000,,Text, with, commas"
    );
    assert_eq!(
        written_event("11,5,Default,Voice,0000,0000,0000,,Otani-san...", marked),
        "11,,Default,Voice,0000,0000,0000,,Otani-san..."
    );
    // a script whose first field is Layer keeps it
    assert_eq!(
        written_event(
            "1,2,Default,Bob,10,20,30,fx,{\\i1}Second",
            FirstEventField::Layer
        ),
        "1,2,Default,Bob,10,20,30,fx,{\\i1}Second"
    );
}
