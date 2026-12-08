use std::io::Cursor;
use std::time::Duration;

use muxkit::{ChapterShape, Identity, PlainChapter};

use super::matroska_identity::attach_matroska_identity;
use super::mp4_tracks::read_mp4_from;
use super::mp4_tracks_tests::aac;
use super::{ChapterNames, SourceChapter, SourceChapters, parse};
use crate::testing::{Mp4File, Mp4Sample, Mp4Track, info, mp4_box, mp4_full_box};

/// ffprobe's document of a file of `format` that holds three chapters. The
/// second starts 247501 ticks of a 90000th of a second in, and the third
/// 27500111 ticks of 100 nanoseconds. The first has a title, the second an
/// empty one, and the third none
fn document_of(format: &str) -> Vec<u8> {
    let document = format!(
        r#"{{
            "streams": [],
            "chapters": [
                {{"id": 0, "time_base": "1/1000", "start": 1500, "start_time": "1.500000",
                  "end": 2750, "end_time": "2.750000", "tags": {{"title": "First"}}}},
                {{"id": 1, "time_base": "1/90000", "start": 247501, "start_time": "2.750011",
                  "end": 360000, "end_time": "4.000000", "tags": {{"TITLE": ""}}}},
                {{"id": 2, "time_base": "1/10000000", "start": 27500111,
                  "start_time": "2.750011", "end": 40920000, "end_time": "4.092000"}}
            ],
            "format": {{"format_name": "{format}"}}
        }}"#
    );

    document.into_bytes()
}

fn row(uid: Option<u64>, nanos: u64, name: &str) -> SourceChapter {
    SourceChapter {
        uid,
        nanos,
        name: name.to_owned(),
    }
}

/// The starts are those of the Matroska stream that ffmpeg wrote of a file
/// with these chapters: `00:00:01.500000000`, `00:00:02.750011111` and
/// `00:00:02.750011100` [measured, ffmpeg n8.1, read with mkvinfo]. That
/// stream gives the output its chapters
#[test]
fn a_file_that_ffmpeg_reads_for_the_mux_has_the_chapters_ffprobe_lists() {
    let info = parse(&document_of("mp3"), None).unwrap();

    let expected = vec![
        row(None, 1_500_000_000, "First"),
        row(None, 2_750_011_111, ""),
        row(None, 2_750_011_100, ""),
    ];
    assert_eq!(info.chapters, SourceChapters::Plain(expected));
}

/// The mux leaves out the chapters of ffmpeg's stream of an Ogg file. It
/// reads an ADTS file itself, and ffmpeg reads no file of NUT for it. A
/// Matroska and an MP4 file give their chapters by remuxkit's own readers
#[test]
fn ffprobes_chapters_are_not_those_of_a_file_whose_output_takes_none_of_ffmpeg() {
    for format in [
        "ogg",
        "aac",
        "nut",
        "matroska,webm",
        "mov,mp4,m4a,3gp,3g2,mj2",
    ] {
        let info = parse(&document_of(format), None).unwrap();
        assert_eq!(info.chapters, SourceChapters::None, "{format}");
    }
}

#[test]
fn a_start_that_does_not_read_or_lies_before_0_gives_no_chapters() {
    let of = |chapter: &str| {
        let document = format!(
            r#"{{"streams": [], "chapters": [{chapter}], "format": {{"format_name": "mp3"}}}}"#
        );
        parse(document.as_bytes(), None).unwrap().chapters
    };

    assert_eq!(
        of(r#"{"time_base": "1/1000", "start": 20}"#),
        SourceChapters::Plain(vec![row(None, 20_000_000, "")])
    );
    assert_eq!(
        of(r#"{"time_base": "1/1000", "start": -20}"#),
        SourceChapters::None
    );
    assert_eq!(
        of(r#"{"time_base": "1/0", "start": 20}"#),
        SourceChapters::None
    );
    assert_eq!(
        of(r#"{"time_base": "1000", "start": 20}"#),
        SourceChapters::None
    );
    assert_eq!(of(r#"{"time_base": "1/1000"}"#), SourceChapters::None);
}

#[test]
fn a_matroska_file_has_the_chapters_of_its_identity_with_their_uids() {
    let chapters_of = |shape: Option<ChapterShape>| {
        let identity = Identity {
            chapters: shape,
            ..Identity::default()
        };
        let mut info = info(Vec::new());
        attach_matroska_identity(&mut info, &identity);
        info.chapters
    };
    let plain = ChapterShape::Plain(vec![
        PlainChapter {
            uid: 71,
            start: Duration::ZERO,
            name: "Start".to_owned(),
        },
        PlainChapter {
            uid: 72,
            start: Duration::from_nanos(90_000_000_123),
            name: String::new(),
        },
    ]);
    let other = ChapterShape::Other {
        editions: 2,
        chapters: 16,
    };

    let rows = vec![row(Some(71), 0, "Start"), row(Some(72), 90_000_000_123, "")];
    assert_eq!(chapters_of(Some(plain)), SourceChapters::Plain(rows));
    let counted = SourceChapters::Other {
        editions: 2,
        chapters: 16,
    };
    assert_eq!(chapters_of(Some(other)), counted);
    assert_eq!(chapters_of(None), SourceChapters::None);
}

/// A `chpl` counts in ticks of 100 nanoseconds. The mux names a chapter
/// without a name by its place, so the probe lists it by that name
#[test]
fn an_mp4_file_has_the_chapters_a_mux_of_it_writes() {
    let sound = |n: u8| Mp4Sample::new(&[n; 8], 1024);
    let track = Mp4Track::new(1, b"soun", aac(), 48000, vec![sound(0), sound(1)]);
    let chapter = |ticks: u64, name: &str| {
        let length = u8::try_from(name.len()).unwrap();
        [&ticks.to_be_bytes()[..], &[length], name.as_bytes()].concat()
    };
    let list = [
        vec![0, 0, 0, 0, 2],
        chapter(0, "Opening"),
        chapter(900_000_000, ""),
    ];
    let mut file = Mp4File::new(vec![track]);
    file.movie_boxes = vec![mp4_box(
        b"udta",
        &mp4_full_box(b"chpl", 1, 0, &list.concat()),
    )];

    let read = read_mp4_from(&mut Cursor::new(file.bytes())).unwrap();

    let rows = vec![
        row(None, 0, "Opening"),
        row(None, 90_000_000_000, "Chapter 02"),
    ];
    assert_eq!(
        SourceChapters::of_mp4(&read.chapters),
        SourceChapters::Plain(rows)
    );

    let without = Mp4File::new(vec![Mp4Track::new(
        1,
        b"soun",
        aac(),
        48000,
        vec![sound(0)],
    )]);
    let read = read_mp4_from(&mut Cursor::new(without.bytes())).unwrap();
    assert_eq!(SourceChapters::of_mp4(&read.chapters), SourceChapters::None);
}

#[test]
fn the_names_of_a_list_are_absent_numbered_or_its_own() {
    let of = |names: &[&str]| ChapterNames::of(names.iter().copied());

    assert_eq!(of(&["", ""]), ChapterNames::Absent);
    assert_eq!(
        of(&["Chapter 01", "Chapter 2", "Chapter 100"]),
        ChapterNames::Numbered
    );
    assert_eq!(of(&["Chapter 01", "The end"]), ChapterNames::Own);
    assert_eq!(of(&["Chapter 01", ""]), ChapterNames::Own);
    assert_eq!(of(&["Chapter", "Chapter 1a"]), ChapterNames::Own);
}
