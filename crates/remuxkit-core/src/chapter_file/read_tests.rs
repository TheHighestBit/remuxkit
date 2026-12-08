use std::path::PathBuf;
use std::time::Duration;

use muxkit::ChapterShape;

use super::{ChapterFileError, read, xml_of};
use crate::probe::SourceChapters;

const TWO_CHAPTERS: &str =
    "CHAPTER01=00:00:00.000\nCHAPTER01NAME=Caf\u{e9}\nCHAPTER02=00:01:00.500\n";

/// The chapters of `TWO_CHAPTERS` as Matroska's chapter XML
const TWO_CHAPTERS_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
     <Chapters>\n  <EditionEntry>\n    \
     <ChapterAtom>\n      <ChapterTimeStart>00:00:00.000</ChapterTimeStart>\n      \
     <ChapterDisplay><ChapterString>Caf\u{e9}</ChapterString></ChapterDisplay>\n    \
     </ChapterAtom>\n    \
     <ChapterAtom><ChapterTimeStart>00:01:00.500</ChapterTimeStart></ChapterAtom>\n  \
     </EditionEntry>\n</Chapters>\n";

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

/// A chapter file whose text starts with `<` is Matroska's chapter XML, in
/// each encoding a text is read in. It states the chapters that the text
/// format states of the same times and names
#[test]
fn a_text_that_starts_with_an_angle_bracket_is_read_as_chapter_xml() {
    let dir = tempfile::tempdir().unwrap();
    let with_mark: Vec<u8> = [&[0xEF, 0xBB, 0xBF], TWO_CHAPTERS_XML.as_bytes()].concat();
    let encodings = [
        TWO_CHAPTERS_XML.as_bytes().to_vec(),
        with_mark,
        utf16(TWO_CHAPTERS_XML, [0xFF, 0xFE], u16::to_le_bytes),
        utf16(TWO_CHAPTERS_XML, [0xFE, 0xFF], u16::to_be_bytes),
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

/// The XML written of a file's chapters is a chapter file of its own. It
/// states those chapters whole, each with the UID it had
#[test]
fn the_xml_written_of_a_files_chapters_reads_back_as_those_chapters() {
    let dir = tempfile::tempdir().unwrap();
    let file = read(&file_of(&dir, TWO_CHAPTERS.as_bytes())).unwrap();

    let written = xml_of(&file.chapters);

    assert_eq!(read(&file_of(&dir, written.as_bytes())).unwrap(), file);
}

/// A text that starts with `<` is held to be XML, so what is wrong with it
/// is said of XML and not of a line of the text format
#[test]
fn an_xml_file_of_something_other_than_chapters_is_refused_as_xml() {
    let dir = tempfile::tempdir().unwrap();

    let refused = read(&file_of(&dir, b"\n<Tags><Tag/></Tags>\n")).unwrap_err();

    assert!(
        matches!(&refused, ChapterFileError::XmlRoot { name } if name == "Tags"),
        "{refused:?}"
    );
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
