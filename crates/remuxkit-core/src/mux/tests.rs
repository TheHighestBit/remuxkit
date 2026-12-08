//! What the mux step decides itself: which tracks, attachments, chapters
//! and tags the output holds and under which values, what it warns of and
//! refuses, and that it hears a cancel and tells its progress. What the
//! muxer writes of them is muxkit's, and its own tests hold it to the
//! standard

use std::fs::File;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::testing::{ebml_header, tag};
use muxkit::{
    AddedAttachment, ChapterRow, ChapterShape, Chapters, EntryEdits, MatroskaFile, TrackEntry, id,
};

use super::{Mux, MuxError, MuxedChapters, MuxedTrack, Source, mux};
use crate::dovi::NalBuf;
use crate::spec::Edit;
use crate::testing::{
    self, Element, block_group, cluster, matroska, run_tool, simple_block, track_entry, zlib,
};

/// ChapterUID and ChapterTimeStart, which a ChapterAtom has to have (RFC
/// 9559, 5.1.7.1.4.1 and 5.1.7.1.4.2)
const CHAPTER_UID: u32 = 0x73C4;
const CHAPTER_TIME_START: u32 = 0x91;

pub(super) fn text(id: u32, value: &str) -> Element {
    Element::Data(id, value.as_bytes().to_vec())
}

pub(super) fn entry(
    number: u64,
    uid: u64,
    track_type: u64,
    codec: &str,
    rest: Vec<Element>,
) -> Element {
    let mut fields = vec![
        Element::uint(id::TRACK_TYPE, track_type),
        text(id::CODEC_ID, codec),
    ];
    fields.extend(rest);
    track_entry(number, uid, fields)
}

fn attached_file(name: &str, media_type: &str, uid: u64, data: &[u8]) -> Element {
    Element::Master(
        id::ATTACHED_FILE,
        vec![
            text(id::FILE_NAME, name),
            text(id::FILE_MEDIA_TYPE, media_type),
            Element::uint(id::FILE_UID, uid),
            Element::Data(id::FILE_DATA, data.to_vec()),
        ],
    )
}

/// ContentEncodings of one compression of `algorithm` over the frames
pub(super) fn compressed(algorithm: u64) -> Element {
    let encoding = vec![
        Element::uint(id::CONTENT_ENCODING_SCOPE, 1),
        Element::Master(
            id::CONTENT_COMPRESSION,
            vec![Element::uint(id::CONTENT_COMP_ALGO, algorithm)],
        ),
    ];
    Element::Master(
        id::CONTENT_ENCODINGS,
        vec![Element::Master(id::CONTENT_ENCODING, encoding)],
    )
}

pub(super) fn info(title: Option<&str>) -> Element {
    let mut fields = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    fields.extend(title.map(|title| text(id::TITLE, title)));
    Element::Master(id::INFO, fields)
}

/// A film of a video, an audio and a subtitle track, numbered 1 to 3 with
/// the UIDs 101 to 103. It has a chapter, a tag of the audio track, a tag
/// of the chapter and a tag of each attachment in `attachments`
pub(super) fn film(attachments: Vec<Element>) -> Vec<u8> {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
            entry(2, 102, 2, "A_AC3", Vec::new()),
            entry(3, 103, 17, "S_TEXT/UTF8", Vec::new()),
        ],
    );
    let chapter = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 71),
            Element::uint(CHAPTER_TIME_START, 0),
        ],
    );
    let chapters = Element::Master(
        id::CHAPTERS,
        vec![Element::Master(id::EDITION_ENTRY, vec![chapter])],
    );
    let of = |target: u32, uid: u64, comment: &str| {
        tag(vec![Element::uint(target, uid)], &[("COMMENT", comment)])
    };
    let mut tags = vec![
        of(id::TAG_TRACK_UID, 102, "of the audio"),
        of(id::TAG_CHAPTER_UID, 71, "of the chapter"),
    ];
    for file in &attachments {
        let Element::Master(_, fields) = file else {
            continue;
        };
        let uid = fields.iter().find(|field| field.id() == id::FILE_UID);
        tags.extend(uid.map(|uid| tag(vec![uid.clone()], &[("COMMENT", "of a file")])));
    }
    let tag_targets = |tag: &mut Element| {
        // a Tag of a file names it by a TagAttachmentUID
        let Element::Master(_, fields) = tag else {
            return;
        };
        let Some(Element::Master(_, targets)) = fields.first_mut() else {
            return;
        };
        for target in targets {
            if let Element::Data(target_id, _) = target
                && *target_id == id::FILE_UID
            {
                *target_id = id::TAG_ATTACHMENT_UID;
            }
        }
    };
    tags.iter_mut().for_each(tag_targets);

    let mut segment = vec![info(Some("A film")), tracks];
    if !attachments.is_empty() {
        segment.push(Element::Master(id::ATTACHMENTS, attachments));
    }
    segment.push(chapters);
    segment.push(Element::Master(id::TAGS, tags));
    segment.push(cluster(
        0,
        vec![
            simple_block(1, 0, b"video"),
            simple_block(2, 0, b"audio"),
            simple_block(3, 10, b"a line"),
            simple_block(1, 40, b"more video"),
        ],
    ));

    matroska(segment)
}

pub(super) fn kept(number: u64, uid: u64) -> MuxedTrack {
    MuxedTrack {
        source: 0,
        number,
        // as a job names its tracks: from 0, in the order of the entries
        label: (number - 1).to_string(),
        uid,
        named: Some(uid),
        entry: EntryEdits::default(),
        sync: None,
        alone: false,
        tap: None,
        conversion: None,
    }
}

/// The mux of `source`, written as `in.mkv` in `dir`, into `out.mkv`,
/// keeping its three tracks, its chapters and no attachment
pub(super) fn job(dir: &Path, source: &[u8]) -> Mux {
    let input = dir.join("in.mkv");
    std::fs::write(&input, source).unwrap();
    Mux {
        sources: vec![Source::Matroska(input)],
        output: dir.join("out.mkv"),
        webm: false,
        tracks: vec![kept(1, 101), kept(2, 102), kept(3, 103)],
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// Runs `job`, and gives its warnings
pub(super) fn run(job: &Mux) -> Result<Vec<String>, MuxError> {
    mux(
        job,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(false),
    )
}

pub(super) fn output(job: &Mux) -> MatroskaFile<File> {
    MatroskaFile::open(File::open(&job.output).unwrap()).unwrap()
}

/// `units`, each behind a start code of four bytes
pub(super) fn annex_b(units: &[NalBuf]) -> Vec<u8> {
    let mut stream = Vec::new();
    for unit in units {
        stream.extend_from_slice(&[0, 0, 0, 1]);
        stream.extend_from_slice(unit);
    }

    stream
}

/// A block of the output
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Block {
    pub(super) time: Duration,
    pub(super) keyframe: bool,
    pub(super) discardable: bool,
    /// Its units, each read by the length of four bytes ahead of it
    pub(super) units: Vec<NalBuf>,
}

/// Each block of the output of `job`, in the order of the file
pub(super) fn blocks(job: &Mux) -> Vec<Block> {
    let mut file = output(job);
    let mut out = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        let frame = packet.frames.iter().collect::<Vec<_>>().concat();
        let mut units = Vec::new();
        let mut rest = &frame[..];
        while let Some((length, after)) = rest.split_first_chunk::<4>() {
            let (unit, after) = after.split_at(u32::from_be_bytes(*length) as usize);
            units.push(unit.to_vec());
            rest = after;
        }
        out.push(Block {
            time: packet.time,
            keyframe: packet.keyframe,
            discardable: packet.discardable,
            units,
        });
    }

    out
}

/// The unsigned field `field` of the entry's Video master
pub(super) fn video_field(entry: &TrackEntry, field: id::Id) -> Option<u64> {
    let video = children(entry.child(id::VIDEO).unwrap()).unwrap();
    let found = video.iter().find(|child| child.header.id == field)?;

    Some(read_uint(found.data).unwrap())
}

/// The md5 of each picture that the bundle's ffmpeg decodes of `file`, in
/// the order shown
pub(super) fn pictures(file: &Path) -> Vec<String> {
    let file = file.to_str().unwrap();
    let (framemd5, _) = run_tool(
        &testing::ffmpeg(),
        &["-v", "error", "-i", file, "-f", "framemd5", "-"],
    );
    let lines = framemd5.lines().filter(|line| !line.starts_with('#'));

    lines
        .map(|line| line.rsplit(',').next().unwrap().trim().to_owned())
        .collect()
}

/// The frames of the output, each with the TrackNumber it has there
pub(super) fn frames(job: &Mux) -> Vec<(u64, Vec<u8>)> {
    let mut reader = output(job);
    let mut frames = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        frames.extend(packet.frames.iter().map(|frame| (number, frame.to_vec())));
    }

    frames
}

/// The value of each COMMENT the output's tags hold
pub(super) fn comments(job: &Mux) -> Vec<String> {
    let reader = output(job);
    let Some(tags) = reader.tags() else {
        return Vec::new();
    };
    let mut comments = Vec::new();
    for tag in muxkit::ebml::children(tags.data()).unwrap() {
        for field in muxkit::ebml::children(tag.data).unwrap() {
            let simple = muxkit::ebml::children(field.data).unwrap_or_default();
            let named = |id| simple.iter().find(|child| child.header.id == id);
            let comment = named(id::TAG_NAME).is_some_and(|name| name.data == b"COMMENT");
            if field.header.id == id::SIMPLE_TAG
                && comment
                && let Some(value) = named(id::TAG_STRING)
            {
                comments.push(String::from_utf8_lossy(value.data).into_owned());
            }
        }
    }

    comments
}

/// The name, the media type and the data of each attachment of the output
fn attachments(job: &Mux) -> Vec<(String, String, Vec<u8>)> {
    let mut reader = output(job);
    let files = reader.attachments().to_vec();
    let listed = files.iter().map(|file| {
        let mut data = Vec::new();
        reader.copy_attachment(file, &mut data).unwrap();
        let (name, media_type) = (file.name.clone(), file.media_type.clone());
        (name.unwrap(), media_type.unwrap(), data)
    });

    listed.collect()
}

#[test]
fn the_output_holds_the_kept_tracks_in_the_plans_order_under_its_edits() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    let mut subtitle = kept(3, 103);
    subtitle.entry.name = Edit::Set("Forced".to_owned());
    job.tracks = vec![subtitle, kept(1, 101)];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let reader = output(&job);
    let of_entries = |id| -> Vec<Option<Vec<u8>>> {
        let entries = reader.tracks().iter();
        entries
            .map(|entry| entry.child(id).map(<[u8]>::to_vec))
            .collect()
    };
    assert_eq!(of_entries(id::TRACK_NUMBER), [Some(vec![1]), Some(vec![2])]);
    assert_eq!(
        of_entries(id::TRACK_UID),
        [Some(vec![103]), Some(vec![101])]
    );
    assert_eq!(of_entries(id::NAME), [Some(b"Forced".to_vec()), None]);
    assert_eq!(
        frames(&job),
        [
            (2, b"video".to_vec()),
            (1, b"a line".to_vec()),
            (2, b"more video".to_vec())
        ]
    );
    // the tag of the dropped audio track goes with it
    assert_eq!(comments(&job), ["of the chapter"]);
    assert_eq!(
        reader.info().writing_app.as_deref(),
        Some(crate::APP),
        "the statistics of a file are trusted by its WritingApp"
    );
}

#[test]
fn the_title_is_the_sources_unless_the_plan_edits_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    let mut title_under = |edit: Edit<String>| {
        job.title = edit;
        run(&job).unwrap();
        output(&job).info().title.clone()
    };

    assert_eq!(title_under(Edit::Keep).as_deref(), Some("A film"));
    let set = Edit::Set("Another".to_owned());
    assert_eq!(title_under(set).as_deref(), Some("Another"));
    assert_eq!(title_under(Edit::Clear), None);
}

/// Verify expects the UID the plan holds of each track. A drawn one is
/// written. A kept one that the file no longer has stops the job: the
/// file is not the one that was planned for
#[test]
fn each_track_has_the_uid_of_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    job.tracks[1] = MuxedTrack {
        uid: 0x0102_0304_0506,
        named: None,
        ..kept(2, 102)
    };
    run(&job).unwrap();
    let uids: Vec<Option<u64>> = (output(&job).tracks().iter())
        .map(|entry| entry.uid())
        .collect();
    assert_eq!(uids, [Some(101), Some(0x0102_0304_0506), Some(103)]);
    // a tag names a track by the UID it has in the input, and the track
    // with a drawn UID has none there that is its alone
    assert_eq!(comments(&job), ["of the chapter"]);

    job.tracks[1] = kept(2, 999);
    let refused = run(&job).unwrap_err().to_string();
    assert_eq!(
        refused,
        "track 1 does not have the TrackUID it had when the job was planned"
    );
}

#[test]
fn dropped_chapters_take_their_tags() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    run(&job).unwrap();
    assert!(output(&job).chapters().is_some());
    assert_eq!(comments(&job), ["of the audio", "of the chapter"]);

    job.chapters = MuxedChapters::Drop;
    run(&job).unwrap();
    assert!(output(&job).chapters().is_none());
    assert_eq!(comments(&job), ["of the audio"]);
}

pub(super) fn chapter_row(uid: impl Into<Option<u64>>, millis: u64, name: &str) -> ChapterRow {
    ChapterRow {
        uid: uid.into(),
        start: Duration::from_millis(millis),
        name: name.to_owned(),
    }
}

/// The UID, the start in milliseconds and the name of each chapter of the
/// output, whose chapters are a plain list
fn chapter_list(job: &Mux) -> Vec<(u64, u128, String)> {
    let reader = output(job);
    let Some(ChapterShape::Plain(list)) = reader.chapters().map(|chapters| chapters.shape()) else {
        panic!("the output has no plain list of chapters");
    };
    let listed = list.into_iter();

    listed
        .map(|chapter| (chapter.uid, chapter.start.as_millis(), chapter.name))
        .collect()
}

/// The film has one chapter, UID 71 at 0, and a tag of it
#[test]
fn a_list_of_chapters_is_written_over_the_inputs_and_keeps_the_tags_of_its_chapters() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    job.chapters = MuxedChapters::List(vec![
        chapter_row(None, 20, "Second"),
        chapter_row(71, 0, "First"),
    ]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let list = chapter_list(&job);
    assert_eq!(list[0], (71, 0, "First".to_owned()));
    assert_eq!((list[1].1, list[1].2.as_str()), (20, "Second"));
    assert!(list.len() == 2 && ![0, 71].contains(&list[1].0));
    assert_eq!(comments(&job), ["of the audio", "of the chapter"]);

    // a list without the film's chapter takes the chapter's tag with it
    job.chapters = MuxedChapters::List(vec![chapter_row(None, 20, "Only")]);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let list = chapter_list(&job);
    assert_eq!((list[0].1, list[0].2.as_str()), (20, "Only"));
    assert!(list.len() == 1 && ![0, 71].contains(&list[0].0));
    assert_eq!(comments(&job), ["of the audio"]);
}

/// The film has one chapter, UID 71 at 0, and a tag of it. The Chapters a
/// chapter file states take the place of the film's whole, so the tag of
/// the film's chapter goes
#[test]
fn the_chapters_of_a_chapter_file_are_written_in_place_of_the_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    let rows = [chapter_row(None, 5, "One"), chapter_row(None, 30, "")];
    let of_file = Chapters::of_rows(None, &rows).unwrap();
    job.chapters = MuxedChapters::Element(of_file.clone());

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(output(&job).chapters(), Some(&of_file));
    assert_eq!(comments(&job), ["of the audio"]);
}

/// Validation refuses such a list before the job. The mux meets one where
/// the file changed after its probe
#[test]
fn a_list_the_inputs_chapters_cannot_take_leaves_them_as_they_are_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    job.chapters = MuxedChapters::List(vec![chapter_row(99, 0, "No chapter of the film")]);

    assert_eq!(run(&job).unwrap().len(), 1);
    assert_eq!(chapter_list(&job), [(71, 0, String::new())]);
    assert_eq!(comments(&job), ["of the audio", "of the chapter"]);
}

/// The attached files come first, as mkvmerge writes them. A
/// picture's media type is told by its bytes. A kept font's legacy media
/// type takes its current name, as mkvmerge gives it
/// (`r_matroska.cpp:923`). The tag of an attachment that is not kept goes
#[test]
fn the_attachments_are_the_attached_files_then_the_kept_ones() {
    let dir = tempfile::tempdir().unwrap();
    let source = film(vec![
        attached_file("a.ttf", "application/x-truetype-font", 61, b"a font"),
        attached_file("b.otf", "application/vnd.ms-opentype", 62, b"another"),
        attached_file("notes.txt", "text/plain", 63, b"some notes"),
    ]);
    let mut job = job(dir.path(), &source);
    let cover = dir.path().join("poster.bin");
    let png = b"\x89PNG\r\n\x1a\n and the rest of a picture";
    std::fs::write(&cover, png).unwrap();
    job.attached = vec![AddedAttachment {
        path: cover,
        name: "cover.png".to_owned(),
    }];
    job.kept_attachments = vec![1, 2];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let named = |name: &str, media_type: &str, data: &[u8]| {
        (name.to_owned(), media_type.to_owned(), data.to_vec())
    };
    assert_eq!(
        attachments(&job),
        [
            named("cover.png", "image/png", png),
            named("a.ttf", "font/ttf", b"a font"),
            named("b.otf", "font/otf", b"another"),
        ]
    );
    let uids: Vec<Option<u64>> = (output(&job).attachments().iter())
        .map(|file| file.uid)
        .collect();
    assert_eq!(uids[1..], [Some(61), Some(62)]);
    assert_eq!(
        comments(&job),
        ["of the audio", "of the chapter", "of a file", "of a file"]
    );
}

/// A kept attachment that is an attached file over again is stored once:
/// one with the attached file's name, no description as that has none,
/// and its bytes. mkvmerge has the rule for a file attached by its bare
/// name, and goes by the size alone (`output_control.cpp:386-394`). A
/// kept attachment of other bytes is another file, and stays. Verify
/// takes a kept attachment of the attached file's name and size for it.
/// The file that is stored has the kept attachment's FileUID, so the tag
/// of that attachment still names a file, where mkvmerge draws a new UID
#[test]
fn a_kept_attachment_that_is_an_attached_file_over_again_is_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let described = Element::Master(
        id::ATTACHED_FILE,
        vec![
            text(id::FILE_NAME, "cover.jpg"),
            text(id::FILE_DESCRIPTION, "the old one"),
            text(id::FILE_MEDIA_TYPE, "image/jpeg"),
            Element::uint(id::FILE_UID, 62),
            Element::Data(id::FILE_DATA, b"old cover".to_vec()),
        ],
    );
    let source = film(vec![
        attached_file("cover.jpg", "image/jpeg", 61, b"new cover"),
        described,
        attached_file("cover.jpg", "image/jpeg", 63, b"a longer old cover"),
        attached_file("cover.jpg", "image/jpeg", 64, b"old cover"),
    ]);
    let mut job = job(dir.path(), &source);
    let cover = dir.path().join("new.jpg");
    std::fs::write(&cover, b"new cover").unwrap();
    job.attached = vec![AddedAttachment {
        path: cover,
        name: "cover.jpg".to_owned(),
    }];
    job.kept_attachments = vec![1, 2, 3, 4];
    run(&job).unwrap();

    let data: Vec<Vec<u8>> = (attachments(&job).into_iter())
        .map(|(_, _, data)| data)
        .collect();
    assert_eq!(
        data,
        [
            b"new cover".to_vec(),
            b"old cover".to_vec(),
            b"a longer old cover".to_vec(),
            b"old cover".to_vec()
        ],
        "the attached file, then the kept ones with a description, of another size and of \
         other bytes"
    );
    let described: Vec<Option<String>> = (output(&job).attachments().iter())
        .map(|file| file.description.clone())
        .collect();
    let the_old_one = Some("the old one".to_owned());
    assert_eq!(described, [None, the_old_one, None, None]);
    let uids: Vec<Option<u64>> = (output(&job).attachments().iter())
        .map(|file| file.uid)
        .collect();
    assert_eq!(uids, [Some(61), Some(62), Some(63), Some(64)]);
    // the audio's, the chapter's, and one of each file
    assert_eq!(comments(&job).len(), 6);
}

/// mkvmerge attaches no empty file, and a probe lists no attachment
/// without data, so verify would miss it
#[test]
fn an_empty_attached_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    let empty = dir.path().join("empty.ttf");
    std::fs::write(&empty, b"").unwrap();
    job.attached = vec![AddedAttachment {
        path: empty.clone(),
        name: "empty.ttf".to_owned(),
    }];

    let refused = run(&job).unwrap_err().to_string();
    assert_eq!(refused, format!("the file {} is empty", empty.display()));
}

/// A FileMediaType holds printable ASCII (RFC 9559, 5.1.6.1.3), and the
/// muxer writes no other. One kept attachment with another is no reason
/// to write no file
#[test]
fn a_kept_attachment_with_a_media_type_no_element_holds_is_written_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let source = film(vec![attached_file("a.bin", "données/été", 61, b"bytes")]);
    let mut job = job(dir.path(), &source);
    job.kept_attachments = vec![1];

    assert_eq!(
        run(&job).unwrap(),
        [
            "the attachment \"a.bin\" has the media type \"données/été\", which no \
             FileMediaType holds. It is written as application/octet-stream"
        ]
    );
    let named = |name: &str, media_type: &str, data: &[u8]| {
        (name.to_owned(), media_type.to_owned(), data.to_vec())
    };
    assert_eq!(
        attachments(&job),
        [named("a.bin", "application/octet-stream", b"bytes")]
    );
}

/// The output's tracks are plain: a zlib track comes out inflated, under
/// an entry without ContentEncodings. A track the reader cannot undo is
/// kept as it is stored, under the entry it has
#[test]
fn a_zlib_track_comes_out_plain_and_a_bzlib_track_as_it_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 17, "S_HDMV/PGS", vec![compressed(0)]),
            entry(2, 102, 17, "S_HDMV/PGS", vec![compressed(1)]),
        ],
    );
    let blocks = vec![
        simple_block(1, 0, &zlib(b"a picture")),
        simple_block(2, 0, b"as bzlib stores it"),
    ];
    let source = matroska(vec![info(None), tracks, cluster(0, blocks)]);
    let mut job = job(dir.path(), &source);
    job.tracks = vec![kept(1, 101), kept(2, 102)];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut reader = output(&job);
    reader.keep_encodings(&[1, 2]);
    let encoded: Vec<bool> = (reader.tracks().iter())
        .map(|entry| entry.child(id::CONTENT_ENCODINGS).is_some())
        .collect();
    assert_eq!(encoded, [false, true]);
    let mut stored = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        stored.push((number, packet.frames.only().unwrap().to_vec()));
    }
    assert_eq!(
        stored,
        [
            (1, b"a picture".to_vec()),
            (2, b"as bzlib stores it".to_vec())
        ]
    );
}

/// A file of one video track, numbered 1 with the UID 101, whose two
/// blocks each have a BlockMore of BlockAddID 4, under `doc_type`
pub(super) fn file_with_t35_additions(doc_type: &str) -> Vec<u8> {
    let additions = || {
        let more = vec![
            Element::uint(id::BLOCK_ADD_ID, 4),
            Element::Data(id::BLOCK_ADDITIONAL, b"hdr10+".to_vec()),
        ];
        let more = Element::Master(id::BLOCK_MORE, more);
        Element::Master(id::BLOCK_ADDITIONS, vec![more])
    };
    let tracks = Element::Master(id::TRACKS, vec![entry(1, 101, 1, "V_VP9", Vec::new())]);
    let blocks = vec![
        block_group(1, 0, b"a frame", vec![additions()]),
        block_group(1, 40, b"another", vec![additions()]),
    ];
    let segment = vec![info(None), tracks, cluster(0, blocks)];

    [
        ebml_header(doc_type, 4, 8),
        Element::Wide(id::SEGMENT, segment),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

/// A WebM file's blocks hold ITU-T T.35 metadata, HDR10+ for one, under
/// BlockAddID 4, and its entry does not say so. In a Matroska file a
/// reader finds what such a BlockMore holds in "the BlockAddIDType that
/// is located in the TrackEntry" (RFC 9559, 5.1.3.5.2.3), and ffmpeg
/// passes over one that has no mapping. So the entry gets the mapping, as
/// mkvmerge gives it (`r_matroska.cpp:331-349`). A Matroska file's
/// BlockAddID 4 is its own, and stays as it is
#[test]
fn a_webm_sources_t35_additions_get_their_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let mappings_of = |doc_type: &str| -> Vec<Vec<u8>> {
        let mut job = job(dir.path(), &file_with_t35_additions(doc_type));
        job.tracks = vec![kept(1, 101)];
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        let mut reader = output(&job);
        let mut additions = Vec::new();
        while let Some((_, packet)) = reader.next_packet().unwrap() {
            additions.extend(
                packet
                    .additions
                    .iter()
                    .map(|(id, data)| (id, data.to_vec())),
            );
        }
        assert_eq!(
            additions,
            [(4, b"hdr10+".to_vec()), (4, b"hdr10+".to_vec())]
        );

        let fields = muxkit::ebml::children(reader.tracks()[0].data()).unwrap();
        let mappings = (fields.iter()).filter(|f| f.header.id == id::BLOCK_ADDITION_MAPPING);
        mappings.map(|mapping| mapping.data.to_vec()).collect()
    };

    let mapping = [
        Element::uint(id::BLOCK_ADD_ID_VALUE, 4),
        Element::uint(id::BLOCK_ADD_ID_TYPE, 4),
    ];
    let mapping: Vec<u8> = mapping.iter().flat_map(Element::bytes).collect();
    assert_eq!(mappings_of("webm"), [mapping]);
    assert_eq!(mappings_of("matroska"), Vec::<Vec<u8>>::new());
}

/// A frame the reader cannot give fails the mux, and the message names
/// the track as the job does: `0` here, where its TrackNumber is 1
#[test]
fn a_frame_that_does_not_inflate_fails_the_mux_by_the_tracks_label() {
    let dir = tempfile::tempdir().unwrap();
    let tracks = Element::Master(
        id::TRACKS,
        vec![entry(1, 101, 17, "S_HDMV/PGS", vec![compressed(0)])],
    );
    let blocks = vec![simple_block(1, 0, b"not a zlib stream")];
    let source = matroska(vec![info(None), tracks, cluster(0, blocks)]);
    let mut job = job(dir.path(), &source);
    job.tracks = vec![kept(1, 101)];

    let failed = run(&job).unwrap_err().to_string();
    assert!(
        failed.starts_with("track 0 has data that does not inflate"),
        "{failed}"
    );
}

/// What does not read is left out with a warning, and the rest is
/// written: a tag among tags that read, the chapters, and the
/// ContentEncodings of a track, which then stays as it is stored
#[test]
fn what_does_not_read_is_left_out_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    // each a child whose size runs past its parent
    let cut_targets = Element::Data(id::TARGETS, vec![0x63, 0xC5, 0x88]);
    let cut_tag = Element::Master(id::TAG, vec![cut_targets]);
    let cut_atom = Element::Data(id::CHAPTER_ATOM, vec![0x8F, 0x83, 0x89, 0x88, 0x01]);
    let cut_chapters = Element::Master(
        id::CHAPTERS,
        vec![Element::Master(id::EDITION_ENTRY, vec![cut_atom])],
    );
    let cut_encodings = Element::Data(id::CONTENT_ENCODINGS, vec![0x62, 0x40, 0x88]);
    let tracks = Element::Master(
        id::TRACKS,
        vec![entry(1, 101, 17, "S_HDMV/PGS", vec![cut_encodings])],
    );
    let tags = Element::Master(
        id::TAGS,
        vec![
            tag(Vec::new(), &[("COMMENT", "of the file")]),
            cut_tag,
            tag(
                vec![Element::uint(id::TAG_TRACK_UID, 101)],
                &[("COMMENT", "of the track")],
            ),
        ],
    );
    let blocks = vec![simple_block(1, 0, b"as it is stored")];
    let source = matroska(vec![
        info(None),
        tracks,
        cut_chapters,
        tags,
        cluster(0, blocks),
    ]);
    let mut job = job(dir.path(), &source);
    job.tracks = vec![kept(1, 101)];

    let warnings = run(&job).unwrap();
    let starts: Vec<&str> = (warnings.iter())
        .map(|warning| warning.split(':').next().unwrap())
        .collect();
    assert_eq!(
        starts,
        [
            "track 0 has ContentEncodings that cannot be read. The output holds it as it is \
             stored",
            "the source's chapters do not read, and are left out",
            "a tag of the source does not read, and is left out",
        ]
    );
    assert!(output(&job).chapters().is_none());
    assert_eq!(comments(&job), ["of the file", "of the track"]);
    let mut reader = output(&job);
    reader.keep_encodings(&[1]);
    let (_, packet) = reader.next_packet().unwrap().unwrap();
    assert_eq!(packet.frames.only(), Some(&b"as it is stored"[..]));
}

/// A file with a block before 0 has every track moved later by as much,
/// as mkvmerge moves it (`src/input/r_matroska.cpp:2752`). The block may
/// lie in any cluster that can hold one, and not in the first alone, and
/// it may be a block of a track the output drops
#[test]
fn a_block_before_0_moves_every_track_later() {
    let tracks = || {
        Element::Master(
            id::TRACKS,
            vec![
                entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
                entry(2, 102, 2, "A_AC3", Vec::new()),
            ],
        )
    };
    let in_the_first = vec![
        info(None),
        tracks(),
        cluster(
            0,
            vec![simple_block(2, -10, b"early"), simple_block(1, 0, b"video")],
        ),
        cluster(100, vec![simple_block(1, 0, b"more video")]),
    ];
    let in_a_later = vec![
        info(None),
        tracks(),
        cluster(0, vec![simple_block(1, 0, b"video")]),
        cluster(
            100,
            vec![
                simple_block(1, 0, b"more video"),
                simple_block(2, -110, b"early"),
            ],
        ),
    ];
    let written = |segment: &[Element], kept_tracks: Vec<MuxedTrack>| {
        let dir = tempfile::tempdir().unwrap();
        let mut job = job(dir.path(), &matroska(segment.to_vec()));
        job.tracks = kept_tracks;
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        let mut reader = output(&job);
        let mut given = Vec::new();
        while let Some((number, packet)) = reader.next_packet().unwrap() {
            let frame = packet.frames.only().unwrap().to_vec();
            given.push((number, packet.time.as_millis(), frame));
        }
        given.sort();
        given
    };

    let video = [(1, 10, b"video".to_vec()), (1, 110, b"more video".to_vec())];
    let both = [video.to_vec(), vec![(2, 0, b"early".to_vec())]].concat();
    for segment in [&in_the_first, &in_a_later] {
        assert_eq!(written(segment, vec![kept(1, 101), kept(2, 102)]), both);
        // the early block is the dropped track's
        assert_eq!(written(segment, vec![kept(1, 101)]), video);
    }
}

/// Matroska does not order clusters by time. A block before 0 in a cluster
/// behind one that can hold none moves nothing, as the reader looks for
/// such a block only as far as that cluster. It is written at 0, and the
/// job says so
#[test]
fn a_block_before_0_behind_a_later_cluster_is_written_at_0_with_a_warning() {
    let tracks = Element::Master(id::TRACKS, vec![entry(2, 102, 2, "A_AC3", Vec::new())]);
    let segment = vec![
        info(None),
        tracks,
        cluster(40_000, vec![simple_block(2, 0, b"far")]),
        cluster(0, vec![simple_block(2, -5, b"early")]),
    ];
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &matroska(segment));
    job.tracks = vec![kept(2, 102)];

    let warnings = run(&job).unwrap();
    let [warning] = &warnings[..] else {
        panic!("one warning of the block, got {warnings:?}");
    };
    assert!(warning.starts_with("a block of track 2 lies 5ms before the source's start"));
    let mut reader = output(&job);
    let mut times = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        times.push(packet.time.as_millis());
    }
    times.sort();
    assert_eq!(times, [0, 40_000]);
}

/// A film of 400 clusters of audio beside a subtitle track of one line,
/// which lies at the film's start
pub(super) fn long_film() -> Vec<u8> {
    long_film_with_its_line_in(0)
}

/// `long_film` with its one line in the cluster at `cluster`, from 0
pub(super) fn long_film_with_its_line_in(cluster_of_line: u64) -> Vec<u8> {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 17, "S_TEXT/UTF8", Vec::new()),
            entry(2, 102, 2, "A_AC3", Vec::new()),
        ],
    );
    let mut segment = vec![info(None), tracks];
    for n in 0..400u64 {
        let mut blocks = vec![simple_block(2, 0, &[7; 2000])];
        if n == cluster_of_line {
            blocks.push(simple_block(1, 0, b"the one line"));
        }
        segment.push(cluster(n * 32, blocks));
    }

    matroska(segment)
}

/// A recording that was cut off is written up to its last whole cluster,
/// and the job says where it ends
#[test]
fn a_source_that_is_cut_short_is_written_as_far_as_it_reads_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let whole = long_film();
    let cut = &whole[..whole.len() - 1000];
    let mut job = job(dir.path(), cut);
    job.tracks = vec![kept(1, 101), kept(2, 102)];

    let warnings = run(&job).unwrap();
    let [warning] = &warnings[..] else {
        panic!("one warning of the cut, got {warnings:?}");
    };
    assert!(warning.starts_with("the source ends inside an element at byte "));
    let audio = frames(&job).iter().filter(|(track, _)| *track == 2).count();
    assert_eq!(audio, 399, "every cluster but the one that is cut");
}

/// A cancel has to stop the mux of a track of few blocks too: the reader
/// gives no packet while it passes over the blocks of a dropped track
#[test]
fn a_mux_of_a_track_of_few_blocks_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &long_film());
    job.tracks = vec![kept(1, 101)];
    let cancel = AtomicBool::new(false);
    let result = mux(
        &job,
        &testing::ffmpeg(),
        &mut |share| {
            if share >= 0.1 {
                cancel.store(true, Relaxed);
            }
        },
        &cancel,
    );
    assert!(
        matches!(result, Err(MuxError::Cancelled)),
        "cancelled at a tenth of the file, and ended {result:?}"
    );
}

/// The progress follows the read of the input. It never goes back and it
/// ends at the whole
#[test]
fn a_mux_tells_its_progress() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &long_film());
    job.tracks = vec![kept(1, 101), kept(2, 102)];
    let mut told = vec![0.0];
    mux(
        &job,
        &testing::ffmpeg(),
        &mut |share| told.push(share),
        &AtomicBool::new(false),
    )
    .unwrap();

    assert_eq!(told.last(), Some(&1.0));
    assert!(told.len() > 10, "told of {} steps", told.len());
    for step in told.windows(2) {
        assert!(step[0] <= step[1], "back from {} to {}", step[0], step[1]);
    }
}
