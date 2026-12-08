use super::super::id;
use super::super::{Chapters, Error};
use super::chapter_list_tests::{
    LONG_NAME, at_each_stop, chapter, chapter_fields, chapters_listed_and_not, chapters_of,
    checked_film, data_of, doc_type_version, film, rows_of, tag_titles, times_and_names,
    two_chapters,
};
use super::test_files::{
    clusters, edited, every_stop_reads_old_or_new, info, listed_file, segment_of, text, top_level,
    tracks, written,
};
use super::{ChapterEdit, InPlaceEdits, edit_in_place};
use crate::test_media_type;
use crate::testing::{Element, ebml_header};

fn replaced_by(chapters: &Element) -> InPlaceEdits {
    let chapters = Chapters::from_source(&chapters.data()).unwrap();

    InPlaceEdits {
        chapters: ChapterEdit::Element(chapters),
        ..InPlaceEdits::default()
    }
}

/// Chapters of one edition, UID 70: chapter 8 at 5 seconds without a
/// name, and chapter 20, `name` at 20 seconds
fn other_chapters(name: &str) -> Element {
    let (unnamed, _) = chapter_fields(8, 5, "");
    let edition = vec![
        Element::uint(id::EDITION_UID, 70),
        Element::Master(id::CHAPTER_ATOM, unnamed),
        chapter(20, 20, name),
    ];

    Element::Master(
        id::CHAPTERS,
        vec![Element::Master(id::EDITION_ENTRY, edition)],
    )
}

/// The file's chapter 8 has a name, and the new chapter 8 has none: the
/// file's Chapters give the new ones nothing. Of the Tags, those of the
/// new chapters stay. The file's edition and its chapter 9 are gone, and
/// their Tags with them
#[test]
fn chapters_are_written_as_they_are_given_in_place_of_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), &film());
    let new = other_chapters("Trois");

    edited(&path, &replaced_by(&new));

    assert_eq!(data_of(&path, id::CHAPTERS), new.data());
    assert_eq!(chapters_listed_and_not(&path), (1, 0));
    assert_eq!(tag_titles(&path), ["of chapter 8", "of the track"]);
}

#[test]
fn chapters_are_given_to_a_file_without_any() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(
        dir.path(),
        &listed_file(vec![info("A"), tracks(), clusters()]),
    );

    edited(&path, &replaced_by(&two_chapters()));

    assert_eq!(rows_of(&path), times_and_names(&[(0, "One"), (60, "Two")]));
    assert_eq!(chapters_listed_and_not(&path), (1, 0));
}

#[test]
fn chapters_the_file_holds_already_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = film();
    let path = written(dir.path(), &file);

    let own = replaced_by(&two_chapters());
    edit_in_place(&path, &own, test_media_type, &mut |_| {}).unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), file);
}

/// Chapters without an edition are `ChapterEdit::Drop`: the file's go, and
/// with them each Tag of a chapter or of an edition
#[test]
fn chapters_without_an_edition_take_the_files_chapters_and_their_tags_away() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), &film());

    edited(&path, &replaced_by(&Element::Master(id::CHAPTERS, vec![])));

    assert!(!top_level(&path).contains(&id::CHAPTERS));
    assert_eq!(tag_titles(&path), ["of the track"]);
}

/// The file's Chapters start with a CRC-32, so the new ones start with
/// the CRC-32 of their own data (RFC 8794, 11.3.1). The file's Chapters do
/// not match theirs. Nothing of them is written again, so they go all the
/// same
#[test]
fn chapters_in_place_of_checked_ones_start_with_a_crc_32_of_their_own() {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), &checked_film(&[id::CHAPTERS]));
    let new = other_chapters("Trois");

    edited(&path, &replaced_by(&new));

    let chapters = data_of(&path, id::CHAPTERS);
    let crc = [
        &[0xBF, 0x84][..],
        &crc32fast::hash(&new.data()).to_le_bytes(),
    ]
    .concat();
    assert_eq!(chapters, [crc, new.data()].concat());
}

/// A stop leaves the file with its old Chapters, with the new ones, or
/// with both, and a SeekHead lists one of the two. The same edit then
/// finishes what the stop left: one Chapters that a SeekHead lists, and
/// one Tags with each Tag that stays once. The longer name makes Chapters
/// that do not fit over the file's
#[test]
fn a_stop_at_any_write_of_new_chapters_leaves_the_old_chapters_or_the_new() {
    for name in ["3", LONG_NAME] {
        let source = film();
        let edits = replaced_by(&other_chapters(name));
        every_stop_reads_old_or_new(&source, &edits);

        let old = times_and_names(&[(0, "One"), (60, "Two")]);
        let new = times_and_names(&[(5, ""), (20, name)]);
        at_each_stop(&source, &edits, |stopped, done| {
            let read = rows_of(stopped);
            assert!(read == old || read == new, "after {done} writes: {read:?}");

            edited(stopped, &edits);
            assert_eq!(rows_of(stopped), new, "edited again after {done} writes");
            assert_eq!(chapters_listed_and_not(stopped), (1, 0), "{done} writes");
            assert_eq!(
                tag_titles(stopped),
                ["of chapter 8", "of the track"],
                "edited again after {done} writes"
            );
        });
    }
}

/// A ChapLanguageBCP47 is an element of Matroska version 4 (RFC 9559,
/// 5.1.7.1.4.12). The file's chapter 8 has one. New chapters with one for
/// that chapter alone add nothing of version 4, and a second chapter with
/// one does
#[test]
fn new_chapters_raise_the_doc_type_version_to_4_where_they_add_a_bcp_47_language() {
    let with_bcp47 = |uid: u64, secs: u64, name: &str| {
        let (mut fields, mut display) = chapter_fields(uid, secs, name);
        display.push(text(id::CHAP_LANGUAGE_BCP47, "en"));
        fields.push(Element::Master(id::CHAPTER_DISPLAY, display));

        Element::Master(id::CHAPTER_ATOM, fields)
    };
    let mut version_2 = ebml_header("matroska", 2, 8).bytes();
    let of_file = chapters_of(vec![with_bcp47(8, 0, "One")]);
    let file = listed_file(vec![info("A"), tracks(), of_file, clusters()]);
    version_2.extend(&file[ebml_header("matroska", 4, 8).bytes().len()..]);

    let cases = [
        (chapters_of(vec![with_bcp47(8, 5, "Uno")]), 2),
        (
            chapters_of(vec![chapter(8, 0, "One"), chapter(9, 60, "Two")]),
            2,
        ),
        (
            chapters_of(vec![with_bcp47(8, 0, "One"), with_bcp47(9, 60, "Two")]),
            4,
        ),
    ];

    for (place, (new, expected)) in cases.into_iter().enumerate() {
        let dir = tempfile::tempdir().unwrap();
        let path = written(dir.path(), &version_2);

        edited(&path, &replaced_by(&new));

        assert_eq!(doc_type_version(&path), expected, "case {place}");
    }
}

/// Bytes that are no element lie between the clusters and the Chapters,
/// which no SeekHead lists. So only the search of the file's end for the
/// ID of a Chapters finds them. An edit writes no such element, and new
/// Chapters would stand beside them, so the edit is refused
#[test]
fn chapters_only_the_search_of_the_files_end_finds_give_way_to_no_new_chapters() {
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
    let before = std::fs::read(&path).unwrap();

    let edits = replaced_by(&other_chapters("Trois"));
    let result = edit_in_place(&path, &edits, test_media_type, &mut |_| {});

    assert!(matches!(result, Err(Error::Format(_))));
    assert_eq!(std::fs::read(&path).unwrap(), before);
}
