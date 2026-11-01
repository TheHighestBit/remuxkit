use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::check::check;
use super::super::ebml::{Header, children, read_uint};
use super::super::id::{self, Id};
use super::super::layout::Layout;
use super::super::{AddedAttachment, EntryEdits, Error, check_edited_positions, identify};
use super::writes::{self, Piece, Plan, Step, Write};
use super::{AttachmentChanges, DeletedAttachment, InPlaceEdits, TrackEdit, edit_in_place, plan};
use crate::languages::LanguageTag;
use crate::matroska::Identity;
use crate::spec::{Edit, TrackFlag};
use crate::testing::{
    Element, cluster, ebml_header, matroska, seek_head, simple_block, tag, track_entry,
};

const CHAPTER_UID: Id = 0x73C4;
const CHAPTER_TIME_START: Id = 0x91;
const EDITION_UID: Id = 0x45BC;

pub(super) fn text(id: Id, value: &str) -> Element {
    Element::Data(id, value.as_bytes().to_vec())
}

/// A Void of `length` bytes, up to 128
pub(super) fn void(length: usize) -> Element {
    Element::Data(id::VOID, vec![0; length - 2])
}

pub(super) fn info(title: &str) -> Element {
    Element::Master(
        id::INFO,
        vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            text(id::TITLE, title),
        ],
    )
}

/// Tracks of two subtitle tracks, 1 and 2, with UIDs 101 and 102. Track 1
/// has its default flag on
pub(super) fn tracks() -> Element {
    tracks_with_private(0)
}

/// `tracks`, track 2 with a CodecPrivate of `private` bytes
fn tracks_with_private(private: usize) -> Element {
    let entry = |number, rest: Vec<Element>| {
        let mut fields = vec![
            Element::uint(id::TRACK_TYPE, 0x11),
            text(id::CODEC_ID, "S_TEXT/UTF8"),
        ];
        fields.extend(rest);
        track_entry(number, 100 + number, fields)
    };
    let mut second = vec![text(id::LANGUAGE, "eng")];
    if private > 0 {
        second.push(Element::Data(id::CODEC_PRIVATE, vec![b'p'; private]));
    }

    Element::Master(
        id::TRACKS,
        vec![
            entry(1, vec![Element::uint(id::FLAG_DEFAULT, 1)]),
            entry(2, second),
        ],
    )
}

pub(super) fn clusters() -> Element {
    cluster(
        0,
        vec![simple_block(1, 0, b"one"), simple_block(2, 0, b"two")],
    )
}

/// Attachments of `files`, each a name, its bytes and its UID
pub(super) fn attachments(files: &[(&str, &[u8], u64)]) -> Element {
    let files = files.iter().map(|(name, data, uid)| {
        Element::Master(
            id::ATTACHED_FILE,
            vec![
                text(id::FILE_NAME, name),
                text(id::FILE_MEDIA_TYPE, "application/octet-stream"),
                Element::Data(id::FILE_DATA, data.to_vec()),
                Element::uint(id::FILE_UID, *uid),
            ],
        )
    });

    Element::Master(id::ATTACHMENTS, files.collect())
}

/// Chapters of one edition with one chapter, of UIDs 7 and 8
pub(super) fn chapters() -> Element {
    let atom = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 8),
            Element::uint(CHAPTER_TIME_START, 0),
        ],
    );
    let edition = Element::Master(id::EDITION_ENTRY, vec![Element::uint(EDITION_UID, 7), atom]);
    Element::Master(id::CHAPTERS, vec![edition])
}

/// Tags with one Tag on chapter 8
fn chapter_tags() -> Element {
    Element::Master(
        id::TAGS,
        vec![tag(
            vec![Element::uint(id::TAG_CHAPTER_UID, 8)],
            &[("TITLE", "one")],
        )],
    )
}

/// A Segment that starts with a SeekHead listing each of `elements` whose
/// ID is in `listed`, then a Void of `room` bytes, then `elements`
pub(super) fn segment_of(listed: &[Id], room: usize, elements: Vec<Element>) -> Vec<Element> {
    let count = elements.iter().filter(|e| listed.contains(&e.id())).count();
    let mut at = seek_head(&vec![(0, 0); count]).bytes().len() + room;
    let mut entries = Vec::new();
    for element in &elements {
        if listed.contains(&element.id()) {
            entries.push((element.id(), at as u64));
        }

        at += element.bytes().len();
    }

    let mut segment = vec![seek_head(&entries)];
    if room > 0 {
        segment.push(void(room));
    }

    segment.extend(elements);
    segment
}

/// The tests' file of `elements`, listed by a SeekHead with a Void of 40
/// bytes after it
pub(super) fn listed_file(elements: Vec<Element>) -> Vec<u8> {
    let listed = [
        id::INFO,
        id::TRACKS,
        id::ATTACHMENTS,
        id::CHAPTERS,
        id::TAGS,
    ];
    matroska(segment_of(&listed, 40, elements))
}

pub(super) fn written(dir: &Path, bytes: &[u8]) -> PathBuf {
    let path = dir.join("in.mkv");
    std::fs::write(&path, bytes).unwrap();
    path
}

/// The file at `path` after `edits`, checked for its positions
pub(super) fn edited(path: &Path, edits: &InPlaceEdits) -> Identity {
    edit_in_place(path, edits, &mut |_| {}).unwrap();
    check(path).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    check_edited_positions(path, &edits.written_ids(), &stop).unwrap();

    identify(path).unwrap()
}

pub(super) fn titled(title: &str) -> InPlaceEdits {
    InPlaceEdits {
        title: Edit::Set(title.to_owned()),
        ..InPlaceEdits::default()
    }
}

pub(super) fn track_edit(number: u64, entry: EntryEdits) -> TrackEdit {
    TrackEdit {
        number: Some(number),
        uid: Some(100 + number),
        label: format!("track {number}"),
        entry,
    }
}

pub(super) fn flags(set: &[(TrackFlag, bool)]) -> EntryEdits {
    EntryEdits {
        flags: set.iter().copied().collect::<BTreeMap<_, _>>(),
        ..EntryEdits::default()
    }
}

pub(super) fn named(number: u64, name: &str) -> InPlaceEdits {
    let entry = EntryEdits {
        name: Edit::Set(name.to_owned()),
        ..EntryEdits::default()
    };
    InPlaceEdits {
        tracks: vec![track_edit(number, entry)],
        ..InPlaceEdits::default()
    }
}

pub(super) fn deleted(place: u64, uid: u64) -> DeletedAttachment {
    DeletedAttachment {
        place,
        uid: Some(uid),
    }
}

pub(super) fn layout_of(path: &Path) -> Layout {
    Layout::read(&mut std::io::BufReader::new(
        std::fs::File::open(path).unwrap(),
    ))
    .unwrap()
}

/// The IDs of the Segment's children of the file at `path`, in file order
pub(super) fn top_level(path: &Path) -> Vec<Id> {
    let bytes = std::fs::read(path).unwrap();
    let ebml = Header::parse(&bytes).unwrap();
    let segment_at = ebml.len() + ebml.size.unwrap() as usize;
    let segment = Header::parse(&bytes[segment_at..]).unwrap();
    let data = &bytes[segment_at + segment.len()..];

    children(data)
        .unwrap()
        .iter()
        .map(|c| c.header.id)
        .collect()
}

/// The writes of `plan`
fn writes_of(plan: &Plan) -> Vec<&Write> {
    plan.writes().collect()
}

/// The bytes `write` puts at its place in the file `original`
fn bytes_of(write: &Write, original: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for piece in &write.pieces {
        match piece {
            Piece::Bytes(data) => bytes.extend(data),
            Piece::Kept { from, length } => {
                bytes.extend(&original[*from as usize..][..*length as usize]);
            }
            Piece::Attached { path, .. } => bytes.extend(std::fs::read(path).unwrap()),
        }
    }

    bytes
}

/// The file `original` after the first `done` writes of `plan`, and the
/// first `torn` bytes of the write after them
fn file_after(original: &[u8], plan: &Plan, done: usize, torn: usize) -> Vec<u8> {
    let mut file = original.to_vec();
    let total = plan.writes().count();
    let mut count = 0;
    for step in &plan.steps {
        let write = match step {
            Step::Write(write) => write,
            Step::Truncate(length) if done == total => {
                file.truncate(*length as usize);
                continue;
            }
            Step::Truncate(_) | Step::Sync => continue,
        };

        let bytes = bytes_of(write, original);
        let taken = match count {
            _ if count < done => bytes.len(),
            _ if count == done => torn.min(bytes.len()),
            _ => 0,
        };
        let at = write.at as usize;
        if file.len() < at + taken {
            file.resize(at + taken, 0);
        }

        file[at..at + taken].copy_from_slice(&bytes[..taken]);
        count += 1;
    }

    file
}

#[test]
fn a_value_of_the_same_length_is_written_over_its_own_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters()]),
    );
    let before = std::fs::read(&path).unwrap();
    let edits = InPlaceEdits {
        title: Edit::Set("B".to_owned()),
        tracks: vec![track_edit(1, flags(&[(TrackFlag::Default, false)]))],
        ..InPlaceEdits::default()
    };
    let plan = plan(&path, &edits).unwrap();
    let lengths: Vec<u64> = plan.writes().map(Write::length).collect();
    assert_eq!(lengths, [1, 1], "the title's byte and the flag's");

    let identity = edited(&path, &edits);
    assert_eq!(identity.title.as_deref(), Some("B"));
    assert_eq!(identity.tracks[0].flags.default, Some(false));
    let after = std::fs::read(&path).unwrap();
    let changed = (before.iter().zip(&after)).filter(|(a, b)| a != b);
    assert_eq!(changed.count(), 2);
}

#[test]
fn a_shorter_title_moves_like_a_longer_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A longer title"), tracks(), clusters()]),
    );
    let old_info = layout_of(&path).first(id::INFO).unwrap();

    let identity = edited(&path, &titled("B"));
    assert_eq!(identity.title.as_deref(), Some("B"));
    let new_info = layout_of(&path).first(id::INFO).unwrap();
    assert_ne!(new_info.at, old_info.at);
    // the old span's bytes past its new Void header stay
    let bytes = std::fs::read(&path).unwrap();
    let old_data = &bytes[old_info.data_at() as usize..][..old_info.header.size.unwrap() as usize];
    let old_title = old_data.windows(14).any(|w| w == b"A longer title");
    assert!(old_title, "the old Info's data stays under its Void header");
}

#[test]
fn a_crc_32_is_computed_anew() {
    let dir = tempfile::tempdir().unwrap();
    let checked_info = Element::Checked(id::INFO, vec![text(id::TITLE, "A")]);
    let path = written(
        dir.path(),
        &listed_file(vec![checked_info, void(60), tracks(), clusters()]),
    );

    edited(&path, &titled("A new title"));
    let bytes = std::fs::read(&path).unwrap();
    let info = layout_of(&path).first(id::INFO).unwrap();
    let data = &bytes[info.data_at() as usize..][..info.header.size.unwrap() as usize];
    let fields = children(data).unwrap();
    assert_eq!(fields[0].header.id, id::CRC_32);
    let rest = &data[fields[0].bytes.len()..];
    assert_eq!(fields[0].data, crc32fast::hash(rest).to_le_bytes());
}

#[test]
fn a_language_raises_the_doc_type_version_to_4() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = ebml_header("matroska", 2, 8).bytes();
    let file = listed_file(vec![info("A"), tracks(), clusters()]);
    bytes.extend(&file[ebml_header("matroska", 4, 8).bytes().len()..]);
    let path = written(dir.path(), &bytes);
    let entry = EntryEdits {
        language: Some(LanguageTag::parse("de-AT").unwrap()),
        ..EntryEdits::default()
    };
    let edits = InPlaceEdits {
        tracks: vec![track_edit(2, entry)],
        ..InPlaceEdits::default()
    };

    let identity = edited(&path, &edits);
    let entry = &identity.tracks[1];
    assert_eq!(
        (entry.language.as_deref(), entry.language_bcp47.as_deref()),
        (Some("ger"), Some("de-AT"))
    );
    let bytes = std::fs::read(&path).unwrap();
    let ebml = Header::parse(&bytes).unwrap();
    let fields = children(&bytes[ebml.len()..][..ebml.size.unwrap() as usize]).unwrap();
    let version = (fields.iter())
        .find(|f| f.header.id == id::DOC_TYPE_VERSION)
        .unwrap();
    assert_eq!(read_uint(version.data).unwrap(), 4);
}

#[test]
fn attachments_are_deleted_and_added_and_their_tags_follow() {
    let dir = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8], u64); 2] = [("a.ttf", b"aaaa", 61), ("b.ttf", b"bbbb", 62)];
    let tags = Element::Master(
        id::TAGS,
        vec![tag(
            vec![Element::uint(id::TAG_ATTACHMENT_UID, 61)],
            &[("COMMENT", "of a")],
        )],
    );
    let path = written(
        dir.path(),
        &listed_file(vec![
            info("A"),
            tracks(),
            attachments(&files),
            clusters(),
            tags,
        ]),
    );
    let added = dir.path().join("cover.png");
    std::fs::write(&added, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01").unwrap();
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: vec![deleted(1, 61)],
            added: vec![AddedAttachment {
                path: added,
                name: "cover.png".to_owned(),
            }],
        }),
        ..InPlaceEdits::default()
    };

    let identity = edited(&path, &edits);
    let names: Vec<_> = (identity.attachments.iter())
        .map(|a| {
            (
                a.place,
                a.name.clone().unwrap(),
                a.media_type.clone().unwrap(),
            )
        })
        .collect();
    let named =
        |place, name: &str, media_type: &str| (place, name.to_owned(), media_type.to_owned());
    assert_eq!(
        names,
        [
            named(1, "b.ttf", "application/octet-stream"),
            named(2, "cover.png", "image/png")
        ]
    );
    // the Tag of the deleted file goes with it
    assert!(!top_level(&path).contains(&id::TAGS), "no Tags are left");
}

#[test]
fn an_attachment_of_another_uid_is_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8], u64); 2] = [("a.ttf", b"aaaa", 61), ("b.ttf", b"bbbb", 62)];
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), attachments(&files), clusters()]),
    );
    let before = std::fs::read(&path).unwrap();
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: vec![deleted(1, 62)],
            added: Vec::new(),
        }),
        ..InPlaceEdits::default()
    };

    let refused = edit_in_place(&path, &edits, &mut |_| {});
    assert!(
        matches!(&refused, Err(Error::Format(reason)) if reason.contains("another UID")),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn deleting_every_attachment_voids_the_attachments_and_their_entries() {
    let dir = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8], u64); 1] = [("a.ttf", b"aaaa", 61)];
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), attachments(&files), clusters()]),
    );
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: vec![deleted(1, 61)],
            added: Vec::new(),
        }),
        ..InPlaceEdits::default()
    };

    let identity = edited(&path, &edits);
    assert!(identity.attachments.is_empty(), "every attachment is gone");
    let layout = layout_of(&path);
    let listed: Vec<Id> = (layout.seek_heads[0].entries.iter())
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(listed, [id::INFO, id::TRACKS]);
}

#[test]
fn dropped_chapters_take_the_tags_that_name_them() {
    let dir = tempfile::tempdir().unwrap();
    let tags = Element::Master(
        id::TAGS,
        vec![
            tag(
                vec![Element::uint(id::TAG_CHAPTER_UID, 8)],
                &[("TITLE", "one")],
            ),
            tag(
                vec![Element::uint(id::TAG_TRACK_UID, 101)],
                &[("TITLE", "track")],
            ),
        ],
    );
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), chapters(), clusters(), tags]),
    );
    let edits = InPlaceEdits {
        drop_chapters: true,
        ..InPlaceEdits::default()
    };

    edited(&path, &edits);
    assert!(
        !top_level(&path).contains(&id::CHAPTERS),
        "no Chapters are left"
    );
    let bytes = std::fs::read(&path).unwrap();
    let tags = layout_of(&path).first(id::TAGS).unwrap();
    let data = &bytes[tags.data_at() as usize..][..tags.header.size.unwrap() as usize];
    assert_eq!(children(data).unwrap().len(), 1, "the track's Tag stays");
}

#[test]
fn bytes_like_chapters_in_a_frame_are_neither_read_nor_voided() {
    let dir = tempfile::tempdir().unwrap();
    let frame = [
        b"frame".as_slice(),
        &[0x10, 0x43, 0xA7, 0x70, 0x82, 0x01, 0x02],
    ]
    .concat();
    let last = Element::Unsized(
        id::CLUSTER,
        vec![Element::uint(id::TIMESTAMP, 10), simple_block(1, 0, &frame)],
    );
    let path = written(
        dir.path(),
        &matroska(vec![info("A"), tracks(), clusters(), last]),
    );
    assert_eq!(layout_of(&path).all(id::CHAPTERS).count(), 0);
    let before = std::fs::read(&path).unwrap();
    let edits = InPlaceEdits {
        drop_chapters: true,
        ..InPlaceEdits::default()
    };

    edit_in_place(&path, &edits, &mut |_| {}).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn a_segment_of_unknown_size_keeps_it_and_a_last_cluster_gets_one() {
    let dir = tempfile::tempdir().unwrap();
    let segment = segment_of(&[id::INFO, id::TRACKS], 40, vec![info("A"), tracks()]);
    let unsized_cluster = Element::Unsized(
        id::CLUSTER,
        vec![Element::uint(id::TIMESTAMP, 0), simple_block(1, 0, b"one")],
    );
    let mut bytes = ebml_header("matroska", 4, 8).bytes();
    bytes.extend(Element::Unsized(id::SEGMENT, [segment, vec![unsized_cluster]].concat()).bytes());
    let path = written(dir.path(), &bytes);

    let title = "a title longer than the Void after the SeekHead holds";
    edit_in_place(&path, &titled(title), &mut |_| {}).unwrap();
    let identity = identify(&path).unwrap();
    assert_eq!(identity.title.as_deref(), Some(title));
    let bytes = std::fs::read(&path).unwrap();
    let ebml = Header::parse(&bytes).unwrap();
    let segment = Header::parse(&bytes[ebml.len() + ebml.size.unwrap() as usize..]).unwrap();
    assert_eq!(segment.size, None);
    assert_eq!(
        top_level(&path).last(),
        Some(&id::INFO),
        "the cluster has its size"
    );
}

#[test]
fn a_second_attachments_is_merged_into_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let first: [(&str, &[u8], u64); 1] = [("a.ttf", b"aaaa", 61)];
    let second: [(&str, &[u8], u64); 2] = [("b.ttf", b"bbbb", 62), ("c.ttf", b"cccc", 63)];
    let elements = vec![
        info("A"),
        tracks(),
        attachments(&first),
        attachments(&second),
        clusters(),
    ];
    let path = written(dir.path(), &listed_file(elements));
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: vec![deleted(2, 62)],
            added: Vec::new(),
        }),
        ..InPlaceEdits::default()
    };

    let identity = edited(&path, &edits);
    let names: Vec<_> = (identity.attachments.iter())
        .filter_map(|a| a.name.clone())
        .collect();
    assert_eq!(names, ["a.ttf", "c.ttf"]);
    assert_eq!(layout_of(&path).all(id::ATTACHMENTS).count(), 1);
}

#[test]
fn the_unlisted_tracks_a_stopped_edit_left_go_instead_of_being_merged() {
    let dir = tempfile::tempdir().unwrap();
    let mut new = tracks();
    if let Element::Master(_, entries) = &mut new {
        entries.push(void(4));
    }
    // the old Tracks first, which no SeekHead lists
    let old_at = seek_head(&[(0, 0), (0, 0)]).bytes().len() + 40 + info("A").bytes().len();
    let new_at = old_at + tracks().bytes().len();
    let segment = vec![
        seek_head(&[
            (id::INFO, (old_at - info("A").bytes().len()) as u64),
            (id::TRACKS, new_at as u64),
        ]),
        void(40),
        info("A"),
        tracks(),
        new,
        clusters(),
    ];
    let path = written(dir.path(), &matroska(segment));
    assert_eq!(
        identify(&path).unwrap().tracks.len(),
        4,
        "a read merges both"
    );

    let identity = edited(&path, &named(1, "First"));
    let names: Vec<_> = identity.tracks.iter().map(|t| t.name.clone()).collect();
    assert_eq!(names, [Some("First".to_owned()), None]);
    assert_eq!(layout_of(&path).all(id::TRACKS).count(), 1);
}

#[test]
fn two_tracks_of_the_same_entries_that_no_seek_head_tells_apart_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &matroska(vec![info("A"), tracks(), tracks(), clusters()]),
    );
    let before = std::fs::read(&path).unwrap();

    let refused = edit_in_place(&path, &named(1, "First"), &mut |_| {});
    assert!(
        matches!(&refused, Err(Error::Format(reason)) if reason.contains("same entries")),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn a_segment_size_too_short_for_the_new_size_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let segment = segment_of(&[id::INFO], 0, vec![info("A"), clusters()]);
    let mut bytes = ebml_header("matroska", 4, 8).bytes();
    // a one-byte size holds up to 126
    bytes.extend(Element::Master(id::SEGMENT, segment).bytes());
    let path = written(dir.path(), &bytes);

    let refused = edit_in_place(&path, &titled(&"a".repeat(80)), &mut |_| {});
    assert!(
        matches!(&refused, Err(Error::Format(reason)) if reason.contains("Segment's size")),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn bytes_past_the_segment_are_written_over_and_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = listed_file(vec![info("A"), tracks(), clusters()]);
    let segment_end = bytes.len() as u64;
    bytes.extend([0xAB; 500]);
    let path = written(dir.path(), &bytes);

    let title = "a title longer than the Void after the SeekHead holds";
    let identity = edited(&path, &titled(title));
    assert_eq!(identity.title.as_deref(), Some(title));
    let len = std::fs::metadata(&path).unwrap().len();
    assert!(len > segment_end && len < segment_end + 500, "{len}");
}

#[test]
fn a_second_segment_after_the_first_is_not_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let mut bytes = listed_file(vec![info("A"), tracks(), clusters()]);
    bytes.extend(matroska(vec![info("B")]));
    let path = written(dir.path(), &bytes);

    let title = "a title longer than the Void after the SeekHead holds";
    let refused = edit_in_place(&path, &titled(title), &mut |_| {});
    assert!(
        matches!(&refused, Err(Error::Format(reason)) if reason.contains("another Segment")),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn a_failure_while_appending_cuts_the_file_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters()]),
    );
    let before = std::fs::read(&path).unwrap();
    let added = dir.path().join("added.bin");
    std::fs::write(&added, [7; 300]).unwrap();
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: Vec::new(),
            added: vec![AddedAttachment {
                path: added.clone(),
                name: "added.bin".to_owned(),
            }],
        }),
        ..InPlaceEdits::default()
    };

    let plan = plan(&path, &edits).unwrap();
    // the file shrinks after the plan reads its length
    std::fs::write(&added, [7; 10]).unwrap();
    let failed = writes::apply(&path, &plan, &mut |_| {});
    assert!(matches!(failed, Err(Error::Io(_))), "{failed:?}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn a_refused_edit_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters()]),
    );
    let before = std::fs::read(&path).unwrap();
    let edits = InPlaceEdits {
        title: Edit::Set("B".to_owned()),
        tracks: vec![track_edit(3, flags(&[(TrackFlag::Forced, true)]))],
        ..InPlaceEdits::default()
    };

    let refused = edit_in_place(&path, &edits, &mut |_| {});
    assert!(
        matches!(&refused, Err(Error::Format(reason)) if reason.contains("track 3")),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// Edits that touch every element: the title, a track's name and newer
/// flag, the attachments and the chapters
fn sweeping_edits(dir: &Path) -> InPlaceEdits {
    let added = dir.join("added.bin");
    std::fs::write(&added, [7; 700]).unwrap();
    InPlaceEdits {
        title: Edit::Set("A new title".to_owned()),
        tracks: vec![track_edit(
            2,
            EntryEdits {
                name: Edit::Set("Second".to_owned()),
                ..flags(&[(TrackFlag::Commentary, true)])
            },
        )],
        attachments: Some(AttachmentChanges {
            deleted: vec![deleted(2, 62)],
            added: vec![AddedAttachment {
                path: added,
                name: "added.bin".to_owned(),
            }],
        }),
        drop_chapters: true,
    }
}

/// A file of every element ahead of its clusters, Tags after them. A Void
/// of `pad` bytes after the SeekHead's Void shifts the rest
fn sweeping_file(pad: usize, private: usize) -> Vec<u8> {
    let files: [(&str, &[u8], u64); 2] = [("a.ttf", &[1; 600], 61), ("b.ttf", &[2; 600], 62)];
    let mut elements = Vec::new();
    if pad >= 2 {
        elements.push(Element::Wide(
            id::VOID,
            vec![Element::Data(id::VOID, vec![0; pad])],
        ));
    }

    elements.extend([
        info("A"),
        void(60),
        tracks_with_private(private),
        attachments(&files),
        chapters(),
        clusters(),
        chapter_tags(),
    ]);
    listed_file(elements)
}

#[test]
fn a_stop_after_any_write_leaves_the_old_or_the_new_values() {
    let dir = tempfile::tempdir().unwrap();
    every_stop_reads_old_or_new(&sweeping_file(0, 0), &sweeping_edits(dir.path()));
}

#[test]
fn moved_elements_that_share_a_void_read_old_or_new_after_any_stop() {
    let wide_void = Element::Wide(id::VOID, vec![Element::Data(id::VOID, vec![0; 280])]);
    let source = listed_file(vec![info("A"), tracks(), wide_void, clusters()]);
    let mut edits = named(2, "Second");
    edits.title = Edit::Set("A new title".to_owned());

    every_stop_reads_old_or_new(&source, &edits);
}

#[test]
fn a_write_torn_at_a_block_boundary_leaves_the_old_or_the_new_values() {
    let dir = tempfile::tempdir().unwrap();
    let edits = [
        sweeping_edits(dir.path()),
        named(2, "Second"),
        titled("B"),
        InPlaceEdits {
            tracks: vec![track_edit(1, flags(&[(TrackFlag::Default, false)]))],
            ..InPlaceEdits::default()
        },
    ];
    for pad in (0..1100).step_by(97) {
        for private in [0, 900] {
            let source = sweeping_file(pad, private);
            for edits in &edits {
                for block in [512, 4096] {
                    every_tear_reads_old_or_new(&source, edits, block);
                }
            }
        }
    }
}

/// Edits a copy of `source` by `edits` and stops after each of its writes
/// in turn. Asserts that every stop leaves a file that reads with the old
/// values or the new ones, and whose positions check
pub(super) fn every_stop_reads_old_or_new(source: &[u8], edits: &InPlaceEdits) {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), source);
    let plan = plan(&path, edits).unwrap();
    let writes = writes_of(&plan).len();
    for done in 0..=writes {
        let state = file_after(source, &plan, done, 0);
        reads_old_or_new(source, &plan, &state, done, &format!("after {done} writes"));
    }
}

/// Edits a copy of `source` by `edits` and tears each write at each
/// boundary of `block` bytes inside it. Asserts what
/// `every_stop_reads_old_or_new` does of each torn file
pub(super) fn every_tear_reads_old_or_new(source: &[u8], edits: &InPlaceEdits, block: u64) {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), source);
    let plan = plan(&path, edits).unwrap();
    for (done, write) in writes_of(&plan).into_iter().enumerate() {
        let end = write.at + write.length();
        let boundaries = (write.at / block + 1) * block..end;
        for boundary in boundaries.step_by(block as usize) {
            let state = file_after(source, &plan, done, (boundary - write.at) as usize);
            let label = format!("write {done} at {} torn at {boundary}", write.at);
            reads_old_or_new(source, &plan, &state, done, &label);
        }
    }
}

/// Asserts that `state`, the file `source` partway through `plan`, reads
/// with the values of `source` or those `plan` makes. `done` writes are
/// whole
fn reads_old_or_new(source: &[u8], plan: &Plan, state: &[u8], done: usize, label: &str) {
    let dir = tempfile::tempdir().unwrap();
    let old = identify(&written(dir.path(), source)).unwrap();
    let final_state = file_after(source, plan, writes_of(plan).len(), 0);
    let new = identify(&written(dir.path(), &final_state)).unwrap();
    let path = written(dir.path(), state);
    let read = identify(&path).unwrap_or_else(|e| panic!("{label}: {e}"));

    assert!(
        [&old.title, &new.title].contains(&&read.title),
        "{label}: {:?}",
        read.title
    );
    assert!(
        old_or_new(&old.tracks, &new.tracks, &read.tracks),
        "{label}: {:?}",
        read.tracks
    );
    let attachments = |identity: &Identity| -> Vec<(Option<String>, Option<u64>)> {
        (identity.attachments.iter())
            .map(|a| (a.name.clone(), a.size))
            .collect()
    };
    assert!(
        old_or_new(&attachments(&old), &attachments(&new), &attachments(&read)),
        "{label}: {:?}",
        attachments(&read)
    );

    // until the Segment's size is written, the bytes past it are not part
    // of the file
    let layout = layout_of(&written(dir.path(), source));
    let segment_sized = (writes_of(plan).iter()).position(|w| w.at == layout.segment.at);
    match check(&path) {
        Ok(_) => {}
        Err(Error::Format(reason)) if segment_sized.is_some_and(|sized| done <= sized) => {
            assert!(
                reason.starts_with("the Segment ends at byte"),
                "{label}: {reason}"
            );
        }
        Err(error) => panic!("{label}: {error}"),
    }
}

/// Whether `read` is `old` or `new`. A stop between the new instance of a
/// master and the Void over the old one leaves both, and a read lists the
/// entries of both
fn old_or_new<T: PartialEq + Clone>(old: &[T], new: &[T], read: &[T]) -> bool {
    let both = [old, new].concat();
    let both_new_first = [new, old].concat();

    read == old || read == new || read == both || read == both_new_first
}

#[test]
fn a_value_that_spans_two_blocks_moves_rather_than_tear() {
    let source = listed_file(vec![info(&"A".repeat(1500)), tracks(), clusters()]);

    every_tear_reads_old_or_new(&source, &titled(&"B".repeat(1500)), 512);
}

#[test]
fn an_edit_that_appends_to_a_file_cut_inside_its_last_cluster_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let segment = segment_of(
        &[id::INFO, id::TRACKS],
        40,
        vec![info("A"), tracks(), clusters()],
    );
    let mut bytes = ebml_header("matroska", 4, 8).bytes();
    bytes.extend(Element::Unsized(id::SEGMENT, segment).bytes());
    bytes.truncate(bytes.len() - 3);
    let path = written(dir.path(), &bytes);

    let title = "a title longer than the Void after the SeekHead holds";
    let refused = edit_in_place(&path, &titled(title), &mut |_| {});
    assert!(
        matches!(&refused, Err(Error::Format(reason)) if reason.contains("past the end of the file")),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn a_sync_parts_the_segment_size_from_the_seek_heads() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters()]),
    );
    let title = "a title longer than the Void after the SeekHead holds";
    let plan = plan(&path, &titled(title)).unwrap();
    let segment_at = layout_of(&path).segment.at;

    let sized = (plan.steps.iter())
        .position(|step| matches!(step, Step::Write(write) if write.at == segment_at))
        .expect("the Segment's size is written");
    assert_eq!(plan.steps[sized + 1], Step::Sync);
}

#[test]
fn a_matroska_file_inside_a_void_lends_the_file_none_of_its_elements() {
    let dir = tempfile::tempdir().unwrap();
    let inner_tags = Element::Master(id::TAGS, vec![tag(Vec::new(), &[("FOREIGN", "yes")])]);
    let inner = matroska(vec![info("Inner"), tracks(), clusters(), inner_tags]);
    let void = Element::Data(id::VOID, inner);
    let source = listed_file(vec![info("A"), tracks(), clusters(), chapter_tags(), void]);
    let path = written(dir.path(), &source);
    let layout = layout_of(&path);
    assert_eq!(layout.all(id::INFO).count(), 1, "the file's own Info alone");
    assert_eq!(layout.all(id::TAGS).count(), 1, "the file's own Tags alone");
    let edits = InPlaceEdits {
        drop_chapters: true,
        ..InPlaceEdits::default()
    };

    edited(&path, &edits);
    // the one Tag named a chapter
    assert_eq!(
        layout_of(&path).all(id::TAGS).count(),
        0,
        "no Tags merged in"
    );
}
