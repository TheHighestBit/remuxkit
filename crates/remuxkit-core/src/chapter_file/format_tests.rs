use std::path::Path;

use muxkit::testing::Element;
use muxkit::{Chapters, id};

use super::{ChapterFileFormat, text_of, written, xml_of};
use crate::testing::chapter_file;

#[test]
fn a_chapter_file_is_xml_where_its_name_ends_in_xml_and_text_elsewhere() {
    let format = |name: &str| ChapterFileFormat::written_at(Path::new(name));

    assert_eq!(format("list.xml"), ChapterFileFormat::Xml);
    assert_eq!(format("dir.d/Film.chapters.XML"), ChapterFileFormat::Xml);
    assert_eq!(format("list.txt"), ChapterFileFormat::Text);
    assert_eq!(format("list"), ChapterFileFormat::Text);
    assert_eq!(format("list.xml.txt"), ChapterFileFormat::Text);
    assert_eq!(format("dir.xml/list"), ChapterFileFormat::Text);
}

/// The text format states a time and a name for each chapter of one list.
/// Two editions are more than that, and XML states them
#[test]
fn chapters_that_are_no_plain_list_are_written_as_xml_alone() {
    let plain = chapter_file(&[(0, "Start"), (90, "End")]).chapters;
    let atom = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(id::CHAPTER_UID, 1),
            Element::uint(id::CHAPTER_TIME_START, 0),
        ],
    );
    let edition = Element::Master(id::EDITION_ENTRY, vec![atom]);
    let two_editions = Element::Master(id::CHAPTERS, vec![edition.clone(), edition]);
    let two_editions = Chapters::from_source(&two_editions.data()).unwrap();

    let text = written(&plain, ChapterFileFormat::Text);
    let two_lines_each = "CHAPTER01=00:00:00.000\nCHAPTER01NAME=Start\n\
                          CHAPTER02=00:01:30.000\nCHAPTER02NAME=End\n";
    assert_eq!(text.as_deref(), Some(two_lines_each));
    assert_eq!(
        written(&plain, ChapterFileFormat::Xml),
        Some(xml_of(&plain))
    );
    assert_eq!(written(&two_editions, ChapterFileFormat::Text), None);
    assert_eq!(
        written(&two_editions, ChapterFileFormat::Xml),
        Some(xml_of(&two_editions))
    );

    let muxkit::ChapterShape::Plain(list) = plain.shape() else {
        panic!("a plain list");
    };
    assert_eq!(text, Some(text_of(&list)));
}
