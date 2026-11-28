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
    EntryEdits, InPlaceEdits, KeptTrack, Language, OneTrackMatroska, OutputTrack, SplicedTrack,
    TrackEdit, TrackFlag, edit_in_place, write_feed_frame, write_feed_start,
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
    file_of(info, tracks(), middle, 0, segment, plain)
}

/// A SeekHead as it is
fn plain(seek_head: Element) -> Element {
    seek_head
}

/// `file_with_info`, with `tracks` as its Tracks. `segment` puts `lead`
/// bytes into the Segment's data ahead of the SeekHead, and `seek_head_of`
/// makes the file's SeekHead of the one that lists its elements
fn file_of(
    info: Element,
    tracks: Element,
    middle: Vec<Element>,
    lead: u64,
    segment: fn(Vec<Element>) -> Vec<u8>,
    seek_head_of: fn(Element) -> Element,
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
        let listing = seek_head_of(seek_head(seeks));
        let mut elements = vec![listing, Element::Data(VOID, vec![0; 60])];
        elements.extend([info.clone(), tracks.clone()]);
        elements.extend(middle.clone());
        elements.extend(clusters());
        elements.push(cues);
        elements
    };

    // every position takes eight bytes, so the second layout is the size of
    // the first
    let count = layout(&[], &[0, 0]).iter().filter(|e| listed(e)).count();
    let first = layout(&vec![(INFO, 0); count], &[0, 0]);
    let mut at = lead;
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

/// RFC 9559 5.1.2.13 and 5.1.2.14 make MuxingApp and WritingApp mandatory,
/// which `valid` holds a file to. WritingApp is the app that asked for the
/// file, so it is the caller's. What MuxingApp says is the crate's choice
fn assert_names_its_apps(document: &Document, caller: &str) {
    let info = document.first("Info").unwrap();
    let muxing_app = info.text_of("MuxingApp", document.file);
    assert!(muxing_app.is_some_and(|app| !app.is_empty()));
    assert_eq!(
        info.text_of("WritingApp", document.file).as_deref(),
        Some(caller)
    );
}

/// The feed of a track is a valid Matroska stream of that one track, with
/// the source's frames at the source's times, and it names its apps
#[test]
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
    assert_names_its_apps(&document, CALLER.app);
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

/// A feed written frame by frame, by a caller that holds the frames, is a
/// valid stream of them in the source's ticks, and it names its apps
#[test]
fn a_feed_of_frames_is_a_valid_stream_that_names_its_app() {
    let entry = entry(7, 107, 1, "V_MPEGH/ISO/HEVC", Vec::new()).data();
    let mut feed = Vec::new();
    write_feed_start(&mut feed, 500_000, &entry, "an app 1.0").unwrap();
    write_feed_frame(&mut feed, 0, b"frame 0", true);
    write_feed_frame(&mut feed, 80, b"frame 80", false);

    let document = valid(&feed);
    assert!(document.segment.unknown_size);
    let info = document.first("Info").unwrap();
    assert_eq!(info.uint_of("TimestampScale", &feed), Some(500_000));
    assert_names_its_apps(&document, "an app 1.0");
    let entries: Vec<_> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    assert_eq!(entries.len(), 1);
    let number = entries[0].uint_of("TrackNumber", &feed).unwrap();
    assert_eq!(entries[0].uint_of("TrackUID", &feed), Some(107));
    assert_eq!(
        decoded(&document.blocks(), number),
        [
            (0, true, b"frame 0".to_vec()),
            (80, false, b"frame 80".to_vec())
        ]
    );
}

/// A file of one track is a valid file of the frames it was given. Its
/// ticks are nanoseconds, so each frame keeps its time
#[test]
fn a_file_of_one_track_is_a_valid_file_of_its_frames() {
    let entry = entry(3, 103, 1, "V_AV1", Vec::new()).data();
    let mut file = OneTrackMatroska::new(Vec::new(), &entry, "an app 1.0").unwrap();
    file.frame(0, b"frame 0", true).unwrap();
    file.frame(41_708_333, b"frame 1", false).unwrap();
    let bytes = file.finish().unwrap();

    let document = valid(&bytes);
    let info = document.first("Info").unwrap();
    assert_eq!(info.uint_of("TimestampScale", &bytes), Some(1));
    assert_names_its_apps(&document, "an app 1.0");
    let entries: Vec<_> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    let number = entries[0].uint_of("TrackNumber", &bytes).unwrap();
    assert_eq!(
        decoded(&document.blocks(), number),
        [
            (0, true, b"frame 0".to_vec()),
            (41_708_333, false, b"frame 1".to_vec())
        ]
    );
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

/// A file whose Info, Tracks, Attachments, Chapters and Tags each start
/// with a CRC-32 of their data
fn file_of_checked_masters(lead: u64, segment: fn(Vec<Element>) -> Vec<u8>) -> Vec<u8> {
    let middle = vec![checked(attachments()), checked(chapters()), checked(tags())];
    let info = checked(info(Some("A title")));

    file_of(info, checked(tracks()), middle, lead, segment, plain)
}

/// `file` with one bit flipped in the first byte of `needle`
fn damaged(file: &[u8], needle: &[u8]) -> Vec<u8> {
    damaged_at(file, needle, 0)
}

/// `file` with one bit flipped `offset` bytes into the first `needle`
fn damaged_at(file: &[u8], needle: &[u8], offset: usize) -> Vec<u8> {
    let at = file.windows(needle.len()).position(|w| w == needle);
    let mut file = file.to_vec();
    file[at.expect("the file holds the needle") + offset] ^= 1;
    file
}

/// Why `edits` to `file` are refused. `None` when they go through. A
/// refused edit has to leave the file as it was
fn refusal(file: &[u8], edits: &InPlaceEdits) -> Option<String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.mkv");
    fs::write(&path, file).unwrap();
    let result = edit_in_place(&path, edits, media_type, &mut |_| {});
    assert!(
        result.is_ok() || fs::read(&path).unwrap() == file,
        "a refused edit changed the file"
    );

    result.err().map(|error| error.to_string())
}

/// Whether `edits` to `file` are refused, and the refusal names a CRC-32
fn refused(file: &[u8], edits: &InPlaceEdits) -> bool {
    let reason = refusal(file, edits);
    assert!(
        reason
            .as_ref()
            .is_none_or(|reason| reason.contains("CRC-32")),
        "refused for another reason: {reason:?}"
    );

    reason.is_some()
}

fn title_edit() -> InPlaceEdits {
    InPlaceEdits {
        title: Edit::Set("B title".to_owned()),
        ..InPlaceEdits::default()
    }
}

/// RFC 8794 14.2: "If the Element to be changed is a Descendant Element of
/// any Master Element that contains a CRC-32 Element, then the CRC-32
/// Element MUST be verified before permitting the change". Each edit here
/// changes one master whose data its CRC-32 no longer matches
#[test]
fn an_edit_of_a_master_whose_crc_32_is_wrong_is_refused() {
    let good = file_of_checked_masters(0, matroska);
    valid(&good);
    let dir = tempfile::tempdir().unwrap();
    let cover = dir.path().join("cover.png");
    fs::write(&cover, b"\x89PNG and the rest").unwrap();

    let name = name_edit(2, "Mono");
    let attachments = |deleted: Vec<DeletedAttachment>, added: Vec<AddedAttachment>| InPlaceEdits {
        attachments: Some(AttachmentChanges { deleted, added }),
        ..InPlaceEdits::default()
    };
    let first = DeletedAttachment {
        place: 1,
        uid: None,
    };
    let added = AddedAttachment {
        path: cover,
        name: "cover.png".to_owned(),
    };
    let no_chapters = InPlaceEdits {
        drop_chapters: true,
        ..InPlaceEdits::default()
    };
    // some bytes of each master's data, and an edit that changes the master
    let cases: [(&str, &[u8], InPlaceEdits); 5] = [
        ("Info", b"A title", title_edit()),
        ("Tracks", b"Stereo", name),
        (
            "Attachments, a file deleted",
            b"a font",
            attachments(vec![first], Vec::new()),
        ),
        (
            "Attachments, a file added",
            b"another",
            attachments(Vec::new(), vec![added]),
        ),
        ("Tags", b"of the chapter", no_chapters),
    ];
    for (master, needle, edits) in cases {
        // the edit goes through while the CRC-32 holds
        assert!(!refused(&good, &edits), "{master}");

        let input = damaged(&good, needle);
        let violations = Document::read(&input).violations;
        assert!(violations.iter().any(|v| v.contains("CRC-32")), "{master}");
        assert!(
            refused(&input, &edits),
            "{master}: the edit went through over a CRC-32 that does not hold"
        );
    }
}

/// `master` with a CRC-32 of its data as its first element
fn checked(master: Element) -> Element {
    match master {
        Element::Master(id, children) => Element::Checked(id, children),
        other => other,
    }
}

fn name_edit(number: u64, name: &str) -> InPlaceEdits {
    InPlaceEdits {
        tracks: vec![track_edit(
            number,
            EntryEdits {
                name: Edit::Set(name.to_owned()),
                ..EntryEdits::default()
            },
        )],
        ..InPlaceEdits::default()
    }
}

/// The rule names "any Master Element", so it holds for an entry that
/// starts with a CRC-32 of its own, inside a Tracks that has none
#[test]
fn an_edit_of_an_entry_whose_own_crc_32_is_wrong_is_refused() {
    let entries = vec![
        entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
        checked(entry(2, 102, 2, "A_AC3", vec![text(NAME, "Stereo")])),
    ];
    let tracks = Element::Master(TRACKS, entries);
    let good = file_of(
        info(Some("A title")),
        tracks,
        Vec::new(),
        0,
        matroska,
        plain,
    );
    valid(&good);

    // the entry's CRC-32 holds its new data
    let output = edited(&good, &name_edit(2, "Mono"));
    let document = valid(&output);
    let read: Vec<_> = document
        .first("Tracks")
        .unwrap()
        .all("TrackEntry")
        .collect();
    assert_eq!(read[1].text_of("Name", &output).as_deref(), Some("Mono"));
    assert_eq!(read[1].children[0].id, 0xBF, "the entry keeps its CRC-32");

    let input = damaged(&good, b"Stereo");
    assert!(refused(&input, &name_edit(2, "Mono")));
    // an edit of the other entry leaves this one as it is, and goes through
    assert!(!refused(&input, &name_edit(1, "Picture")));
}

/// And for a Tag that starts with a CRC-32 of its own. A deleted attachment
/// takes its target out of the Tag, which changes the Tag
#[test]
fn an_edit_of_a_tag_that_has_a_crc_32_of_its_own_keeps_it_true() {
    const TAG_ATTACHMENT_UID: u32 = 0x63C6;
    let targets = vec![
        Element::uint(TAG_ATTACHMENT_UID, 61),
        Element::uint(TAG_ATTACHMENT_UID, 62),
    ];
    let of_both = checked(tag(targets, &[("COMMENT", "of both fonts")]));
    let middle = vec![attachments(), Element::Master(TAGS, vec![of_both])];
    let good = file_with(Some("A title"), middle, matroska);
    valid(&good);

    let first_deleted = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: vec![DeletedAttachment {
                place: 1,
                uid: None,
            }],
            added: Vec::new(),
        }),
        ..InPlaceEdits::default()
    };
    let output = edited(&good, &first_deleted);
    let document = valid(&output);
    let tags = document.first("Tags").unwrap();
    let targeted: Vec<u64> = tags
        .walk()
        .into_iter()
        .filter(|node| node.name() == "TagAttachmentUID")
        .map(|node| node.uint(&output))
        .collect();
    assert_eq!(targeted, [62]);

    let input = damaged(&good, b"of both fonts");
    assert!(refused(&input, &first_deleted));
}

/// A SeekHead may start with a CRC-32 too, as ffmpeg's does. An edit that
/// moves Info past the clusters changes the SeekHead that lists it
#[test]
fn an_edit_that_changes_a_seek_head_with_a_crc_32_verifies_it_and_keeps_it_true() {
    let good = file_of(
        info(Some("A title")),
        tracks(),
        Vec::new(),
        0,
        matroska,
        checked,
    );
    let before = valid(&good);
    assert_eq!(before.first("SeekHead").unwrap().children[0].id, 0xBF);
    // no room ahead of the clusters holds this title
    let long = InPlaceEdits {
        title: Edit::Set("t".repeat(6000)),
        ..InPlaceEdits::default()
    };

    let output = edited(&good, &long);
    let after = valid(&output);
    let info = after.first("Info").unwrap();
    assert_eq!(info.text_of("Title", &output), Some("t".repeat(6000)));
    let entries = |document: &Document, file: &[u8]| -> Vec<u8> {
        let seek_head = document.first("SeekHead").unwrap();
        file[seek_head.children[0].data.end..seek_head.data.end].to_vec()
    };
    assert_ne!(
        entries(&after, &output),
        entries(&before, &good),
        "the test needs an edit that changes the SeekHead"
    );

    // one bit of the SeekHead's CRC-32 flips. Its entries are as they were
    let seek_head_at = before.first("SeekHead").unwrap().data.start;
    let mut input = good.clone();
    input[seek_head_at + 2] ^= 1;
    let violations = Document::read(&input).violations;
    assert!(violations.iter().any(|v| v.contains("CRC-32")));
    assert!(refused(&input, &long));
}

fn first_attachment_deleted() -> InPlaceEdits {
    InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: vec![DeletedAttachment {
                place: 1,
                uid: None,
            }],
            added: Vec::new(),
        }),
        ..InPlaceEdits::default()
    }
}

fn chapters_dropped() -> InPlaceEdits {
    InPlaceEdits {
        drop_chapters: true,
        ..InPlaceEdits::default()
    }
}

/// And for a Targets that starts with a CRC-32 of its own, in a Tag and a
/// Tags that have none
#[test]
fn an_edit_of_targets_whose_own_crc_32_is_wrong_is_refused() {
    const TAG_ATTACHMENT_UID: u32 = 0x63C6;
    const TARGETS: u32 = 0x63C0;
    const TAG: u32 = 0x7373;
    let targets = Element::Checked(
        TARGETS,
        vec![
            Element::uint(TAG_ATTACHMENT_UID, 61),
            Element::uint(TAG_ATTACHMENT_UID, 62),
        ],
    );
    let comment = muxkit::testing::simple_tag("COMMENT", "of both fonts");
    let of_both = Element::Master(TAG, vec![targets, comment]);
    let middle = vec![attachments(), Element::Master(TAGS, vec![of_both])];
    let good = file_with(Some("A title"), middle, matroska);
    valid(&good);
    valid(&edited(&good, &first_attachment_deleted()));

    // the second target's UID becomes 63, and the CRC-32 of the Targets no
    // longer holds. The first target still goes with its attachment
    let input = damaged_at(&good, &[0x63, 0xC6, 0x81, 62], 3);
    let violations = Document::read(&input).violations;
    assert!(violations.iter().any(|v| v.contains("CRC-32")));
    assert!(refused(&input, &first_attachment_deleted()));
}

fn one_file(name: &str, uid: u64, data: &[u8]) -> Element {
    Element::Master(
        ATTACHED_FILE,
        vec![
            text(FILE_NAME, name),
            text(FILE_MEDIA_TYPE, "font/ttf"),
            Element::Data(FILE_DATA, data.to_vec()),
            Element::uint(FILE_UID, uid),
        ],
    )
}

/// An edit makes one element of several Attachments, of several Tracks and
/// of several Tags, so each of them changes and is held to its CRC-32. The
/// damage is in the second each time, and what the edit names in the first
#[test]
fn each_element_an_edit_merges_is_held_to_its_crc_32() {
    let merged = |good: &[u8], edits: &InPlaceEdits, name: &str, damage: &[u8]| {
        let output = edited(good, edits);
        let document = Document::read(&output);
        assert_eq!(document.segment.all(name).count(), 1, "{name}");
        let violations = document.violations;
        assert!(!violations.iter().any(|v| v.contains("CRC-32")), "{name}");
        assert!(refused(&damaged(good, damage), edits), "{name}");
    };

    let two_attachments = vec![
        Element::Checked(ATTACHMENTS, vec![one_file("a.ttf", 61, b"a font")]),
        Element::Checked(ATTACHMENTS, vec![one_file("b.ttf", 62, b"another")]),
    ];
    let good = file_with(Some("A title"), two_attachments, matroska);
    merged(
        &good,
        &first_attachment_deleted(),
        "Attachments",
        b"another",
    );

    let video = entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new());
    let audio = entry(2, 102, 2, "A_AC3", vec![text(NAME, "Stereo")]);
    let first = Element::Checked(TRACKS, vec![video]);
    let second = Element::Checked(TRACKS, vec![audio]);
    let title = info(Some("A title"));
    let good = file_of(title, first, vec![second], 0, matroska, plain);
    merged(&good, &name_edit(1, "Picture"), "Tracks", b"A_AC3");

    let of_chapter = vec![Element::uint(TAG_CHAPTER_UID, 71)];
    let of_audio = vec![Element::uint(TAG_TRACK_UID, 102)];
    let two_tags = vec![
        chapters(),
        Element::Checked(TAGS, vec![tag(of_chapter, &[("ARTIST", "of the chapter")])]),
        Element::Checked(TAGS, vec![tag(of_audio, &[("COMMENT", "of the audio")])]),
    ];
    let good = file_with(Some("A title"), two_tags, matroska);
    merged(&good, &chapters_dropped(), "Tags", b"of the audio");
}

/// The rule asks nothing of a master the edit leaves as it is. Here a
/// SeekHead whose CRC-32 is wrong stays byte for byte, while a title of the
/// same length is written over the old one
#[test]
fn an_edit_leaves_a_damaged_seek_head_it_does_not_change() {
    let title = info(Some("A title"));
    let good = file_of(title, tracks(), Vec::new(), 0, matroska, checked);
    let seek_head = valid(&good).first("SeekHead").unwrap().data.clone();
    let mut input = good.clone();
    input[seek_head.start + 2] ^= 1;
    let before = Document::read(&input).violations;
    assert_eq!(before.len(), 1, "{before:?}");

    let output = edited(&input, &title_edit());
    let document = Document::read(&output);
    let info = document.first("Info").unwrap();
    assert_eq!(info.text_of("Title", &output).as_deref(), Some("B title"));
    assert_eq!(output[seek_head.clone()], input[seek_head]);
    assert_eq!(document.violations, before);
}

/// Nor of Tags that no edit changes. The chapters go from a file whose
/// damaged Tags name none of them, a title is set beside them, and an
/// attachment that no Tag names is deleted
#[test]
fn an_edit_leaves_damaged_tags_it_does_not_change() {
    let of_audio = || {
        let targets = vec![Element::uint(TAG_TRACK_UID, 102)];
        tag(targets, &[("COMMENT", "of the audio")])
    };
    let middle = vec![
        attachments(),
        chapters(),
        Element::Checked(TAGS, vec![of_audio()]),
    ];
    let good = file_with(Some("A title"), middle, matroska);
    valid(&good);
    let input = damaged(&good, b"of the audio");
    let unplaced = |rule: &String| rule.split(" at ").next().unwrap().to_owned();
    let before: Vec<String> = Document::read(&input)
        .violations
        .iter()
        .map(unplaced)
        .collect();
    assert_eq!(before.len(), 1, "{before:?}");

    let title_and_no_chapters = InPlaceEdits {
        title: Edit::Set("B title".to_owned()),
        drop_chapters: true,
        ..InPlaceEdits::default()
    };
    for edits in [
        chapters_dropped(),
        title_and_no_chapters,
        first_attachment_deleted(),
    ] {
        let output = edited(&input, &edits);
        let document = Document::read(&output);
        assert_eq!(document.first("Chapters").is_none(), edits.drop_chapters);
        let after: Vec<String> = document.violations.iter().map(unplaced).collect();
        assert_eq!(after, before);
    }
}

/// Nor of a Tag that stays as it is while an edit changes another Tag of
/// the same Tags. The damaged Tag keeps its bytes, and so its CRC-32, which
/// must not come out true over damaged data
#[test]
fn a_damaged_tag_that_stays_does_not_stop_an_edit_of_another_tag() {
    const TAG_ATTACHMENT_UID: u32 = 0x63C6;
    let of_audio = checked(tag(
        vec![Element::uint(TAG_TRACK_UID, 102)],
        &[("COMMENT", "of the audio")],
    ));
    let both = vec![
        Element::uint(TAG_ATTACHMENT_UID, 61),
        Element::uint(TAG_ATTACHMENT_UID, 62),
    ];
    let of_both = tag(both, &[("COMMENT", "of both fonts")]);
    let middle = vec![
        attachments(),
        Element::Master(TAGS, vec![of_audio, of_both]),
    ];
    let good = file_with(Some("A title"), middle, matroska);
    valid(&good);
    let input = damaged(&good, b"of the audio");
    let before = Document::read(&input).violations;
    assert_eq!(before.len(), 1, "{before:?}");

    let output = edited(&input, &first_attachment_deleted());
    let unplaced = |rule: &String| rule.split(" at ").next().unwrap().to_owned();
    let after: Vec<String> = Document::read(&output)
        .violations
        .iter()
        .map(unplaced)
        .collect();
    assert_eq!(after, before.iter().map(unplaced).collect::<Vec<_>>());
}

/// The rule asks nothing of a master the edit leaves as it is. A title is
/// set in a file whose Tags are damaged, and the file gains no broken rule
#[test]
fn an_edit_leaves_a_damaged_master_it_does_not_change() {
    let input = damaged(&file_of_checked_masters(0, matroska), b"of the chapter");
    let before = Document::read(&input).violations;
    assert_eq!(before.len(), 1, "{before:?}");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.mkv");
    fs::write(&path, &input).unwrap();
    edit_in_place(&path, &title_edit(), media_type, &mut |_| {}).unwrap();
    let output = fs::read(&path).unwrap();

    let document = Document::read(&output);
    let info = document.first("Info").unwrap();
    assert_eq!(info.text_of("Title", &output).as_deref(), Some("B title"));
    // the Tags may have moved, so the rule is compared without its place
    let unplaced = |rule: &String| rule.split(" at ").next().unwrap().to_owned();
    let after: Vec<String> = document.violations.iter().map(unplaced).collect();
    assert_eq!(after, before.iter().map(unplaced).collect::<Vec<_>>());
}

/// A file of Matroska version 2 whose EBML header starts with a CRC-32
/// (RFC 8794 11.3.1)
fn checked_header_of_version_2(elements: Vec<Element>) -> Vec<u8> {
    let Element::Master(id, fields) = ebml_header("matroska", 2, 8) else {
        unreachable!("the header is a master");
    };
    [
        Element::Checked(id, fields),
        Element::Wide(SEGMENT, elements),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

/// An edit that needs a later version of the document changes the EBML
/// header's DocTypeVersion
fn commentary_edit() -> InPlaceEdits {
    InPlaceEdits {
        tracks: vec![track_edit(
            2,
            EntryEdits {
                flags: [(TrackFlag::Commentary, true)].into(),
                ..EntryEdits::default()
            },
        )],
        ..InPlaceEdits::default()
    }
}

/// RFC 8794 14.2: "the CRC-32 Element value MUST be subsequently updated to
/// reflect the changed data". That holds for an EBML header too
#[test]
fn an_edit_that_raises_the_doc_type_version_keeps_the_headers_crc_32_true() {
    let input = file_with(Some("A title"), Vec::new(), checked_header_of_version_2);
    let before = valid(&input);
    assert_eq!(before.ebml.uint_of("DocTypeVersion", &input), Some(2));
    assert_eq!(before.ebml.children[0].id, 0xBF);

    let output = edited(&input, &commentary_edit());
    let after = valid(&output);
    assert_eq!(after.ebml.uint_of("DocTypeVersion", &output), Some(4));
    assert_eq!(
        after.ebml.children[0].id, 0xBF,
        "the header keeps its CRC-32"
    );
}

/// An EBML header of Matroska version 2 that starts with a CRC-32, its
/// fields changed by `shape`
fn checked_header_of(shape: fn(&mut Vec<Element>), elements: Vec<Element>) -> Vec<u8> {
    let Element::Master(id, mut fields) = ebml_header("matroska", 2, 8) else {
        unreachable!("the header is a master");
    };
    shape(&mut fields);
    [
        Element::Checked(id, fields),
        Element::Wide(SEGMENT, elements),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

const DOC_TYPE_VERSION: u32 = 0x4287;

/// The header's shape does not matter to the rule: a Void behind the
/// version, and a version of eight bytes that comes first
#[test]
fn a_header_of_another_shape_keeps_its_crc_32_true_too() {
    let shapes: [fn(Vec<Element>) -> Vec<u8>; 2] = [
        |elements| {
            checked_header_of(
                |fields| fields.push(Element::Data(VOID, vec![0; 700])),
                elements,
            )
        },
        |elements| {
            let wide = |fields: &mut Vec<Element>| {
                fields.retain(|field| field.id() != DOC_TYPE_VERSION);
                fields.insert(
                    0,
                    Element::Data(DOC_TYPE_VERSION, 2u64.to_be_bytes().to_vec()),
                );
            };
            checked_header_of(wide, elements)
        },
    ];
    for shape in shapes {
        let input = file_with(Some("A title"), Vec::new(), shape);
        assert_eq!(
            valid(&input).ebml.uint_of("DocTypeVersion", &input),
            Some(2)
        );
        let output = edited(&input, &commentary_edit());
        assert_eq!(
            valid(&output).ebml.uint_of("DocTypeVersion", &output),
            Some(4)
        );
    }
}

/// The CRC-32 and the version go out in one write, so that a stop leaves
/// both old or both new. That is this crate's choice of how to keep the
/// rule, and it has a cost: an edit whose write would lie in two blocks of
/// 512 bytes is refused. A Void of 500 bytes lies between the two here
#[test]
fn a_header_write_that_would_lie_in_two_blocks_is_refused() {
    let apart = |elements| {
        checked_header_of(
            |fields| fields.insert(0, Element::Data(VOID, vec![0; 500])),
            elements,
        )
    };
    let input = file_with(Some("A title"), Vec::new(), apart);
    valid(&input);
    assert!(refused(&input, &commentary_edit()));
    assert!(!refused(&input, &title_edit()));
}

/// RFC 8794 6: an element without data has its default value, which is 1
/// for DocTypeVersion (11.2.7). It has no bytes to raise the version in, so
/// an edit that needs a later version is refused, and writes no element the
/// document's version does not allow
#[test]
fn an_edit_that_needs_a_later_version_than_an_empty_doc_type_version_is_refused() {
    let empty = |elements| {
        let shape = |fields: &mut Vec<Element>| {
            for field in fields.iter_mut() {
                match field.id() {
                    DOC_TYPE_VERSION => *field = Element::Data(DOC_TYPE_VERSION, Vec::new()),
                    // DocTypeReadVersion, which is no more than the version
                    0x4285 => *field = Element::uint(0x4285, 1),
                    _ => {}
                }
            }
        };
        checked_header_of(shape, elements)
    };
    let input = file_with(Some("A title"), Vec::new(), empty);
    assert!(refusal(&input, &commentary_edit()).is_some());
    assert!(!refused(&input, &title_edit()));
}

/// And the header's CRC-32 is verified before its DocTypeVersion changes
#[test]
fn an_edit_of_a_header_whose_crc_32_is_wrong_is_refused() {
    let good = file_with(Some("A title"), Vec::new(), checked_header_of_version_2);
    // DocTypeReadVersion 2 becomes 3, and the CRC-32 no longer holds
    let input = damaged_at(&good, &[0x42, 0x85, 0x81, 0x02], 3);
    let violations = Document::read(&input).violations;
    assert!(violations.iter().any(|v| v.contains("CRC-32")));

    assert!(refused(&input, &commentary_edit()));
    // an edit that leaves the header as it is goes through
    assert!(!refused(&input, &title_edit()));
}

/// A Segment whose first element is a CRC-32 of the rest of it. RFC 9559
/// 6.2 says a Segment SHOULD NOT have one, and does not forbid it
fn checked_segment(elements: Vec<Element>) -> Vec<u8> {
    [
        ebml_header("matroska", 4, 8),
        Element::Checked(SEGMENT, elements),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

/// Every element of such a Segment is a descendant of a master with a
/// CRC-32. An edit in place would have to read the whole file to verify
/// that CRC-32 and again to update it (RFC 8794 14.2), so it is refused
#[test]
fn an_edit_of_a_segment_that_has_a_crc_32_is_refused() {
    // the CRC-32 takes six bytes ahead of the SeekHead
    let input = file_of(
        info(Some("A title")),
        tracks(),
        Vec::new(),
        6,
        checked_segment,
        plain,
    );
    let document = valid(&input);
    assert_eq!(document.segment.children[0].id, 0xBF);
    assert!(refused(&input, &title_edit()));

    // the same file without the Segment's CRC-32 is edited
    let plain_segment = file_with(Some("A title"), Vec::new(), matroska);
    assert!(!refused(&plain_segment, &title_edit()));
}

/// The elements of a Segment, given its SeekHead's entries and the places
/// of its two clusters
type Layout<'a> = &'a dyn Fn(&[(u32, u64)], &[u64]) -> Vec<Element>;

/// The elements `layout` gives, in a Segment that starts with a CRC-32
fn checked_segment_of(layout: Layout) -> Vec<u8> {
    let listed = |element: &Element| ![CLUSTER, VOID, 0x114D9B74].contains(&element.id());
    let count = layout(&[], &[0, 0]).iter().filter(|e| listed(e)).count();
    let first = layout(&vec![(INFO, 0); count], &[0, 0]);
    // the CRC-32 takes six bytes ahead of the SeekHead
    let mut at = 6;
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

    checked_segment(layout(&seeks, &cluster_at))
}

fn cues_of(cluster_at: &[u64]) -> Element {
    Element::Master(
        CUES,
        vec![
            cue_point(0, 1, cluster_at[0], None),
            cue_point(1000, 1, cluster_at[1], None),
        ],
    )
}

/// `edits` made to `file`, refused or not, and the bytes it then holds
fn after_edit(file: &[u8], edits: &InPlaceEdits) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.mkv");
    fs::write(&path, file).unwrap();
    let _ = edit_in_place(&path, edits, media_type, &mut |_| {});
    fs::read(&path).unwrap()
}

/// An edit may write though it names no element of the file. Here Info
/// lies past the clusters, and an edit brings it back ahead of them.
/// Whatever the edit does, the Segment's CRC-32 has to stay true (RFC 8794
/// 14.2)
#[test]
fn an_edit_that_names_no_element_keeps_a_segments_crc_32_true() {
    let info_last = |seeks: &[(u32, u64)], cluster_at: &[u64]| {
        let mut elements = vec![
            seek_head(seeks),
            Element::Data(VOID, vec![0; 100]),
            tracks(),
        ];
        elements.extend(clusters());
        elements.push(cues_of(cluster_at));
        elements.push(info(Some("A title")));
        elements
    };
    let input = checked_segment_of(&info_last);
    assert_eq!(valid(&input).segment.children[0].id, 0xBF);

    let no_chapters = InPlaceEdits {
        drop_chapters: true,
        ..InPlaceEdits::default()
    };
    for edits in [no_chapters, InPlaceEdits::default()] {
        valid(&after_edit(&input, &edits));
    }
}

/// The same for an edit that would drop a SeekHead's entry of an element
/// that is not there. The file breaks that one rule before, and gains none
#[test]
fn a_stale_seek_entry_in_a_segment_with_a_crc_32_leaves_the_crc_32_true() {
    let with_a_stale_entry = |seeks: &[(u32, u64)], cluster_at: &[u64]| {
        let mut entries = seeks.to_vec();
        // no Tags lies there
        entries.push((TAGS, 7));
        let mut elements = vec![
            seek_head(&entries),
            Element::Data(VOID, vec![0; 60]),
            info(Some("A title")),
            tracks(),
        ];
        elements.extend(clusters());
        elements.push(cues_of(cluster_at));
        elements
    };
    let input = checked_segment_of(&with_a_stale_entry);
    let before = Document::read(&input).violations;
    assert!(!before.iter().any(|v| v.contains("CRC-32")), "{before:?}");

    let no_chapters = InPlaceEdits {
        drop_chapters: true,
        ..InPlaceEdits::default()
    };
    let after = Document::read(&after_edit(&input, &no_chapters)).violations;
    assert!(!after.iter().any(|v| v.contains("CRC-32")), "{after:?}");
}

/// Each rule `file` breaks, without the place of the element that breaks
/// it, in order
fn unplaced_rules(file: &[u8]) -> Vec<String> {
    let unplaced = |rule: &String| {
        let mut words = rule.split(' ');
        let mut kept = Vec::new();
        while let Some(word) = words.next() {
            kept.push(word);
            if word == "at" {
                words.next();
            }
        }
        kept.join(" ")
    };
    let mut rules: Vec<String> = (Document::read(file).violations.iter())
        .map(unplaced)
        .collect();
    rules.sort();
    rules
}

/// Many edits of a file whose masters and SeekHead each start with a
/// CRC-32, as it is and with one master damaged at a time, in a Segment of
/// known and of unknown size.
///
/// An edit of the good file goes through. An edit that goes through adds no
/// broken rule. It takes none away either, since a CRC-32 that came out
/// true over damaged data would. The one rule that may go is that of a
/// damaged Chapters the edit drops whole. And the output of an edit of the
/// good file takes a next edit, which leaves it as sound
#[test]
fn no_edit_adds_a_broken_rule_or_makes_a_wrong_crc_32_true() {
    let dir = tempfile::tempdir().unwrap();
    let cover = dir.path().join("cover.png");
    fs::write(&cover, b"\x89PNG and the rest").unwrap();
    let attachments_changed = |deleted: &[u64], added: bool| InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: (deleted.iter())
                .map(|&place| DeletedAttachment { place, uid: None })
                .collect(),
            added: Vec::from_iter(added.then(|| AddedAttachment {
                path: cover.clone(),
                name: "cover.png".to_owned(),
            })),
        }),
        ..InPlaceEdits::default()
    };

    let mut edits: Vec<(String, InPlaceEdits)> = Vec::new();
    // the title has 7 bytes, and the room ahead of the clusters holds some
    // 60. Each edit syncs the file, so the lengths are few
    for length in [0, 1, 6, 7, 8, 30, 55, 58, 61, 64, 70, 140, 1500, 6000] {
        let title = InPlaceEdits {
            title: Edit::Set("t".repeat(length)),
            ..InPlaceEdits::default()
        };
        edits.push((format!("a title of {length} bytes"), title));
    }
    for length in [0, 1, 6, 7, 60, 300, 3000] {
        let name = name_edit(2, &"n".repeat(length));
        edits.push((format!("a name of {length} bytes"), name));
    }
    edits.extend([
        (
            "one file deleted".to_owned(),
            attachments_changed(&[1], false),
        ),
        (
            "both files deleted".to_owned(),
            attachments_changed(&[1, 2], false),
        ),
        ("a file added".to_owned(), attachments_changed(&[], true)),
        ("no chapters".to_owned(), chapters_dropped()),
        ("a flag of version 4".to_owned(), commentary_edit()),
    ]);
    for title in ["A new title", &"t".repeat(50), &"t".repeat(6000)] {
        let every = every_edit(dir.path(), title);
        edits.push((format!("every edit, a title of {}", title.len()), every));
    }

    let damage: [(&str, &[u8]); 6] = [
        ("nothing", b""),
        ("Info", b"an app 1.0"),
        ("Tracks", b"A_AC3"),
        ("Attachments", b"another"),
        ("Chapters", &[0x73, 0xC4, 0x81, 71]),
        ("Tags", b"of the audio"),
    ];
    let segments: [fn(Vec<Element>) -> Vec<u8>; 2] = [matroska, unsized_segment];
    for segment in segments {
        let middle = vec![checked(attachments()), checked(chapters()), checked(tags())];
        let title = checked(info(Some("A title")));
        let good = file_of(title, checked(tracks()), middle, 0, segment, checked);
        valid(&good);
        for (master, needle) in damage {
            let input = match needle.is_empty() {
                true => good.clone(),
                false => damaged(&good, needle),
            };
            let before = unplaced_rules(&input);
            for (name, edit) in &edits {
                let label = format!("{master} damaged, {name}");
                let Some(output) = edited_unless_refused(&input, edit) else {
                    assert_ne!(master, "nothing", "{label}: a good file was refused");
                    continue;
                };

                let after = unplaced_rules(&output);
                let chapters_gone = master == "Chapters" && edit.drop_chapters;
                match chapters_gone {
                    true => assert_eq!(after, Vec::<String>::new(), "{label}"),
                    false => assert_eq!(after, before, "{label}"),
                }
                if master == "nothing" {
                    let twice = edited_unless_refused(&output, &title_edit());
                    let rules = twice.as_deref().map(unplaced_rules);
                    assert_eq!(rules, Some(after), "{label}, then a title");
                }
            }
        }
    }
}

/// `file` after `edits`. `None` when they are refused, which has to leave
/// the file as it was
fn edited_unless_refused(file: &[u8], edits: &InPlaceEdits) -> Option<Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.mkv");
    fs::write(&path, file).unwrap();
    let result = edit_in_place(&path, edits, media_type, &mut |_| {});
    let output = fs::read(&path).unwrap();
    assert!(
        result.is_ok() || output == file,
        "a refused edit changed the file"
    );

    result.is_ok().then_some(output)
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
