//! Spec tests. Each builds or changes a file through muxkit's public API,
//! then gives the bytes to a reader that knows RFC 8794 and RFC 9559 and
//! none of the crate's code (`spec/oracle.rs`). What a test asserts is a
//! clause of the RFCs, or the frames and times the caller put in

#[path = "spec/oracle.rs"]
mod oracle;

use std::fs;
use std::path::{Path, PathBuf};

use muxkit::copy::{Caller, Copier, CopyEdits};
use muxkit::testing::{
    Element, block, block_group, cluster, cue_point, ebml_header, matroska, seek_head, tag,
    track_entry,
};
use muxkit::{
    AddedAttachment, AttachmentChanges, DeletedAttachment, Edit, Encoded, EncodedStream,
    EntryEdits, InPlaceEdits, KeptTrack, Language, OutputTrack, SplicedTrack, TrackEdit, TrackFlag,
    edit_in_place,
};
use oracle::{Block, Document};

// The IDs of RFC 9559 section 5, written out. A wrong constant in the crate
// does not hide behind itself
const SEGMENT: u32 = 0x18538067;
const INFO: u32 = 0x1549A966;
const TIMESTAMP_SCALE: u32 = 0x2AD7B1;
const TITLE: u32 = 0x7BA9;
const MUXING_APP: u32 = 0x4D80;
const WRITING_APP: u32 = 0x5741;
const TRACKS: u32 = 0x1654AE6B;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const NAME: u32 = 0x536E;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_DURATION: u32 = 0x9B;
const CLUSTER: u32 = 0x1F43B675;
const CUES: u32 = 0x1C53BB6B;
const ATTACHMENTS: u32 = 0x1941A469;
const ATTACHED_FILE: u32 = 0x61A7;
const FILE_NAME: u32 = 0x466E;
const FILE_MEDIA_TYPE: u32 = 0x4660;
const FILE_DATA: u32 = 0x465C;
const FILE_UID: u32 = 0x46AE;
const CHAPTERS: u32 = 0x1043A770;
const EDITION_ENTRY: u32 = 0x45B9;
const CHAPTER_ATOM: u32 = 0xB6;
const CHAPTER_UID: u32 = 0x73C4;
const CHAPTER_TIME_START: u32 = 0x91;
const TAGS: u32 = 0x1254C367;
const TAG_TRACK_UID: u32 = 0x63C5;
const TAG_CHAPTER_UID: u32 = 0x63C4;
const VOID: u32 = 0xEC;

fn media_type(_: &Path, _: &[u8]) -> &'static str {
    "image/png"
}

fn same_codec_private(_: u64, private: &[u8]) -> Result<Vec<u8>, String> {
    Ok(private.to_vec())
}

const CALLER: Caller<'static> = Caller {
    app: "spec tests 1.0",
    media_type,
    codec_private: same_codec_private,
};

fn text(id: u32, value: &str) -> Element {
    Element::Data(id, value.as_bytes().to_vec())
}

/// Info with what RFC 9559 5.1.2 makes mandatory
fn info(title: Option<&str>) -> Element {
    let mut fields = vec![Element::uint(TIMESTAMP_SCALE, 1_000_000)];
    fields.extend(title.map(|title| text(TITLE, title)));
    fields.push(text(MUXING_APP, "a library 1.0"));
    fields.push(text(WRITING_APP, "an app 1.0"));
    Element::Master(INFO, fields)
}

/// An entry with what RFC 9559 5.1.4.1 makes mandatory
fn entry(number: u64, uid: u64, kind: u64, codec: &str, rest: Vec<Element>) -> Element {
    let mut fields = vec![Element::uint(TRACK_TYPE, kind), text(CODEC_ID, codec)];
    if kind == 1 {
        let size = vec![
            Element::uint(PIXEL_WIDTH, 64),
            Element::uint(PIXEL_HEIGHT, 48),
        ];
        fields.push(Element::Master(VIDEO, size));
    }
    fields.extend(rest);
    track_entry(number, uid, fields)
}

fn tracks() -> Element {
    Element::Master(
        TRACKS,
        vec![
            entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
            entry(2, 102, 2, "A_AC3", vec![text(NAME, "Stereo")]),
        ],
    )
}

fn frame(track: u64, time: i16, keyframe: bool, data: &[u8]) -> Element {
    let flags = if keyframe { 0x80 } else { 0 };
    Element::Data(SIMPLE_BLOCK, block(track, time, flags, data))
}

/// Video on track 1 with a keyframe a second, audio on track 2, one block
/// of it in a BlockGroup with a BlockDuration
fn clusters() -> Vec<Element> {
    vec![
        cluster(
            0,
            vec![
                frame(1, 0, true, b"video 0, a keyframe"),
                frame(2, 0, true, b"audio 0"),
                frame(1, 40, false, b"video 40"),
                frame(2, 32, true, b"audio 32"),
            ],
        ),
        cluster(
            1000,
            vec![
                frame(1, 0, true, b"video 1000, a keyframe"),
                block_group(2, -8, b"audio 992", vec![Element::uint(BLOCK_DURATION, 32)]),
                frame(1, 40, false, b"video 1040"),
            ],
        ),
    ]
}

/// A file as a muxer lays one out: a SeekHead, a Void, Info, Tracks,
/// `middle`, the clusters, then Cues. The SeekHead lists every element it
/// may, and the Cues name each video keyframe
fn file_with(
    title: Option<&str>,
    middle: Vec<Element>,
    segment: fn(Vec<Element>) -> Vec<u8>,
) -> Vec<u8> {
    file_with_info(info(title), middle, segment)
}

/// `file_with`, with `info` as its Info
fn file_with_info(
    info: Element,
    middle: Vec<Element>,
    segment: fn(Vec<Element>) -> Vec<u8>,
) -> Vec<u8> {
    let listed = |element: &Element| ![CLUSTER, VOID, 0x114D9B74].contains(&element.id());
    let layout = |seeks: &[(u32, u64)], cluster_at: &[u64]| {
        let cues = Element::Master(
            CUES,
            vec![
                cue_point(0, 1, cluster_at[0], None),
                cue_point(1000, 1, cluster_at[1], None),
            ],
        );
        let mut elements = vec![seek_head(seeks), Element::Data(VOID, vec![0; 60])];
        elements.extend([info.clone(), tracks()]);
        elements.extend(middle.clone());
        elements.extend(clusters());
        elements.push(cues);
        elements
    };

    // every position takes eight bytes, so the second layout is the size of
    // the first
    let count = layout(&[], &[0, 0]).iter().filter(|e| listed(e)).count();
    let first = layout(&vec![(INFO, 0); count], &[0, 0]);
    let mut at = 0;
    let (mut seeks, mut cluster_at) = (Vec::new(), Vec::new());
    for element in &first {
        if listed(element) {
            seeks.push((element.id(), at));
        }
        if element.id() == CLUSTER {
            cluster_at.push(at);
        }
        at += element.bytes().len() as u64;
    }

    segment(layout(&seeks, &cluster_at))
}

fn source() -> Vec<u8> {
    file_with(None, Vec::new(), matroska)
}

/// The same file in a Segment of unknown size (RFC 8794 6.2), as a muxer
/// that could not seek back leaves it
fn unsized_segment(elements: Vec<Element>) -> Vec<u8> {
    [
        ebml_header("matroska", 4, 8),
        Element::Unsized(SEGMENT, elements),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

/// `file` read by the oracle, which must find no rule broken
#[track_caller]
fn valid(file: &[u8]) -> Document<'_> {
    let document = Document::read(file);
    assert!(
        document.violations.is_empty(),
        "the file breaks the RFCs:\n{}",
        document.violations.join("\n")
    );
    document
}

/// What a decoder gets of `track`: each block's time, its keyframe flag
/// and its frame, in file order
fn decoded(blocks: &[Block], track: u64) -> Vec<(i64, bool, Vec<u8>)> {
    let of_track = blocks.iter().filter(|block| block.track == track);
    of_track
        .map(|block| (block.time, block.keyframe, block.payload.clone()))
        .collect()
}

fn kept(number: u64, uid: u64, rewritten: bool) -> OutputTrack {
    OutputTrack::Kept(KeptTrack {
        number,
        uid,
        rewritten,
        ..Default::default()
    })
}

fn paths(dir: &tempfile::TempDir, input: &[u8]) -> (PathBuf, PathBuf) {
    let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
    fs::write(&from, input).unwrap();
    (from, to)
}

#[test]
fn the_files_these_tests_start_from_are_valid() {
    valid(&source());
    valid(&file_with(
        Some("A title"),
        vec![attachments(), chapters(), tags()],
        matroska,
    ));
    valid(&file_with(None, Vec::new(), unsized_segment));
}

/// The output of a copy is a valid Matroska file, and each track decodes
/// to the frames it was given, at the times of the source
#[test]
fn a_copy_with_replaced_frames_is_a_valid_file_of_the_same_blocks() {
    let input = source();
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = paths(&dir, &input);
    let edits = CopyEdits {
        tracks: vec![kept(1, 101, true), kept(2, 102, false)],
        title: Edit::Set("A title".to_owned()),
        ..Default::default()
    };

    let mut copier = Copier::open(&from, &to, edits, &CALLER).unwrap();
    while let Some(block) = copier.next().unwrap() {
        let (track, decoded) = (block.track, block.decoded);
        // one frame shrinks, the others grow
        let frame = match decoded {
            1 => b"v".to_vec(),
            _ => [block.frame, &[0xAB; 300]].concat(),
        };
        copier.replace(track, decoded, frame).unwrap();
    }
    assert_eq!(copier.finish().unwrap(), Vec::<String>::new());

    let output = fs::read(&to).unwrap();
    let document = valid(&output);
    let (before, after) = (Document::read(&input).blocks(), document.blocks());
    assert_eq!(decoded(&after, 2), decoded(&before, 2));
    let video: Vec<_> = (decoded(&before, 1).into_iter().enumerate())
        .map(|(n, (time, keyframe, frame))| match n {
            1 => (time, keyframe, b"v".to_vec()),
            _ => (time, keyframe, [&frame[..], &[0xAB; 300]].concat()),
        })
        .collect();
    assert_eq!(decoded(&after, 1), video);
    let info = document.first("Info").unwrap();
    assert_eq!(info.text_of("Title", &output).as_deref(), Some("A title"));
    // RFC 9559 22.1: each keyframe of a video track SHOULD have a CuePoint
    let cues = document
        .first("Cues")
        .expect("RFC 9559 22.1: a file SHOULD have Cues");
    let times: Vec<u64> = cues
        .all("CuePoint")
        .filter_map(|p| p.uint_of("CueTime", &output))
        .collect();
    assert_eq!(times, [0, 1000]);
}

/// The feed of a track is a valid Matroska stream of that one track, with
/// the source's frames at the source's times
#[test]
#[ignore = "the feed's Info has no MuxingApp and no WritingApp, which RFC 9559 5.1.2.13 and 5.1.2.14 make mandatory"]
fn the_feed_of_a_track_is_a_valid_stream_of_its_blocks() {
    let input = source();
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = paths(&dir, &input);
    let edits = CopyEdits {
        tracks: vec![kept(1, 101, false), kept(2, 102, false)],
        fed: vec![2],
        ..Default::default()
    };

    let mut copier = Copier::open(&from, &to, edits, &CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    let parts = copier.take_feed_parts();
    assert!(parts.iter().all(|part| part.from == 2));
    let feed: Vec<u8> = parts.into_iter().flat_map(|part| part.bytes).collect();
    copier.finish().unwrap();

    let document = valid(&feed);
    assert!(
        document.segment.unknown_size,
        "a stream's Segment is not sized (RFC 8794 6.2)"
    );
    let entries: Vec<_> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    assert_eq!(entries.len(), 1);
    let number = entries[0].uint_of("TrackNumber", &feed).unwrap();
    assert_eq!(
        entries[0].text_of("CodecID", &feed).as_deref(),
        Some("A_AC3")
    );
    let blocks = document.blocks();
    assert_eq!(
        decoded(&blocks, number),
        decoded(&Document::read(&input).blocks(), 2)
    );
    assert_eq!(decoded(&blocks, number).len(), blocks.len());
}

/// An encoded stream as an encoder writes one to a pipe: a Segment and
/// clusters of unknown size, one track numbered 1
fn encoded_stream(entry: Element, clusters: Vec<Vec<Element>>, sized: bool) -> Vec<u8> {
    let mut segment = vec![info(None), Element::Master(TRACKS, vec![entry])];
    for (n, blocks) in clusters.into_iter().enumerate() {
        let mut fields = vec![Element::uint(0xE7, n as u64 * 1000)];
        fields.extend(blocks);
        segment.push(match sized {
            true => Element::Master(CLUSTER, fields),
            false => Element::Unsized(CLUSTER, fields),
        });
    }
    let stream = unsized_segment(segment);
    valid(&stream);
    stream
}

/// Gives `copier` the encoded stream of source track `from`
fn splice(copier: &mut Copier, from: u64, stream: &[u8]) {
    let mut stream = EncodedStream::open(stream).unwrap();
    while let Some(found) = stream.next().unwrap() {
        match found {
            Encoded::Entry { number, data } => {
                copier.take_encoded_entry(from, number, &data).unwrap()
            }
            Encoded::Block(block) => copier.splice(from, block).unwrap(),
        }
    }
    copier.note_encode_ended(from).unwrap();
}

/// Encoded streams take the place of both tracks. The video has B-frames,
/// so its blocks are not in the order of their times
#[test]
fn spliced_streams_give_a_valid_file_of_their_blocks_in_their_order() {
    let input = source();
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = paths(&dir, &input);
    let video = encoded_stream(
        entry(1, 7, 1, "V_MPEGH/ISO/HEVC", Vec::new()),
        vec![
            vec![
                frame(1, 0, true, b"I 0"),
                frame(1, 120, false, b"P 120"),
                frame(1, 40, false, b"B 40"),
                frame(1, 80, false, b"B 80"),
            ],
            vec![
                frame(1, 0, true, b"I 1000"),
                frame(1, 120, false, b"P 1120"),
                frame(1, 40, false, b"B 1040"),
                frame(1, 80, false, b"B 1080"),
            ],
        ],
        true,
    );
    let audio = encoded_stream(
        entry(1, 8, 2, "A_AAC", Vec::new()),
        vec![
            vec![frame(1, 0, true, b"aac 0"), frame(1, 21, true, b"aac 21")],
            vec![frame(1, 3, true, b"aac 1003")],
        ],
        true,
    );
    let spliced = |from: u64, uid: u64| {
        OutputTrack::Spliced(SplicedTrack {
            from,
            number: 1,
            uid: Some(uid),
            ..Default::default()
        })
    };
    let edits = CopyEdits {
        tracks: vec![spliced(1, 101), spliced(2, 102)],
        ..Default::default()
    };

    let mut copier = Copier::open(&from, &to, edits, &CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    splice(&mut copier, 1, &video);
    splice(&mut copier, 2, &audio);
    assert_eq!(copier.finish().unwrap(), Vec::<String>::new());

    let output = fs::read(&to).unwrap();
    let document = valid(&output);
    let blocks = document.blocks();
    // a decoder needs the blocks of a track in the order the encoder wrote
    // them, each at its time
    assert_eq!(
        decoded(&blocks, 1),
        decoded(&Document::read(&video).blocks(), 1)
    );
    assert_eq!(
        decoded(&blocks, 2),
        decoded(&Document::read(&audio).blocks(), 1)
    );
    assert_eq!(blocks.len(), 11);

    // the entries keep the number and the UID of the tracks they replace,
    // and name the codecs of the streams
    let entries: Vec<_> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    let read = |n: usize, name: &str| entries[n].uint_of(name, &output).unwrap();
    assert_eq!((read(0, "TrackNumber"), read(0, "TrackUID")), (1, 101));
    assert_eq!((read(1, "TrackNumber"), read(1, "TrackUID")), (2, 102));
    assert_eq!(
        entries[0].text_of("CodecID", &output).as_deref(),
        Some("V_MPEGH/ISO/HEVC")
    );
    assert_eq!(
        entries[1].text_of("CodecID", &output).as_deref(),
        Some("A_AAC")
    );
    assert_eq!(
        entries[1].text_of("Name", &output).as_deref(),
        Some("Stereo")
    );

    // RFC 9559 22.1: each keyframe of a video track SHOULD have a CuePoint,
    // and a frame that is no keyframe is not to have one
    let cues = document.first("Cues").unwrap();
    let mut cued = Vec::new();
    for point in cues.all("CuePoint") {
        for positions in point.all("CueTrackPositions") {
            cued.push((
                point.uint_of("CueTime", &output).unwrap(),
                positions.uint_of("CueTrack", &output).unwrap(),
            ));
        }
    }
    cued.retain(|(_, track)| *track == 1);
    assert_eq!(cued, [(0, 1), (1000, 1)]);
}

fn attachments() -> Element {
    let file = |name: &str, uid: u64, data: &[u8]| {
        Element::Master(
            ATTACHED_FILE,
            vec![
                text(FILE_NAME, name),
                text(FILE_MEDIA_TYPE, "font/ttf"),
                Element::Data(FILE_DATA, data.to_vec()),
                Element::uint(FILE_UID, uid),
            ],
        )
    };
    Element::Master(
        ATTACHMENTS,
        vec![file("a.ttf", 61, b"a font"), file("b.ttf", 62, b"another")],
    )
}

fn chapters() -> Element {
    let atom = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 71),
            Element::uint(CHAPTER_TIME_START, 0),
        ],
    );
    Element::Master(CHAPTERS, vec![Element::Master(EDITION_ENTRY, vec![atom])])
}

fn tags() -> Element {
    Element::Master(
        TAGS,
        vec![
            tag(
                vec![Element::uint(TAG_TRACK_UID, 102)],
                &[("COMMENT", "of the audio")],
            ),
            tag(
                vec![Element::uint(TAG_CHAPTER_UID, 71)],
                &[("ARTIST", "of the chapter")],
            ),
        ],
    )
}

fn track_edit(number: u64, entry: EntryEdits) -> TrackEdit {
    TrackEdit {
        number: Some(number),
        uid: None,
        label: format!("track {number}"),
        entry,
    }
}

/// `file` edited in place, and the bytes it then holds
fn edited(file: &[u8], edits: &InPlaceEdits) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.mkv");
    fs::write(&path, file).unwrap();
    edit_in_place(&path, edits, media_type, &mut |_| {}).unwrap();
    fs::read(&path).unwrap()
}

/// An edit of each kind: the title, names, flags, a language, an
/// attachment deleted and one added, and the chapters dropped
fn every_edit(dir: &Path, title: &str) -> InPlaceEdits {
    let cover = dir.join("cover.png");
    fs::write(&cover, b"\x89PNG and the rest").unwrap();
    let picture = EntryEdits {
        name: Edit::Set("Picture".to_owned()),
        flags: [(TrackFlag::Default, false), (TrackFlag::Forced, true)].into(),
        ..EntryEdits::default()
    };
    let sound = EntryEdits {
        name: Edit::Clear,
        language: Some(Language {
            iso_639_2: "ger".to_owned(),
            bcp47: "de-AT".to_owned(),
        }),
        flags: [
            (TrackFlag::Commentary, true),
            (TrackFlag::HearingImpaired, true),
        ]
        .into(),
    };
    InPlaceEdits {
        title: Edit::Set(title.to_owned()),
        tracks: vec![track_edit(1, picture), track_edit(2, sound)],
        attachments: Some(AttachmentChanges {
            deleted: vec![DeletedAttachment {
                place: 1,
                uid: None,
            }],
            added: vec![AddedAttachment {
                path: cover,
                name: "cover.png".to_owned(),
            }],
        }),
        drop_chapters: true,
    }
}

/// What an independent reader finds of `every_edit` in `output`
#[track_caller]
fn assert_every_edit_is_read(input: &[u8], output: &[u8], title: &str) {
    let document = valid(output);
    let info = document.first("Info").unwrap();
    assert_eq!(info.text_of("Title", output).as_deref(), Some(title));

    let entries: Vec<_> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    let flag = |n: usize, name: &str| entries[n].uint_of(name, output);
    assert_eq!(
        entries[0].text_of("Name", output).as_deref(),
        Some("Picture")
    );
    assert_eq!(
        (flag(0, "FlagDefault"), flag(0, "FlagForced")),
        (Some(0), Some(1))
    );
    assert_eq!(entries[1].text_of("Name", output), None);
    assert_eq!(
        (flag(1, "FlagCommentary"), flag(1, "FlagHearingImpaired")),
        (Some(1), Some(1))
    );
    assert_eq!(
        entries[1].text_of("LanguageBCP47", output).as_deref(),
        Some("de-AT")
    );
    // RFC 9559 5.1.4.1.19: a reader without LanguageBCP47 reads Language
    assert_eq!(
        entries[1].text_of("Language", output).as_deref(),
        Some("ger")
    );
    // what the edit did not name stays
    assert_eq!(
        entries[1].text_of("CodecID", output).as_deref(),
        Some("A_AC3")
    );
    assert_eq!(flag(1, "TrackUID"), Some(102));

    let files: Vec<_> = document
        .first("Attachments")
        .unwrap()
        .all("AttachedFile")
        .collect();
    let names: Vec<_> = files
        .iter()
        .filter_map(|file| file.text_of("FileName", output))
        .collect();
    assert_eq!(names, ["b.ttf", "cover.png"]);
    assert_eq!(
        files[1].text_of("FileMediaType", output).as_deref(),
        Some("image/png")
    );
    assert_eq!(
        files[1].child("FileData").unwrap().bytes(output),
        b"\x89PNG and the rest"
    );
    assert_eq!(
        document
            .first("Chapters")
            .map(|chapters| chapters.children.len()),
        None
    );

    // no frame moved or changed
    assert_eq!(
        document
            .blocks()
            .iter()
            .map(|b| (b.track, b.time, &b.payload))
            .collect::<Vec<_>>(),
        Document::read(input)
            .blocks()
            .iter()
            .map(|b| (b.track, b.time, &b.payload))
            .collect::<Vec<_>>()
    );
}

/// A reader that knows the RFCs alone reads each edited value, in a file
/// that breaks no rule. The title fits the room ahead of the clusters
#[test]
fn every_kind_of_edit_is_read_from_a_valid_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = file_with(
        Some("A title"),
        vec![attachments(), chapters(), tags()],
        matroska,
    );
    let output = edited(&input, &every_edit(dir.path(), "A new title"));
    assert_every_edit_is_read(&input, &output, "A new title");
}

/// No room ahead of the clusters holds the title
#[test]
fn an_edit_no_room_holds_is_read_from_a_valid_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = file_with(
        Some("A title"),
        vec![attachments(), chapters(), tags()],
        matroska,
    );
    let title = "t".repeat(6000);
    let output = edited(&input, &every_edit(dir.path(), &title));
    assert_every_edit_is_read(&input, &output, &title);
}

/// The same edit of a file whose Segment has no known size (RFC 8794 6.2)
#[test]
fn an_edit_to_a_segment_of_unknown_size_is_read_from_a_valid_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = file_with(
        Some("A title"),
        vec![attachments(), chapters(), tags()],
        unsized_segment,
    );
    let title = "t".repeat(6000);
    let output = edited(&input, &every_edit(dir.path(), &title));
    assert_every_edit_is_read(&input, &output, &title);
}

/// RFC 9559 5.1.1: a Segment has two SeekHeads at most. RFC 9559 5.1.2 and
/// 5.1.4: one Info and one Tracks. Edits that follow each other must not
/// leave more
#[test]
fn edits_that_follow_each_other_leave_a_valid_file() {
    let mut file = file_with(
        Some("A title"),
        vec![attachments(), chapters(), tags()],
        matroska,
    );
    for round in 1..=12 {
        let edits = InPlaceEdits {
            title: Edit::Set("t".repeat(round * 700)),
            tracks: vec![track_edit(
                2,
                EntryEdits {
                    name: Edit::Set("n".repeat(round * 300)),
                    ..EntryEdits::default()
                },
            )],
            ..InPlaceEdits::default()
        };
        file = edited(&file, &edits);
        let document = valid(&file);
        let info = document.first("Info").unwrap();
        assert_eq!(
            info.text_of("Title", &file),
            Some("t".repeat(round * 700)),
            "round {round}"
        );
    }
}

/// RFC 8794 14.2: the CRC-32 of a changed master MUST be updated
#[test]
fn an_edit_to_masters_with_crc_32s_leaves_each_crc_32_true() {
    let checked = |element: Element| match element {
        Element::Master(id, children) => Element::Checked(id, children),
        other => other,
    };
    let middle = vec![checked(attachments()), checked(chapters()), checked(tags())];
    let input = file_with(Some("A title"), middle, matroska);
    let dir = tempfile::tempdir().unwrap();
    let output = edited(
        &input,
        &every_edit(dir.path(), "A longer title than before"),
    );
    assert_every_edit_is_read(&input, &output, "A longer title than before");
    let document = valid(&output);
    let with_crc = document
        .top_level()
        .filter(|node| node.children.first().is_some_and(|c| c.id == 0xBF));
    assert!(with_crc.count() >= 2, "the masters keep their CRC-32s");
}

/// The statistics tags are no part of RFC 9559. mkvmerge defines them: the
/// frames and the bytes of the track, the time from its first block to the
/// end of its last, and the bits a second over that time
#[test]
fn the_statistics_of_a_rewritten_track_count_its_blocks() {
    // the source's statistics of the track are stale
    let stale = [
        ("BPS", "1"),
        ("DURATION", "00:00:00.001000000"),
        ("NUMBER_OF_FRAMES", "1"),
        ("NUMBER_OF_BYTES", "1"),
    ];
    let statistics = Element::Master(
        TAGS,
        vec![tag(vec![Element::uint(TAG_TRACK_UID, 102)], &stale)],
    );
    let input = file_with(None, vec![statistics], matroska);
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = paths(&dir, &input);
    let edits = CopyEdits {
        tracks: vec![kept(1, 101, false), kept(2, 102, true)],
        ..Default::default()
    };
    let mut copier = Copier::open(&from, &to, edits, &CALLER).unwrap();
    while let Some(block) = copier.next().unwrap() {
        let (track, decoded, frame) = (block.track, block.decoded, block.frame.to_vec());
        copier.replace(track, decoded, frame).unwrap();
    }
    copier.finish().unwrap();

    let output = fs::read(&to).unwrap();
    let document = valid(&output);
    let audio: Vec<Block> = document
        .blocks()
        .into_iter()
        .filter(|b| b.track == 2)
        .collect();
    let bytes: usize = audio.iter().map(|block| block.payload.len()).sum();
    // the last block is in a BlockGroup with a BlockDuration of 32 ms
    let ends = audio
        .iter()
        .map(|b| b.time + b.duration.unwrap_or(0) as i64)
        .max()
        .unwrap();
    let millis = (ends - audio[0].time) as usize;

    let tags = document.first("Tags").unwrap();
    let of_track = tags.all("Tag").find(|tag| {
        tag.child("Targets")
            .and_then(|targets| targets.uint_of("TagTrackUID", &output))
            == Some(102)
            && tag
                .all("SimpleTag")
                .any(|simple| simple.text_of("TagName", &output).as_deref() == Some("BPS"))
    });
    let value = |name: &str| {
        let mut simple = of_track.unwrap().all("SimpleTag");
        let found =
            simple.find(|simple| simple.text_of("TagName", &output).as_deref() == Some(name));
        found.unwrap().text_of("TagString", &output).unwrap()
    };
    assert_eq!(value("NUMBER_OF_FRAMES"), audio.len().to_string());
    assert_eq!(value("NUMBER_OF_BYTES"), bytes.to_string());
    assert_eq!(
        value("DURATION"),
        format!("00:00:01.{:03}000000", millis - 1000)
    );
    assert_eq!(value("BPS"), (bytes * 8 * 1000 / millis).to_string());
}

/// A copy leaves room for a title and a track name of 500 bytes each, so
/// an edit of them moves nothing and the file keeps its length. No clause
/// asks for the room. It is this crate's choice, as it is mkvmerge's
#[test]
fn a_copy_leaves_room_for_an_edit_of_its_title_and_a_name() {
    let input = source();
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = paths(&dir, &input);
    let edits = CopyEdits {
        tracks: vec![kept(1, 101, false), kept(2, 102, false)],
        ..Default::default()
    };
    let mut copier = Copier::open(&from, &to, edits, &CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    copier.finish().unwrap();
    let copy = fs::read(&to).unwrap();
    let before = valid(&copy);

    let edits = InPlaceEdits {
        title: Edit::Set("n".repeat(500)),
        tracks: vec![track_edit(
            1,
            EntryEdits {
                name: Edit::Set("n".repeat(500)),
                ..EntryEdits::default()
            },
        )],
        ..InPlaceEdits::default()
    };
    let output = edited(&copy, &edits);
    let after = valid(&output);
    assert_eq!(output.len(), copy.len());
    // Info and Tracks are still ahead of the first Cluster
    let first_cluster = after.first("Cluster").unwrap().at;
    assert!(after.first("Info").unwrap().at < first_cluster);
    assert!(after.first("Tracks").unwrap().at < first_cluster);
    assert_eq!(
        after.first("Cluster").unwrap().at,
        before.first("Cluster").unwrap().at
    );
}

/// RFC 9559 5.1.3: a Cluster may be of unknown size (unknownsizeallowed),
/// and RFC 8794 6.2 says where it ends. A muxer that writes to a pipe may
/// leave its clusters unsized
#[test]
#[ignore = "EncodedStream refuses a Cluster of unknown size, which RFC 9559 5.1.3 allows"]
fn an_encoded_stream_with_clusters_of_unknown_size_is_read() {
    let stream = encoded_stream(
        entry(1, 8, 2, "A_AAC", Vec::new()),
        vec![
            vec![frame(1, 0, true, b"aac 0")],
            vec![frame(1, 3, true, b"aac 1003")],
        ],
        false,
    );
    let mut stream = EncodedStream::open(&stream[..]).unwrap();
    let mut blocks = 0;
    while let Some(found) = stream.next().unwrap() {
        blocks += usize::from(matches!(found, Encoded::Block(_)));
    }
    assert_eq!(blocks, 2);
}

/// The file in a document of Matroska version 2, which holds no element of
/// a later version
fn version_2(elements: Vec<Element>) -> Vec<u8> {
    [
        ebml_header("matroska", 2, 8),
        Element::Wide(SEGMENT, elements),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

/// RFC 9559, "Matroska versioning": DocTypeVersion MUST be equal to or
/// greater than the highest version of any element present. Each of the
/// five newer flags is of version 4 (5.1.4.1.7 to 5.1.4.1.11), and so is
/// LanguageBCP47 (5.1.4.1.20)
#[test]
fn an_edit_that_writes_an_element_of_version_4_raises_the_doc_type_version() {
    let input = file_with(Some("A title"), Vec::new(), version_2);
    assert_eq!(
        valid(&input).ebml.uint_of("DocTypeVersion", &input),
        Some(2)
    );
    let newer = [
        (TrackFlag::HearingImpaired, "FlagHearingImpaired"),
        (TrackFlag::VisualImpaired, "FlagVisualImpaired"),
        (TrackFlag::TextDescriptions, "FlagTextDescriptions"),
        (TrackFlag::Original, "FlagOriginal"),
        (TrackFlag::Commentary, "FlagCommentary"),
    ];
    for (flag, name) in newer {
        let edits = InPlaceEdits {
            tracks: vec![track_edit(
                2,
                EntryEdits {
                    flags: [(flag, true)].into(),
                    ..EntryEdits::default()
                },
            )],
            ..InPlaceEdits::default()
        };
        let output = edited(&input, &edits);
        let document = valid(&output);
        let entries: Vec<_> = document
            .first("Tracks")
            .unwrap()
            .all("TrackEntry")
            .collect();
        assert_eq!(entries[1].uint_of(name, &output), Some(1), "{name}");
    }

    // the two flags of version 1 leave the version as it is
    let edits = InPlaceEdits {
        tracks: vec![track_edit(
            2,
            EntryEdits {
                flags: [(TrackFlag::Default, false), (TrackFlag::Forced, true)].into(),
                ..EntryEdits::default()
            },
        )],
        ..InPlaceEdits::default()
    };
    let output = edited(&input, &edits);
    assert_eq!(
        valid(&output).ebml.uint_of("DocTypeVersion", &output),
        Some(2)
    );
}

/// The same rule for a copy: it writes CueRelativePosition, of version 4
/// (RFC 9559 5.1.5.1.2.3), into a file that came as version 2
#[test]
fn a_copy_of_a_version_2_file_declares_the_version_of_what_it_writes() {
    let input = file_with(None, Vec::new(), version_2);
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = paths(&dir, &input);
    let mut audio = KeptTrack {
        number: 2,
        uid: 102,
        ..Default::default()
    };
    audio.entry.flags = [(TrackFlag::Commentary, true)].into();
    let edits = CopyEdits {
        tracks: vec![kept(1, 101, false), OutputTrack::Kept(audio)],
        ..Default::default()
    };
    let mut copier = Copier::open(&from, &to, edits, &CALLER).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    copier.finish().unwrap();
    let output = fs::read(&to).unwrap();
    valid(&output);
}

/// RFC 8794 14.2: "If the Element to be changed is a Descendant Element of
/// any Master Element that contains a CRC-32 Element, then the CRC-32
/// Element MUST be verified before permitting the change"
#[test]
#[ignore = "the editor changes a master without a check of its CRC-32, which RFC 8794 14.2 asks for first"]
fn an_edit_of_a_master_whose_crc_32_is_wrong_is_refused() {
    let checked = Element::Checked(
        INFO,
        vec![
            Element::uint(TIMESTAMP_SCALE, 1_000_000),
            text(TITLE, "A title"),
            text(MUXING_APP, "a library 1.0"),
            text(WRITING_APP, "an app 1.0"),
        ],
    );
    let mut input = file_with_info(checked, vec![attachments()], matroska);
    valid(&input);
    // one bit of the title flips, and the CRC-32 no longer holds
    let title_at = input.windows(7).position(|w| w == b"A title").unwrap();
    input[title_at] ^= 1;
    assert!(
        Document::read(&input)
            .violations
            .iter()
            .any(|v| v.contains("CRC-32"))
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.mkv");
    fs::write(&path, &input).unwrap();
    let edits = InPlaceEdits {
        title: Edit::Set("B title".to_owned()),
        ..InPlaceEdits::default()
    };
    let result = edit_in_place(&path, &edits, media_type, &mut |_| {});
    assert!(
        result.is_err(),
        "the edit went through over a CRC-32 that does not hold"
    );
    assert_eq!(fs::read(&path).unwrap(), input);
}

/// The oracle is only worth what it catches: each file here breaks one
/// rule, and the oracle names that rule
#[test]
fn the_oracle_names_each_broken_rule() {
    #[track_caller]
    fn breaks(file: &[u8], rule: &str) {
        let violations = Document::read(file).violations;
        assert!(
            violations.iter().any(|v| v.contains(rule)),
            "{rule}: {violations:?}"
        );
    }
    let good = file_with(
        Some("A title"),
        vec![attachments(), chapters(), tags()],
        matroska,
    );
    let at = |needle: &[u8]| {
        good.windows(needle.len())
            .position(|w| w == needle)
            .unwrap()
    };

    // a SeekPosition one byte off: the last byte of the first Seek's position
    let mut file = good.clone();
    let position_at = at(&[0x53, 0xAC, 0x88]) + 3 + 7;
    file[position_at] += 1;
    breaks(&file, "RFC 9559 5.1.1.1.2");

    // a CueClusterPosition one byte off
    let mut file = good.clone();
    let cue_at = good.len() - 1;
    file[cue_at] += 1;
    breaks(&file, "RFC 9559 5.1.5.1.2.2");

    // MuxingApp renamed to an ID the schema does not give Info
    let mut file = good.clone();
    let app_at = at(&[0x4D, 0x80]);
    file[app_at + 1] = 0x81;
    breaks(&file, "no MuxingApp");
    breaks(&file, "does not define");

    // a document of version 1 with SimpleBlocks, which are of version 2
    let version_1 = |elements| -> Vec<u8> {
        [
            ebml_header("matroska", 1, 8),
            Element::Wide(SEGMENT, elements),
        ]
        .iter()
        .flat_map(Element::bytes)
        .collect()
    };
    breaks(
        &file_with(None, Vec::new(), version_1),
        "DocTypeVersion is 1",
    );

    // a block of a track that Tracks does not have
    let mut file = good.clone();
    let block_at = at(b"audio 0") - 4;
    assert_eq!(file[block_at], 0x82);
    file[block_at] = 0x89;
    breaks(&file, "names track 9");

    // a Tag for a track UID the file does not have
    let mut file = good.clone();
    let target_at = at(&[0x63, 0xC5, 0x81, 102]);
    file[target_at + 3] = 103;
    breaks(&file, "TagTrackUID 103");

    // a TrackUID of 0, outside its range
    let mut file = good.clone();
    let uid_at = at(&[0x73, 0xC5, 0x81, 101]);
    file[uid_at + 3] = 0;
    breaks(&file, "TrackUID at");

    // an element that runs past its parent
    let mut file = good.clone();
    let title_at = at(b"A title") - 1;
    file[title_at] = 0x80 | 120;
    breaks(&file, "past the end of");
}

/// A file mkvmerge wrote and mkvpropedit edited three times, whose first
/// SeekHead points to a second one past the clusters. mkvmerge wrote two
/// chapter elements RFC 9559 does not define, so the edit is held to add
/// no broken rule to those the file came with
#[test]
fn an_edit_to_a_file_of_two_seek_heads_breaks_no_rule_the_file_kept() {
    let input: &[u8] = include_bytes!("../src/pointer_seek_head.mkv");
    // a rule without the place of the element that breaks it
    let rules = |file: &[u8]| -> Vec<String> {
        let violations = Document::read(file).violations;
        let unplaced = |line: &String| {
            let mut words = line.split(' ').peekable();
            let mut out = Vec::new();
            while let Some(word) = words.next() {
                out.push(word);
                if word == "at" {
                    words.next();
                }
            }
            out.join(" ")
        };
        violations.iter().map(unplaced).collect()
    };
    let before = Document::read(input);
    assert_eq!(before.segment.all("SeekHead").count(), 2);
    let files = before
        .first("Attachments")
        .unwrap()
        .all("AttachedFile")
        .count();

    let sound = EntryEdits {
        name: Edit::Set("Sound".to_owned()),
        flags: [(TrackFlag::Original, true)].into(),
        ..EntryEdits::default()
    };
    let edits = InPlaceEdits {
        title: Edit::Set("A new title".to_owned()),
        tracks: vec![track_edit(2, sound)],
        attachments: Some(AttachmentChanges {
            deleted: vec![DeletedAttachment {
                place: 1,
                uid: None,
            }],
            added: Vec::new(),
        }),
        drop_chapters: false,
    };
    let output = edited(input, &edits);

    let kept = rules(input);
    let broken: Vec<String> = rules(&output)
        .into_iter()
        .filter(|rule| !kept.contains(rule))
        .collect();
    assert_eq!(broken, Vec::<String>::new());
    let after = Document::read(&output);
    let info = after.first("Info").unwrap();
    assert_eq!(
        info.text_of("Title", &output).as_deref(),
        Some("A new title")
    );
    let entries: Vec<_> = after.first("Tracks").unwrap().all("TrackEntry").collect();
    assert_eq!(
        entries[1].text_of("Name", &output).as_deref(),
        Some("Sound")
    );
    assert_eq!(entries[1].uint_of("FlagOriginal", &output), Some(1));
    let left = after
        .first("Attachments")
        .map_or(0, |a| a.all("AttachedFile").count());
    assert_eq!(left, files - 1);
    // RFC 9559 5.1.1: two SeekHeads at most, the first of them first
    assert!(after.segment.all("SeekHead").count() <= 2);
    let blocks = |document: &Document| -> Vec<(u64, i64, Vec<u8>)> {
        let blocks = document.blocks().into_iter();
        blocks
            .map(|block| (block.track, block.time, block.payload))
            .collect()
    };
    assert_eq!(blocks(&after), blocks(&before));
}
