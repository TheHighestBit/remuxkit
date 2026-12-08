//! The shape of a Chapters element: whether its chapters are a plain list
//! of times and names, or chapters an editor leaves as they are. The
//! elements are those of RFC 9559, 5.1.7

use std::time::Duration;

use muxkit::{ChapterShape, Chapters, PlainChapter};

use super::*;

pub(super) const EDITION_UID: u32 = 0x45BC;
pub(super) const EDITION_FLAG_DEFAULT: u32 = 0x45DB;
pub(super) const EDITION_FLAG_ORDERED: u32 = 0x45DD;
pub(super) const CHAPTER_STRING_UID: u32 = 0x5654;
pub(super) const CHAPTER_TIME_END: u32 = 0x92;
pub(super) const CHAPTER_FLAG_HIDDEN: u32 = 0x98;
pub(super) const CHAPTER_SEGMENT_UUID: u32 = 0x6E67;
pub(super) const CHAPTER_PHYSICAL_EQUIV: u32 = 0x63C3;
pub(super) const CHAPTER_DISPLAY: u32 = 0x80;
pub(super) const CHAP_STRING: u32 = 0x85;
pub(super) const CHAP_LANGUAGE: u32 = 0x437C;
pub(super) const CHAP_LANGUAGE_BCP47: u32 = 0x437D;
pub(super) const CHAP_COUNTRY: u32 = 0x437E;
pub(super) const CHAP_PROCESS: u32 = 0x6944;
// RFC 9559 has neither of these two. mkvmerge 100 writes an
// EditionFlagHidden and a ChapterFlagEnabled under these IDs
pub(super) const EDITION_FLAG_HIDDEN: u32 = 0x45BD;
pub(super) const CHAPTER_FLAG_ENABLED: u32 = 0x4598;
pub(super) const CHAPTER_TRACK: u32 = 0x8F;
// elements of Matroska version 5
pub(super) const EDITION_DISPLAY: u32 = 0x4520;
pub(super) const CHAPTER_SKIP_TYPE: u32 = 0x4588;

/// A ChapterAtom of `uid` that starts at `start` nanoseconds, then `rest`
pub(super) fn atom(uid: u64, start: u64, rest: Vec<Element>) -> Element {
    let mut fields = vec![
        Element::uint(CHAPTER_UID, uid),
        Element::uint(CHAPTER_TIME_START, start),
    ];
    fields.extend(rest);
    Element::Master(CHAPTER_ATOM, fields)
}

/// A ChapterDisplay of `name` in English
pub(super) fn display(name: &str) -> Element {
    Element::Master(
        CHAPTER_DISPLAY,
        vec![text(CHAP_STRING, name), text(CHAP_LANGUAGE, "eng")],
    )
}

pub(super) fn edition(fields: Vec<Element>) -> Element {
    Element::Master(EDITION_ENTRY, fields)
}

/// The shape of a Chapters element that holds `children`
fn shape_of(children: Vec<Element>) -> ChapterShape {
    let chapters = Element::Master(CHAPTERS, children).data();

    Chapters::from_source(&chapters).unwrap().shape()
}

/// A plain list of chapters, each given as its UID, its start in
/// nanoseconds and its name
fn plain(chapters: &[(u64, u64, &str)]) -> ChapterShape {
    let chapters = chapters.iter().map(|&(uid, start, name)| PlainChapter {
        uid,
        start: Duration::from_nanos(start),
        name: name.to_owned(),
    });

    ChapterShape::Plain(chapters.collect())
}

/// A ChapterTimeStart counts nanoseconds (RFC 9559, 5.1.7.1.4.3). A
/// chapter needs no ChapterDisplay, and such a chapter has no name. The
/// list keeps the order of the element, whatever the times
#[test]
fn one_edition_of_times_and_names_is_a_plain_list_in_the_elements_order() {
    let every_plain_field = vec![
        Element::uint(CHAPTER_TIME_END, 95_000_000_000),
        text(CHAPTER_STRING_UID, "middle"),
        Element::uint(CHAPTER_FLAG_HIDDEN, 0),
        Element::uint(CHAPTER_FLAG_ENABLED, 1),
        Element::uint(CHAPTER_PHYSICAL_EQUIV, 50),
        Element::Master(
            CHAPTER_DISPLAY,
            vec![
                text(CHAP_STRING, "Middle"),
                text(CHAP_LANGUAGE, "eng"),
                text(CHAP_LANGUAGE, "ger"),
                text(CHAP_LANGUAGE_BCP47, "en"),
                text(CHAP_COUNTRY, "us"),
            ],
        ),
    ];
    let shape = shape_of(vec![edition(vec![
        Element::uint(EDITION_UID, 5),
        Element::uint(EDITION_FLAG_HIDDEN, 0),
        Element::uint(EDITION_FLAG_DEFAULT, 1),
        Element::uint(EDITION_FLAG_ORDERED, 0),
        atom(71, 0, vec![display("Start")]),
        atom(72, 90_000_000_123, every_plain_field),
        atom(73, 60_000_000_000, Vec::new()),
    ])]);

    let expected = [
        (71, 0, "Start"),
        (72, 90_000_000_123, "Middle"),
        (73, 60_000_000_000, ""),
    ];
    assert_eq!(shape, plain(&expected));
}

/// A Void and a CRC-32 may lie in any master (RFC 8794, 11.3), and say
/// nothing of the chapters
#[test]
fn a_void_and_a_crc_32_do_not_change_the_shape() {
    let void = || Element::Data(VOID, vec![0; 3]);
    let named = Element::Checked(CHAPTER_DISPLAY, vec![void(), text(CHAP_STRING, "Start")]);
    let chapter = Element::Checked(
        CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 71),
            void(),
            Element::uint(CHAPTER_TIME_START, 1_000_000_000),
            named,
        ],
    );
    let chapters = Element::Checked(
        CHAPTERS,
        vec![
            void(),
            Element::Checked(EDITION_ENTRY, vec![void(), chapter]),
        ],
    );
    let shape = Chapters::from_source(&chapters.data()).unwrap().shape();

    assert_eq!(shape, plain(&[(71, 1_000_000_000, "Start")]));
}

/// An element without data has its default value (RFC 8794, 6.1): 0 for
/// EditionFlagOrdered and ChapterFlagHidden (RFC 9559, 5.1.7.1.3 and
/// 5.1.7.1.4.5), and 1 for ChapterFlagEnabled
#[test]
fn a_flag_without_data_has_its_default_value() {
    let empty = |id: u32| Element::Data(id, Vec::new());
    let flags = vec![empty(CHAPTER_FLAG_HIDDEN), empty(CHAPTER_FLAG_ENABLED)];
    let shape = shape_of(vec![edition(vec![
        empty(EDITION_FLAG_ORDERED),
        atom(71, 0, flags),
    ])]);

    assert_eq!(shape, plain(&[(71, 0, "")]));
}

/// The first zero byte of a string ends it, and what follows is ignored
/// (RFC 8794, 13)
#[test]
fn a_name_ends_at_its_first_zero_byte() {
    let padded = Element::Master(
        CHAPTER_DISPLAY,
        vec![Element::Data(CHAP_STRING, b"Start\0old".to_vec())],
    );
    let shape = shape_of(vec![edition(vec![atom(71, 0, vec![padded])])]);

    assert_eq!(shape, plain(&[(71, 0, "Start")]));
}

#[test]
fn chapters_without_an_edition_are_an_empty_plain_list() {
    assert_eq!(shape_of(Vec::new()), plain(&[]));
}

/// Each of these says more of a chapter than a time and a name, or leaves
/// a chapter without the UID an edit would name it by. The counts are of
/// the EditionEntries, and of the ChapterAtoms at any depth
#[test]
fn chapters_that_are_no_list_of_times_and_names_are_counted() {
    let one = || atom(71, 0, vec![display("Start")]);
    let with = |field: Element| vec![edition(vec![atom(71, 0, vec![field])])];
    let in_edition = |field: Element| vec![edition(vec![field, one()])];
    let without = |id: u32| {
        let fields = vec![
            Element::uint(CHAPTER_UID, 71),
            Element::uint(CHAPTER_TIME_START, 0),
        ];
        let kept = fields.into_iter().filter(|field| field.id() != id);
        vec![edition(vec![Element::Master(CHAPTER_ATOM, kept.collect())])]
    };
    // an unsigned integer takes eight bytes at most (RFC 8794, 7.2)
    let unread_uid = vec![edition(vec![Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::Data(CHAPTER_UID, vec![1; 9]),
            Element::uint(CHAPTER_TIME_START, 0),
        ],
    )])];
    let track = Element::Master(CHAPTER_TRACK, vec![Element::uint(0x89, 101)]);
    let two_names = Element::Master(
        CHAPTER_DISPLAY,
        vec![text(CHAP_STRING, "Start"), text(CHAP_STRING, "Anfang")],
    );
    let cases: Vec<(&str, Vec<Element>, (u64, u64))> = vec![
        (
            "two editions",
            vec![
                edition(vec![one()]),
                edition(vec![one(), atom(72, 5, vec![])]),
            ],
            (2, 3),
        ),
        (
            "a chapter inside a chapter",
            with(atom(72, 0, vec![])),
            (1, 2),
        ),
        (
            "an ordered edition",
            in_edition(Element::uint(EDITION_FLAG_ORDERED, 1)),
            (1, 1),
        ),
        (
            "a hidden edition",
            in_edition(Element::uint(EDITION_FLAG_HIDDEN, 1)),
            (1, 1),
        ),
        (
            "an edition with a name",
            in_edition(Element::Master(EDITION_DISPLAY, Vec::new())),
            (1, 1),
        ),
        (
            "a hidden chapter",
            with(Element::uint(CHAPTER_FLAG_HIDDEN, 1)),
            (1, 1),
        ),
        (
            "a disabled chapter",
            with(Element::uint(CHAPTER_FLAG_ENABLED, 0)),
            (1, 1),
        ),
        (
            "two names",
            vec![edition(vec![atom(
                71,
                0,
                vec![display("Start"), display("Anfang")],
            )])],
            (1, 1),
        ),
        ("two ChapStrings in one display", with(two_names), (1, 1)),
        ("a chapter of some tracks", with(track), (1, 1)),
        (
            "a chapter process",
            with(Element::Master(CHAP_PROCESS, Vec::new())),
            (1, 1),
        ),
        (
            "a chapter of another file",
            with(Element::Data(CHAPTER_SEGMENT_UUID, vec![7; 16])),
            (1, 1),
        ),
        (
            "a chapter to skip",
            with(Element::uint(CHAPTER_SKIP_TYPE, 1)),
            (1, 1),
        ),
        ("a ChapterUID that does not read", unread_uid, (1, 1)),
        ("no ChapterUID", without(CHAPTER_UID), (1, 1)),
        ("no ChapterTimeStart", without(CHAPTER_TIME_START), (1, 1)),
        (
            "a ChapterUID of 0",
            vec![edition(vec![atom(0, 0, vec![])])],
            (1, 1),
        ),
        (
            "two chapters of one ChapterUID",
            vec![edition(vec![atom(71, 0, vec![]), atom(71, 5, vec![])])],
            (1, 2),
        ),
        ("a chapter outside an edition", vec![one()], (0, 0)),
    ];

    for (what, children, (editions, chapters)) in cases {
        let expected = ChapterShape::Other { editions, chapters };
        assert_eq!(shape_of(children), expected, "{what}");
    }
}
