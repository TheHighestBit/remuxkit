//! What the probe reads of a script for the copy that ffmpeg reads in its
//! place: whether a reordered script's events can be put into the order
//! ffmpeg reads them in

use super::text_encoding::{TextFacts, read_text_facts};
use super::{ContainerInfo, IrregularLine, IrregularTextLine};

/// `text` in UTF-16 behind its byte order mark, in the byte order
/// `big_endian` names
fn utf16(text: &str, big_endian: bool) -> Vec<u8> {
    let mark = match big_endian {
        true => [0xFE, 0xFF],
        false => [0xFF, 0xFE],
    };
    let units = text.encode_utf16().flat_map(|unit| match big_endian {
        true => unit.to_be_bytes(),
        false => unit.to_le_bytes(),
    });

    mark.into_iter().chain(units).collect()
}

/// What the probe reads of `text`, written as a file of `format`, as
/// ffprobe names it
async fn facts_of(format: &str, text: &[u8]) -> TextFacts {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.txt");
    std::fs::write(&path, text).unwrap();
    let container = ContainerInfo {
        format: Some(format.to_owned()),
        ..ContainerInfo::default()
    };

    read_text_facts(&path, &container).await
}

/// A script with `format` as the `Format:` line of its events, and one
/// event in ASS's order
fn script(format: &str) -> String {
    format!(
        "[Script Info]\r\nScriptType: v4.00+\r\n\r\n[Events]\r\n{format}\r\n\
         Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Text\r\n"
    )
}

/// ffmpeg reads the layer and the times as the first three fields, and
/// mkvmerge by their names. A script whose line puts the times after the
/// text cannot be read alike. A script in ffmpeg's order needs no rewrite
#[tokio::test]
async fn the_probe_reads_whether_a_reordered_scripts_events_can_be_put_into_ffmpegs_order() {
    let swapped = "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text";
    let read = facts_of("ass", script(swapped).as_bytes()).await;
    assert!(read.read_from_a_copy);
    assert_eq!(read.irregular_line, None);

    let times_after_the_text =
        "Format: Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text, Start, End";
    let read = facts_of("ass", script(times_after_the_text).as_bytes()).await;
    assert!(!read.read_from_a_copy);
    let cannot_read = IrregularTextLine {
        number: 5,
        kind: IrregularLine::FormatLineFfmpegCannotRead,
    };
    assert_eq!(read.irregular_line, Some(cannot_read));

    let ass = "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    assert_eq!(
        facts_of("ass", script(ass).as_bytes()).await,
        TextFacts::default()
    );
}

/// The probe reads a script in UTF-16 as mkvmerge reads it, and reads every
/// `Format:` line of its events: a second line in another order reorders
/// the events after it
#[tokio::test]
async fn the_probe_reads_each_format_line_of_a_script_in_each_encoding() {
    let ass = "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let swapped = "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text";
    let two = format!(
        "{}{swapped}\r\nDialogue: 0,0:00:03.00,0:00:04.00,,Default,0,0,0,,x\r\n",
        script(ass)
    );

    for text in [
        two.as_bytes().to_vec(),
        utf16(&two, false),
        utf16(&two, true),
    ] {
        let read = facts_of("ass", &text).await;
        assert!(read.read_from_a_copy);
        assert_eq!(read.irregular_line, None);
    }
}
