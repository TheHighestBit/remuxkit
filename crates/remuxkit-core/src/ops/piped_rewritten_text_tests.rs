//! Which text subtitle files ffmpeg reads through a copy of their text,
//! which go to the muxer so, and which keep mkvmerge, by the probe alone.
//! The copy is named among the job's scratch files, and the mux writes it

use std::path::PathBuf;

use super::graph::{Graph, anchor, mux_lines};
use super::mux::muxes;
use super::{Step, compile};
use crate::mux::{Mux, PipedSubtitles, Source, TextCopy};
use crate::plan::PlanContext;
use crate::probe::{self, MediaInfo, TextEncoding};
use crate::spec::{RemuxSpec, TrackSelection};
use crate::testing::{audio, dev_tools, info, matroska_info, plan_context, subtitle, video};

/// A file of `format`, as ffprobe names it, of one subtitle track of
/// `codec`. The probe read its text as `text`
fn text_file(format: &str, codec: &str, text: Option<TextEncoding>) -> MediaInfo {
    let mut track = subtitle(0);
    let common = track.common_mut().unwrap();
    common.codec = codec.to_owned();
    common.start_secs = Some(1.0);
    let mut file = info(vec![track]);
    file.container.format = Some(format.to_owned());
    file.container.start_secs = Some(1.0);
    file.container.text_encoding = text;

    file
}

fn subrip(text: Option<TextEncoding>) -> MediaInfo {
    text_file("srt", "subrip", text)
}

fn script(text: Option<TextEncoding>) -> MediaInfo {
    text_file("ass", "ass", text)
}

/// `file`, whose script's events the probe read as reordered, and as ones
/// the muxer can put into ffmpeg's order where `rewritable` says so
fn reordered(mut file: MediaInfo, rewritable: bool) -> MediaInfo {
    file.container.ssa_events_reordered = true;
    file.container.ssa_events_rewritable = rewritable;

    file
}

fn keeping_all(file: &MediaInfo) -> RemuxSpec {
    RemuxSpec::keeping_all(file, "in.sub", "out.mkv")
}

/// Whether remuxkit's muxer writes the output that keeps every track of
/// `file`
fn on_the_pipe(file: &MediaInfo) -> bool {
    muxes(&keeping_all(file), std::slice::from_ref(file))
}

/// The graph of the plan of `spec` over `probes`, and its mux
fn planned(spec: &RemuxSpec, probes: &[MediaInfo]) -> (Graph, Mux) {
    let context = PlanContext {
        sources: probes.to_vec(),
        ..plan_context(&probes[0])
    };
    let graph = compile(spec, &context, anchor(spec));
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    (graph, mux.expect("the muxer writes the output"))
}

/// The copy the plan of the job that keeps every track of `file` names, and
/// how the read takes the file's text after the pipe
fn copy_of(file: &MediaInfo) -> (Option<TextCopy>, Option<PipedSubtitles>) {
    let (_, mux) = planned(&keeping_all(file), std::slice::from_ref(file));

    match &mux.sources[0] {
        Source::Remuxed(remuxing) => (remuxing.text_copy.clone(), remuxing.subtitles),
        other => panic!("{other:?}"),
    }
}

/// Whether the copy is UTF-8 of a text in UTF-16, and whether it puts a
/// script's events into ffmpeg's order
fn rewrites(copy: Option<TextCopy>) -> Option<(bool, bool)> {
    copy.map(|copy| (copy.from_utf16, copy.ssa_events_reordered))
}

/// ffmpeg's reader of SubRip cuts each character that starts a line of a
/// file in UTF-16 to its first byte (`ff_text_peek_r8`,
/// `libavformat/subtitles.c`). ffmpeg reads a copy in UTF-8
#[test]
fn a_subrip_file_in_utf16_goes_to_the_muxer_through_a_copy_in_utf8() {
    let file = subrip(Some(TextEncoding::Utf16));
    assert!(on_the_pipe(&file));

    let (copy, subtitles) = copy_of(&file);
    assert_eq!(rewrites(copy), Some((true, false)));
    // the copy is UTF-8, which the read takes as it is
    assert_eq!(
        subtitles,
        Some(PipedSubtitles::SubRip {
            windows_1252: false
        })
    );
}

/// ffmpeg's reader of scripts ends a line of UTF-16 at a surrogate without
/// its pair, and reads a byte after the last whole unit as a character
/// [measured]. ffmpeg reads a copy in UTF-8
#[test]
fn a_script_in_utf16_goes_to_the_muxer_through_a_copy_in_utf8() {
    let file = script(Some(TextEncoding::Utf16));
    assert!(on_the_pipe(&file));

    assert_eq!(rewrites(copy_of(&file).0), Some((true, false)));
}

/// A character beyond the Basic Multilingual Plane is a surrogate pair in
/// UTF-16 (the Unicode Standard, 3.9). The copy holds the character, where
/// mkvmerge writes each surrogate of the pair as U+FFFD [measured]. The
/// probe reads such a file, and the plan sends it to the muxer through a
/// copy in UTF-8
#[tokio::test]
async fn a_text_in_utf16_with_a_character_beyond_the_bmp_goes_to_the_muxer() {
    let dir = tempfile::tempdir().unwrap();
    let cue = "1\r\n00:00:01,000 --> 00:00:02,000\r\nend \u{1F600}\r\n";
    let script = "[Script Info]\r\nTitle: \u{1F600}\r\nScriptType: v4.00+\r\n\r\n[Events]\r\n\
                  Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n\
                  Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,\u{1F600}\r\n";
    let files = [("in.srt", cue, "srt"), ("in.ass", script, "ass")];

    for (name, text, format) in files {
        for big_endian in [false, true] {
            let units = text.encode_utf16().flat_map(|unit| match big_endian {
                true => unit.to_be_bytes(),
                false => unit.to_le_bytes(),
            });
            let mark: [u8; 2] = if big_endian {
                [0xFE, 0xFF]
            } else {
                [0xFF, 0xFE]
            };
            let path = dir.path().join(name);
            std::fs::write(&path, mark.into_iter().chain(units).collect::<Vec<u8>>()).unwrap();
            let file = probe::probe_with(&dev_tools(), &path).await.unwrap();
            assert_eq!(file.container.format.as_deref(), Some(format));
            assert_eq!(file.container.text_encoding, Some(TextEncoding::Utf16));

            assert!(on_the_pipe(&file), "{name}");
            assert_eq!(rewrites(copy_of(&file).0), Some((true, false)), "{name}");
        }
    }
}

/// mkvmerge reads the fields of a script's events by its `Format:` lines,
/// and ffmpeg by their place. ffmpeg reads a copy with each event's fields
/// in its order. A script in Windows-1252 is copied as it is, and read as
/// Windows-1252 after the pipe. A script in UTF-16 is copied in UTF-8
#[test]
fn a_script_whose_events_name_another_order_goes_to_the_muxer_through_a_copy_in_ffmpegs_order() {
    let file = reordered(script(None), true);
    assert!(on_the_pipe(&file));
    assert_eq!(rewrites(copy_of(&file).0), Some((false, true)));

    let file = reordered(script(Some(TextEncoding::Windows1252)), true);
    assert!(on_the_pipe(&file));
    let (copy, subtitles) = copy_of(&file);
    assert_eq!(rewrites(copy), Some((false, true)));
    assert_eq!(subtitles, Some(PipedSubtitles::Ssa { windows_1252: true }));

    let file = reordered(script(Some(TextEncoding::Utf16)), true);
    assert!(on_the_pipe(&file));
    assert_eq!(rewrites(copy_of(&file).0), Some((true, true)));
}

/// A script whose events cannot be put into ffmpeg's order keeps mkvmerge:
/// one whose `Format:` line names no times, or names them after the text
/// (`ssa_script_in_ffmpegs_order`)
#[test]
fn a_script_whose_events_cannot_be_put_into_ffmpegs_order_keeps_mkvmerge() {
    assert!(!on_the_pipe(&reordered(script(None), false)));
    assert!(!on_the_pipe(&reordered(
        script(Some(TextEncoding::Utf16)),
        false
    )));
}

/// A text in UTF-8 or in Windows-1252 and a script in ffmpeg's order are
/// read by ffmpeg as they are, as before. The probe reads no order of a
/// SubRip file's events
#[test]
fn a_text_that_ffmpeg_reads_as_mkvmerge_does_has_no_copy() {
    for text in [None, Some(TextEncoding::Windows1252)] {
        assert!(on_the_pipe(&subrip(text)));
        assert_eq!(copy_of(&subrip(text)).0, None);
        assert_eq!(copy_of(&script(text)).0, None);
    }

    let mut file = subrip(None);
    file.container.ssa_events_reordered = true;
    assert_eq!(copy_of(&file).0, None);
}

/// The copy of an extra's text lies among the job's scratch files, as one
/// the mux writes. Its name ends with the file's number and kind. The
/// plan's debug text says that ffmpeg reads the copy
#[test]
fn the_copy_is_a_scratch_file_that_the_mux_writes() {
    let film = matroska_info(vec![video(0), audio(1)]);
    let extra = subrip(Some(TextEncoding::Utf16));
    let mut spec = RemuxSpec::keeping_all(&film, "in.mkv", "out.mkv");
    spec.extras.push("extra.srt".into());
    spec.tracks
        .push(TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap());

    let (graph, mux) = planned(&spec, &[film, extra]);

    assert!(matches!(&mux.sources[0], Source::Matroska(_)));
    let Source::Remuxed(remuxing) = &mux.sources[1] else {
        panic!("{:?}", mux.sources[1]);
    };
    let copy = remuxing.text_copy.as_ref().expect("a copy of the text");
    let name = copy.path.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("out.mkv.remuxkit-tmp."), "{name}");
    assert!(name.ends_with(".1.srt"), "{name}");
    assert!(graph.scratch().contains(&copy.path));
    let writes: Vec<&PathBuf> = (graph.order().unwrap().into_iter())
        .filter(|ix| matches!(graph[*ix].step, Step::Mux(_)))
        .flat_map(|ix| &graph[ix].writes)
        .collect();
    assert!(writes.contains(&&copy.path), "{writes:?}");
    let lines = mux_lines(&mux);
    let read = "file A read by ffmpeg, from a copy of its text";
    assert!(lines.iter().any(|line| line == read), "{lines:?}");
}
