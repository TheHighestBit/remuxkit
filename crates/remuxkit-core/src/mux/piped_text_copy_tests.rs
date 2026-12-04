//! A text subtitle file that ffmpeg reads through a copy of its text: a
//! SubRip file or a script in UTF-16, and a script whose events name their
//! fields in another order. Each block and each entry is what mkvmerge v100
//! writes of the file [measured]. The copy lies among the job's scratch
//! files and is gone after the read

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::id;

use super::piped_cancel_tests::{cancelled_midway, read_as_it_plays};
use super::piped_tests::piped_job;
use super::tests::{output, run};
use super::{Mux, MuxError, PipedSubtitles, Source, TextCopy};

/// A block of the output: its time, how long it lasts and its text
type Block = (Duration, Option<Duration>, String);

fn blocks(job: &Mux) -> Vec<Block> {
    let mut file = output(job);
    let mut out = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        let bytes = packet.frames.iter().collect::<Vec<_>>().concat();
        out.push((
            packet.time,
            packet.duration,
            String::from_utf8(bytes).unwrap(),
        ));
    }

    out
}

fn block(time_ms: u64, lasts_ms: u64, text: &str) -> Block {
    let lasts = Some(Duration::from_millis(lasts_ms));

    (Duration::from_millis(time_ms), lasts, text.to_owned())
}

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

fn written(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();

    path
}

/// The job of the one track of the text file at `path`, of the kind
/// `subtitles`, which ffmpeg reads through the copy `copy`
fn copied_job(path: PathBuf, subtitles: PipedSubtitles, copy: TextCopy) -> Mux {
    let mut job = piped_job(path, 0, &[0]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.subtitles = Some(subtitles);
    remuxing.text_copy = Some(copy);

    job
}

const SUBRIP: PipedSubtitles = PipedSubtitles::SubRip {
    windows_1252: false,
};

const SCRIPT: PipedSubtitles = PipedSubtitles::Ssa {
    windows_1252: false,
};

fn copy_at(path: PathBuf, from_utf16: bool, ssa_events_reordered: bool) -> TextCopy {
    TextCopy {
        path,
        from_utf16,
        ssa_events_reordered,
    }
}

/// A SubRip file with coordinates on a time line, and characters beyond
/// ASCII that start a line
const CUES: &str = "1\r\n00:00:01,000 --> 00:00:02,500 X1:100 X2:200 Y1:300 Y2:400\r\n\
                    \u{E4}rger \u{FC}ber \u{20AC}\r\n\u{65E5}\u{672C}\u{8A9E} line\r\n\r\n\
                    2\r\n00:00:05,000 --> 00:00:06,000\r\n\u{C9}t\u{E9} \u{2013} plain\r\n";

/// mkvmerge reads a SubRip file in UTF-16 as the same file in UTF-8, in
/// either byte order [measured]. Each character is whole. The coordinates
/// are left out. The lines of a cue are joined by CR LF. The entry is the
/// one of any SubRip file
#[test]
fn a_subrip_file_in_utf16_goes_out_as_mkvmerge_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    for big_endian in [false, true] {
        let path = written(dir.path(), "in.srt", &utf16(CUES, big_endian));
        let copy = copy_at(dir.path().join("copy.srt"), true, false);
        let job = copied_job(path, SUBRIP, copy);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        assert_eq!(
            blocks(&job),
            [
                block(
                    1000,
                    1500,
                    "\u{E4}rger \u{FC}ber \u{20AC}\r\n\u{65E5}\u{672C}\u{8A9E} line"
                ),
                block(5000, 1000, "\u{C9}t\u{E9} \u{2013} plain"),
            ],
            "big endian: {big_endian}"
        );
        let file = output(&job);
        let entry = &file.tracks()[0];
        assert_eq!(entry.child(id::CODEC_ID), Some(&b"S_TEXT/UTF8"[..]));
        assert_eq!(entry.child(id::LANGUAGE), Some(&b"und"[..]));
        assert!(!dir.path().join("copy.srt").exists());
    }
}

/// mkvmerge writes a surrogate without its pair as U+FFFD, and keeps the
/// character after it [measured]
#[test]
fn a_surrogate_without_its_pair_goes_out_as_the_replacement_character() {
    let dir = tempfile::tempdir().unwrap();
    // A, the high surrogate D83D, B, in UTF-16LE
    let mut text = utf16("1\r\n00:00:01,000 --> 00:00:02,000\r\nA", false);
    text.extend([0x3D, 0xD8]);
    text.extend(&utf16("B\r\n", false)[2..]);
    let path = written(dir.path(), "in.srt", &text);
    let job = copied_job(
        path,
        SUBRIP,
        copy_at(dir.path().join("copy.srt"), true, false),
    );

    run(&job).unwrap();

    assert_eq!(blocks(&job), [block(1000, 1000, "A\u{FFFD}B")]);
}

/// U+1F600 is the surrogate pair D83D DE00 in UTF-16, and F0 9F 98 80 in
/// UTF-8 (the Unicode Standard, 3.9). A cue holds the character whole, in
/// either byte order. mkvmerge writes each surrogate of the pair as U+FFFD
/// [measured], and the output holds the character the file states
#[test]
fn a_character_beyond_the_bmp_of_a_subrip_file_in_utf16_goes_out_whole() {
    let dir = tempfile::tempdir().unwrap();
    let cue = "1\r\n00:00:01,000 --> 00:00:02,000\r\n\u{1F600} at the start\r\nend \u{1F600}\r\n";
    for big_endian in [false, true] {
        let path = written(dir.path(), "in.srt", &utf16(cue, big_endian));
        let job = copied_job(
            path,
            SUBRIP,
            copy_at(dir.path().join("copy.srt"), true, false),
        );

        run(&job).unwrap();

        let (_, _, text) = &blocks(&job)[0];
        assert_eq!(
            text.as_bytes(),
            b"\xF0\x9F\x98\x80 at the start\r\nend \xF0\x9F\x98\x80",
            "big endian: {big_endian}"
        );
    }
}

/// A script in UTF-16 with U+1F600 in its header and in an event. The
/// CodecPrivate and the block each hold the character as F0 9F 98 80, in
/// either byte order
#[test]
fn a_character_beyond_the_bmp_of_a_script_in_utf16_goes_out_whole() {
    let dir = tempfile::tempdir().unwrap();
    let ass_order =
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let script = [
        "[Script Info]\r\nTitle: \u{1F600}\r\n\r\n[Events]\r\n",
        ass_order,
        "\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,end \u{1F600}\r\n",
    ]
    .concat();
    for big_endian in [false, true] {
        let path = written(dir.path(), "in.ass", &utf16(&script, big_endian));
        let job = copied_job(
            path,
            SCRIPT,
            copy_at(dir.path().join("copy.ass"), true, false),
        );

        run(&job).unwrap();

        let file = output(&job);
        let private = [
            &b"[Script Info]\r\nTitle: \xF0\x9F\x98\x80\r\n\r\n[Events]\r\n"[..],
            ass_order.as_bytes(),
            b"\r\n\r\n",
        ]
        .concat();
        assert_eq!(file.tracks()[0].codec_private(), Some(&private[..]));
        let (_, _, text) = &blocks(&job)[0];
        assert_eq!(
            text.as_bytes(),
            b"0,0,Default,,0,0,0,,end \xF0\x9F\x98\x80",
            "big endian: {big_endian}"
        );
    }
}

/// The script's header, ahead of the `Format:` line of its events
const HEAD: &str = "[Script Info]\r\nTitle: T\u{EB}st\r\nScriptType: v4.00+\r\n\r\n\
                    [V4+ Styles]\r\nFormat: Name, Fontname, Fontsize\r\n\
                    Style: Default,Arial,20\r\nStyle: Other,Arial,30\r\n\r\n[Events]\r\n";

/// A `Format:` line with the name and the style swapped
const SWAPPED: &str =
    "Format: Layer, Start, End, Name, Style, MarginL, MarginR, MarginV, Effect, Text";

/// Three events and a comment line, by `SWAPPED`
const SWAPPED_EVENTS: &str = "Dialogue: 0,0:00:01.00,0:00:02.50,,Default,0,0,0,,First line\\Nsecond\r\n\
     Comment: 0,0:00:02.00,0:00:03.00,,Default,0,0,0,,a comment, here\r\n\
     Dialogue: 2,0:00:03.00,0:00:04.00,Bob,Other,10,20,30,fx,{\\i1}Second, with, commas\r\n\
     Dialogue: 1,0:00:05.00,0:00:06.25,Al,Default,0,0,0,,Gr\u{FC}\u{DF}e \u{2013} \u{20AC}\r\n";

/// What mkvmerge writes of the script of `SWAPPED` [measured]: each event's
/// fields by their names, and the script's own `Format:` line in the
/// CodecPrivate
fn assert_swapped_script_as_mkvmerge_writes_it(job: &Mux) {
    let file = output(job);
    let entry = &file.tracks()[0];
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"S_TEXT/ASS"[..]));
    let private = [
        HEAD,
        SWAPPED,
        "\r\nComment: 0,0:00:02.00,0:00:03.00,,Default,0,0,0,,a comment, here\r\n\r\n",
    ]
    .concat();
    assert_eq!(
        String::from_utf8_lossy(entry.codec_private().unwrap()),
        private
    );
    assert_eq!(
        blocks(job),
        [
            block(1000, 1500, "0,0,Default,,0,0,0,,First line\\Nsecond"),
            block(
                3000,
                1000,
                "1,2,Other,Bob,10,20,30,fx,{\\i1}Second, with, commas"
            ),
            block(
                5000,
                1250,
                "2,1,Default,Al,0,0,0,,Gr\u{FC}\u{DF}e \u{2013} \u{20AC}"
            ),
        ]
    );
}

#[test]
fn a_script_whose_events_name_another_order_goes_out_as_mkvmerge_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    let script = [HEAD, SWAPPED, "\r\n", SWAPPED_EVENTS].concat();
    let path = written(dir.path(), "in.ass", script.as_bytes());
    let job = copied_job(
        path,
        SCRIPT,
        copy_at(dir.path().join("copy.ass"), false, true),
    );

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_swapped_script_as_mkvmerge_writes_it(&job);
    assert!(!dir.path().join("copy.ass").exists());
}

/// A script in Windows-1252 is read as such after the pipe, and a script in
/// UTF-16 is copied in UTF-8. mkvmerge writes each as it writes the script
/// in UTF-8 [measured]
#[test]
fn a_script_in_windows_1252_or_in_utf16_whose_events_name_another_order_goes_out_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let script = [HEAD, SWAPPED, "\r\n", SWAPPED_EVENTS].concat();
    // each character of the script is one of Windows-1252
    let windows_1252: Vec<u8> = (script.chars())
        .map(|character| match character {
            '\u{20AC}' => 0x80,
            '\u{2013}' => 0x96,
            other => u8::try_from(u32::from(other)).unwrap(),
        })
        .collect();
    let in_windows_1252 = PipedSubtitles::Ssa { windows_1252: true };
    let files = [
        ("in1252.ass", windows_1252, false, in_windows_1252),
        ("le.ass", utf16(&script, false), true, SCRIPT),
        ("be.ass", utf16(&script, true), true, SCRIPT),
    ];

    for (name, bytes, from_utf16, subtitles) in files {
        let path = written(dir.path(), name, &bytes);
        let copy = copy_at(dir.path().join("copy.ass"), from_utf16, true);
        let job = copied_job(path, subtitles, copy);

        run(&job).unwrap();

        assert_swapped_script_as_mkvmerge_writes_it(&job);
    }
}

/// mkvmerge writes the layer of a script that names none empty [measured]
#[test]
fn a_script_without_a_layer_goes_out_with_empty_layers() {
    let dir = tempfile::tempdir().unwrap();
    let format = "Format: Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let script = [
        HEAD,
        format,
        "\r\nDialogue: 0:00:01.00,0:00:02.50,Default,,0,0,0,,First\r\n",
        "Dialogue: 0:00:03.00,0:00:04.00,Other,Bob,10,20,30,fx,Second, with, commas\r\n",
    ]
    .concat();
    let path = written(dir.path(), "in.ass", script.as_bytes());
    let job = copied_job(
        path,
        SCRIPT,
        copy_at(dir.path().join("copy.ass"), false, true),
    );

    run(&job).unwrap();

    let file = output(&job);
    let private = [HEAD, format, "\r\n\r\n"].concat();
    assert_eq!(
        String::from_utf8_lossy(file.tracks()[0].codec_private().unwrap()),
        private
    );
    assert_eq!(
        blocks(&job),
        [
            block(1000, 1500, "0,,Default,,0,0,0,,First"),
            block(3000, 1000, "1,,Other,Bob,10,20,30,fx,Second, with, commas"),
        ]
    );
}

/// ffmpeg's reader of scripts ends a line of UTF-16 at a surrogate without
/// its pair, and leaves out the unit after it [measured]. Through the copy
/// the script goes out as mkvmerge writes it: U+FFFD for the surrogate
#[test]
fn a_script_in_utf16_with_a_surrogate_without_its_pair_goes_out_as_mkvmerge_writes_it() {
    let dir = tempfile::tempdir().unwrap();
    let ass_order =
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";
    let mut text = utf16(&[HEAD, ass_order, "\r\n"].concat(), false);
    text.extend(&utf16("Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,A", false)[2..]);
    // the high surrogate D83D, B
    text.extend([0x3D, 0xD8]);
    text.extend(&utf16("B\r\n", false)[2..]);
    let path = written(dir.path(), "in.ass", &text);
    let job = copied_job(
        path,
        SCRIPT,
        copy_at(dir.path().join("copy.ass"), true, false),
    );

    run(&job).unwrap();

    assert_eq!(
        blocks(&job),
        [block(1000, 1000, "0,0,Default,,0,0,0,,A\u{FFFD}B")]
    );
}

/// A copy that keeps a script's order fails the read at the guard on the
/// order of the events, after ffmpeg read the copy. A text without a mark
/// of UTF-16 fails the read ahead of ffmpeg. Neither read leaves a copy
#[test]
fn the_copy_is_gone_after_a_failed_read() {
    let dir = tempfile::tempdir().unwrap();
    let script = [HEAD, SWAPPED, "\r\n", SWAPPED_EVENTS].concat();
    let path = written(dir.path(), "in.ass", &utf16(&script, false));
    let copy = dir.path().join("copy.ass");
    let job = copied_job(path, SCRIPT, copy_at(copy.clone(), true, false));

    match run(&job) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains(SWAPPED), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert!(!copy.exists());

    let path = written(dir.path(), "plain.srt", CUES.as_bytes());
    let job = copied_job(path, SUBRIP, copy_at(copy.clone(), true, false));
    assert!(matches!(run(&job), Err(MuxError::Failed(_))));
    assert!(!copy.exists());
}

/// ffmpeg reads the file as it plays, and holds the second cue back for 40
/// seconds. The cancel kills ffmpeg, and the copy goes with the read
#[test]
fn the_copy_is_gone_after_a_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let cues = "1\r\n00:00:00,500 --> 00:00:01,000\r\nOne\r\n\r\n\
                2\r\n00:00:40,000 --> 00:00:41,000\r\nTwo\r\n";
    let path = written(dir.path(), "in.srt", &utf16(cues, false));
    let copy = dir.path().join("copy.srt");
    let job = read_as_it_plays(copied_job(path, SUBRIP, copy_at(copy.clone(), true, false)));

    let (ended, _) = cancelled_midway(job);

    assert!(matches!(ended, Err(MuxError::Cancelled)), "{ended:?}");
    assert!(!copy.exists());
}

/// Each read of a file writes a copy of its own, beside the one the plan
/// names, as each read of the pipe starts an ffmpeg of its own. The first
/// read writes the one the plan names
#[test]
fn a_second_read_of_a_file_writes_a_copy_of_its_own() {
    let planned = copy_at(
        PathBuf::from("dir/out.mkv.remuxkit-tmp.0.0.ass"),
        true,
        true,
    );

    let first = planned.of_read(0);
    let second = planned.of_read(1);

    assert_eq!(first, planned);
    assert_ne!(second.path, planned.path);
    assert_eq!(second.path.parent(), planned.path.parent());
    assert_eq!(second.path.extension(), planned.path.extension());
    assert_eq!(
        (second.from_utf16, second.ssa_events_reordered),
        (true, true)
    );
}
