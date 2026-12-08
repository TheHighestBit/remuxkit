use std::path::Path;
use std::time::Duration;

use super::super::ebml::{Header, children, read_uint};
use super::super::id::{self, Id};
use super::super::{ChapterRow, ChapterShape, Error, identify};
use super::test_files::{
    clusters, edited, every_stop_reads_old_or_new, file_after, info, layout_of, listed_file,
    segment_of, text, top_level, tracks, writes_of, written,
};
use super::{ChapterEdit, InPlaceEdits, edit_in_place, plan};
use crate::test_media_type;
use crate::testing::{Element, cluster, ebml_header, matroska, simple_block, tag};

/// A name that takes more bytes than the Chapters of `two_chapters`, so
/// the Chapters that hold it do not fit over them
pub(super) const LONG_NAME: &str =
    "A name that takes more bytes than the Chapters it is written over, by far";

fn row(uid: impl Into<Option<u64>>, secs: u64, name: &str) -> ChapterRow {
    ChapterRow {
        uid: uid.into(),
        start: Duration::from_secs(secs),
        name: name.to_owned(),
    }
}

fn listed(rows: Vec<ChapterRow>) -> InPlaceEdits {
    InPlaceEdits {
        chapters: ChapterEdit::List(rows),
        ..InPlaceEdits::default()
    }
}

/// The fields of a chapter `uid` that starts at `secs` seconds, and its
/// ChapterDisplay with `name` in English
pub(super) fn chapter_fields(uid: u64, secs: u64, name: &str) -> (Vec<Element>, Vec<Element>) {
    let fields = vec![
        Element::uint(id::CHAPTER_UID, uid),
        Element::uint(id::CHAPTER_TIME_START, secs * 1_000_000_000),
    ];
    let display = vec![text(id::CHAP_STRING, name), text(id::CHAP_LANGUAGE, "eng")];

    (fields, display)
}

pub(super) fn chapter(uid: u64, secs: u64, name: &str) -> Element {
    let (mut fields, display) = chapter_fields(uid, secs, name);
    fields.push(Element::Master(id::CHAPTER_DISPLAY, display));

    Element::Master(id::CHAPTER_ATOM, fields)
}

/// Chapters of one edition, UID 7, with `chapters`
pub(super) fn chapters_of(chapters: Vec<Element>) -> Element {
    let mut edition = vec![Element::uint(id::EDITION_UID, 7)];
    edition.extend(chapters);

    Element::Master(
        id::CHAPTERS,
        vec![Element::Master(id::EDITION_ENTRY, edition)],
    )
}

/// Chapter 8, "One" at 0, and chapter 9, "Two" at a minute
pub(super) fn two_chapters() -> Element {
    chapters_of(vec![chapter(8, 0, "One"), chapter(9, 60, "Two")])
}

/// A Tag of each chapter of `two_chapters`, one of their edition and one
/// of track 101, each with a TITLE that says so
fn tags_of_all() -> Element {
    let of = |target: Id, uid: u64, title: &str| {
        tag(vec![Element::uint(target, uid)], &[("TITLE", title)])
    };

    Element::Master(
        id::TAGS,
        vec![
            of(id::TAG_CHAPTER_UID, 8, "of chapter 8"),
            of(id::TAG_CHAPTER_UID, 9, "of chapter 9"),
            of(id::TAG_EDITION_UID, 7, "of the edition"),
            of(id::TAG_TRACK_UID, 101, "of the track"),
        ],
    )
}

pub(super) fn film() -> Vec<u8> {
    listed_file(vec![
        info("A"),
        tracks(),
        two_chapters(),
        clusters(),
        tags_of_all(),
    ])
}

/// The UID, the start in seconds and the name of each chapter of the file
/// at `path`. Empty for a file without chapters
fn list_of(path: &Path) -> Vec<(u64, u64, String)> {
    match identify(path).unwrap().chapters {
        None => Vec::new(),
        Some(ChapterShape::Plain(list)) => {
            let listed = list.into_iter();
            listed
                .map(|chapter| (chapter.uid, chapter.start.as_secs(), chapter.name))
                .collect()
        }
        Some(other) => panic!("no plain list: {other:?}"),
    }
}

/// The list without its UIDs
pub(super) fn rows_of(path: &Path) -> Vec<(u64, String)> {
    let list = list_of(path).into_iter();

    list.map(|(_, secs, name)| (secs, name)).collect()
}

/// The data of the file's one element `id`
pub(super) fn data_of(path: &Path, id: Id) -> Vec<u8> {
    let layout = layout_of(path);
    let found: Vec<_> = layout.all(id).collect();
    let [element] = found[..] else {
        panic!("the file has {} elements {id:#x}", found.len());
    };
    let bytes = std::fs::read(path).unwrap();

    bytes[element.data_at() as usize..][..element.header.size.unwrap() as usize].to_vec()
}

/// The TITLE of each Tag of the file at `path`
pub(super) fn tag_titles(path: &Path) -> Vec<String> {
    let tags = data_of(path, id::TAGS);
    let mut titles = Vec::new();
    for tag in children(&tags).unwrap() {
        for simple in children(tag.data).unwrap() {
            if simple.header.id != id::SIMPLE_TAG {
                continue;
            }

            let fields = children(simple.data).unwrap();
            let value = fields.iter().find(|f| f.header.id == id::TAG_STRING);
            titles.extend(value.map(|value| String::from_utf8_lossy(value.data).into_owned()));
        }
    }

    titles
}

/// The count of the file's Chapters that a SeekHead lists, and of those
/// that none lists
pub(super) fn chapters_listed_and_not(path: &Path) -> (usize, usize) {
    let layout = layout_of(path);
    let listed = layout.all(id::CHAPTERS).filter(|c| layout.is_listed(*c));
    let listed = listed.count();

    (listed, layout.all(id::CHAPTERS).count() - listed)
}

/// Stops the edit of `source` by `edits` after each of its writes in turn,
/// from none of them to all. `at_stop` is given the file each stop left,
/// and the count of the writes done
pub(super) fn at_each_stop(
    source: &[u8],
    edits: &InPlaceEdits,
    mut at_stop: impl FnMut(&Path, usize),
) {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), source);
    let plan = plan(&path, edits, test_media_type).unwrap();
    for done in 0..=writes_of(&plan).len() {
        let stopped = written(dir.path(), &file_after(source, &plan, done, 0));
        at_stop(&stopped, done);
    }
}

pub(super) fn times_and_names(rows: &[(u64, &str)]) -> Vec<(u64, String)> {
    let rows = rows.iter();

    rows.map(|(secs, name)| (*secs, (*name).to_owned()))
        .collect()
}

pub(super) fn doc_type_version(path: &Path) -> u64 {
    let bytes = std::fs::read(path).unwrap();
    let ebml = Header::parse(&bytes).unwrap();
    let fields = children(&bytes[ebml.len()..][..ebml.size.unwrap() as usize]).unwrap();
    let version = fields.iter().find(|f| f.header.id == id::DOC_TYPE_VERSION);

    read_uint(version.unwrap().data).unwrap()
}

/// A row with a chapter's UID is that chapter, and a row without one is a
/// new chapter with a UID of its own. The rows are written in the order of
/// their times. Chapter 9 has no row, so it goes, and its Tag with it
#[test]
fn a_list_is_written_over_the_files_chapters_and_the_tags_of_the_chapters_it_holds_stay() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), &film());

    edited(
        &path,
        &listed(vec![row(None, 30, "New"), row(8, 5, "Opening")]),
    );

    let list = list_of(&path);
    assert_eq!(list[0], (8, 5, "Opening".to_owned()));
    assert_eq!((list[1].1, list[1].2.as_str()), (30, "New"));
    assert!(list.len() == 2 && ![0, 8, 9].contains(&list[1].0));
    assert_eq!(chapters_listed_and_not(&path), (1, 0));
    assert_eq!(
        tag_titles(&path),
        ["of chapter 8", "of the edition", "of the track"]
    );
}

/// The file's first Chapters are written where there is room, and a
/// SeekHead lists them. A chapter without a name is written too
#[test]
fn a_list_gives_chapters_to_a_file_without_any() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters()]),
    );

    edited(
        &path,
        &listed(vec![row(None, 0, "Start"), row(None, 90, "")]),
    );

    assert_eq!(rows_of(&path), times_and_names(&[(0, "Start"), (90, "")]));
    assert_eq!(chapters_listed_and_not(&path), (1, 0));
}

/// A list without a row is `ChapterEdit::Drop`: the Chapters go, and with
/// them each Tag of a chapter or of an edition
#[test]
fn a_list_without_a_row_takes_the_chapters_and_their_tags_away() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), &film());

    edited(&path, &listed(Vec::new()));

    assert!(!top_level(&path).contains(&id::CHAPTERS));
    assert_eq!(tag_titles(&path), ["of the track"]);
}

/// The rows state each chapter of the file with its UID, its time and its
/// name. Nothing is written then, also where the Chapters or their
/// EditionEntry do not match their CRC-32: no element changes
#[test]
fn a_list_the_file_holds_already_writes_nothing() {
    let files = [
        film(),
        checked_film(&[id::CHAPTERS]),
        checked_film(&[id::EDITION_ENTRY]),
    ];

    for file in files {
        let dir = tempfile::tempdir().unwrap();
        let path = written(dir.path(), &file);

        let own = listed(vec![row(9, 60, "Two"), row(8, 0, "One")]);
        edit_in_place(&path, &own, test_media_type, &mut |_| {}).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), file);
    }
}

/// A stop leaves the file with its old Chapters, with the new ones, or
/// with both, and a SeekHead lists one of the two. A read gives the listed
/// ones. The same edit then finishes what the stop left: one Chapters that
/// a SeekHead lists, and one Tags with each Tag that stays once
#[test]
fn a_stop_at_any_write_of_a_list_leaves_the_old_chapters_or_the_new() {
    for name in ["I", LONG_NAME] {
        let source = film();
        let edits = listed(vec![row(8, 5, name), row(None, 30, "New")]);
        every_stop_reads_old_or_new(&source, &edits);

        let old = times_and_names(&[(0, "One"), (60, "Two")]);
        let new = times_and_names(&[(5, name), (30, "New")]);
        at_each_stop(&source, &edits, |stopped, done| {
            let read = rows_of(stopped);
            assert!(read == old || read == new, "after {done} writes: {read:?}");

            edited(stopped, &edits);
            assert_eq!(rows_of(stopped), new, "edited again after {done} writes");
            assert_eq!(chapters_listed_and_not(stopped), (1, 0), "{done} writes");
            assert_eq!(
                tag_titles(stopped),
                ["of chapter 8", "of the edition", "of the track"],
                "edited again after {done} writes"
            );
        });
    }
}

/// A list is made from what a read of the file gives. So the edit writes
/// over the Chapters the read took, at any stop of an edit before it
#[test]
fn a_list_made_from_a_read_of_a_stopped_file_is_written_over_what_was_read() {
    let stopped_edit = listed(vec![row(8, 5, LONG_NAME), row(None, 30, "New")]);

    at_each_stop(&film(), &stopped_edit, |stopped, done| {
        let read = list_of(stopped);
        let renamed = read
            .iter()
            .map(|(uid, secs, _)| row(*uid, *secs, "Renamed"));
        let expected: Vec<(u64, String)> = (read.iter())
            .map(|(_, secs, _)| (*secs, "Renamed".to_owned()))
            .collect();

        edited(stopped, &listed(renamed.collect()));

        assert_eq!(rows_of(stopped), expected, "after {done} writes");
    });
}

/// The first Chapters of a file are appended, and a SeekHead lists them in
/// a later write. A stop between the two leaves Chapters that no SeekHead
/// lists. The same edit then leaves them listed, as the whole edit does
#[test]
fn a_first_list_that_stopped_is_finished_with_chapters_a_seek_head_lists() {
    let source = listed_file(vec![info("A"), tracks(), clusters()]);
    let edits = listed(vec![row(None, 0, "Start"), row(None, 90, "End")]);
    let new = times_and_names(&[(0, "Start"), (90, "End")]);
    let mut left_unlisted = false;

    at_each_stop(&source, &edits, |stopped, done| {
        let read = rows_of(stopped);
        assert!(
            read.is_empty() || read == new,
            "after {done} writes: {read:?}"
        );
        left_unlisted |= chapters_listed_and_not(stopped) == (0, 1);

        edited(stopped, &edits);
        assert_eq!(rows_of(stopped), new, "edited again after {done} writes");
        assert_eq!(chapters_listed_and_not(stopped), (1, 0), "{done} writes");
    });

    assert!(
        left_unlisted,
        "no stop left Chapters that no SeekHead lists"
    );
}

/// The SeekHead of this file lists no Chapters, so a stop leaves two that
/// none lists. A read takes the first of them, and so does the edit. The
/// edit leaves one Chapters, which the SeekHead lists
#[test]
fn a_list_over_chapters_no_seek_head_lists_is_finished_after_any_stop() {
    let source = matroska(segment_of(
        &[id::INFO, id::TRACKS, id::TAGS],
        40,
        vec![
            info("A"),
            tracks(),
            two_chapters(),
            clusters(),
            tags_of_all(),
        ],
    ));

    for name in ["I", LONG_NAME] {
        let edits = listed(vec![row(8, 5, name), row(9, 60, "Two")]);
        let old = times_and_names(&[(0, "One"), (60, "Two")]);
        let new = times_and_names(&[(5, name), (60, "Two")]);
        at_each_stop(&source, &edits, |stopped, done| {
            let read = rows_of(stopped);
            assert!(read == old || read == new, "after {done} writes: {read:?}");

            edited(stopped, &edits);
            assert_eq!(rows_of(stopped), new, "edited again after {done} writes");
            assert_eq!(chapters_listed_and_not(stopped), (1, 0), "{done} writes");
        });
    }
}

/// The file ends in a cluster of more than the 5 MiB that a read searches
/// for elements, so Chapters appended behind it are found by that search
/// alone until a SeekHead lists them. A stop leaves such Chapters, and an
/// edit writes no element that only the search found. The same edit still
/// writes its list over the listed Chapters, which a read takes. The
/// Chapters the stop left stay in the file, and no SeekHead lists them
#[test]
fn a_list_is_written_over_the_listed_chapters_beside_ones_only_the_search_finds() {
    let long_cluster = cluster(0, vec![simple_block(1, 0, &vec![1; (5 << 20) + 1000])]);
    let source = matroska(segment_of(
        &[id::INFO, id::TRACKS, id::CHAPTERS],
        40,
        vec![info("A"), tracks(), two_chapters(), long_cluster],
    ));
    let edits = listed(vec![row(8, 5, LONG_NAME), row(9, 60, "Two")]);
    let old = times_and_names(&[(0, "One"), (60, "Two")]);
    let new = times_and_names(&[(5, LONG_NAME), (60, "Two")]);
    let mut left_searched = false;

    at_each_stop(&source, &edits, |stopped, done| {
        let read = rows_of(stopped);
        assert!(read == old || read == new, "after {done} writes: {read:?}");
        let layout = layout_of(stopped);
        let searched = layout.all(id::CHAPTERS).any(|c| layout.is_searched(c));
        left_searched |= searched;

        edited(stopped, &edits);
        assert_eq!(rows_of(stopped), new, "edited again after {done} writes");
        assert_eq!(chapters_listed_and_not(stopped).0, 1, "{done} writes");
        let in_file = top_level(stopped).into_iter();
        let in_file = in_file.filter(|id| *id == id::CHAPTERS).count();
        assert_eq!(in_file, 1 + usize::from(searched), "{done} writes");
    });

    assert!(left_searched, "no stop left Chapters only the search finds");
}

/// Each master of `chapters`, a Chapters, starts with a CRC-32 of the rest
/// of its data (RFC 8794, 11.3.1): the Chapters, its EditionEntry, each
/// ChapterAtom and each ChapterDisplay
fn assert_crcs_hold(chapters: &[u8]) {
    let mut masters = vec![chapters];
    while let Some(data) = masters.pop() {
        let fields = children(data).unwrap();
        assert_eq!(fields[0].header.id, id::CRC_32);
        let rest = &data[fields[0].bytes.len()..];
        assert_eq!(fields[0].data, crc32fast::hash(rest).to_le_bytes());

        let inside = [id::EDITION_ENTRY, id::CHAPTER_ATOM, id::CHAPTER_DISPLAY];
        let nested = fields.iter().filter(|f| inside.contains(&f.header.id));
        masters.extend(nested.map(|master| master.data));
    }
}

/// `two_chapters`, each master with a CRC-32. The masters named in `wrong`
/// start with one that does not match: the Chapters, the EditionEntry, the
/// ChapterAtom of chapter 8, or its ChapterDisplay
fn checked_chapters(wrong: &[Id]) -> Element {
    let master = |id: Id, wrong_here: bool, mut children: Vec<Element>| match wrong_here {
        true => {
            children.insert(0, Element::Data(id::CRC_32, vec![1, 2, 3, 4]));
            Element::Master(id, children)
        }
        false => Element::Checked(id, children),
    };
    let wrong_in = |id: Id| wrong.contains(&id);
    let atom = |uid: u64, secs: u64, name: &str, wrong_here: bool| {
        let (mut fields, display) = chapter_fields(uid, secs, name);
        let wrong_display = wrong_here && wrong_in(id::CHAPTER_DISPLAY);
        fields.push(master(id::CHAPTER_DISPLAY, wrong_display, display));

        master(
            id::CHAPTER_ATOM,
            wrong_here && wrong_in(id::CHAPTER_ATOM),
            fields,
        )
    };
    let edition = vec![
        Element::uint(id::EDITION_UID, 7),
        atom(8, 0, "One", true),
        atom(9, 60, "Two", false),
    ];
    let edition = master(id::EDITION_ENTRY, wrong_in(id::EDITION_ENTRY), edition);

    master(id::CHAPTERS, wrong_in(id::CHAPTERS), vec![edition])
}

pub(super) fn checked_film(wrong: &[Id]) -> Vec<u8> {
    listed_file(vec![
        info("A"),
        tracks(),
        checked_chapters(wrong),
        clusters(),
    ])
}

/// Each master of these Chapters starts with a CRC-32 that matches. A
/// master the rows change has other data then, and the CRC-32 of that
/// data (RFC 8794, 11.3.1)
#[test]
fn an_edited_list_has_the_crc_32_of_each_master_counted_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), &checked_film(&[]));
    assert_crcs_hold(&data_of(&path, id::CHAPTERS));

    edited(
        &path,
        &listed(vec![row(8, 5, "Opening"), row(9, 60, "Two")]),
    );

    assert_eq!(
        rows_of(&path),
        [(5, "Opening".to_owned()), (60, "Two".to_owned())]
    );
    assert_crcs_hold(&data_of(&path, id::CHAPTERS));
}

/// Chapters of two editions are no plain list, so a list takes their
/// place whole. They start with a CRC-32, and the list's Chapters start
/// with the CRC-32 of their own data (RFC 8794, 11.3.1)
#[test]
fn a_list_over_checked_chapters_that_are_no_plain_list_starts_with_its_crc_32() {
    let edition = |uid: u64, chapter: Element| {
        Element::Master(
            id::EDITION_ENTRY,
            vec![Element::uint(id::EDITION_UID, uid), chapter],
        )
    };
    let two_editions = Element::Checked(
        id::CHAPTERS,
        vec![
            edition(7, chapter(8, 0, "One")),
            edition(17, chapter(18, 0, "Uno")),
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    let file = listed_file(vec![info("A"), tracks(), two_editions, clusters()]);
    let path = written(dir.path(), &file);

    edited(&path, &listed(vec![row(None, 5, "Opening")]));

    assert_eq!(rows_of(&path), times_and_names(&[(5, "Opening")]));
    let chapters = data_of(&path, id::CHAPTERS);
    let fields = children(&chapters).unwrap();
    assert_eq!(fields[0].header.id, id::CRC_32);
    let rest = &chapters[fields[0].bytes.len()..];
    assert_eq!(fields[0].data, crc32fast::hash(rest).to_le_bytes());
}

/// RFC 8794, 14.2: an element is changed in place only when it matches its
/// CRC-32. Each row here changes chapter 8 or its name, or neither. A
/// master that the rows leave as it is keeps its bytes, the CRC-32 that
/// does not match among them
#[test]
fn a_master_that_does_not_match_its_crc_32_is_changed_by_no_list() {
    let renamed = || vec![row(8, 0, "Opening"), row(9, 60, "Two")];
    let moved = || vec![row(8, 5, "One"), row(9, 60, "Two")];
    let other_renamed = || vec![row(8, 0, "One"), row(9, 60, "Second")];
    let cases = [
        (id::CHAPTERS, renamed(), false),
        (id::CHAPTERS, other_renamed(), false),
        (id::EDITION_ENTRY, renamed(), false),
        (id::EDITION_ENTRY, other_renamed(), false),
        (id::CHAPTER_ATOM, renamed(), false),
        (id::CHAPTER_ATOM, moved(), false),
        (id::CHAPTER_ATOM, other_renamed(), true),
        (id::CHAPTER_DISPLAY, renamed(), false),
        (id::CHAPTER_DISPLAY, moved(), true),
        (id::CHAPTER_DISPLAY, other_renamed(), true),
    ];

    for (wrong, rows, written_anyway) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = written(dir.path(), &checked_film(&[wrong]));
        let before = std::fs::read(&path).unwrap();
        let label = format!("{wrong:#x} does not match, {rows:?}");
        let expected: Vec<(u64, String)> = (rows.iter())
            .map(|row| (row.start.as_secs(), row.name.clone()))
            .collect();

        let result = edit_in_place(&path, &listed(rows), test_media_type, &mut |_| {});
        match written_anyway {
            true => {
                result.unwrap_or_else(|error| panic!("{label}: {error}"));
                assert_eq!(rows_of(&path), expected, "{label}");
                let chapters = data_of(&path, id::CHAPTERS);
                let wrong_crc = [0xBF, 0x84, 1, 2, 3, 4];
                let kept = chapters.windows(6).filter(|bytes| *bytes == wrong_crc);
                assert_eq!(kept.count(), 1, "{label}");
            }
            false => {
                assert!(matches!(result, Err(Error::Format(_))), "{label}");
                assert_eq!(std::fs::read(&path).unwrap(), before, "{label}");
            }
        }
    }
}

/// A name the rows add is written with a ChapLanguageBCP47, an element of
/// Matroska version 4 (RFC 9559, 5.1.7.1.4.12). A chapter that is moved
/// or renamed keeps the languages its name has, so nothing of version 4
/// is added. Chapter 8 states its language in both elements, chapter 9 in
/// the older one, and chapter 10 has no name
#[test]
fn a_list_raises_the_doc_type_version_to_4_where_it_adds_a_bcp_47_language() {
    let with_languages = |uid: u64, secs: u64, name: &str, bcp47: bool| {
        let (mut fields, mut display) = chapter_fields(uid, secs, name);
        if bcp47 {
            display.push(text(id::CHAP_LANGUAGE_BCP47, "en"));
        }
        fields.push(Element::Master(id::CHAPTER_DISPLAY, display));

        Element::Master(id::CHAPTER_ATOM, fields)
    };
    let (without_name, _) = chapter_fields(10, 120, "");
    let chapters = chapters_of(vec![
        with_languages(8, 0, "One", true),
        with_languages(9, 60, "Two", false),
        Element::Master(id::CHAPTER_ATOM, without_name),
    ]);
    let mut version_2 = ebml_header("matroska", 2, 8).bytes();
    let file = listed_file(vec![info("A"), tracks(), chapters, clusters()]);
    version_2.extend(&file[ebml_header("matroska", 4, 8).bytes().len()..]);

    let own = || vec![row(8, 0, "One"), row(9, 60, "Two"), row(10, 120, "")];
    let with = |place: usize, changed: ChapterRow| {
        let mut rows = own();
        match place < rows.len() {
            true => rows[place] = changed,
            false => rows.push(changed),
        }

        rows
    };
    let cases = [
        (with(0, row(8, 5, "Opening")), 2),
        (with(1, row(9, 65, "Second")), 2),
        (with(3, row(None, 90, "")), 2),
        (with(3, row(None, 90, "New")), 4),
        (with(2, row(10, 120, "Three")), 4),
    ];

    for (rows, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let path = written(dir.path(), &version_2);
        let label = format!("{rows:?}");

        edited(&path, &listed(rows));

        assert_eq!(doc_type_version(&path), expected, "{label}");
    }
}

/// Bytes that are no element lie between the clusters and the Chapters,
/// which no SeekHead lists. So only the search of the file's end for the
/// ID of a Chapters finds them. An edit writes no such element, and a
/// list of its own would stand beside them, so the edit is refused
#[test]
fn chapters_only_the_search_of_the_files_end_finds_are_changed_by_no_list() {
    let dir = tempfile::tempdir().unwrap();
    let segment = segment_of(
        &[id::INFO, id::TRACKS],
        40,
        vec![info("A"), tracks(), clusters()],
    );
    let mut bytes = ebml_header("matroska", 4, 8).bytes();
    bytes.extend(Element::Unsized(id::SEGMENT, segment).bytes());
    bytes.extend([0; 3]);
    bytes.extend(two_chapters().bytes());
    let path = written(dir.path(), &bytes);
    assert_eq!(rows_of(&path).len(), 2, "a read finds them");
    let before = std::fs::read(&path).unwrap();

    let rows = vec![row(8, 0, "Opening"), row(9, 60, "Two")];
    let result = edit_in_place(&path, &listed(rows), test_media_type, &mut |_| {});

    assert!(matches!(result, Err(Error::Format(_))));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
