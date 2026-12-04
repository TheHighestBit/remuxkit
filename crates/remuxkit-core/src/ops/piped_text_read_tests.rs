//! Which SubRip files and scripts keep mkvmerge, through the probe and the
//! plan, for a thing that ffmpeg's reader reads unlike mkvmerge's. Each file
//! is written here as text, once with the thing and once without it, in
//! UTF-8 and in UTF-16. What each reader makes of each thing was measured
//! with ffmpeg 8.1.3 and mkvmerge v100 (`TextReadUnlikeMkvmerge`)

use super::mux::muxes;
use crate::probe::{self, TextReadUnlikeMkvmerge};
use crate::spec::RemuxSpec;
use crate::testing::dev_tools;

/// Three cues in UTF-8
const CUES: &str = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst line\r\n\r\n\
                    2\r\n00:00:03,000 --> 00:00:04,500\r\nsecond\r\nline two\r\n\r\n\
                    3\r\n00:00:05,000 --> 00:00:06,000\r\nthird\r\n";

/// The lines of a script ahead of its events
const HEAD: &str = "[Script Info]\r\nScriptType: v4.00+\r\n\r\n\
                    [V4+ Styles]\r\nFormat: Name, Fontname, Fontsize\r\nStyle: Default,Arial,20\r\n\r\n";

/// A script whose events name their fields in ASS's order
fn ordered(events_line: &str, first: &str) -> String {
    let format = "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let second = "Dialogue: 0,0:00:03.00,0:00:04.00,Default,Ann,0,0,0,,second";

    format!("{HEAD}{events_line}\r\n{format}\r\n{first}\r\n{second}\r\n")
}

/// A script whose events name Name ahead of Style, which the muxer puts
/// into ffmpeg's order
fn swapped(events_line: &str, first: &str) -> String {
    let format = "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text";
    let second = "Dialogue: 0,0:00:03.00,0:00:04.00,Ann,Default,0,0,0,,second";

    format!("{HEAD}{events_line}\r\n{format}\r\n{first}\r\n{second}\r\n")
}

const ORDERED_EVENT: &str = "Dialogue: 0,0:00:01.00,0:00:02.00,Default,Bob,0,0,0,,hello, world";

const SWAPPED_EVENT: &str = "Dialogue: 0,0:00:01.00,0:00:02.00,Bob,Default,0,0,0,,hello, world";

/// `text` in UTF-16 behind its byte order mark, little-endian
fn utf16(text: &str) -> Vec<u8> {
    let units = text.encode_utf16().flat_map(u16::to_le_bytes);

    [0xFF, 0xFE].into_iter().chain(units).collect()
}

/// What the probe found in the file `name` of `text` that ffmpeg reads
/// unlike mkvmerge, and whether the muxer writes the job that keeps every
/// track of the file
async fn found_and_carried(name: &str, text: &[u8]) -> (Option<TextReadUnlikeMkvmerge>, bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, text).unwrap();
    let file = probe::probe_with(&dev_tools(), &path).await.unwrap();
    let spec = RemuxSpec::keeping_all(&file, path, "out.mkv");

    (
        file.container.text_read_unlike_mkvmerge,
        muxes(&spec, std::slice::from_ref(&file)),
    )
}

/// The file `name` of `with` keeps mkvmerge, where the probe found `found`.
/// The file of `without` goes to the muxer. Each in UTF-8 and in UTF-16
async fn assert_kept_with_and_carried_without(
    name: &str,
    with: &str,
    without: &str,
    found: TextReadUnlikeMkvmerge,
) {
    for (text, expected) in [(with, (Some(found), false)), (without, (None, true))] {
        for bytes in [text.as_bytes().to_vec(), utf16(text)] {
            let read = found_and_carried(name, &bytes).await;
            assert_eq!(read, expected, "{text:?}");
        }
    }
}

/// ffmpeg's reader of SubRip stops at a NUL, and loses every cue after it.
/// mkvmerge reads on [measured]
#[tokio::test]
async fn a_subrip_file_with_a_nul_keeps_mkvmerge() {
    let with = CUES.replace("second", "sec\0ond");

    assert_kept_with_and_carried_without("in.srt", &with, CUES, TextReadUnlikeMkvmerge::Nul).await;
}

/// ffmpeg's reader of scripts ends a line at a NUL, and keeps the rest of
/// the line in the header [measured]
#[tokio::test]
async fn a_script_with_a_nul_keeps_mkvmerge() {
    let without = ordered("[Events]", ORDERED_EVENT);
    let with = without.replace("hello", "hel\0lo");

    assert_kept_with_and_carried_without("in.ass", &with, &without, TextReadUnlikeMkvmerge::Nul)
        .await;
}

/// ffmpeg takes `00:00:03,000 -> 00:00:04,500` for text of the cue before.
/// mkvmerge takes it for a timing line [measured]
#[tokio::test]
async fn a_subrip_file_with_a_timing_line_one_reader_takes_alone_keeps_mkvmerge() {
    let with = CUES.replace("00:00:03,000 -->", "00:00:03,000 ->");

    let found = TextReadUnlikeMkvmerge::SubripTimingLine;
    assert_kept_with_and_carried_without("in.srt", &with, CUES, found).await;
}

/// mkvmerge leaves out a cue that ends before it starts. ffmpeg keeps it
/// until the next cue [measured]
#[tokio::test]
async fn a_subrip_file_with_a_cue_that_ends_before_it_starts_keeps_mkvmerge() {
    let with = CUES.replace("00:00:04,500", "00:00:02,500");

    let found = TextReadUnlikeMkvmerge::SubripTimingLine;
    assert_kept_with_and_carried_without("in.srt", &with, CUES, found).await;
}

/// Both readers end a line of SubRip at a CR alone, and read a text in UTF-8
/// from after its byte order mark [measured]
#[tokio::test]
async fn a_subrip_file_of_crs_alone_or_behind_a_mark_of_utf8_goes_to_the_muxer() {
    let crs = CUES.replace("\r\n", "\r");
    let behind_a_mark = format!("\u{FEFF}{CUES}");
    let files = [
        crs.as_bytes().to_vec(),
        utf16(&crs),
        behind_a_mark.into_bytes(),
    ];

    for bytes in files {
        assert_eq!(found_and_carried("in.srt", &bytes).await, (None, true));
    }
}

/// ffmpeg reads `Dialogue:` and a tab as an event, and mkvmerge keeps the
/// line in the header. mkvmerge reads `dialogue: ` as an event, and ffmpeg
/// keeps the line in the header [measured]
#[tokio::test]
async fn a_script_with_a_dialogue_line_of_another_form_keeps_mkvmerge() {
    let found = TextReadUnlikeMkvmerge::DialogueLineForm;
    let tab = SWAPPED_EVENT.replace("Dialogue: ", "Dialogue:\t");
    let without = swapped("[Events]", SWAPPED_EVENT);
    assert_kept_with_and_carried_without("in.ass", &swapped("[Events]", &tab), &without, found)
        .await;

    let lower = ORDERED_EVENT.replace("Dialogue: ", "dialogue: ");
    let without = ordered("[Events]", ORDERED_EVENT);
    assert_kept_with_and_carried_without("in.ass", &ordered("[Events]", &lower), &without, found)
        .await;
}

/// ffmpeg reads every event of a script whose `[Events]` line has a
/// no-break space or a vertical tab ahead of it. The muxer's reads find no
/// such section, so the copy would not put the events in ffmpeg's order
/// [measured]
#[tokio::test]
async fn a_script_with_an_event_outside_the_events_read_keeps_mkvmerge() {
    let found = TextReadUnlikeMkvmerge::EventOutsideTheEvents;
    let without = swapped("[Events]", SWAPPED_EVENT);
    for blank in ["\u{A0}", "\x0B"] {
        let with = swapped(&format!("{blank}[Events]"), SWAPPED_EVENT);
        assert_kept_with_and_carried_without("in.ass", &with, &without, found).await;
    }
}

/// mkvmerge leaves `[Events]` at a line of `[V4+ Styles]` with a vertical
/// tab ahead of it, and reads no event after it. The muxer's reads stay in
/// `[Events]` [measured]
#[tokio::test]
async fn a_script_with_a_section_line_mkvmerge_reads_alone_keeps_mkvmerge() {
    let found = TextReadUnlikeMkvmerge::SectionLine;
    let without = ordered("[Events]", ORDERED_EVENT);
    let with = without.replace(
        "\r\nDialogue: 0,0:00:03.00",
        "\r\n\x0B[V4+ Styles]\r\nDialogue: 0,0:00:03.00",
    );

    assert_kept_with_and_carried_without("in.ass", &with, &without, found).await;
}

/// mkvmerge leaves out an event whose End lies before its Start, and one
/// whose Start does not read. ffmpeg keeps the first and moves the second
/// into the header [measured]
#[tokio::test]
async fn a_script_with_an_event_whose_times_read_otherwise_keeps_mkvmerge() {
    let found = TextReadUnlikeMkvmerge::EventTimes;
    let end_before = SWAPPED_EVENT.replace("0:00:02.00", "0:00:00.50");
    let without = swapped("[Events]", SWAPPED_EVENT);
    let with = swapped("[Events]", &end_before);
    assert_kept_with_and_carried_without("in.ass", &with, &without, found).await;

    let unread = ORDERED_EVENT.replace("0:00:01.00", "x");
    let without = ordered("[Events]", ORDERED_EVENT);
    let with = ordered("[Events]", &unread);
    assert_kept_with_and_carried_without("in.ass", &with, &without, found).await;
}

/// mkvmerge reads a script whose `Format:` line names End ahead of Start by
/// the names. The copy puts Start ahead of End, as ffmpeg reads them, so the
/// times are read alike [measured]
#[tokio::test]
async fn a_script_whose_end_lies_ahead_of_its_start_goes_to_the_muxer() {
    let format = "Format: Layer, End, Start, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let first = "Dialogue: 0,0:00:02.00,0:00:01.00,Default,Bob,0,0,0,,first";
    let second = "Dialogue: 0,0:00:04.00,0:00:03.00,Default,Ann,0,0,0,,second";
    let script = format!("{HEAD}[Events]\r\n{format}\r\n{first}\r\n{second}\r\n");

    for bytes in [script.as_bytes().to_vec(), utf16(&script)] {
        assert_eq!(found_and_carried("in.ass", &bytes).await, (None, true));
    }
}

/// ffmpeg's reader of scripts ends a line at an LF alone. A script of CRs
/// alone is one line of its header to ffmpeg. A CR inside an event's line
/// ends the event to mkvmerge [measured]
#[tokio::test]
async fn a_script_with_a_carriage_return_that_no_line_feed_follows_keeps_mkvmerge() {
    let found = TextReadUnlikeMkvmerge::LoneCarriageReturn;
    let without = swapped("[Events]", SWAPPED_EVENT);
    let with = without.replace("\r\n", "\r");
    assert_kept_with_and_carried_without("in.ass", &with, &without, found).await;

    let without = ordered("[Events]", ORDERED_EVENT);
    let with = without.replace("hello", "hel\rlo");
    assert_kept_with_and_carried_without("in.ass", &with, &without, found).await;
}
