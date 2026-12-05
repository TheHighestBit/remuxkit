//! What the probe says of the text of a file of text subtitles: UTF-16
//! behind its byte order mark, valid UTF-8, or neither, and whether ffmpeg
//! reads a copy of a script whose events are in another order than the one
//! it reads them in

use super::text_encoding::{TextFacts, read_text_facts, text_encoding_of};
use super::{ContainerInfo, IrregularLine, TextEncoding};

/// A cue with "Grüße – €" in it, in UTF-8
const CUE: &str = "1\n00:00:01,000 --> 00:00:02,000\nGr\u{FC}\u{DF}e \u{2013} \u{20AC}\n";

fn utf16(text: &str, big_endian: bool) -> Vec<u8> {
    let units = text.encode_utf16();
    let bytes = units.flat_map(|unit| match big_endian {
        true => unit.to_be_bytes(),
        false => unit.to_le_bytes(),
    });

    bytes.collect()
}

/// A mark of UTF-16 says the text is UTF-16, in either byte order (the
/// Unicode Standard, 3.10, and ffmpeg's reader of these files)
#[test]
fn a_text_behind_a_mark_of_utf16_is_utf16() {
    let little = [&[0xFF, 0xFE][..], &utf16(CUE, false)].concat();
    let big = [&[0xFE, 0xFF][..], &utf16(CUE, true)].concat();

    assert_eq!(text_encoding_of(&little), Some(TextEncoding::Utf16));
    assert_eq!(text_encoding_of(&big), Some(TextEncoding::Utf16));
}

#[test]
fn a_text_that_is_valid_utf8_from_end_to_end_states_no_encoding() {
    assert_eq!(text_encoding_of(CUE.as_bytes()), None);
    let behind_its_mark = [&[0xEF, 0xBB, 0xBF][..], CUE.as_bytes()].concat();
    assert_eq!(text_encoding_of(&behind_its_mark), None);
    assert_eq!(text_encoding_of(b""), None);
}

/// One byte that is no part of a UTF-8 sequence makes the whole text one
/// that remuxkit reads as Windows-1252. Here 0x96 is the en dash of
/// Windows-1252, and 0x80 its euro sign
#[test]
fn a_text_that_is_neither_is_read_as_windows_1252() {
    let windows_1252 = b"1\n00:00:01,000 --> 00:00:02,000\nGr\xFC\xDFe \x96 \x80\n";
    assert_eq!(
        text_encoding_of(windows_1252),
        Some(TextEncoding::Windows1252)
    );

    // valid UTF-8 up to a last byte that starts a sequence and ends nothing
    let cut = [CUE.as_bytes(), &[0xE2]].concat();
    assert_eq!(text_encoding_of(&cut), Some(TextEncoding::Windows1252));
}

/// The probe reads the text of a SubRip file and of an SSA or ASS script,
/// as ffprobe names their formats, and of no other file
#[tokio::test]
async fn the_probe_reads_the_text_of_a_subrip_file_and_of_a_script_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.sub");
    std::fs::write(&path, b"Gr\xFC\xDFe").unwrap();
    let read = |format: &str| {
        let container = ContainerInfo {
            format: Some(format.to_owned()),
            ..ContainerInfo::default()
        };
        let path = path.clone();
        async move { read_text_facts(&path, &container).await.encoding }
    };

    assert_eq!(read("srt").await, Some(TextEncoding::Windows1252));
    assert_eq!(read("ass").await, Some(TextEncoding::Windows1252));
    assert_eq!(read("matroska,webm").await, None);
    assert_eq!(read("webvtt").await, None);
}

/// A script whose `[Events]` section has `format` for its `Format:` line
fn script(format: &str) -> String {
    format!(
        "[Script Info]\r\nScriptType: v4.00+\r\n\r\n[V4+ Styles]\r\nFormat: Name, Fontname\r\n\
         Style: Default,Arial\r\n\r\n[Events]\r\n{format}\r\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Gr\u{FC}\u{DF}e\r\n"
    )
}

/// What the probe reads of `text`, written as the file of a script
async fn facts_of_script(text: &[u8]) -> TextFacts {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.ass");
    std::fs::write(&path, text).unwrap();
    let container = ContainerInfo {
        format: Some("ass".to_owned()),
        ..ContainerInfo::default()
    };

    read_text_facts(&path, &container).await
}

/// ffmpeg reads the fields of every script's events in ASS's order, or in
/// SSA's with Marked first. mkvmerge reads them by the script's `Format:`
/// line. ffmpeg reads a copy of a script whose line names another order.
/// A script whose line puts the times after the text has no such copy
#[tokio::test]
async fn a_script_whose_format_line_names_another_order_of_fields_is_read_from_a_copy() {
    let ass = "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let ssa = "Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let text_first =
        "Format: Text, Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect";
    let fewer = "Format: Layer, Start, End, Style, Text";

    for format in [ass, ssa] {
        let read = facts_of_script(script(format).as_bytes()).await;
        assert_eq!(read, TextFacts::default(), "{format}");
    }
    let read = facts_of_script(script(fewer).as_bytes()).await;
    assert!(read.read_from_a_copy);
    assert_eq!(read.irregular_line, None);

    let read = facts_of_script(script(text_first).as_bytes()).await;
    assert!(!read.read_from_a_copy);
    let found = read.irregular_line.map(|line| (line.number, line.kind));
    assert_eq!(found, Some((9, IrregularLine::FormatLineFfmpegCannotRead)));
}

/// The probe reads the line of a script in UTF-16, as ffmpeg reads the
/// script, and of one in Windows-1252
#[tokio::test]
async fn the_order_of_a_scripts_fields_is_read_in_each_encoding_of_its_text() {
    let fewer = "Format: Layer, Start, End, Style, Text";
    let little = [&[0xFF, 0xFE][..], &utf16(&script(fewer), false)].concat();
    let big = [&[0xFE, 0xFF][..], &utf16(&script(fewer), true)].concat();
    for text in [little, big] {
        let read = facts_of_script(&text).await;
        assert_eq!(read.encoding, Some(TextEncoding::Utf16));
        assert!(read.read_from_a_copy);
    }

    // each character of the script is one of Latin-1, which Windows-1252
    // writes as its code point
    let windows_1252: Vec<u8> = (script(fewer).chars()).map(|c| c as u32 as u8).collect();
    let read = facts_of_script(&windows_1252).await;
    assert_eq!(read.encoding, Some(TextEncoding::Windows1252));
    assert!(read.read_from_a_copy);
}

/// The events of a SubRip file have no Format line to name an order
#[tokio::test]
async fn a_subrip_file_is_read_for_its_encoding_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.srt");
    let line = "[Events]\nFormat: Text, Layer\n";
    std::fs::write(&path, [CUE, line].concat()).unwrap();
    let container = ContainerInfo {
        format: Some("srt".to_owned()),
        ..ContainerInfo::default()
    };

    assert_eq!(
        read_text_facts(&path, &container).await,
        TextFacts::default()
    );
}
