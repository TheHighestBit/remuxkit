use std::io::{BufReader, Cursor};
use std::time::Duration;

use super::Error;
use super::chapters::{ChapterShape, PlainChapter};
use super::ebml::{Header, write_element};
use super::id::{self, Id};
use super::identify::identify_from;
use super::identity::{
    AdditionMapping, AttachedFile, Colour, ContentCompression, ContentEncoding, Identity,
    MasteringMetadata, TrackFlags, Video,
};
use super::layout::Layout;
use crate::testing::{
    Element, cluster, ebml_header, matroska, seek_head, simple_block, track_entry,
};

/// A file whose first SeekHead lists the Tags and a second SeekHead, both
/// past the clusters. The second SeekHead lists the Attachments. They lie
/// past the clusters too. Three edits by mkvpropedit made the file
const POINTER_SEEK_HEAD: &[u8] = include_bytes!("pointer_seek_head.mkv");

fn identified(bytes: Vec<u8>) -> Result<Identity, Error> {
    identify_from(&mut BufReader::new(Cursor::new(bytes)))
}

fn float(id: Id, value: f32) -> Element {
    Element::Data(id, value.to_be_bytes().to_vec())
}

fn text(id: Id, value: &str) -> Element {
    Element::Data(id, value.as_bytes().to_vec())
}

fn info() -> Element {
    Element::Master(
        id::INFO,
        vec![text(id::TITLE, "A Film"), text(id::WRITING_APP, "app 1.0")],
    )
}

/// A file of `segment`'s elements, then a cluster
fn file_of(segment: Vec<Element>) -> Vec<u8> {
    let blocks = cluster(0, vec![simple_block(1, 0, &[1])]);

    matroska([segment, vec![blocks]].concat())
}

/// A subtitle track's entry, `rest` after its number, UID and type
fn subtitles(number: u64, rest: Vec<Element>) -> Element {
    let mut fields = vec![
        Element::uint(id::TRACK_TYPE, 0x11),
        text(id::CODEC_ID, "S_TEXT/UTF8"),
    ];
    fields.extend(rest);
    track_entry(number, 100 + number, fields)
}

fn tracks(entries: Vec<Element>) -> Element {
    Element::Master(id::TRACKS, entries)
}

fn numbers(identity: &Identity) -> Vec<Option<u64>> {
    identity.tracks.iter().map(|entry| entry.number).collect()
}

#[test]
fn the_elements_past_the_clusters_are_read_through_mkvpropedits_seek_heads() {
    let layout = Layout::read(&mut BufReader::new(Cursor::new(POINTER_SEEK_HEAD))).unwrap();
    let first_cluster = layout.first_cluster.unwrap();
    let attachments = layout.first(id::ATTACHMENTS).unwrap();
    assert!(attachments.at > first_cluster, "past the clusters");
    assert_eq!(layout.seek_heads.len(), 2);
    let listed = |n: usize| -> Vec<Id> {
        layout.seek_heads[n]
            .entries
            .iter()
            .map(|(id, _)| *id)
            .collect()
    };
    assert_eq!(listed(0), [id::SEEK_HEAD, id::TAGS]);
    assert!(listed(1).contains(&id::ATTACHMENTS));

    let identity = identified(POINTER_SEEK_HEAD.to_vec()).unwrap();
    let codecs: Vec<_> = (identity.tracks.iter())
        .map(|entry| (entry.number, entry.codec_id.as_deref()))
        .collect();
    assert_eq!(
        codecs,
        [(Some(1), Some("V_MPEG4/ISO/ASP")), (Some(2), Some("A_AC3"))]
    );
    assert!(
        identity
            .writing_app
            .is_some_and(|app| app.starts_with("mkvmerge"))
    );
    let [cover] = &identity.attachments[..] else {
        panic!("got {:?}", identity.attachments);
    };
    let media_type = cover.media_type.as_deref();
    assert_eq!(
        (cover.place, cover.name.as_deref(), media_type, cover.size),
        (1, Some("cover.jpg"), Some("image/jpeg"), Some(5000))
    );
}

#[test]
fn info_and_an_entrys_fields_are_read() {
    let entry = subtitles(
        1,
        vec![
            // a string padded with zeros
            Element::Data(id::NAME, b"Main\0\0".to_vec()),
            text(id::LANGUAGE, "ger"),
            text(id::LANGUAGE_BCP47, "de-AT"),
            Element::uint(id::FLAG_DEFAULT, 0),
            Element::uint(id::FLAG_COMMENTARY, 1),
            Element::uint(id::DEFAULT_DURATION, 41_708_333),
        ],
    );
    let identity = identified(file_of(vec![info(), tracks(vec![entry])])).unwrap();
    assert_eq!(identity.title.as_deref(), Some("A Film"));
    assert_eq!(identity.writing_app.as_deref(), Some("app 1.0"));

    let [entry] = &identity.tracks[..] else {
        panic!("got {:?}", identity.tracks);
    };
    assert_eq!(
        (entry.number, entry.uid, entry.track_type),
        (Some(1), Some(101), Some(0x11))
    );
    assert_eq!(entry.codec_id.as_deref(), Some("S_TEXT/UTF8"));
    assert_eq!(entry.name.as_deref(), Some("Main"));
    let languages = (entry.language.as_deref(), entry.language_bcp47.as_deref());
    assert_eq!(languages, (Some("ger"), Some("de-AT")));
    let flags = TrackFlags {
        default: Some(false),
        commentary: Some(true),
        ..TrackFlags::default()
    };
    assert_eq!(entry.flags, flags);
    assert_eq!(entry.default_duration, Some(41_708_333));
}

#[test]
fn an_entrys_colour_is_read() {
    let mastering = Element::Master(
        id::MASTERING_METADATA,
        vec![
            float(id::PRIMARY_R_CHROMATICITY_X, 0.68),
            float(id::WHITE_POINT_CHROMATICITY_Y, 0.329),
            Element::Data(id::LUMINANCE_MAX, 1000f64.to_be_bytes().to_vec()),
        ],
    );
    let colour = Element::Master(
        id::COLOUR,
        vec![
            Element::uint(id::PRIMARIES, 9),
            Element::uint(id::CHROMA_SITING_HORZ, 1),
            Element::uint(id::MAX_CLL, 1000),
            mastering,
        ],
    );
    let video = Element::Master(id::VIDEO, vec![Element::uint(id::PIXEL_WIDTH, 64), colour]);
    let identity = identified(file_of(vec![tracks(vec![subtitles(1, vec![video])])])).unwrap();

    let mastering = MasteringMetadata {
        primary_r_x: Some(f64::from(0.68f32)),
        white_point_y: Some(f64::from(0.329f32)),
        luminance_max: Some(1000.0),
        ..MasteringMetadata::default()
    };
    let colour = Colour {
        primaries: Some(9),
        chroma_siting_horz: Some(1),
        max_cll: Some(1000),
        mastering: Some(mastering),
        ..Colour::default()
    };
    let expected = Video {
        pixel_width: Some(64),
        colour: Some(colour),
        ..Video::default()
    };
    assert_eq!(identity.tracks[0].video, Some(expected));
}

#[test]
fn an_entrys_encodings_and_mappings_are_read() {
    let stripping = Element::Master(
        id::CONTENT_ENCODING,
        vec![
            Element::uint(id::CONTENT_ENCODING_ORDER, 1),
            Element::Master(
                id::CONTENT_COMPRESSION,
                vec![
                    Element::uint(id::CONTENT_COMP_ALGO, 3),
                    Element::Data(id::CONTENT_COMP_SETTINGS, vec![0, 0, 1]),
                ],
            ),
        ],
    );
    let mapping = Element::Master(
        id::BLOCK_ADDITION_MAPPING,
        vec![
            Element::uint(id::BLOCK_ADD_ID_TYPE, 4),
            Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![7]),
        ],
    );
    let fields = vec![
        Element::Master(id::CONTENT_ENCODINGS, vec![stripping]),
        mapping,
    ];
    let identity = identified(file_of(vec![tracks(vec![subtitles(1, fields)])])).unwrap();

    // the scope and the kind take their defaults
    let encoding = ContentEncoding {
        order: 1,
        scope: 1,
        kind: 0,
        compression: Some(ContentCompression {
            algorithm: 3,
            settings: Some(vec![0, 0, 1]),
        }),
    };
    assert_eq!(identity.tracks[0].content_encodings, [encoding]);
    let mapping = AdditionMapping {
        id_type: Some(4),
        extra_data: Some(vec![7]),
        ..AdditionMapping::default()
    };
    assert_eq!(identity.tracks[0].block_addition_mappings, [mapping]);

    // a caller keeps an identity in this form
    let json = serde_json::to_string(&identity).unwrap();
    assert_eq!(serde_json::from_str::<Identity>(&json).unwrap(), identity);
}

/// Attachments of `files`, each a FileName, then a FileMediaType when
/// given, then the FileData when given, then a FileUID
fn attachments(files: &[(&str, Option<&str>, Option<usize>, u64)]) -> Element {
    let files = files.iter().map(|&(name, media_type, data, uid)| {
        let mut fields = vec![text(id::FILE_NAME, name)];
        fields.extend(media_type.map(|media_type| text(id::FILE_MEDIA_TYPE, media_type)));
        fields.extend(data.map(|bytes| Element::Data(id::FILE_DATA, vec![1; bytes])));
        fields.push(Element::uint(id::FILE_UID, uid));
        Element::Master(id::ATTACHED_FILE, fields)
    });

    Element::Master(id::ATTACHMENTS, files.collect())
}

#[test]
fn every_attached_file_is_read_with_its_place() {
    let description = Element::Master(
        id::ATTACHED_FILE,
        vec![
            text(id::FILE_DESCRIPTION, "The cover"),
            text(id::FILE_NAME, "cover.png"),
            text(id::FILE_MEDIA_TYPE, "image/png"),
            Element::Data(id::FILE_DATA, vec![1; 300]),
        ],
    );
    let Element::Master(_, mut files) = attachments(&[("empty.ttf", Some("font/ttf"), None, 77)])
    else {
        unreachable!()
    };
    files.push(description);
    let segment = vec![Element::Master(id::ATTACHMENTS, files)];
    let identity = identified(file_of(segment)).unwrap();

    let empty = AttachedFile {
        place: 1,
        uid: Some(77),
        name: Some("empty.ttf".to_owned()),
        media_type: Some("font/ttf".to_owned()),
        ..AttachedFile::default()
    };
    let cover = AttachedFile {
        place: 2,
        name: Some("cover.png".to_owned()),
        media_type: Some("image/png".to_owned()),
        description: Some("The cover".to_owned()),
        size: Some(300),
        ..AttachedFile::default()
    };
    assert_eq!(identity.attachments, [empty, cover]);
}

#[test]
fn an_attachments_data_is_stepped_over_not_read() {
    // the FileData says a GiB, and the file ends at its header
    let mut fields = Vec::new();
    write_element(&mut fields, id::FILE_NAME, b"big.bin");
    write_element(
        &mut fields,
        id::FILE_MEDIA_TYPE,
        b"application/octet-stream",
    );
    Header::new(id::FILE_DATA, 1 << 30).write(&mut fields);
    let mut file = Vec::new();
    Header::new(id::ATTACHED_FILE, fields.len() as u64 + (1 << 30)).write(&mut file);
    file.extend(fields);
    let mut bytes = ebml_header("matroska", 4, 8).bytes();
    Header {
        id: id::SEGMENT,
        size: None,
        size_length: 8,
    }
    .write(&mut bytes);
    Header::new(id::ATTACHMENTS, file.len() as u64 + (1 << 30)).write(&mut bytes);
    bytes.extend(file);

    let identity = identified(bytes).unwrap();
    let sizes: Vec<_> = identity
        .attachments
        .iter()
        .map(|a| (a.place, a.size))
        .collect();
    assert_eq!(sizes, [(1, Some(1 << 30))]);
}

#[test]
fn attached_files_are_placed_in_the_order_their_attachments_are_found() {
    // the SeekHead lists the late Attachments, so they are found first
    let front = attachments(&[
        ("a.ttf", Some("font/ttf"), Some(30), 1),
        ("b.ttf", Some("font/ttf"), Some(30), 2),
    ]);
    let late = attachments(&[("c.ttf", Some("font/ttf"), Some(30), 3)]);
    let blocks = cluster(0, vec![simple_block(1, 0, &[1])]);
    let seek_head_len = seek_head(&[(id::ATTACHMENTS, 0)]).bytes().len();
    let late_at = seek_head_len + front.bytes().len() + blocks.bytes().len();
    let seeks = seek_head(&[(id::ATTACHMENTS, late_at as u64)]);
    let identity = identified(matroska(vec![seeks, front, blocks, late])).unwrap();

    let placed: Vec<_> = (identity.attachments.iter())
        .map(|a| (a.place, a.name.clone().unwrap()))
        .collect();
    let expected = [(1, "c.ttf"), (2, "a.ttf"), (3, "b.ttf")].map(|(p, n)| (p, n.to_owned()));
    assert_eq!(placed, expected);
}

#[test]
fn a_field_that_cannot_be_read_is_left_out_with_the_rest_of_its_master() {
    // a flag of nine bytes and a float of two
    let bad_values = subtitles(
        1,
        vec![
            Element::Data(id::FLAG_DEFAULT, vec![0; 9]),
            Element::Master(
                id::VIDEO,
                vec![Element::Master(
                    id::COLOUR,
                    vec![Element::Master(
                        id::MASTERING_METADATA,
                        vec![Element::Data(id::LUMINANCE_MAX, vec![0; 2])],
                    )],
                )],
            ),
        ],
    );
    // a Void of unknown size ends the entry's fields
    let mut unknown_void = Element::Unsized(id::VOID, Vec::new()).bytes();
    unknown_void.extend(text(id::NAME, "lost").bytes());
    let cut = subtitles(2, vec![Element::Data(id::CRC_32, Vec::new())]);
    let Element::Master(_, mut cut_fields) = cut else {
        unreachable!()
    };
    cut_fields.pop();
    let mut cut = Vec::new();
    let fields: Vec<u8> = cut_fields.iter().flat_map(Element::bytes).collect();
    write_element(&mut cut, id::TRACK_ENTRY, &[fields, unknown_void].concat());
    // a Title that runs past its Info
    let mut info = Vec::new();
    write_element(&mut info, id::WRITING_APP, b"app");
    Header::new(id::TITLE, 100).write(&mut info);
    let mut info_element = Vec::new();
    write_element(&mut info_element, id::INFO, &info);

    let tracks_data: Vec<u8> = [bad_values.bytes(), cut, subtitles(3, Vec::new()).bytes()].concat();
    let mut tracks_element = Vec::new();
    write_element(&mut tracks_element, id::TRACKS, &tracks_data);
    let mut segment = info_element;
    segment.extend(tracks_element);
    let mut bytes = ebml_header("matroska", 4, 8).bytes();
    write_element(&mut bytes, id::SEGMENT, &segment);

    let identity = identified(bytes).unwrap();
    assert_eq!(identity.writing_app.as_deref(), Some("app"));
    assert_eq!(identity.title, None);
    assert_eq!(numbers(&identity), [Some(1), Some(2), Some(3)]);
    let [bad, cut, _] = &identity.tracks[..] else {
        unreachable!()
    };
    assert_eq!(bad.flags.default, None);
    let colour = bad.video.as_ref().and_then(|video| video.colour.as_ref());
    let mastering = colour.and_then(|colour| colour.mastering);
    assert_eq!(mastering, Some(MasteringMetadata::default()));
    assert_eq!(
        (cut.codec_id.as_deref(), cut.name.as_deref()),
        (Some("S_TEXT/UTF8"), None)
    );
}

#[test]
fn an_entrys_codec_private_is_stepped_over() {
    // larger than any field a read takes
    let private = Element::Data(id::CODEC_PRIVATE, vec![0; 3 << 20]);
    let entry = subtitles(1, vec![private, text(id::NAME, "after")]);
    let identity = identified(file_of(vec![tracks(vec![entry])])).unwrap();
    assert_eq!(identity.tracks[0].name.as_deref(), Some("after"));
}

#[test]
fn every_tracks_ahead_of_the_clusters_holds_entries() {
    let segment = vec![
        tracks(vec![subtitles(1, Vec::new())]),
        tracks(vec![subtitles(2, Vec::new()), subtitles(3, Vec::new())]),
    ];
    let identity = identified(file_of(segment)).unwrap();
    assert_eq!(numbers(&identity), [Some(1), Some(2), Some(3)]);
}

/// The chapters are read as a reader of the file's clusters holds them:
/// the children of the Chapters that read
#[test]
fn the_shape_of_the_chapters_that_read_is_given() {
    let atom = |uid, start, name: &str| {
        let named = Element::Master(id::CHAPTER_DISPLAY, vec![text(id::CHAP_STRING, name)]);
        let fields = vec![
            Element::uint(id::CHAPTER_UID, uid),
            Element::uint(id::CHAPTER_TIME_START, start),
            named,
        ];
        Element::Master(id::CHAPTER_ATOM, fields)
    };
    let edition = Element::Master(
        id::EDITION_ENTRY,
        vec![atom(71, 0, "Start"), atom(72, 5_000_000_000, "End")],
    );
    let plain = ChapterShape::Plain(vec![
        PlainChapter {
            uid: 71,
            start: Duration::ZERO,
            name: "Start".to_owned(),
        },
        PlainChapter {
            uid: 72,
            start: Duration::from_secs(5),
            name: "End".to_owned(),
        },
    ]);
    let chapters_of = |segment: Vec<Element>| identified(file_of(segment)).unwrap().chapters;

    let whole = Element::Master(id::CHAPTERS, vec![edition.clone()]);
    assert_eq!(chapters_of(vec![info(), whole]), Some(plain.clone()));

    // a second EditionEntry that runs past the Chapters
    let mut cut = edition.bytes();
    cut.extend([0x45, 0xB9, 0x85, 0x00]);
    let cut = Element::Data(id::CHAPTERS, cut);
    assert_eq!(chapters_of(vec![info(), cut]), Some(plain));

    let two_editions = Element::Master(id::CHAPTERS, vec![edition.clone(), edition]);
    let other = ChapterShape::Other {
        editions: 2,
        chapters: 4,
    };
    assert_eq!(chapters_of(vec![info(), two_editions]), Some(other));

    let no_chapter = Element::Master(id::CHAPTERS, vec![Element::Data(id::VOID, vec![0; 4])]);
    assert_eq!(chapters_of(vec![info(), no_chapter]), None);
    assert_eq!(chapters_of(vec![info()]), None);
}
