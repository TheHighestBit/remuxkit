//! What the reader takes of an MP4 file for the whole file: its title, its
//! comment and encoder, its encoder delay and its chapters, each as
//! mkvmerge v100 reads it, and a `moov` that zlib compressed

use std::io::{Cursor, Write};

use flate2::Compression;
use flate2::write::ZlibEncoder;

use super::head::Chapter;
use super::movie::Movie;
use super::{FileRefusal, Mp4Error};
use crate::testing::{
    Mp4Edit, Mp4File, Mp4Sample, Mp4Track, hvcc, mp4_box, mp4_full_box, sample_entry, visual_entry,
};

const TITLE: [u8; 4] = [0xA9, b'n', b'a', b'm'];
const ENCODER: [u8; 4] = [0xA9, b't', b'o', b'o'];
const COMMENT: [u8; 4] = [0xA9, b'c', b'm', b't'];

fn read(file: &[u8]) -> Movie {
    Movie::read(&mut Cursor::new(file)).unwrap()
}

/// A video track of three samples of 24 ticks each, at 600 a second
fn video(track_id: u32) -> Mp4Track {
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&[]))]);
    let samples = (0..3).map(|n| Mp4Sample::new(&[n; 40], 24)).collect();

    Mp4Track::new(track_id, b"vide", entry, 600, samples)
}

/// A file of one video track whose `moov` holds a `udta` of `boxes`
fn with_udta(boxes: &[Vec<u8>]) -> Vec<u8> {
    let mut file = Mp4File::new(vec![video(1)]);
    file.movie_boxes = vec![mp4_box(b"udta", &boxes.concat())];

    file.bytes()
}

/// A `data` of an item: a type, a locale and `text`
fn data(text: &[u8]) -> Vec<u8> {
    mp4_box(b"data", &[&[0, 0, 0, 1, 0, 0, 0, 0], text].concat())
}

/// An item of an `ilst`: a `data` of `text`
fn item(kind: &[u8; 4], text: &str) -> Vec<u8> {
    mp4_box(kind, &data(text.as_bytes()))
}

/// A `meta` of an `ilst` of `items`
fn meta(items: &[Vec<u8>]) -> Vec<u8> {
    mp4_full_box(b"meta", 0, 0, &mp4_box(b"ilst", &items.concat()))
}

/// A `----` item of `name` whose data is `text`
fn free_form(name: &str, text: &str) -> Vec<u8> {
    let part = |kind: &[u8; 4], text: &str| mp4_box(kind, &[&[0; 4], text.as_bytes()].concat());
    let data = [&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()].concat();
    let parts = [
        part(b"mean", "com.apple.iTunes"),
        part(b"name", name),
        mp4_box(b"data", &data),
    ];

    mp4_box(b"----", &parts.concat())
}

/// A `chpl` of `version` with `chapters`, each a time in ticks of 100 ns
/// and a name
fn chapter_list(version: u8, chapters: &[(u64, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    if version != 0 {
        body.extend([0; 4]);
    }
    body.push(chapters.len() as u8);
    for (ticks, name) in chapters {
        body.extend(ticks.to_be_bytes());
        body.push(name.len() as u8);
        body.extend_from_slice(name);
    }

    mp4_full_box(b"chpl", version, 0, &body)
}

fn chapter(millis: u64, name: &str) -> Chapter {
    Chapter {
        nanos: millis * 1_000_000,
        name: name.to_owned(),
    }
}

fn chapters_of(file: &[u8]) -> Vec<Chapter> {
    read(file).chapters(&mut Cursor::new(file)).unwrap()
}

/// mkvmerge takes a file's title from `©nam`: a QuickTime string in `udta`,
/// four bytes of length and language and then the text, or an item of
/// `udta/meta/ilst`. The one that comes later in the file stands, without
/// the white space around it (`r_qtmp4.cpp:974-978, 1149-1163`). `©cmt`
/// and `©too` of the `ilst` are the file's comment and its encoder
#[test]
fn the_title_the_comment_and_the_encoder_are_udtas() {
    let quicktime = mp4_box(&TITLE, &[&[0, 9, 0x15, 0xC7], &b" Old name"[..]].concat());
    let head = read(&with_udta(std::slice::from_ref(&quicktime))).head;
    assert_eq!(head.title.as_deref(), Some("Old name"));
    assert_eq!((head.comment, head.encoder), (None, None));

    let items = [
        item(&TITLE, "  A film \n"),
        item(&COMMENT, "ripped at home"),
        item(&ENCODER, "an encoder 1.0"),
    ];
    let head = read(&with_udta(&[quicktime.clone(), meta(&items)])).head;
    assert_eq!(head.title.as_deref(), Some("A film"));
    assert_eq!(head.comment.as_deref(), Some("ripped at home"));
    assert_eq!(head.encoder.as_deref(), Some("an encoder 1.0"));

    // the string after the list
    let head = read(&with_udta(&[meta(&items), quicktime])).head;
    assert_eq!(head.title.as_deref(), Some("Old name"));

    // a title of white space is none, and a file without a `udta` has none
    let blank = read(&with_udta(&[meta(&[item(&TITLE, "  ")])])).head;
    assert_eq!(blank.title, None);
    let plain = read(&Mp4File::new(vec![video(1)]).bytes()).head;
    assert_eq!((plain.title, plain.encoder_delay_samples), (None, None));

    // mkvmerge takes each `data` of an item that holds more than its type
    // and its locale, so the last of them stands [measured: v100]. An item
    // whose `data` holds no more leaves a title ahead of it standing
    let title_of = |items: &[Vec<u8>]| read(&with_udta(&[meta(items)])).head.title;
    let twice = mp4_box(&TITLE, &[data(b"First"), data(b"Last")].concat());
    assert_eq!(title_of(&[twice]).as_deref(), Some("Last"));
    let says_nothing = mp4_box(&TITLE, &data(b""));
    let kept = title_of(&[item(&TITLE, "A film"), says_nothing]);
    assert_eq!(kept.as_deref(), Some("A film"));
}

/// Text ends at its first zero byte, as mkvmerge reads a string
/// [measured: v100, a `chpl` name with a zero in it]. Text behind a byte
/// order mark of UTF-16 is read in that order
#[test]
fn text_ends_at_a_zero_and_may_be_utf_16() {
    let title_of = |text: &[u8]| {
        let item = mp4_box(&TITLE, &data(text));
        read(&with_udta(&[meta(&[item])])).head.title
    };
    assert_eq!(title_of(b"A film\0and more").as_deref(), Some("A film"));

    let units = |of: fn(u16) -> [u8; 2]| "Ein Film".encode_utf16().flat_map(of);
    let big: Vec<u8> = [0xFE, 0xFF]
        .into_iter()
        .chain(units(u16::to_be_bytes))
        .collect();
    let little: Vec<u8> = [0xFF, 0xFE]
        .into_iter()
        .chain(units(u16::to_le_bytes))
        .collect();
    assert_eq!(title_of(&big).as_deref(), Some("Ein Film"));
    assert_eq!(title_of(&little).as_deref(), Some("Ein Film"));
}

/// `iTunSMPB` holds hexadecimal numbers as text. The second is the count
/// of samples the encoder put ahead of the audio
/// (`r_qtmp4.cpp:1102-1103, 1177-1188`)
#[test]
fn the_encoder_delay_is_the_second_number_of_itunsmpb() {
    let gapless = " 00000000 00000840 000001CA 0000000000A7C4B6 00000000";
    let delay = |items: &[Vec<u8>]| read(&with_udta(&[meta(items)])).head.encoder_delay_samples;

    assert_eq!(delay(&[free_form("iTunSMPB", gapless)]), Some(0x840));
    assert_eq!(delay(&[free_form("iTunNORM", gapless)]), None);
    // a value cut short ahead of its second number
    let cut_short = free_form("iTunSMPB", " 00000000 0000");
    assert_eq!(delay(std::slice::from_ref(&cut_short)), None);
    // and one after a whole value leaves that one standing
    let items = [free_form("iTunSMPB", gapless), cut_short];
    assert_eq!(delay(&items), Some(0x840));
}

/// A `chpl` holds each chapter's time in ticks of 100 ns and its name. The
/// chapters come out in the order of their times, each on its millisecond,
/// and one without a name is named by its place, as mkvmerge writes them
/// (`r_qtmp4.cpp:1007-1037, 1239-1258`). A list of version 0 has no four
/// bytes ahead of its count (`libavformat/mov.c:612-616`)
#[test]
fn the_chapters_of_a_chapter_list_come_out_sorted_and_named() {
    let listed: [(u64, &[u8]); 3] = [
        (600_009_999, b"The end"),
        (0, b"\xEF\xBB\xBFOpening"),
        (300_000_000, b""),
    ];
    let expected = [
        chapter(0, "Opening"),
        chapter(30_000, "Chapter 02"),
        chapter(60_000, "The end"),
    ];

    for version in [1, 0] {
        let file = with_udta(&[chapter_list(version, &listed)]);
        assert_eq!(chapters_of(&file), expected, "version {version}");
    }

    // a list cut inside its last name gives the chapters ahead of it
    let mut cut = chapter_list(1, &listed);
    cut.truncate(cut.len() - 1);
    let size = (cut.len() as u32).to_be_bytes();
    cut[..4].copy_from_slice(&size);
    let whole = chapters_of(&with_udta(&[cut]));
    assert_eq!(whole, [chapter(0, "Opening"), chapter(60_000, "The end")]);

    assert_eq!(chapters_of(&Mp4File::new(vec![video(1)]).bytes()), []);

    // the first list of a file is the one read (`r_qtmp4.cpp:1009`)
    let lists = [
        chapter_list(1, &listed),
        chapter_list(1, &[(0, b"Another")]),
    ];
    assert_eq!(chapters_of(&with_udta(&lists)), expected);
}

/// A track that another names as its chapters holds a chapter a sample: the
/// name's length in two bytes, then the name, at the sample's time
/// (`r_qtmp4.cpp:1191-1228`). A name may be UTF-16 behind its byte order
/// mark. A sample of two bytes or fewer is no chapter. The file's `chpl`
/// stands where it has both
#[test]
fn a_chapter_track_gives_the_chapters_of_a_file_without_a_list() {
    let named = |name: &[u8], ticks: u32| {
        let length = (name.len() as u16).to_be_bytes();
        Mp4Sample::new(&[&length[..], name].concat(), ticks)
    };
    let utf_16: Vec<u8> = [0xFE, 0xFF]
        .into_iter()
        .chain("Zwei".encode_utf16().flat_map(u16::to_be_bytes))
        .collect();
    let samples = vec![
        named(b"One", 1500),
        Mp4Sample::new(&[0, 0], 500),
        named(&utf_16, 1000),
    ];
    let text = Mp4Track::new(
        4,
        b"text",
        sample_entry(b"text", &[0; 40], &[]),
        1000,
        samples,
    );
    let mut video = video(1);
    video.references = vec![(*b"chap", vec![4])];
    let mut file = Mp4File::new(vec![video, text.clone()]);

    let expected = [chapter(0, "One"), chapter(2000, "Zwei")];
    assert_eq!(chapters_of(&file.bytes()), expected);

    file.movie_boxes = vec![mp4_box(
        b"udta",
        &chapter_list(1, &[(10_000_000, b"Listed")]),
    )];
    assert_eq!(chapters_of(&file.bytes()), [chapter(1000, "Listed")]);

    // the chapters start where the track's edit puts its samples: here half
    // a second later
    let mut delayed = text;
    delayed.edits = Some(vec![Mp4Edit::new(500, -1), Mp4Edit::new(3000, 0)]);
    let mut video = self::video(1);
    video.references = vec![(*b"chap", vec![4])];
    let file = Mp4File::new(vec![video, delayed]);
    let expected = [chapter(500, "One"), chapter(2500, "Zwei")];
    assert_eq!(chapters_of(&file.bytes()), expected);
}

/// A sample of a chapter track: the name's length in two bytes, then
/// `name`, then `after`
fn chapter_sample(name: &[u8], after: &[u8], ticks: u32) -> Mp4Sample {
    let length = (name.len() as u16).to_be_bytes();

    Mp4Sample::new(&[&length[..], name, after].concat(), ticks)
}

/// A file of a video track, then `texts`. The video names the tracks
/// `named` as its chapters
fn with_chapter_tracks(texts: Vec<Mp4Track>, named: &[u32]) -> Mp4File {
    let mut video = video(1);
    video.references = vec![(*b"chap", named.to_vec())];
    let mut tracks = vec![video];
    tracks.extend(texts);

    Mp4File::new(tracks)
}

/// A text track keyed `track_id` at 1000 ticks a second
fn text_track(track_id: u32, samples: Vec<Mp4Sample>) -> Mp4Track {
    let entry = sample_entry(b"text", &[0; 40], &[]);

    Mp4Track::new(track_id, b"text", entry, 1000, samples)
}

/// A chapter's name is the bytes its sample counts. What follows them is
/// none of it: ffmpeg writes an `encd` box there. A sample that lies past
/// the file's end makes no chapter, and nor does one of more bytes than a
/// name takes (`r_qtmp4.cpp:1213-1223`). The first track of the file that
/// is named as chapters is the one read (`r_qtmp4.cpp:1195`)
#[test]
fn a_chapter_tracks_name_is_what_its_sample_counts() {
    let samples = vec![
        chapter_sample(b"One", b"and more", 1000),
        chapter_sample(b"Big", &[b'x'; 70_000], 1000),
        chapter_sample(b"Two", &mp4_box(b"encd", &[0, 0, 1, 0]), 1000),
    ];
    let mut file = with_chapter_tracks(vec![text_track(4, samples)], &[4]);
    file.moov_first = true;
    let whole = file.bytes();
    assert_eq!(
        chapters_of(&whole),
        [chapter(0, "One"), chapter(2000, "Two")]
    );

    // the file's last sample is the last chapter's
    let cut = &whole[..whole.len() - 1];
    assert_eq!(chapters_of(cut), [chapter(0, "One")]);

    let first = text_track(4, vec![chapter_sample(b"Of the first", b"", 1000)]);
    let second = text_track(5, vec![chapter_sample(b"Of the second", b"", 1000)]);
    let file = with_chapter_tracks(vec![first, second], &[5, 4]);
    assert_eq!(chapters_of(&file.bytes()), [chapter(0, "Of the first")]);
}

/// A chapter starts where its track's edit list puts its sample. A sample
/// that the edit starts before 0 and ends after it is a chapter at 0, and
/// one that is over by 0 is none: nothing of it is shown. An edit list the
/// reader does not read leaves each chapter at its sample's own time,
/// where mkvmerge has every chapter (`r_qtmp4.cpp:1223`)
#[test]
fn a_chapter_track_follows_its_edit_list_where_the_reader_reads_it() {
    let chapters_with = |edits: Vec<Mp4Edit>| {
        let samples = vec![
            chapter_sample(b"One", b"", 1000),
            chapter_sample(b"Two", b"", 1200),
            chapter_sample(b"Three", b"", 800),
        ];
        let mut text = text_track(4, samples);
        text.edits = Some(edits);
        chapters_of(&with_chapter_tracks(vec![text], &[4]).bytes())
    };

    // the media from its half second on: the first chapter is under way
    let under_way = chapters_with(vec![Mp4Edit::new(2500, 500)]);
    let expected = [
        chapter(0, "One"),
        chapter(500, "Two"),
        chapter(1700, "Three"),
    ];
    assert_eq!(under_way, expected);
    // from its first second on: the first chapter is over
    let over = chapters_with(vec![Mp4Edit::new(2000, 1000)]);
    assert_eq!(over, [chapter(0, "Two"), chapter(1200, "Three")]);

    // two parts of the media, which the reader's clock does not play
    let two_parts = chapters_with(vec![Mp4Edit::new(1000, 0), Mp4Edit::new(1000, 2000)]);
    let expected = [
        chapter(0, "One"),
        chapter(1000, "Two"),
        chapter(2200, "Three"),
    ];
    assert_eq!(two_parts, expected);
}

/// The top-level boxes of `file`, each whole
fn top_level(file: &[u8]) -> Vec<&[u8]> {
    let mut boxes = Vec::new();
    let mut rest = file;
    while rest.len() >= 8 {
        let size = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        let (whole, after) = rest.split_at(size);
        boxes.push(whole);
        rest = after;
    }

    boxes
}

/// `file` with each `moov` replaced by a compressed one: a `cmov` of a
/// `dcom` that names `compressor`, and a `cmvd` that states `stated`
/// bytes, or the size of what it holds, ahead of what `held` makes of the
/// `moov`, as zlib packs it
fn with_compressed_moov_of(
    file: &[u8],
    compressor: &[u8; 4],
    stated: Option<u32>,
    held: impl Fn(&[u8]) -> Vec<u8>,
) -> Vec<u8> {
    let mut out = Vec::new();
    for whole in top_level(file) {
        if &whole[4..8] != b"moov" {
            out.extend_from_slice(whole);
            continue;
        }

        let held = held(whole);
        let mut packed = ZlibEncoder::new(Vec::new(), Compression::default());
        packed.write_all(&held).unwrap();
        let size = stated.unwrap_or(held.len() as u32).to_be_bytes();
        let data = [&size[..], &packed.finish().unwrap()].concat();
        let parts = [mp4_box(b"dcom", compressor), mp4_box(b"cmvd", &data)].concat();
        out.extend(mp4_box(b"moov", &mp4_box(b"cmov", &parts)));
    }

    out
}

/// `with_compressed_moov_of` a `cmvd` that holds the `moov` itself
fn with_compressed_moov(file: &[u8], compressor: &[u8; 4], stated: Option<u32>) -> Vec<u8> {
    with_compressed_moov_of(file, compressor, stated, <[u8]>::to_vec)
}

/// QuickTime may hold a `moov` compressed, in a `cmov`. One that zlib
/// packed reads as the plain one does, as mkvmerge and ffmpeg read it
/// (`r_qtmp4.cpp:437-507, 616-621`). Another compressor is refused by
/// name. Data that does not inflate to the size it states fails, and so
/// does data that inflates to something other than a `moov`
#[test]
fn a_moov_that_zlib_compressed_reads_as_the_plain_one() {
    let mut file = Mp4File::new(vec![video(1)]);
    file.movie_boxes = vec![mp4_box(b"udta", &meta(&[item(&TITLE, "A film")]))];
    let plain = file.bytes();
    let movie = read(&plain);

    let compressed = with_compressed_moov(&plain, b"zlib", None);
    let inflated = read(&compressed);
    assert_eq!(inflated.tracks, movie.tracks);
    assert_eq!(inflated.timescale, movie.timescale);
    assert_eq!(inflated.head.title.as_deref(), Some("A film"));

    let error_of = |file: &[u8]| Movie::read(&mut Cursor::new(file)).unwrap_err();
    assert!(matches!(
        error_of(&with_compressed_moov(&plain, b"lzo ", None)),
        Mp4Error::Refused(FileRefusal::CompressedMovie)
    ));
    for stated in [1, 1 << 20] {
        let wrong = with_compressed_moov(&plain, b"zlib", Some(stated));
        let error = error_of(&wrong).to_string();
        assert_eq!(
            error,
            "moov/cmov/cmvd: its data does not decompress to its stated size"
        );
    }
    let too_large = with_compressed_moov(&plain, b"zlib", Some(u32::MAX));
    assert!(matches!(error_of(&too_large), Mp4Error::MovieTooLarge(_)));

    let of_another_box =
        with_compressed_moov_of(&plain, b"zlib", None, |_| mp4_box(b"free", &[0; 64]));
    assert_eq!(
        error_of(&of_another_box).to_string(),
        "moov/cmov/cmvd: its data is not a moov box"
    );
}
