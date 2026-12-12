//! A remux: a file read by the reader and written by the muxer, with
//! tracks dropped and entries edited on the way. What a dropped track
//! leaves behind in the entries, the chapters and the tags is held to RFC
//! 9559, and to the rules this crate has for it where the RFC leaves a
//! choice

use std::io::Cursor;
use std::num::NonZeroU64;
use std::time::{Duration, UNIX_EPOCH};

use muxkit::testing::simple_tag;
use muxkit::{
    Attachment, AttachmentData, ChapterUids, Edit, EntryEdits, Head, Language, MatroskaFile, Muxer,
    MuxerOptions, Packet, Tags, TimestampScale, TrackFlag, TrackNumber,
};

use super::*;

const TRACK_OPERATION: u32 = 0xE2;
const TRACK_JOIN_BLOCKS: u32 = 0xE9;
const TRACK_JOIN_UID: u32 = 0xED;
const CHAPTER_TRACK: u32 = 0x8F;
const CHAPTER_TRACK_UID: u32 = 0x89;
const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63C0;
const TAG_ATTACHMENT_UID: u32 = 0x63C6;
const TAG_EDITION_UID: u32 = 0x63C9;
const FLAG_DEFAULT: u32 = 0x88;
const FLAG_FORCED: u32 = 0x55AA;
const LANGUAGE: u32 = 0x22B59C;
const LANGUAGE_BCP47: u32 = 0x22B59D;

/// A file of a video track, an audio track and a track that joins the
/// blocks of the audio track, with chapters, tags and attachments that
/// name them. With `chapter_tracks` its two chapters each have a
/// ChapterTrack: of the video and the audio track, and of the audio track
/// alone. Its Chapters, its EditionEntry and each ChapterAtom then start
/// with a CRC-32
fn source_of_three_tracks(chapter_tracks: bool) -> Vec<u8> {
    // each field an edit of an entry can set, so that an edit has one to
    // take the place of
    let own_values = || {
        vec![
            text(NAME, "Picture"),
            Element::uint(FLAG_DEFAULT, 1),
            Element::uint(FLAG_FORCED, 0),
            text(LANGUAGE, "eng"),
            text(LANGUAGE_BCP47, "en"),
        ]
    };
    let join = Element::Master(
        TRACK_OPERATION,
        vec![Element::Master(
            TRACK_JOIN_BLOCKS,
            vec![Element::uint(TRACK_JOIN_UID, 102)],
        )],
    );
    let tracks = Element::Master(
        TRACKS,
        vec![
            entry(1, 101, 1, "V_MPEG4/ISO/AVC", own_values()),
            entry(2, 102, 2, "A_AC3", vec![text(NAME, "Stereo")]),
            entry(3, 103, 17, "S_TEXT/UTF8", vec![join]),
        ],
    );
    let master = |id: u32, children: Vec<Element>| match chapter_tracks {
        true => Element::Checked(id, children),
        false => Element::Master(id, children),
    };
    let atom = |uid: u64, of_tracks: &[u64]| {
        let uids = (of_tracks.iter()).map(|uid| Element::uint(CHAPTER_TRACK_UID, *uid));
        let mut fields = vec![
            Element::uint(CHAPTER_UID, uid),
            Element::uint(CHAPTER_TIME_START, 0),
        ];
        if chapter_tracks {
            fields.push(Element::Master(CHAPTER_TRACK, uids.collect()));
        }
        master(CHAPTER_ATOM, fields)
    };
    let edition = master(EDITION_ENTRY, vec![atom(71, &[101, 102]), atom(72, &[102])]);
    let of = |target: u32, uid: u64, comment: &str| {
        tag(vec![Element::uint(target, uid)], &[("COMMENT", comment)])
    };
    let tags = Element::Master(
        TAGS,
        vec![
            of(TAG_TRACK_UID, 101, "of the video"),
            of(TAG_TRACK_UID, 102, "of the audio"),
            of(TAG_CHAPTER_UID, 71, "of a chapter"),
            of(TAG_ATTACHMENT_UID, 61, "of a font"),
            of(TAG_ATTACHMENT_UID, 62, "of another"),
        ],
    );
    let blocks = vec![
        frame(1, 0, true, b"video"),
        frame(2, 0, true, b"audio"),
        frame(3, 10, true, b"a line"),
        frame(1, 40, false, b"more video"),
    ];

    matroska(vec![
        info(Some("A title")),
        tracks,
        attachments(),
        master(CHAPTERS, vec![edition]),
        tags,
        cluster(0, blocks),
    ])
}

/// The source read and written again with the tracks of `kept`, in that
/// order, each with its `edits`, and with the attachments whose FileUIDs
/// are in `fonts`
fn remuxed(source: &[u8], kept: &[(u64, EntryEdits)], fonts: &[u64]) -> Vec<u8> {
    let mut reader = MatroskaFile::open(Cursor::new(source)).unwrap();
    let mut options = MuxerOptions::new("an app 1.0");
    options.date = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    options.segment_uuid = Some([7; 16]);
    options.title = reader.info().title.clone();
    let scale = NonZeroU64::new(reader.info().timestamp_scale).unwrap();
    options.timestamp_scale = TimestampScale::Nanos(scale);
    let mut head = Head::new(options);

    let entries = reader.tracks().to_vec();
    let entry_of = |number: u64| entries.iter().find(|e| e.number() == Some(number));
    let uids: Vec<u64> = kept
        .iter()
        .map(|(number, _)| entry_of(*number).unwrap().uid().unwrap())
        .collect();
    let mut tracks: Vec<(u64, TrackNumber)> = Vec::new();
    for (number, edits) in kept {
        let mut entry = entry_of(*number).unwrap().clone();
        entry.retain_operation_tracks(&uids).unwrap();
        for (flag, set) in &edits.flags {
            entry.set_flag(*flag, *set);
        }
        match &edits.name {
            Edit::Set(name) => entry.set_name(Some(name)),
            Edit::Clear => entry.set_name(None),
            Edit::Keep => {}
        }
        if let Some(language) = &edits.language {
            entry.set_language(language);
        }
        tracks.push((*number, head.add_track(entry).unwrap()));
    }

    let mut kept_fonts = Vec::new();
    for file in reader.attachments().to_vec() {
        if !fonts.contains(&file.uid.unwrap()) {
            continue;
        }
        let mut data = Vec::new();
        reader.copy_attachment(&file, &mut data).unwrap();
        let attachment = Attachment {
            name: file.name.clone().unwrap(),
            media_type: file.media_type.clone().unwrap(),
            description: file.description.clone(),
            uid: file.uid,
            data: AttachmentData::Bytes(data),
        };
        kept_fonts.push(head.add_attachment(attachment).unwrap());
    }
    if let Some(mut chapters) = reader.chapters().cloned() {
        chapters.retain_tracks(&uids).unwrap();
        head.set_chapters(chapters);
    }
    if let Some(mut tags) = reader.tags().cloned() {
        tags.retain_tracks(&uids).unwrap();
        tags.retain_attachments(&kept_fonts).unwrap();
        head.add_tags(&tags);
    }

    let numbers: Vec<u64> = kept.iter().map(|(number, _)| *number).collect();
    reader.read_tracks(&numbers);
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        let (_, track) = tracks.iter().find(|(of, _)| *of == number).unwrap();
        muxer.write(*track, &packet).unwrap();
    }

    muxer.finish().unwrap().output.into_inner()
}

/// The SimpleTags of each Tag of `document` but the statistics, with what
/// the Tag targets
fn comments(document: &Document) -> Vec<(String, u64)> {
    let file = document.file;
    let mut found = Vec::new();
    for tag in document.first("Tags").unwrap().all("Tag") {
        let targets = tag.child("Targets").unwrap();
        for simple in tag.all("SimpleTag") {
            if simple.text_of("TagName", file).as_deref() != Some("COMMENT") {
                continue;
            }
            let target = targets
                .children
                .iter()
                .find(|target| target.name() != "TargetTypeValue");
            let uid = target.map_or(0, |target| target.uint(file));
            found.push((simple.text_of("TagString", file).unwrap(), uid));
        }
    }
    found
}

#[test]
fn the_file_this_remux_starts_from_is_valid() {
    valid(&source_of_three_tracks(false));
}

/// A remux that keeps every track and changes nothing gives each track's
/// frames at their times under the same entries, UIDs, title, chapters and
/// attachments. That an entry and the chapters come out in the very bytes
/// the source has is this crate's choice, and no rule's: it keeps what it
/// does not edit as it is, so that an element it does not know is not lost
#[test]
fn a_remux_of_every_track_holds_what_the_source_holds() {
    let source = source_of_three_tracks(false);
    let keep = |number: u64| (number, EntryEdits::default());
    let file = remuxed(&source, &[keep(1), keep(2), keep(3)], &[61, 62]);
    let (before, after) = (valid(&source), valid(&file));

    let blocks = |document: &Document| -> Vec<(u64, i64, bool, Vec<u8>)> {
        let blocks = document.blocks();
        let of = |b: &Block| (b.track, b.time, b.keyframe, b.payload.clone());
        blocks.iter().map(of).collect()
    };
    assert_eq!(blocks(&after), blocks(&before));
    let (was, is) = (
        before.first("Chapters").unwrap(),
        after.first("Chapters").unwrap(),
    );
    assert_eq!(is.bytes(&file), was.bytes(&source));
    // an attachment's fields may come in another order
    let attached = |document: &Document, file: &[u8]| -> Vec<(String, String, u64, Vec<u8>)> {
        let files = document.first("Attachments").unwrap().all("AttachedFile");
        files
            .map(|f| {
                (
                    f.text_of("FileName", file).unwrap(),
                    f.text_of("FileMediaType", file).unwrap(),
                    f.uint_of("FileUID", file).unwrap(),
                    f.child("FileData").unwrap().bytes(file).to_vec(),
                )
            })
            .collect()
    };
    assert_eq!(attached(&after, &file), attached(&before, &source));
    let entries = |document: &Document, file: &[u8]| -> Vec<Vec<u8>> {
        let entries = document.first("Tracks").unwrap().all("TrackEntry");
        entries.map(|entry| entry.bytes(file).to_vec()).collect()
    };
    assert_eq!(entries(&after, &file), entries(&before, &source));
    let title = after.first("Info").unwrap().text_of("Title", &file);
    assert_eq!(title.as_deref(), Some("A title"));
    assert_eq!(comments(&after), comments(&before));
}

/// What names a dropped track goes with it, so that the file names no
/// track it does not have:
///
/// - RFC 9559 5.1.8.1.1.3: a TagTrackUID "MUST match the TrackUID value of
///   a track found in this Segment". A Tag of the dropped track alone is
///   left out: without its target it would describe every track.
/// - A TrackOperation that joins the dropped track's blocks would read a
///   track the file lacks, and goes (5.1.4.1.30).
/// - A Tag of an attachment the file does not keep goes with it.
/// - The tracks are numbered anew from 1 in the order they are kept, and
///   each block names its track's new number.
#[test]
fn a_dropped_track_takes_what_names_it() {
    let source = source_of_three_tracks(false);
    let keep = |number: u64| (number, EntryEdits::default());
    let file = remuxed(&source, &[keep(3), keep(1)], &[61]);
    let document = valid(&file);

    let entries: Vec<&oracle::Node> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    let numbered: Vec<(u64, u64)> = (entries.iter())
        .map(|e| {
            (
                e.uint_of("TrackNumber", &file).unwrap(),
                e.uint_of("TrackUID", &file).unwrap(),
            )
        })
        .collect();
    assert_eq!(numbered, [(1, 103), (2, 101)]);
    assert!(entries[0].child("TrackOperation").is_none());

    let of_blocks: Vec<(u64, Vec<u8>)> = (document.blocks().iter())
        .map(|block| (block.track, block.payload.clone()))
        .collect();
    let expected: [(u64, &[u8]); 3] = [(2, b"video"), (1, b"a line"), (2, b"more video")];
    assert_eq!(
        of_blocks,
        expected.map(|(track, frame)| (track, frame.to_vec()))
    );

    let kept = [
        ("of the video", 101),
        ("of a chapter", 71),
        ("of a font", 61),
    ];
    assert_eq!(
        comments(&document),
        kept.map(|(comment, uid)| (comment.to_owned(), uid))
    );
    let fonts = (document.first("Attachments").unwrap())
        .all("AttachedFile")
        .count();
    assert_eq!(fonts, 1);
}

/// A ChapterTrack lists the tracks its chapter is for. RFC 9559 does not
/// have the element, which older files do, so the oracle does not know it
/// and this test reads it with the crate's own EBML reader. The rule is
/// this crate's: the UID of a dropped track goes from a ChapterTrack that
/// names a kept track too, and one that names dropped tracks alone stays
/// as it is, since without it the chapter would be for every track.
///
/// Each master of the source's chapters starts with a CRC-32. One whose
/// data changes has it counted again: "the CRC-32 Element value MUST be
/// subsequently updated to reflect the changed data" (RFC 8794 14.2). The
/// oracle holds each CRC-32 to its data
#[test]
fn a_chapter_track_loses_the_uid_of_a_dropped_track() {
    use muxkit::ebml::{children, read_uint};

    let source = source_of_three_tracks(true);
    let keep = |number: u64| (number, EntryEdits::default());
    let file = remuxed(&source, &[keep(1), keep(3)], &[61, 62]);
    let document = Document::read(&file);
    let unknown = |violation: &&String| !violation.contains("an element 0x8F");
    let others: Vec<&String> = document.violations.iter().filter(unknown).collect();
    assert_eq!(others, Vec::<&String>::new());

    let chapters = document.first("Chapters").unwrap().bytes(&file);
    let of = |data, id: u32| -> Vec<muxkit::ebml::Child<'_>> {
        let found = children(data).unwrap().into_iter();
        found.filter(|child| child.header.id == id).collect()
    };
    let mut listed = Vec::new();
    for edition in of(chapters, EDITION_ENTRY) {
        for atom in of(edition.data, CHAPTER_ATOM) {
            for track in of(atom.data, CHAPTER_TRACK) {
                let uids = of(track.data, CHAPTER_TRACK_UID);
                let uids = uids.iter().map(|uid| read_uint(uid.data).unwrap());
                listed.push(uids.collect::<Vec<u64>>());
            }
        }
    }
    assert_eq!(listed, [vec![101], vec![102]]);
}

/// What the targets of a Tag are held to in a file without a track and
/// without the chapters of its source:
///
/// - RFC 9559 5.1.8.1.1.3: a TagTrackUID of 0 says the Tag is for every
///   track, and stays. Any other "MUST match the TrackUID value of a track
///   found in this Segment", so the one of a dropped track goes.
/// - A Tag of a kept and of a dropped track is the kept track's still. A
///   Tag of dropped tracks alone is left out: without a target it would
///   describe the file.
/// - 5.1.8.1.1.4 and 5.1.8.1.1.5: a TagEditionUID and a TagChapterUID
///   "MUST match" an edition and a chapter of the Segment, which has none
///   left. Their Tags are left out.
/// - A Tag without a target is the file's, and stays.
#[test]
fn a_tag_keeps_the_targets_the_file_still_has() {
    let of = |targets: &[(u32, u64)], comment: &str| {
        let targets = targets.iter().map(|(id, uid)| Element::uint(*id, *uid));
        tag(targets.collect(), &[("COMMENT", comment)])
    };
    let all = Element::Master(
        TAGS,
        vec![
            of(&[(TAG_TRACK_UID, 0)], "of every track"),
            of(
                &[(TAG_TRACK_UID, 101), (TAG_TRACK_UID, 102)],
                "of two tracks",
            ),
            of(&[(TAG_TRACK_UID, 102)], "of the dropped track"),
            of(&[(TAG_EDITION_UID, 5)], "of an edition"),
            of(&[(TAG_CHAPTER_UID, 71)], "of a chapter"),
            of(&[], "of the file"),
        ],
    );
    let mut tags = Tags::from_source(&all.data()).unwrap();
    tags.retain_tracks(&[101]).unwrap();
    tags.retain_chapters(&ChapterUids::default()).unwrap();

    let source = source_of_three_tracks(false);
    let reader = MatroskaFile::open(Cursor::new(&source[..])).unwrap();
    let mut head = Head::new(MuxerOptions::new("an app 1.0"));
    let video = head.add_track(reader.tracks()[0].clone()).unwrap();
    head.add_tags(&tags);
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let mut frame = Packet::new(Duration::ZERO, b"video");
    frame.keyframe = true;
    muxer.write(video, &frame).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();

    let document = valid(&file);
    let mut left: Vec<(String, Vec<(String, u64)>)> = Vec::new();
    for tag in document.first("Tags").unwrap().all("Tag") {
        let Some(comment) = tag.all("SimpleTag").find_map(|simple| {
            let named = simple.text_of("TagName", &file).as_deref() == Some("COMMENT");
            simple.text_of("TagString", &file).filter(|_| named)
        }) else {
            continue;
        };
        let targets = tag.child("Targets").unwrap().children.iter();
        let uids = targets.filter(|target| target.name() != "TargetTypeValue");
        let uids = uids.map(|target| (target.name().to_owned(), target.uint(&file)));
        left.push((comment, uids.collect()));
    }
    let track = |uid: u64| ("TagTrackUID".to_owned(), uid);
    assert_eq!(
        left,
        [
            ("of every track".to_owned(), vec![track(0)]),
            ("of two tracks".to_owned(), vec![track(101)]),
            ("of the file".to_owned(), vec![]),
        ]
    );
}

/// The frames of a track may be written anew, as an encode writes them.
/// What the track's tags say of the old frames under some names then no
/// longer holds, and those SimpleTags go. A Tag left with none goes whole,
/// since a Tag holds one or more (RFC 9559, 5.1.8.1.2). A Tag that names
/// the track beside another loses them too. One of every track, of
/// another track or of the file keeps its own. The first Tag starts with a
/// CRC-32, which the oracle holds to its new data
#[test]
fn a_track_whose_frames_are_new_loses_the_simple_tags_named_for_it() {
    let targets = |uids: &[u64]| -> Vec<Element> {
        let uids = uids.iter().map(|uid| Element::uint(TAG_TRACK_UID, *uid));
        uids.collect()
    };
    let of = |uids: &[u64], simple: &[(&str, &str)]| tag(targets(uids), simple);
    let checked = Element::Checked(
        TAG,
        vec![
            Element::Master(TARGETS, targets(&[101])),
            simple_tag("ENCODER", "an old encoder"),
            simple_tag("COMMENT", "of the video"),
            simple_tag("ENCODER_SETTINGS", "its settings"),
        ],
    );
    let all = Element::Master(
        TAGS,
        vec![
            checked,
            of(&[101], &[("ENCODER", "an old encoder")]),
            of(&[102], &[("ENCODER", "of the audio")]),
            of(
                &[101, 102],
                &[("ENCODER", "of both"), ("COMMENT", "of both")],
            ),
            of(&[0], &[("ENCODER", "of every track")]),
            of(&[], &[("ENCODER", "of the file")]),
        ],
    );
    let mut tags = Tags::from_source(&all.data()).unwrap();
    let named = ["ENCODER", "ENCODER_SETTINGS"];
    tags.remove_simple_tags_of_tracks(&named, &[101]).unwrap();

    let source = source_of_three_tracks(false);
    let reader = MatroskaFile::open(Cursor::new(&source[..])).unwrap();
    let mut options = MuxerOptions::new("an app 1.0");
    options.statistics = false;
    let mut head = Head::new(options);
    let video = head.add_track(reader.tracks()[0].clone()).unwrap();
    let audio = head.add_track(reader.tracks()[1].clone()).unwrap();
    head.add_tags(&tags);
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    for (track, data) in [(video, &b"video"[..]), (audio, b"audio")] {
        let mut frame = Packet::new(Duration::ZERO, data);
        frame.keyframe = true;
        muxer.write(track, &frame).unwrap();
    }
    let file = muxer.finish().unwrap().output.into_inner();

    let document = valid(&file);
    // the tracks a Tag names, and the name and the string of each of its
    // SimpleTags
    type Read = (Vec<u64>, Vec<(String, String)>);
    let mut left: Vec<Read> = Vec::new();
    for tag in document.first("Tags").unwrap().all("Tag") {
        let targets = tag.child("Targets").unwrap().children.iter();
        let uids = targets.filter(|target| target.name() == "TagTrackUID");
        let simple = tag.all("SimpleTag").map(|simple| {
            let name = simple.text_of("TagName", &file).unwrap();
            (name, simple.text_of("TagString", &file).unwrap())
        });
        left.push((uids.map(|uid| uid.uint(&file)).collect(), simple.collect()));
    }
    let tag = |uids: &[u64], simple: &[(&str, &str)]| {
        let simple = simple
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        (uids.to_vec(), simple.collect::<Vec<_>>())
    };
    assert_eq!(
        left,
        [
            tag(&[101], &[("COMMENT", "of the video")]),
            tag(&[102], &[("ENCODER", "of the audio")]),
            tag(&[101, 102], &[("COMMENT", "of both")]),
            tag(&[0], &[("ENCODER", "of every track")]),
            tag(&[], &[("ENCODER", "of the file")]),
        ]
    );
}

/// An edit of an entry sets a field in place of the entry's own, so that
/// the entry holds each once (RFC 9559 5.1.4.1: each has a maxOccurs of
/// 1), and clears a name. What the edits do not name stays as it is. The
/// source's video entry has a Name, both flags and both languages of its
/// own, and the oracle counts each
#[test]
fn an_edit_of_an_entry_replaces_what_it_names() {
    let source = source_of_three_tracks(false);
    let renamed = EntryEdits {
        flags: [(TrackFlag::Default, false), (TrackFlag::Forced, true)].into(),
        name: Edit::Set("Main".to_owned()),
        language: Some(Language {
            iso_639_2: "ger".to_owned(),
            bcp47: "de".to_owned(),
        }),
    };
    let unnamed = EntryEdits {
        name: Edit::Clear,
        ..EntryEdits::default()
    };
    let file = remuxed(&source, &[(1, renamed), (2, unnamed)], &[]);
    let document = valid(&file);
    let entries: Vec<&oracle::Node> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();

    let video = entries[0];
    assert_eq!(video.text_of("Name", &file).as_deref(), Some("Main"));
    assert_eq!(video.uint_of("FlagDefault", &file), Some(0));
    assert_eq!(video.uint_of("FlagForced", &file), Some(1));
    assert_eq!(video.text_of("Language", &file).as_deref(), Some("ger"));
    assert_eq!(video.text_of("LanguageBCP47", &file).as_deref(), Some("de"));
    assert_eq!(
        video.text_of("CodecID", &file).as_deref(),
        Some("V_MPEG4/ISO/AVC")
    );
    assert!(video.child("Video").is_some());

    let audio = entries[1];
    assert!(audio.child("Name").is_none());
    assert_eq!(audio.text_of("CodecID", &file).as_deref(), Some("A_AC3"));
    assert!(document.first("Attachments").is_none());
}
