use std::path::PathBuf;
use std::time::Duration;

use muxkit::ChapterShape;

use super::{ChapterFileError, read};
use crate::probe::SourceChapters;

const TWO_CHAPTERS: &str =
    "CHAPTER01=00:00:00.000\nCHAPTER01NAME=Caf\u{e9}\nCHAPTER02=00:01:00.500\n";

/// A file of `bytes` in `dir`
fn file_of(dir: &tempfile::TempDir, bytes: &[u8]) -> PathBuf {
    let path = dir.path().join("list.txt");
    std::fs::write(&path, bytes).unwrap();

    path
}

/// The time and the name of each chapter of a plain list
fn times_and_names(shape: &ChapterShape) -> Vec<(Duration, &str)> {
    let ChapterShape::Plain(chapters) = shape else {
        panic!("no plain list: {shape:?}");
    };
    let chapters = chapters.iter();

    chapters
        .map(|chapter| (chapter.start, chapter.name.as_str()))
        .collect()
}

fn utf16(text: &str, mark: [u8; 2], bytes_of: fn(u16) -> [u8; 2]) -> Vec<u8> {
    let units = text.encode_utf16().flat_map(bytes_of);

    mark.into_iter().chain(units).collect()
}

#[test]
fn a_text_file_states_a_plain_list_of_chapters_with_a_uid_each() {
    let dir = tempfile::tempdir().unwrap();

    let file = read(&file_of(&dir, TWO_CHAPTERS.as_bytes())).unwrap();

    let shape = file.chapters.shape();
    let expected = [
        (Duration::ZERO, "Caf\u{e9}"),
        (Duration::from_millis(60_500), ""),
    ];
    assert_eq!(times_and_names(&shape), expected);
    let ChapterShape::Plain(chapters) = &shape else {
        unreachable!()
    };
    assert_ne!(chapters[0].uid, chapters[1].uid);
    assert!(chapters.iter().all(|chapter| chapter.uid != 0));
}

#[test]
fn a_files_chapters_are_listed_as_a_probe_lists_those_of_a_file() {
    let dir = tempfile::tempdir().unwrap();

    let file = read(&file_of(&dir, TWO_CHAPTERS.as_bytes())).unwrap();

    let SourceChapters::Plain(listed) = file.listed() else {
        panic!("no plain list");
    };
    let stated: Vec<(u64, &str)> = (listed.iter())
        .map(|chapter| (chapter.nanos, chapter.name.as_str()))
        .collect();
    assert_eq!(stated, [(0, "Caf\u{e9}"), (60_500_000_000, "")]);
    assert!(listed.iter().all(|chapter| chapter.uid.is_some()));
}

#[test]
fn a_text_reads_alike_as_utf8_with_or_without_a_mark_and_as_utf16_behind_one() {
    let dir = tempfile::tempdir().unwrap();
    let with_mark: Vec<u8> = [&[0xEF, 0xBB, 0xBF], TWO_CHAPTERS.as_bytes()].concat();
    let encodings = [
        TWO_CHAPTERS.as_bytes().to_vec(),
        with_mark,
        utf16(TWO_CHAPTERS, [0xFF, 0xFE], u16::to_le_bytes),
        utf16(TWO_CHAPTERS, [0xFE, 0xFF], u16::to_be_bytes),
    ];

    for bytes in encodings {
        let file = read(&file_of(&dir, &bytes)).unwrap();
        let expected = [
            (Duration::ZERO, "Caf\u{e9}"),
            (Duration::from_millis(60_500), ""),
        ];
        assert_eq!(times_and_names(&file.chapters.shape()), expected);
    }
}

#[test]
fn a_text_in_another_encoding_is_refused_and_none_is_guessed() {
    let dir = tempfile::tempdir().unwrap();
    // the name's last letter as Latin-1 codes it, and UTF-16 without a mark
    let latin1 = b"CHAPTER01=00:00:00.000\nCHAPTER01NAME=Caf\xE9\n".to_vec();
    let without_mark: Vec<u8> = utf16(TWO_CHAPTERS, [0xFF, 0xFE], u16::to_le_bytes)[2..].to_vec();

    for bytes in [latin1, without_mark] {
        let refused = read(&file_of(&dir, &bytes)).unwrap_err();
        assert!(matches!(refused, ChapterFileError::Encoding), "{refused:?}");
    }
}

#[test]
fn a_file_that_is_not_there_is_refused() {
    let dir = tempfile::tempdir().unwrap();

    let refused = read(&dir.path().join("none.txt")).unwrap_err();

    assert!(matches!(refused, ChapterFileError::Io(_)), "{refused:?}");
}
