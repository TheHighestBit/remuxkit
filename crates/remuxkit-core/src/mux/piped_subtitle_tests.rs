//! A file of subtitles that ffmpeg reads, written by the muxer: each block
//! and each entry as mkvmerge v100 writes the file. The files are written
//! by the tests, and each expected value is worked out from the file by
//! mkvmerge's rules [measured]

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::{TrackEntry, id};

use super::piped_tests::piped_job;
use super::tests::{output, run};
use super::{Mux, MuxError, PipedSubtitles, Source};
use crate::testing::{VobSubCue, sub_picture_unit, vobsub_pair};

/// The job of `streams` of the subtitle file at `path`, a file of the kind
/// `subtitles` that ffmpeg reads
fn subtitle_job(path: PathBuf, streams: &[u64], subtitles: PipedSubtitles) -> Mux {
    let mut job = piped_job(path, 0, streams);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.subtitles = Some(subtitles);

    job
}

/// A block of the output: its track's number, its time, how long it lasts
/// and its bytes
type Block = (u64, Duration, Option<Duration>, Vec<u8>);

fn blocks(job: &Mux) -> Vec<Block> {
    let mut file = output(job);
    let mut out = Vec::new();
    while let Some((number, packet)) = file.next_packet().unwrap() {
        let bytes = packet.frames.iter().collect::<Vec<_>>().concat();
        out.push((number, packet.time, packet.duration, bytes));
    }

    out
}

fn text_block(time_ms: u64, lasts_ms: u64, text: &str) -> Block {
    let lasts = Some(Duration::from_millis(lasts_ms));

    (
        1,
        Duration::from_millis(time_ms),
        lasts,
        text.as_bytes().to_vec(),
    )
}

fn written(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();

    path
}

const UTF8: PipedSubtitles = PipedSubtitles::SubRip {
    windows_1252: false,
};

/// A SubRip file with CR LF in its first cue and LF after it, coordinates
/// on a time line, its cues out of time order, a cue that ends where it
/// starts, a cue of blanks, and no line end at its end
const SUBRIP: &str = "1\r\n00:00:01,000 --> 00:00:02,500 X1:100 X2:200 Y1:300 Y2:400\r\n\
                      <i>One</i> line  \r\n  Two line\r\n\r\n\
                      2\n00:00:05,000 --> 00:00:06,000\nLater\n\n\
                      3\n00:00:03,000 --> 00:00:03,000\nZero\n\n\
                      4\n00:00:03,500 --> 00:00:04,000\n   \n\n\
                      5\n00:00:07,000 --> 00:00:08,250\nA\n\t\nB";

/// mkvmerge writes each cue in time order, its lines ending with CR LF and
/// without the blanks at their ends, and without the coordinates. It
/// leaves out the cue that lasts no time and the cue of blanks
#[test]
fn a_subrip_files_cues_go_out_as_mkvmerge_writes_them() {
    let dir = tempfile::tempdir().unwrap();
    let job = subtitle_job(written(dir.path(), "in.srt", SUBRIP.as_bytes()), &[0], UTF8);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(
        blocks(&job),
        [
            text_block(1000, 1500, "<i>One</i> line\r\nTwo line"),
            text_block(5000, 1000, "Later"),
            text_block(7000, 1250, "A\r\n\r\nB"),
        ]
    );
    let file = output(&job);
    let entry = &file.tracks()[0];
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"S_TEXT/UTF8"[..]));
    // a file of text names no language, which mkvmerge writes as `und`
    assert_eq!(entry.child(id::LANGUAGE), Some(&b"und"[..]));
    assert_eq!(entry.child(id::LANGUAGE_BCP47), Some(&b"und"[..]));
}

/// "Grüße – €" in Windows-1252, where 0x96 is the en dash and 0x80 the
/// euro sign (the Unicode Consortium's CP1252.TXT)
const CUE_IN_WINDOWS_1252: &[u8] = b"1\n00:00:01,000 --> 00:00:02,000\nGr\xFC\xDFe \x96 \x80\n";

/// A text that is neither UTF-16 behind its mark nor valid UTF-8 is read
/// as Windows-1252. ffmpeg passes its bytes on as they are
#[test]
fn a_file_in_windows_1252_goes_out_in_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), "in.srt", CUE_IN_WINDOWS_1252);
    let job = subtitle_job(path, &[0], PipedSubtitles::SubRip { windows_1252: true });

    run(&job).unwrap();

    assert_eq!(blocks(&job), [text_block(1000, 1000, "Grüße – €")]);
}

/// A text that is valid UTF-8 passes as it is. ffmpeg skips a UTF-8 byte
/// order mark, which is then in no cue
#[test]
fn a_file_in_utf8_goes_out_as_it_is_without_its_byte_order_mark() {
    let dir = tempfile::tempdir().unwrap();
    let cue = "1\n00:00:01,000 --> 00:00:02,000\nGrüße – €\n";
    let marked = [&[0xEF, 0xBB, 0xBF][..], cue.as_bytes()].concat();

    for (name, bytes) in [("plain.srt", cue.as_bytes()), ("marked.srt", &marked[..])] {
        let job = subtitle_job(written(dir.path(), name, bytes), &[0], UTF8);
        run(&job).unwrap();
        assert_eq!(
            blocks(&job),
            [text_block(1000, 1000, "Grüße – €")],
            "{name}"
        );
    }
}

/// An ASS script: its `[Script Info]` with a comment line, its styles, its
/// events with a `Comment:` line and an event that ends with blanks, and a
/// `[Fonts]` section after them
const ASS: &str = "[Script Info]\n; a comment line\nScriptType: v4.00+\n\n\
                   [V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n\n\
                   [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:01.00,0:00:02.50,Default,,0,0,0,,First line\\Nsecond  \n\
                   Comment: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,a comment\n\
                   Dialogue: 2,0:00:03.00,0:00:04.00,Default,Bob,10,20,30,fx,{\\i1}Second, with, commas\n\
                   \n[Fonts]\nfontname: f_0.ttf\n!!%#!Q1&\n";

/// The script's header as mkvmerge writes it: each line with CR LF, the
/// `[Fonts]` section left out, the empty line before it kept
const ASS_HEADER: &str = "[Script Info]\r\n; a comment line\r\nScriptType: v4.00+\r\n\r\n\
                          [V4+ Styles]\r\nFormat: Name, Fontname\r\nStyle: Default,Arial\r\n\r\n\
                          [Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n\
                          Comment: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,a comment\r\n\r\n";

fn codec_id(entry: &TrackEntry) -> String {
    String::from_utf8(entry.child(id::CODEC_ID).unwrap().to_vec()).unwrap()
}

/// A block of a script holds `ReadOrder, Layer, Style, Name, MarginL,
/// MarginR, MarginV, Effect, Text` (the Matroska codec specifications,
/// `S_TEXT/ASS`). The read order counts the events in the script's order
#[test]
fn an_ass_scripts_entry_and_events_go_out_as_mkvmerge_writes_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), "in.ass", ASS.as_bytes());
    let job = subtitle_job(
        path,
        &[0],
        PipedSubtitles::Ssa {
            windows_1252: false,
        },
    );

    run(&job).unwrap();

    let file = output(&job);
    let entry = &file.tracks()[0];
    assert_eq!(codec_id(entry), "S_TEXT/ASS");
    assert_eq!(entry.codec_private(), Some(ASS_HEADER.as_bytes()));
    assert_eq!(
        blocks(&job),
        [
            text_block(1000, 1500, "0,0,Default,,0,0,0,,First line\\Nsecond"),
            text_block(
                3000,
                1000,
                "1,2,Default,Bob,10,20,30,fx,{\\i1}Second, with, commas"
            ),
        ]
    );
}

/// An SSA script names its first field Marked, where ASS has the layer.
/// mkvmerge names it `S_TEXT/SSA`, and writes the layer of each event
/// empty
#[test]
fn an_ssa_script_goes_out_as_ssa_without_layers() {
    let dir = tempfile::tempdir().unwrap();
    let ssa = "[Script Info]\nScriptType: v4.00\n\n[V4 Styles]\nFormat: Name, Fontname\n\
               Style: Default,Arial\n\n[Events]\n\
               Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
               Dialogue: Marked=0,0:00:01.00,0:00:02.00,Default,,0000,0000,0000,,Text\n";
    let path = written(dir.path(), "in.ssa", ssa.as_bytes());
    let job = subtitle_job(
        path,
        &[0],
        PipedSubtitles::Ssa {
            windows_1252: false,
        },
    );

    run(&job).unwrap();

    let file = output(&job);
    assert_eq!(codec_id(&file.tracks()[0]), "S_TEXT/SSA");
    assert_eq!(
        blocks(&job),
        [text_block(1000, 1000, "0,,Default,,0000,0000,0000,,Text")]
    );
}

/// ffmpeg reads a script behind a byte order mark of UTF-16 as UTF-16, in
/// either byte order, and writes its text in UTF-8. It skips a UTF-8 byte
/// order mark, which is then not in the CodecPrivate
#[test]
fn a_script_behind_a_byte_order_mark_goes_out_in_utf8_without_the_mark() {
    let dir = tempfile::tempdir().unwrap();
    let script = "[Script Info]\nTitle: Tëst €\n\n[Events]\n\
                  Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                  Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Grüße – €\n";
    let units = || script.encode_utf16();
    let little: Vec<u8> = [0xFF, 0xFE]
        .into_iter()
        .chain(units().flat_map(u16::to_le_bytes))
        .collect();
    let big: Vec<u8> = [0xFE, 0xFF]
        .into_iter()
        .chain(units().flat_map(u16::to_be_bytes))
        .collect();
    let marked = [&[0xEF, 0xBB, 0xBF][..], script.as_bytes()].concat();
    let header = "[Script Info]\r\nTitle: Tëst €\r\n\r\n[Events]\r\n\
                  Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n\r\n";

    for (name, bytes) in [("le.ass", little), ("be.ass", big), ("utf8.ass", marked)] {
        let path = written(dir.path(), name, &bytes);
        let job = subtitle_job(
            path,
            &[0],
            PipedSubtitles::Ssa {
                windows_1252: false,
            },
        );
        run(&job).unwrap();

        let file = output(&job);
        assert_eq!(
            file.tracks()[0].codec_private(),
            Some(header.as_bytes()),
            "{name}"
        );
        let event = text_block(1000, 1000, "0,0,Default,,0,0,0,,Grüße – €");
        assert_eq!(blocks(&job), [event], "{name}");
    }
}

/// The header and the events of a script in Windows-1252 are both read as
/// such
#[test]
fn a_script_in_windows_1252_goes_out_in_utf8() {
    let dir = tempfile::tempdir().unwrap();
    // "Tëst €" and "Grüße – €", where 0x96 is the en dash and 0x80 the euro
    // sign
    let script = b"[Script Info]\nTitle: T\xEBst \x80\n\n[Events]\n\
                   Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Gr\xFC\xDFe \x96 \x80\n";
    let path = written(dir.path(), "in.ass", script);
    let job = subtitle_job(path, &[0], PipedSubtitles::Ssa { windows_1252: true });

    run(&job).unwrap();

    let header = "[Script Info]\r\nTitle: Tëst €\r\n\r\n[Events]\r\n\
                  Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n\r\n";
    let file = output(&job);
    assert_eq!(file.tracks()[0].codec_private(), Some(header.as_bytes()));
    let event = text_block(1000, 1000, "0,0,Default,,0,0,0,,Grüße – €");
    assert_eq!(blocks(&job), [event]);
}

/// ffmpeg reads every script's events in ASS's order of fields. A script
/// that names another order would come out with its fields mixed up
#[test]
fn a_script_whose_events_name_another_order_of_fields_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let script = "[Script Info]\n\n[Events]\n\
                  Format: Start, End, Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                  Dialogue: 0:00:01.00,0:00:02.50,4,Default,,0,0,0,,Reordered\n";
    let path = written(dir.path(), "in.ass", script.as_bytes());
    let job = subtitle_job(
        path,
        &[0],
        PipedSubtitles::Ssa {
            windows_1252: false,
        },
    );

    match run(&job) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("Format: Start, End"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// The lines of a VobSub index ahead of its streams, which mkvmerge and
/// ffmpeg write as the CodecPrivate, each with LF
const VOBSUB_HEADER: [&str; 3] = [
    "size: 720x480",
    "palette: 000000, ffffff, 808080, ff0000, 00ff00, 0000ff, ffff00, 00ffff, ff00ff, 101010, \
     202020, 303030, 404040, 505050, 606060, 707070",
    "forced subs: OFF",
];

/// Each packet of a VobSub stream is its sub-picture unit as the `.sub`
/// holds it, at the time the index gives it. It lasts until the unit's
/// control sequence stops the display: 88 steps of 1024 ticks of 90 kHz
/// are 1001.24 ms, and 44 steps 500.62 ms, each to the millisecond as
/// mkvmerge writes them. The output writes them plain, where mkvmerge
/// compresses them with zlib (docs/design/native-muxer.md's table of
/// differences)
#[test]
fn a_vobsub_pairs_streams_go_out_with_their_languages_and_display_times() {
    let dir = tempfile::tempdir().unwrap();
    let cue = |stream, millis, shown_steps, width| VobSubCue {
        stream,
        millis,
        shown_steps,
        width,
    };
    let cues = [
        cue(0, 1000, 88, 4),
        cue(1, 1500, 88, 5),
        cue(0, 3000, 44, 6),
        cue(1, 600_000, 44, 7),
    ];
    let (index, sub) = vobsub_pair(&VOBSUB_HEADER, &[(0, "en"), (1, "de")], &cues);
    let path = written(dir.path(), "in.idx", index.as_bytes());
    written(dir.path(), "in.sub", &sub);
    let job = subtitle_job(path, &[0, 1], PipedSubtitles::VobSub);

    run(&job).unwrap();

    let file = output(&job);
    let private = "size: 720x480\npalette: 000000, ffffff, 808080, ff0000, 00ff00, 0000ff, ffff00, \
                   00ffff, ff00ff, 101010, 202020, 303030, 404040, 505050, 606060, 707070\n\
                   forced subs: OFF\n";
    for (entry, (iso_639_2, bcp47)) in file.tracks().iter().zip([("eng", "en"), ("ger", "de")]) {
        assert_eq!(codec_id(entry), "S_VOBSUB");
        assert_eq!(entry.codec_private(), Some(private.as_bytes()));
        assert_eq!(entry.child(id::LANGUAGE), Some(iso_639_2.as_bytes()));
        assert_eq!(entry.child(id::LANGUAGE_BCP47), Some(bcp47.as_bytes()));
        // plain, where mkvmerge compresses
        assert_eq!(entry.child(id::CONTENT_ENCODINGS), None);
    }
    let packet = |number: u64, cue: &VobSubCue, lasts_ms: u64| {
        let lasts = Some(Duration::from_millis(lasts_ms));
        (
            number,
            Duration::from_millis(cue.millis),
            lasts,
            sub_picture_unit(cue),
        )
    };
    assert_eq!(
        blocks(&job),
        [
            packet(1, &cues[0], 1001),
            packet(2, &cues[1], 1001),
            packet(1, &cues[2], 501),
            packet(2, &cues[3], 501),
        ]
    );
}

/// Two streams stored one after the other, where the first stream's last
/// index entry points at the pack where the second stream starts. ffmpeg
/// gives that entry as a packet of no bytes. mkvmerge writes no block of
/// it [measured]. The output is the one of the index without the entry
#[test]
fn a_vobsub_index_entry_of_another_streams_pack_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let cue = |stream, millis| VobSubCue {
        stream,
        millis,
        shown_steps: 88,
        width: 4,
    };
    let cues = [cue(0, 1000), cue(0, 3000), cue(1, 1500), cue(1, 4000)];
    let (index, sub) = vobsub_pair(&VOBSUB_HEADER, &[(0, "en"), (1, "de")], &cues);
    // each cue is a pack of 2048 bytes, and the second stream's first is
    // the third
    let last_of_the_first = "filepos: 000000800
";
    let pointing = format!(
        "{last_of_the_first}timestamp: 00:00:06:000, filepos: 000001000
"
    );
    assert_eq!(index.matches(last_of_the_first).count(), 1);
    let pointed = index.replace(last_of_the_first, &pointing);
    let path = written(dir.path(), "in.idx", pointed.as_bytes());
    written(dir.path(), "in.sub", &sub);
    let job = subtitle_job(path, &[0, 1], PipedSubtitles::VobSub);
    let apart = tempfile::tempdir().unwrap();
    let path = written(apart.path(), "in.idx", index.as_bytes());
    written(apart.path(), "in.sub", &sub);
    let without = subtitle_job(path, &[0, 1], PipedSubtitles::VobSub);
    run(&without).unwrap();

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let packet = |number: u64, cue: &VobSubCue| {
        let lasts = Some(Duration::from_millis(1001));
        let time = Duration::from_millis(cue.millis);
        (number, time, lasts, sub_picture_unit(cue))
    };
    assert_eq!(
        blocks(&job),
        [
            packet(1, &cues[0]),
            packet(2, &cues[2]),
            packet(1, &cues[1]),
            packet(2, &cues[3]),
        ]
    );
    assert_eq!(blocks(&job), blocks(&without));
    assert_eq!(
        output(&job).info().duration,
        output(&without).info().duration
    );
}

/// ffmpeg reads a VobSub stream in the order of its index, and raises the
/// time of an entry that lies before the one ahead of it to that one's
/// time. mkvmerge sorts the entries by their times [measured]. The job
/// fails by the guard on ffmpeg's log, which names the stream and the times
#[test]
fn a_vobsub_index_out_of_time_order_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let cue = |millis| VobSubCue {
        stream: 0,
        millis,
        shown_steps: 44,
        width: 4,
    };
    let cues = [cue(1000), cue(3000), cue(2990), cue(5000)];
    let (index, sub) = vobsub_pair(&VOBSUB_HEADER, &[(0, "en")], &cues);
    let path = written(dir.path(), "in.idx", index.as_bytes());
    written(dir.path(), "in.sub", &sub);
    let job = subtitle_job(path, &[0], PipedSubtitles::VobSub);

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("previous: 3000, current: 2990"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}
