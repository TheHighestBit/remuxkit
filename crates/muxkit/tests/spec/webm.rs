//! A WebM file, held to the WebM Container Guidelines as they stood on
//! 2026-05-07 (webmproject.org/docs/container). "Muxers should treat all
//! guidelines marked SHOULD in this section as MUST", its "Muxer
//! Guidelines" start, so each SHOULD cited here is held as a rule. The file
//! is a Matroska file too, and the oracle holds it to RFC 9559 first.
//! Where a rule is mkvmerge's and not the guidelines', the test says so.
//! The quotes are the page's own words

use std::io::Cursor;
use std::num::NonZeroU64;
use std::time::{Duration, UNIX_EPOCH};

use muxkit::testing::{Element, simple_tag, tag, track_entry};
use muxkit::{
    Additions, Attachment, AttachmentData, Chapters, DocType, Head, MatroskaFile, Muxer,
    MuxerOptions, Packet, Tags, TimestampScale, TrackEntry, TrackNumber,
};

use super::oracle::{Document, Node};

const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const PIXEL_CROP_BOTTOM: u32 = 0x54AA;
const PIXEL_CROP_TOP: u32 = 0x54BB;
const DISPLAY_WIDTH: u32 = 0x54B0;
const DISPLAY_HEIGHT: u32 = 0x54BA;
const DISPLAY_UNIT: u32 = 0x54B2;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const BLOCK_ADDITION_MAPPING: u32 = 0x41E4;
const BLOCK_ADD_ID_VALUE: u32 = 0x41F0;
const BLOCK_ADD_ID_TYPE: u32 = 0x41E7;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const CONTENT_ENCODING: u32 = 0x6240;
const CONTENT_ENCODING_SCOPE: u32 = 0x5032;
const CONTENT_COMPRESSION: u32 = 0x5034;
const CONTENT_COMP_ALGO: u32 = 0x4254;
const CONTENT_ENCRYPTION: u32 = 0x5035;
const CONTENT_ENCODING_TYPE: u32 = 0x5033;
const SEGMENT_UUID: u32 = 0x73A4;
const CRC_32: u32 = 0xBF;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_UID: u32 = 0x73C5;
const LANGUAGE_BCP47: u32 = 0x22B59D;
const CODEC_NAME: u32 = 0x258688;
const FLAG_INTERLACED: u32 = 0x9A;
const CHANNELS: u32 = 0x9F;
const MIN_CACHE: u32 = 0x6DE7;
const MAX_CACHE: u32 = 0x6DF8;
const DEFAULT_DECODED_FIELD_DURATION: u32 = 0x234E7A;
const TRACK_OFFSET: u32 = 0x537F;
const ATTACHMENT_LINK: u32 = 0x7446;
const CODEC_SETTINGS: u32 = 0x3A9697;
const CODEC_DECODE_ALL: u32 = 0xAA;
const TRACK_OVERLAY: u32 = 0x6FAB;
const COLOUR_SPACE: u32 = 0x2EB524;
const GAMMA_VALUE: u32 = 0x2FB523;
const FRAME_RATE: u32 = 0x2383E3;
const CHANNEL_POSITIONS: u32 = 0x7D7B;
const REFERENCE_PRIORITY: u32 = 0xFA;
const SLICES: u32 = 0x8E;

const EDITION_ENTRY: u32 = 0x45B9;
const EDITION_UID: u32 = 0x45BC;
const EDITION_FLAG_HIDDEN: u32 = 0x45BD;
const EDITION_FLAG_DEFAULT: u32 = 0x45DB;
const EDITION_FLAG_ORDERED: u32 = 0x45DD;
const CHAPTER_ATOM: u32 = 0xB6;
const CHAPTER_UID: u32 = 0x73C4;
const CHAPTER_STRING_UID: u32 = 0x5654;
const CHAPTER_TIME_START: u32 = 0x91;
const CHAPTER_TIME_END: u32 = 0x92;
const CHAPTER_FLAG_HIDDEN: u32 = 0x98;
const CHAPTER_FLAG_ENABLED: u32 = 0x4598;
const CHAPTER_SEGMENT_UUID: u32 = 0x6E67;
const CHAPTER_SEGMENT_EDITION_UID: u32 = 0x6EBC;
const CHAPTER_PHYSICAL_EQUIV: u32 = 0x63C3;
const CHAPTER_TRACK: u32 = 0x8F;
const CHAPTER_TRACK_UID: u32 = 0x89;
const CHAPTER_DISPLAY: u32 = 0x80;
const CHAP_STRING: u32 = 0x85;
const CHAP_LANGUAGE: u32 = 0x437C;
const CHAP_LANGUAGE_BCP47: u32 = 0x437D;
const CHAP_COUNTRY: u32 = 0x437E;
const CHAP_PROCESS: u32 = 0x6944;
const CHAP_PROCESS_CODEC_ID: u32 = 0x6955;

const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63C0;
const TARGET_TYPE_VALUE: u32 = 0x68CA;
const TARGET_TYPE: u32 = 0x63CA;
const TAG_TRACK_UID: u32 = 0x63C5;
const TAG_EDITION_UID: u32 = 0x63C9;
const TAG_CHAPTER_UID: u32 = 0x63C4;
const TAG_ATTACHMENT_UID: u32 = 0x63C6;
const SIMPLE_TAG: u32 = 0x67C8;
const TAG_NAME: u32 = 0x45A3;
const TAG_STRING: u32 = 0x4487;
const TAG_LANGUAGE: u32 = 0x447A;
const TAG_LANGUAGE_BCP47: u32 = 0x447B;
const TAG_DEFAULT: u32 = 0x4484;
const TAG_BINARY: u32 = 0x4485;

/// Elements the guidelines' table lists as unsupported, or as deprecated,
/// that a Matroska file may hold: each is given to the head or to a packet
/// of `a_webm_file_has_none_of_the_elements_webm_lists_as_unsupported`
const UNSUPPORTED: [(u32, &str); 31] = [
    (SEGMENT_UUID, "SegmentUID"),
    (CRC_32, "CRC-32"),
    (MIN_CACHE, "MinCache"),
    (MAX_CACHE, "MaxCache"),
    (
        DEFAULT_DECODED_FIELD_DURATION,
        "DefaultDecodedFieldDuration",
    ),
    (TRACK_OFFSET, "TrackOffset"),
    (ATTACHMENT_LINK, "AttachmentLink"),
    (CODEC_SETTINGS, "CodecSettings"),
    (CODEC_DECODE_ALL, "CodecDecodeAll"),
    (TRACK_OVERLAY, "TrackOverlay"),
    (COLOUR_SPACE, "ColourSpace"),
    (GAMMA_VALUE, "GammaValue"),
    (FRAME_RATE, "FrameRate"),
    (CHANNEL_POSITIONS, "ChannelPositions"),
    (REFERENCE_PRIORITY, "ReferencePriority"),
    (SLICES, "Slices"),
    (EDITION_UID, "EditionUID"),
    (EDITION_FLAG_HIDDEN, "EditionFlagHidden"),
    (EDITION_FLAG_DEFAULT, "EditionFlagDefault"),
    (EDITION_FLAG_ORDERED, "EditionFlagOrdered"),
    (CHAPTER_FLAG_HIDDEN, "ChapterFlagHidden"),
    (CHAPTER_FLAG_ENABLED, "ChapterFlagEnabled"),
    (CHAPTER_SEGMENT_UUID, "ChapterSegmentUID"),
    (CHAPTER_SEGMENT_EDITION_UID, "ChapterSegmentEditionUID"),
    (CHAPTER_PHYSICAL_EQUIV, "ChapterPhysicalEquiv"),
    (CHAPTER_TRACK, "ChapterTrack"),
    (CHAPTER_TRACK_UID, "ChapterTrackNumber"),
    (CHAP_PROCESS, "ChapProcess"),
    (TAG_EDITION_UID, "TagEditionUID"),
    (TAG_CHAPTER_UID, "TagChapterUID"),
    (TAG_ATTACHMENT_UID, "TagAttachmentUID"),
];

const MILLIS: fn(u64) -> Duration = Duration::from_millis;

/// Options of a WebM file that give the same bytes on every run
fn options() -> MuxerOptions {
    let mut options = MuxerOptions::new("an app 1.0");
    options.doc_type = DocType::WebM;
    options.date = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    options
}

fn entry_of(track_type: u64, codec: &str, uid: u64, rest: Vec<Element>) -> TrackEntry {
    let mut fields = vec![
        Element::uint(TRACK_TYPE, track_type),
        Element::Data(CODEC_ID, codec.as_bytes().to_vec()),
    ];
    fields.extend(rest);

    TrackEntry::from_source(&track_entry(99, uid, fields).data()).unwrap()
}

/// A video track of `codec` with a picture of 64 by 64, then `display`
fn video_of(codec: &str, uid: u64, display: Vec<Element>) -> TrackEntry {
    let mut size = vec![
        Element::uint(PIXEL_WIDTH, 64),
        Element::uint(PIXEL_HEIGHT, 64),
    ];
    size.extend(display);

    entry_of(1, codec, uid, vec![Element::Master(VIDEO, size)])
}

fn vp9(uid: u64) -> TrackEntry {
    video_of("V_VP9", uid, Vec::new())
}

/// An Opus track at 48 kHz
fn opus(uid: u64) -> TrackEntry {
    let rate = Element::Data(SAMPLING_FREQUENCY, 48000f64.to_be_bytes().to_vec());

    entry_of(2, "A_OPUS", uid, vec![Element::Master(AUDIO, vec![rate])])
}

fn key(millis: u64, frame: &[u8]) -> Packet<'_> {
    let mut packet = Packet::new(MILLIS(millis), frame);
    packet.keyframe = true;
    packet
}

/// A head of a VP9 and an Opus track, with their numbers
fn film() -> (Head, [TrackNumber; 2]) {
    let mut head = Head::new(options());
    let tracks = [vp9(11), opus(12)].map(|entry| head.add_track(entry).unwrap());

    (head, tracks)
}

fn muxed(head: Head, packets: &[(TrackNumber, Packet)]) -> Vec<u8> {
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    for (track, packet) in packets {
        muxer.write(*track, packet).unwrap();
    }

    muxer.finish().unwrap().output.into_inner()
}

/// `file` breaks no rule of the RFCs, and every position a seek depends on
/// names what it says
fn valid(file: &[u8]) -> Document<'_> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.webm");
    std::fs::write(&path, file).unwrap();
    let checked = muxkit::check(&path);
    assert!(checked.is_ok(), "{checked:?}");

    let document = Document::read(file);
    assert!(
        document.violations.is_empty(),
        "the file breaks the RFCs:\n{}",
        document.violations.join("\n")
    );

    document
}

/// Every element of the Segment of `document` that has `id`
fn elements_of<'d>(document: &'d Document, id: u32) -> Vec<&'d Node> {
    let all = document.segment.walk();

    all.into_iter().filter(|node| node.id == id).collect()
}

/// The TagString of every SimpleTag of `document`, by its TagName
fn simple_tags(document: &Document, file: &[u8]) -> Vec<(String, String)> {
    let named = |tag: &&Node| {
        let text = |id: u32| {
            let field = tag.children.iter().find(|child| child.id == id);
            field.map(|field| field.text(file)).unwrap_or_default()
        };
        (text(TAG_NAME), text(TAG_STRING))
    };

    elements_of(document, SIMPLE_TAG)
        .iter()
        .map(named)
        .collect()
}

/// "The DocType SHOULD be 'webm'", and the DocTypeReadVersion follows
/// Matroska's: a reader of version 2 reads a file of SimpleBlocks. The file
/// holds each packet it was given, and the crate's reader tells it for a
/// WebM file
#[test]
fn a_webm_file_says_what_it_is_and_holds_what_it_was_given() {
    let (head, [video, audio]) = film();
    let packets = [
        (video, key(0, b"v0")),
        (audio, key(0, b"a0")),
        (audio, key(20, b"a20")),
        (video, Packet::new(MILLIS(40), b"v40")),
        (audio, key(40, b"a40")),
    ];
    let file = muxed(head, &packets);
    let document = valid(&file);

    assert_eq!(document.ebml.text_of("DocType", &file).unwrap(), "webm");
    assert_eq!(document.ebml.uint_of("DocTypeReadVersion", &file), Some(2));
    let read: Vec<(u64, i64, Vec<u8>)> = (document.blocks().iter())
        .map(|block| (block.track, block.time, block.payload.clone()))
        .collect();
    let given: Vec<(u64, i64, Vec<u8>)> = (packets.iter())
        .map(|(track, packet)| {
            let frame = packet.frames.only().unwrap().to_vec();
            (track.get(), packet.time.as_millis() as i64, frame)
        })
        .collect();
    assert_eq!(read, given);

    let reader = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    assert_eq!(reader.doc_type(), DocType::WebM);
}

/// "The TimecodeScale element SHOULD be set to a default of 1.000.000
/// nanoseconds". A Matroska file of audio alone gets a finer one by its
/// tracks, and the same head as a WebM file does not. A time between two
/// milliseconds is written on the nearer one
#[test]
fn a_webm_files_ticks_are_milliseconds() {
    let scale_of = |options: MuxerOptions| {
        let mut head = Head::new(options);
        let audio = head.add_track(opus(12)).unwrap();
        let fine = Packet::new(Duration::from_micros(20_400), b"a");
        let file = muxed(head, &[(audio, key(0, b"a")), (audio, fine)]);
        let document = valid(&file);
        let info = document.first("Info").unwrap();
        let times: Vec<i64> = document.blocks().iter().map(|block| block.time).collect();

        (info.uint_of("TimestampScale", &file).unwrap(), times)
    };

    assert_eq!(scale_of(options()), (1_000_000, vec![0, 20]));
    let mut matroska = options();
    matroska.doc_type = DocType::Matroska;
    assert_ne!(scale_of(matroska).0, 1_000_000);

    // a caller that asks for a millisecond gets it, and one that asks for
    // another scale gets no file
    let asked = |nanos: u64| {
        let mut options = options();
        options.timestamp_scale = TimestampScale::Nanos(NonZeroU64::new(nanos).unwrap());
        let mut head = Head::new(options);
        head.add_track(opus(12)).unwrap();
        Muxer::start(Cursor::new(Vec::new()), head).map(|_| ())
    };
    assert!(asked(1_000_000).is_ok());
    let refused = asked(100_000).unwrap_err().to_string();
    assert!(refused.contains("TimestampScale of 1 ms"), "{refused}");
}

/// "All absolute (block + cluster) timecodes MUST be monotonically
/// increasing". A packet that lies before the one written ahead of it, of
/// any track, is refused, and the file goes on without it. Two packets on
/// one millisecond are in order whichever comes first
#[test]
fn a_webm_files_blocks_never_go_back() {
    let (head, [video, audio]) = film();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(video, &key(0, b"v0")).unwrap();
    muxer
        .write(video, &Packet::new(MILLIS(40), b"v40"))
        .unwrap();

    // the refusal names the track by its number in the output
    let refused = muxer.write(audio, &key(20, b"a20")).unwrap_err();
    assert!(
        matches!(&refused, muxkit::Error::Track { number, .. } if *number == audio.get()),
        "{refused:?}"
    );
    let refused = refused.to_string();
    assert!(refused.contains("which WebM does not allow"), "{refused}");

    // 40.4 ms and 40.3 ms are both written at 40
    let after = |micros: u64, frame: &'static [u8]| {
        let mut packet = Packet::new(Duration::from_micros(micros), frame);
        packet.keyframe = true;
        packet
    };
    muxer.write(audio, &after(40_400, b"a40.4")).unwrap();
    muxer.write(audio, &after(40_300, b"a40.3")).unwrap();
    muxer.write(video, &key(2000, b"v2000")).unwrap();
    assert!(muxer.write(audio, &key(1999, b"a1999")).is_err());
    let file = muxer.finish().unwrap().output.into_inner();

    let document = valid(&file);
    let times: Vec<i64> = document.blocks().iter().map(|block| block.time).collect();
    assert_eq!(times, [0, 40, 40, 40, 2000]);
    let clusters: Vec<u64> = (document.segment.all("Cluster"))
        .map(|cluster| cluster.uint_of("Timestamp", &file).unwrap())
        .collect();
    assert!(clusters.is_sorted(), "{clusters:?}");

    // a Matroska file takes the same packets in the same order
    let mut options = options();
    options.doc_type = DocType::Matroska;
    let mut head = Head::new(options);
    let [video, audio] = [vp9(11), opus(12)].map(|entry| head.add_track(entry).unwrap());
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    muxer.write(video, &key(40, b"v40")).unwrap();
    assert!(muxer.write(audio, &key(20, b"a20")).is_ok());
}

/// "Video codec SHOULD be VP8 or VP9" and "Audio codec SHOULD be Vorbis or
/// Opus", under the CodecIDs the guidelines give. AV1 is taken with them,
/// as mkvmerge takes it. A track of any other codec is refused by name,
/// when it is added and when its entry comes late. A CodecID is a string,
/// which may end in zeros (RFC 8794, 7.4)
#[test]
fn a_webm_file_holds_the_codecs_webm_has_and_no_other() {
    for codec in ["V_VP8", "V_VP9", "V_AV1", "A_VORBIS", "A_OPUS", "V_VP9\0"] {
        let kind = if codec.starts_with('V') { 1 } else { 2 };
        let mut head = Head::new(options());
        let added = head.add_track(entry_of(kind, codec, 11, Vec::new()));
        assert!(added.is_ok(), "{codec}: {added:?}");
    }

    let others = [
        (1, "V_MPEGH/ISO/HEVC"),
        (1, "V_MPEG4/ISO/AVC"),
        (2, "A_AC3"),
        (2, "A_FLAC"),
        (17, "S_TEXT/UTF8"),
        (17, "D_WEBVTT/SUBTITLES"),
    ];
    for (kind, codec) in others {
        let mut head = Head::new(options());
        let refused = head.add_track(entry_of(kind, codec, 11, Vec::new()));
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains(codec), "{codec}: {refused}");

        // the same track is a Matroska file's
        let mut matroska = options();
        matroska.doc_type = DocType::Matroska;
        let added = Head::new(matroska).add_track(entry_of(kind, codec, 11, Vec::new()));
        assert!(added.is_ok(), "{codec}: {added:?}");
    }

    let mut head = Head::new(options());
    let late = head.reserve_track(256, None, false).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let refused = muxer.replace_entry(late, entry_of(2, "A_AC3", 12, Vec::new()));
    assert!(refused.unwrap_err().to_string().contains("A_AC3"));
    muxer.replace_entry(late, opus(12)).unwrap();
    muxer.write(late, &key(0, b"a0")).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();
    let document = valid(&file);
    let entry = document.first("Tracks").unwrap().child("TrackEntry");
    assert_eq!(entry.unwrap().text_of("CodecID", &file).unwrap(), "A_OPUS");
}

/// The table lists ContentCompression as unsupported. A player that does
/// not know it would decode the bytes as they are stored, so a compressed
/// track is refused, where a Matroska file takes it. A ContentEncoding is
/// a compression where its ContentEncodingType is 0, which is the type's
/// default, with a ContentCompression or without: a ContentCompression
/// of zlib is the default too (RFC 9559, 5.1.4.1.31.4 and 5.1.4.1.31.6).
/// A track that is encrypted alone, type 1, is WebM's own
#[test]
fn a_track_stored_compressed_is_no_webm_files() {
    let encoding = |fields: Vec<Element>| {
        let mut all = vec![Element::uint(CONTENT_ENCODING_SCOPE, 1)];
        all.extend(fields);
        Element::Master(CONTENT_ENCODING, all)
    };
    let with = |encodings: Vec<Element>| {
        let encodings = Element::Master(CONTENT_ENCODINGS, encodings);
        entry_of(1, "V_VP9", 11, vec![encodings])
    };
    let stripped = || {
        let algorithm = vec![Element::uint(CONTENT_COMP_ALGO, 3)];
        encoding(vec![Element::Master(CONTENT_COMPRESSION, algorithm)])
    };
    let encrypted = || {
        encoding(vec![
            Element::uint(CONTENT_ENCODING_TYPE, 1),
            Element::Master(CONTENT_ENCRYPTION, Vec::new()),
        ])
    };
    let refused = |entry: TrackEntry| {
        let refused = Head::new(options()).add_track(entry);
        refused.unwrap_err().to_string().contains("compressed")
    };

    assert!(refused(with(vec![stripped()])));
    // zlib, by the defaults of the type and of the algorithm
    assert!(refused(with(vec![encoding(Vec::new())])));
    assert!(refused(with(vec![encoding(vec![Element::uint(
        CONTENT_ENCODING_TYPE,
        0
    )])])));
    // encrypted, and compressed under that
    assert!(refused(with(vec![encrypted(), stripped()])));
    let mut matroska = options();
    matroska.doc_type = DocType::Matroska;
    assert!(
        Head::new(matroska)
            .add_track(with(vec![stripped()]))
            .is_ok()
    );

    assert!(
        Head::new(options())
            .add_track(with(vec![encrypted()]))
            .is_ok()
    );
}

/// Chapters of two editions that hold what Matroska has and WebM lists as
/// unsupported, with one chapter inside another
fn chapters_of_matroska() -> Chapters {
    // each display starts with a CRC-32 of its own
    let named = |name: &str| {
        Element::Checked(
            CHAPTER_DISPLAY,
            vec![
                Element::Data(CHAP_STRING, name.as_bytes().to_vec()),
                Element::Data(CHAP_LANGUAGE, b"eng".to_vec()),
                Element::Data(CHAP_LANGUAGE_BCP47, b"en-US".to_vec()),
                Element::Data(CHAP_COUNTRY, b"us".to_vec()),
            ],
        )
    };
    let inner = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 22),
            Element::uint(CHAPTER_TIME_START, 500_000_000),
            Element::uint(CHAPTER_FLAG_ENABLED, 0),
            named("a scene"),
        ],
    );
    let outer = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 21),
            Element::Data(CHAPTER_STRING_UID, b"intro".to_vec()),
            Element::uint(CHAPTER_TIME_START, 0),
            Element::uint(CHAPTER_TIME_END, 1_000_000_000),
            Element::uint(CHAPTER_FLAG_HIDDEN, 1),
            Element::Data(CHAPTER_SEGMENT_UUID, vec![5; 16]),
            Element::uint(CHAPTER_SEGMENT_EDITION_UID, 9),
            Element::uint(CHAPTER_PHYSICAL_EQUIV, 60),
            Element::Master(CHAPTER_TRACK, vec![Element::uint(CHAPTER_TRACK_UID, 11)]),
            named("the start"),
            Element::Master(CHAP_PROCESS, vec![Element::uint(CHAP_PROCESS_CODEC_ID, 1)]),
            inner,
        ],
    );
    let edition = Element::Checked(
        EDITION_ENTRY,
        vec![
            Element::uint(EDITION_UID, 7),
            Element::uint(EDITION_FLAG_HIDDEN, 0),
            Element::uint(EDITION_FLAG_DEFAULT, 1),
            Element::uint(EDITION_FLAG_ORDERED, 1),
            outer,
        ],
    );
    let second = Element::Master(
        EDITION_ENTRY,
        vec![Element::Master(
            CHAPTER_ATOM,
            vec![
                Element::uint(CHAPTER_UID, 31),
                Element::uint(CHAPTER_TIME_START, 0),
                named("another cut"),
            ],
        )],
    );
    let data: Vec<u8> = [edition.bytes(), second.bytes()].concat();

    Chapters::from_source(&data).unwrap()
}

/// Tags as a Matroska file has them: one of the video track with a
/// SimpleTag inside a SimpleTag and with statistics, one of the whole
/// file, one each of an edition, a chapter and an attachment, one of the
/// video track and a chapter, and one of the second track and one of the
/// file that say nothing
fn tags_of_matroska() -> Tags {
    let mut nested = simple_tag("ACTOR", "a name");
    if let Element::Master(_, fields) = &mut nested {
        fields.push(simple_tag("CHARACTER", "a role"));
    }
    let mut of_video = tag(
        vec![
            Element::uint(TARGET_TYPE_VALUE, 50),
            Element::Data(TARGET_TYPE, b"MOVIE".to_vec()),
            Element::uint(TAG_TRACK_UID, 11),
        ],
        &[
            ("COMMENT", "of the video"),
            ("BPS", "123"),
            ("NUMBER_OF_FRAMES", "999"),
            ("_STATISTICS_TAGS", "BPS NUMBER_OF_FRAMES"),
        ],
    );
    // its value ahead of its name, with every field WebM has
    let cover = Element::Master(
        SIMPLE_TAG,
        vec![
            Element::Data(TAG_BINARY, b"a picture".to_vec()),
            Element::Data(TAG_LANGUAGE, b"ger".to_vec()),
            Element::Data(TAG_LANGUAGE_BCP47, b"de".to_vec()),
            Element::uint(TAG_DEFAULT, 0),
            Element::Data(TAG_NAME, b"COVER".to_vec()),
        ],
    );
    if let Element::Master(_, fields) = &mut of_video {
        fields.push(nested);
        fields.push(cover);
    }
    let named = |id: u32, comment: &str| tag(vec![Element::uint(id, 21)], &[("COMMENT", comment)]);
    let of_video_in_a_chapter = tag(
        vec![
            Element::uint(TAG_TRACK_UID, 11),
            Element::uint(TAG_CHAPTER_UID, 21),
        ],
        &[("COMMENT", "of the video in a chapter")],
    );
    let all = [
        of_video,
        tag(Vec::new(), &[("TITLE", "of the file")]),
        named(TAG_EDITION_UID, "of an edition"),
        named(TAG_CHAPTER_UID, "of a chapter"),
        named(TAG_ATTACHMENT_UID, "of an attachment"),
        of_video_in_a_chapter,
        tag(vec![Element::uint(TAG_TRACK_UID, 13)], &[]),
        tag(Vec::new(), &[]),
    ];
    let data: Vec<u8> = all.iter().flat_map(Element::bytes).collect();

    Tags::from_source(&data).unwrap()
}

/// The entry of a video track as an old Matroska file has it: with a
/// CRC-32 of its own and one in its Video, and with elements the table
/// lists as unsupported beside ones it lists as supported and one it does
/// not know, LanguageBCP47
fn entry_of_an_old_file(uid: u64) -> TrackEntry {
    let video = Element::Checked(
        VIDEO,
        vec![
            Element::uint(PIXEL_WIDTH, 64),
            Element::uint(PIXEL_HEIGHT, 64),
            Element::uint(FLAG_INTERLACED, 2),
            Element::Data(COLOUR_SPACE, b"I420".to_vec()),
            Element::Data(GAMMA_VALUE, 2.2f32.to_be_bytes().to_vec()),
            Element::Data(FRAME_RATE, 24f32.to_be_bytes().to_vec()),
        ],
    );
    let entry = Element::Checked(
        TRACK_ENTRY,
        vec![
            Element::uint(TRACK_NUMBER, 99),
            Element::uint(TRACK_UID, uid),
            Element::uint(TRACK_TYPE, 1),
            Element::Data(CODEC_ID, b"V_VP9".to_vec()),
            Element::uint(MIN_CACHE, 1),
            Element::uint(MAX_CACHE, 2),
            Element::uint(DEFAULT_DECODED_FIELD_DURATION, 20_000_000),
            Element::uint(TRACK_OFFSET, 5),
            Element::uint(ATTACHMENT_LINK, 21),
            Element::Data(CODEC_SETTINGS, b"fast".to_vec()),
            Element::uint(CODEC_DECODE_ALL, 1),
            Element::uint(TRACK_OVERLAY, 2),
            Element::Data(CODEC_NAME, b"VP9".to_vec()),
            Element::Data(LANGUAGE_BCP47, b"de".to_vec()),
            video,
        ],
    );

    TrackEntry::from_source(&entry.data()).unwrap()
}

/// The guidelines' table lists what a WebM file has of Matroska's
/// elements. A file whose head and packets were given the others holds
/// none of them.
///
/// - An entry keeps what the table lists as supported, and what it does
///   not know. A BlockGroup keeps the children the table lists.
/// - The chapters keep their UIDs, their times and their names.
/// - The tags keep what describes the file or a track. A Tag of an
///   edition, a chapter or an attachment is left out whole, with or
///   without a track: WebM names none of the three, and the Tag would
///   then describe more than it was written of. A Tag that says nothing
///   is left out. "TagName SHOULD appear before the tag data".
///
/// Two more are mkvmerge's rules: no statistics, and no
/// BlockAdditionMapping, which the table has listed as supported since.
/// The attachment stays, as mkvmerge keeps one, though the table lists
/// Attachments as unsupported
#[test]
fn a_webm_file_has_none_of_the_elements_webm_lists_as_unsupported() {
    let mapping = Element::Master(
        BLOCK_ADDITION_MAPPING,
        vec![
            Element::uint(BLOCK_ADD_ID_VALUE, 4),
            Element::uint(BLOCK_ADD_ID_TYPE, 4),
        ],
    );
    let mut options = options();
    options.segment_uuid = Some([7; 16]);
    let mut head = Head::new(options);
    let video = head.add_track(entry_of_an_old_file(11)).unwrap();
    let mapped = entry_of(1, "V_AV1", 13, vec![mapping]);
    let second = head.add_track(mapped).unwrap();
    let positions = Element::Data(CHANNEL_POSITIONS, vec![0; 4]);
    let sound = Element::Master(AUDIO, vec![Element::uint(CHANNELS, 2), positions]);
    let audio = head.add_track(entry_of(2, "A_OPUS", 14, vec![sound]));
    let audio = audio.unwrap();
    head.set_chapters(chapters_of_matroska());
    head.add_tags(&tags_of_matroska());
    head.add_attachment(Attachment {
        name: "cover.png".to_owned(),
        media_type: "image/png".to_owned(),
        description: None,
        uid: Some(21),
        data: AttachmentData::Bytes(b"a picture".to_vec()),
    })
    .unwrap();
    // a group with a ReferencePriority and with Slices beside its
    // duration
    let others = [
        Element::uint(REFERENCE_PRIORITY, 1).bytes(),
        Element::Master(SLICES, Vec::new()).bytes(),
    ]
    .concat();
    let mut grouped = key(0, b"a0");
    grouped.duration = Some(MILLIS(20));
    grouped.keep_duration = true;
    grouped.unnamed_children = &others;
    let packets = [
        (video, key(0, b"v0")),
        (second, key(0, b"w0")),
        (audio, grouped),
    ];
    let file = muxed(head, &packets);
    let document = valid(&file);

    for (id, name) in UNSUPPORTED {
        let found = elements_of(&document, id);
        assert!(found.is_empty(), "the file has a {name}");
    }
    assert!(elements_of(&document, BLOCK_ADDITION_MAPPING).is_empty());
    // what the table lists as supported, or does not know, is still there
    let entries = document.first("Tracks").unwrap();
    let old = entries.child("TrackEntry").unwrap();
    assert_eq!(old.text_of("CodecName", &file).unwrap(), "VP9");
    assert_eq!(old.text_of("LanguageBCP47", &file).unwrap(), "de");
    let picture = old.child("Video").unwrap();
    assert_eq!(picture.uint_of("FlagInterlaced", &file), Some(2));
    assert_eq!(picture.uint_of("PixelWidth", &file), Some(64));
    let last = document.blocks().pop().unwrap();
    assert_eq!((last.track, last.duration), (audio.get(), Some(20)));
    assert_eq!(last.others, Vec::<Vec<u8>>::new());

    let text_of = |id: u32| -> Vec<String> {
        let found = elements_of(&document, id);
        found.iter().map(|node| node.text(&file)).collect()
    };
    let uint_of = |id: u32| -> Vec<u64> {
        let found = elements_of(&document, id);
        found.iter().map(|node| node.uint(&file)).collect()
    };
    assert_eq!(
        text_of(CHAP_STRING),
        ["the start", "a scene", "another cut"]
    );
    assert_eq!(uint_of(CHAPTER_UID), [21, 22, 31]);
    assert_eq!(uint_of(CHAPTER_TIME_START), [0, 500_000_000, 0]);
    assert_eq!(uint_of(CHAPTER_TIME_END), [1_000_000_000]);
    assert_eq!(text_of(CHAPTER_STRING_UID), ["intro"]);
    assert_eq!(text_of(CHAP_LANGUAGE), ["eng", "eng", "eng"]);
    // the table does not know this one, and the name's language stays
    assert_eq!(text_of(CHAP_LANGUAGE_BCP47), ["en-US", "en-US", "en-US"]);
    assert_eq!(text_of(CHAP_COUNTRY), ["us", "us", "us"]);

    let said = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    assert_eq!(
        simple_tags(&document, &file),
        [
            said("COMMENT", "of the video"),
            said("ACTOR", "a name"),
            said("COVER", ""),
            said("TITLE", "of the file"),
        ]
    );
    assert_eq!(uint_of(TAG_TRACK_UID), [11]);
    // the video's and the file's
    assert_eq!(elements_of(&document, TAG).len(), 2);
    assert_eq!(uint_of(TARGET_TYPE_VALUE), [50]);
    assert_eq!(text_of(TARGET_TYPE), ["MOVIE"]);
    // the cover's fields, its name first
    let cover = elements_of(&document, SIMPLE_TAG)[2];
    let fields: Vec<u32> = cover.children.iter().map(|field| field.id).collect();
    assert_eq!(
        fields,
        [
            TAG_NAME,
            TAG_BINARY,
            TAG_LANGUAGE,
            TAG_LANGUAGE_BCP47,
            TAG_DEFAULT
        ]
    );
    assert_eq!(text_of(TAG_BINARY), ["a picture"]);
    assert_eq!(text_of(TAG_LANGUAGE), ["ger"]);
    assert_eq!(text_of(TAG_LANGUAGE_BCP47), ["de"]);
    assert_eq!(uint_of(TAG_DEFAULT), [0]);

    let attached = document.first("Attachments").unwrap();
    let attached = attached.child("AttachedFile").unwrap();
    assert_eq!(attached.text_of("FileName", &file).unwrap(), "cover.png");
    assert_eq!(
        attached.child("FileData").unwrap().bytes(&file),
        b"a picture"
    );
}

/// A caller that edits what a source holds can fit it to WebM itself, and
/// learn what does not read ahead of the muxer. Chapters that keep nothing
/// say so
#[test]
fn chapters_and_tags_fit_to_webm_ahead_of_the_muxer() {
    let mut tags = tags_of_matroska();
    tags.retain_webm_elements().unwrap();
    let mut head = Head::new(options());
    let video = head.add_track(vp9(11)).unwrap();
    head.add_tags(&tags);
    let mut chapters = chapters_of_matroska();
    chapters.retain_webm_elements().unwrap();
    assert!(!chapters.is_empty());
    head.set_chapters(chapters);
    let fitted = muxed(head, &[(video, key(0, b"v0"))]);

    let mut head = Head::new(options());
    let video = head.add_track(vp9(11)).unwrap();
    head.add_tags(&tags_of_matroska());
    head.set_chapters(chapters_of_matroska());
    assert_eq!(muxed(head, &[(video, key(0, b"v0"))]), fitted);

    // an edition of what WebM does not have alone
    let ordered = Element::Master(EDITION_ENTRY, vec![Element::uint(EDITION_FLAG_ORDERED, 1)]);
    let mut nothing = Chapters::from_source(&ordered.bytes()).unwrap();
    nothing.retain_webm_elements().unwrap();
    assert!(nothing.is_empty());
    let mut head = Head::new(options());
    let video = head.add_track(vp9(11)).unwrap();
    head.set_chapters(Chapters::from_source(&ordered.bytes()).unwrap());
    let file = muxed(head, &[(video, key(0, b"v0"))]);
    assert!(valid(&file).first("Chapters").is_none());

    // a SimpleTag whose TagName says it has more bytes than follow. The
    // Tag reads as a Tag, and not as far as WebM's elements go
    let cut_short = Element::Data(SIMPLE_TAG, vec![0x45, 0xA3, 0x8A, b'a', b'b']);
    let damaged = Element::Master(TAG, vec![Element::Master(TARGETS, Vec::new()), cut_short]);
    let mut tags = Tags::from_source(&damaged.bytes()).unwrap();
    assert!(tags.retain_webm_elements().is_err());
    let mut head = Head::new(options());
    head.add_track(vp9(11)).unwrap();
    head.add_tags(&Tags::from_source(&damaged.bytes()).unwrap());
    assert!(Muxer::start(Cursor::new(Vec::new()), head).is_err());
}

/// "WebM files MUST only support pixels for the DisplayUnit element". A
/// picture whose entry gives it a shape keeps its height and takes the
/// width of that shape. One whose display size is unknown states none, and
/// so has the size of its pixels (RFC 9559, 5.1.4.1.28.12). So does one
/// whose shape gives no size: a side of 0, no height left by the crop, or
/// a width that rounds to 0, which no DisplayWidth is (5.1.4.1.28.12). A
/// size in pixels stays
#[test]
fn a_webm_files_display_size_is_in_pixels() {
    let display_of = |display: Vec<Element>| {
        let mut head = Head::new(options());
        let video = head.add_track(video_of("V_VP9", 11, display)).unwrap();
        let file = muxed(head, &[(video, key(0, b"v0"))]);
        let document = valid(&file);
        let entry = document.first("Tracks").unwrap().child("TrackEntry");
        let video = entry.unwrap().child("Video").unwrap().clone();
        let stated = |name: &str| video.uint_of(name, &file);

        (
            stated("DisplayUnit").unwrap_or(0),
            stated("DisplayWidth"),
            stated("DisplayHeight"),
            stated("PixelWidth"),
            stated("PixelHeight"),
        )
    };
    let shaped = |unit: u64, wide: u64, high: u64| {
        vec![
            Element::uint(DISPLAY_WIDTH, wide),
            Element::uint(DISPLAY_HEIGHT, high),
            Element::uint(DISPLAY_UNIT, unit),
        ]
    };
    let pixels = (Some(64), Some(64));

    // 16:9 over 64 lines is 114 pixels wide: 113.8, rounded
    let (unit, wide, high, ..) = display_of(shaped(3, 16, 9));
    assert_eq!((unit, wide, high), (0, Some(114), Some(64)));
    // centimetres give a shape too
    let (unit, wide, high, ..) = display_of(shaped(1, 40, 20));
    assert_eq!((unit, wide, high), (0, Some(128), Some(64)));
    // a cropped picture has the height that is left
    let mut cropped = shaped(3, 2, 1);
    cropped.push(Element::uint(PIXEL_CROP_TOP, 8));
    cropped.push(Element::uint(PIXEL_CROP_BOTTOM, 8));
    let (unit, wide, high, ..) = display_of(cropped);
    assert_eq!((unit, wide, high), (0, Some(96), Some(48)));

    let no_size = (0, None, None, pixels.0, pixels.1);
    let unknown = display_of(vec![Element::uint(DISPLAY_UNIT, 4)]);
    assert_eq!(unknown, no_size);
    // an unknown size has no shape, whatever sides it states
    assert_eq!(display_of(shaped(4, 16, 9)), no_size);
    assert_eq!(display_of(shaped(3, 16, 0)), no_size);
    assert_eq!(display_of(shaped(3, 0, 9)), no_size);
    assert_eq!(display_of(shaped(3, 1, 1000)), no_size);
    let mut all_cropped = shaped(3, 16, 9);
    all_cropped.push(Element::uint(PIXEL_CROP_TOP, 40));
    all_cropped.push(Element::uint(PIXEL_CROP_BOTTOM, 40));
    let (unit, wide, high, ..) = display_of(all_cropped);
    assert_eq!((unit, wide, high), (0, None, None));
    let in_pixels = display_of(shaped(0, 80, 64));
    assert_eq!(in_pixels, (0, Some(80), Some(64), pixels.0, pixels.1));
    let unstated = display_of(Vec::new());
    assert_eq!(unstated, (0, None, None, pixels.0, pixels.1));
}

/// The table lists BlockAdditions as supported: "For VP9, 0x01 is reserved
/// and 0x04 indicates ITU T.35 metadata". A packet's BlockMores are kept,
/// and the entry's MaxBlockAdditionID covers them (RFC 9559, 5.1.4.1.16)
#[test]
fn a_webm_file_keeps_what_its_blocks_hold_beside_their_frames() {
    let (head, [video, _]) = film();
    let mut with_metadata = key(0, b"v0");
    with_metadata.additions = Additions::one(4, b"t.35 metadata");
    let file = muxed(head, &[(video, with_metadata)]);
    let document = valid(&file);

    let blocks = document.blocks();
    assert_eq!(blocks[0].additions, [(4, b"t.35 metadata".to_vec())]);
    let entry = document.first("Tracks").unwrap().child("TrackEntry");
    assert_eq!(entry.unwrap().uint_of("MaxBlockAdditionID", &file), Some(4));
}

/// The table lists CodecState as unsupported. A packet that has one is
/// refused, and a Matroska file takes it
#[test]
fn a_packet_with_a_codec_state_is_no_webm_files() {
    let mut stated = key(0, b"v0");
    stated.codec_state = Some(b"a state");

    let (head, [video, _]) = film();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let refused = muxer.write(video, &stated).unwrap_err().to_string();
    assert!(refused.contains("CodecState"), "{refused}");

    let mut options = options();
    options.doc_type = DocType::Matroska;
    let mut head = Head::new(options);
    let video = head.add_track(vp9(11)).unwrap();
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    assert!(muxer.write(video, &stated).is_ok());
}

/// "The Cues element SHOULD contain only video key frames", "Key frames
/// SHOULD be placed at the beginning of clusters", and "WebM SHOULD
/// contain the SeekHead element", which tells a player that the file has
/// Cues. The caller gives each video frame ahead of the audio of its time
#[test]
fn a_webm_file_is_cued_at_its_video_keyframes_which_start_its_clusters() {
    let (head, [video, audio]) = film();
    let mut packets = Vec::new();
    for at in (0..6000).step_by(20) {
        if at % 40 == 0 {
            let mut frame = Packet::new(MILLIS(at), b"v");
            frame.keyframe = at % 2000 == 0;
            packets.push((video, frame));
        }
        packets.push((audio, key(at, b"a")));
    }
    let file = muxed(head, &packets);
    let document = valid(&file);

    let cues = document.first("Cues").unwrap();
    let cued: Vec<(u64, u64)> = (cues.all("CuePoint"))
        .map(|point| {
            let positions = point.child("CueTrackPositions").unwrap();
            let track = positions.uint_of("CueTrack", &file).unwrap();
            (point.uint_of("CueTime", &file).unwrap(), track)
        })
        .collect();
    let of_video = |time: u64| (time, video.get());
    assert_eq!(cued, [of_video(0), of_video(2000), of_video(4000)]);

    let blocks = document.blocks();
    for time in [0, 2000, 4000] {
        let keyframe = (blocks.iter())
            .find(|block| block.track == video.get() && block.time == time)
            .unwrap();
        assert_eq!(
            keyframe.relative,
            first_block_at(&document, keyframe.cluster)
        );
    }

    let listed: Vec<u64> = (document.segment.all("SeekHead"))
        .flat_map(|head| head.all("Seek"))
        .map(|seek| seek.uint_of("SeekID", &file).unwrap())
        .collect();
    assert!(listed.contains(&0x1C53BB6B), "{listed:x?}");
}

/// Where the first block of the cluster at `cluster` in the Segment's data
/// starts in the cluster's data
fn first_block_at(document: &Document, cluster: usize) -> usize {
    let blocks = document.blocks();
    let of_cluster = blocks.iter().filter(|block| block.cluster == cluster);

    of_cluster.map(|block| block.relative).min().unwrap()
}
