use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::super::check::check;
use super::super::ebml::Header;
use super::super::id::{self, Id};
use super::super::layout::Layout;
use super::super::{
    Edit, EntryEdits, Error, Language, TrackFlag, check_edited_positions, identify,
};
use super::writes::{Piece, Plan, Step, Write};
use super::{DeletedAttachment, InPlaceEdits, TrackEdit, edit_in_place, plan};
use crate::matroska::Identity;
use crate::matroska::test_media_type;
use crate::testing::{Element, cluster, matroska, seek_head, simple_block, tag, track_entry};

/// A title longer than any room ahead of the clusters of `listed_file`
/// holds. Its Info goes past the end of the Segment, as
/// `an_element_no_void_holds_goes_to_the_end_of_the_segment` checks
pub(super) const TITLE_NO_FRONT_ROOM_HOLDS: &str = concat!(
    "a title longer than the Void after the SeekHead holds, longer than the ",
    "Void and the old Info together, and longer than the Void, the old Info ",
    "and the old Tracks together, so nothing ahead of the clusters holds it",
);

pub(super) const CHAPTER_UID: Id = 0x73C4;
pub(super) const CHAPTER_TIME_START: Id = 0x91;
pub(super) const EDITION_UID: Id = 0x45BC;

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
pub(super) fn tracks_with_private(private: usize) -> Element {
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
pub(super) fn chapter_tags() -> Element {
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
    edit_in_place(path, edits, test_media_type, &mut |_| {}).unwrap();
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

/// The language an edit sets: its ISO 639-2 code and its BCP 47 tag
pub(super) fn language(iso_639_2: &str, bcp47: &str) -> Language {
    Language {
        iso_639_2: iso_639_2.to_owned(),
        bcp47: bcp47.to_owned(),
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

/// The IDs of the Segment's children of the file at `path`, in file order,
/// up to the first that cannot be read whole
pub(super) fn top_level(path: &Path) -> Vec<Id> {
    let bytes = std::fs::read(path).unwrap();
    let ebml = Header::parse(&bytes).unwrap();
    let segment_at = ebml.len() + ebml.size.unwrap() as usize;
    let segment = Header::parse(&bytes[segment_at..]).unwrap();
    let mut at = segment_at + segment.len();
    let mut ids = Vec::new();
    while let Ok(header) = Header::parse(&bytes[at.min(bytes.len())..]) {
        let end = header.size.map(|size| at + header.len() + size as usize);
        let Some(end) = end.filter(|end| *end <= bytes.len()) else {
            break;
        };

        ids.push(header.id);
        at = end;
    }

    ids
}

/// The writes of `plan`
pub(super) fn writes_of(plan: &Plan) -> Vec<&Write> {
    plan.writes().collect()
}

/// The bytes `write` puts at its place in `file`, as the file is before it
fn bytes_of(write: &Write, file: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for piece in &write.pieces {
        match piece {
            Piece::Bytes(data) => bytes.extend(data),
            Piece::Kept { from, length } => {
                bytes.extend(&file[*from as usize..][..*length as usize]);
            }
            Piece::Attached { path, .. } => bytes.extend(std::fs::read(path).unwrap()),
        }
    }

    bytes
}

/// The file `original` after the first `done` writes of `plan`, and the
/// first `torn` bytes of the write after them. A kept piece reads the file
/// as the writes before it left it. A cut follows the writes before it
pub(super) fn file_after(original: &[u8], plan: &Plan, done: usize, torn: usize) -> Vec<u8> {
    let mut file = original.to_vec();
    let total = plan.writes().count();
    let mut count = 0;
    for step in &plan.steps {
        let write = match step {
            Step::Write(write) => write,
            Step::Truncate(length) => {
                if count < done || (count == done && (torn > 0 || done == total)) {
                    file.resize(*length as usize, 0);
                }

                continue;
            }
            Step::Sync => continue,
        };

        let taken = match count {
            _ if count < done => usize::MAX,
            _ if count == done => torn,
            _ => break,
        };
        let bytes = bytes_of(write, &file);
        let taken = taken.min(bytes.len());
        let at = write.at as usize;
        if file.len() < at + taken {
            file.resize(at + taken, 0);
        }

        file[at..at + taken].copy_from_slice(&bytes[..taken]);
        count += 1;
    }

    file
}

/// Edits a copy of `source` by `edits` and stops after each of its writes
/// in turn. Asserts that every stop leaves a file that reads with the old
/// values or the new ones, and whose positions check
pub(super) fn every_stop_reads_old_or_new(source: &[u8], edits: &InPlaceEdits) {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), source);
    let plan = plan(&path, edits, test_media_type).unwrap();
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
    let plan = plan(&path, edits, test_media_type).unwrap();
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
    // of the file. Nor are those a cut that follows a shrunk Segment takes
    let layout = layout_of(&written(dir.path(), source));
    let segment_sized = (writes_of(plan).iter()).position(|w| w.at == layout.segment.at);
    let before_a_cut = cuts_after(plan).contains(&done);
    match check(&path) {
        Ok(_) => {}
        Err(Error::Format(reason))
            if before_a_cut || segment_sized.is_some_and(|sized| done <= sized) =>
        {
            assert!(
                reason.starts_with("the Segment ends at byte"),
                "{label}: {reason}"
            );
        }
        Err(error) => panic!("{label}: {error}"),
    }
}

/// How many writes of `plan` come before each of its cuts
fn cuts_after(plan: &Plan) -> Vec<usize> {
    let mut writes = 0;
    let mut cuts = Vec::new();
    for step in &plan.steps {
        match step {
            Step::Write(_) => writes += 1,
            Step::Truncate(_) => cuts.push(writes),
            Step::Sync => {}
        }
    }

    cuts
}

/// Whether `read` is `old` or `new`. A stop between the new instance of a
/// master and the Void over the old one leaves both, and a read lists the
/// entries of both
fn old_or_new<T: PartialEq + Clone>(old: &[T], new: &[T], read: &[T]) -> bool {
    let both = [old, new].concat();
    let both_new_first = [new, old].concat();

    read == old || read == new || read == both || read == both_new_first
}

/// A SeekHead of `entries` whose positions take as few bytes as they need
pub(super) fn short_seek_head(entries: &[(Id, u64)]) -> Element {
    let seeks = entries.iter().map(|(target, position)| {
        Element::Master(
            id::SEEK,
            vec![
                Element::Data(id::SEEK_ID, target.to_be_bytes().to_vec()),
                Element::uint(id::SEEK_POSITION, *position),
            ],
        )
    });
    Element::Master(id::SEEK_HEAD, seeks.collect())
}

/// A file of `elements` behind a SeekHead whose positions take as few
/// bytes as they need. It lists each element of the IDs in `listed`. A
/// Void of `room` bytes follows the SeekHead, none for 0
pub(super) fn short_listed_file(listed: &[Id], room: usize, elements: Vec<Element>) -> Vec<u8> {
    let mut entries: Vec<(Id, u64)> = Vec::new();
    // the positions settle once the SeekHead's length does
    for _ in 0..4 {
        let mut at = short_seek_head(&entries).bytes().len() + room;
        entries.clear();
        for element in &elements {
            if listed.contains(&element.id()) {
                entries.push((element.id(), at as u64));
            }

            at += element.bytes().len();
        }
    }

    let mut segment = vec![short_seek_head(&entries)];
    if room > 0 {
        segment.push(void(room));
    }

    segment.extend(elements);
    matroska(segment)
}
