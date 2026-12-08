//! A list of chapters written over a source's Chapters: what a row keeps
//! of its chapter, what a new chapter is, where a chapter ends after an
//! edit, and which tags stay. The elements are those of RFC 9559, 5.1.7
//! and 5.1.8. Where a chapter ends after an edit is this crate's rule

use std::collections::HashSet;
use std::time::Duration;

use muxkit::testing::simple_tag;
use muxkit::{ChapterRow, ChapterShape, ChapterUids, Chapters, Error, Tags};

use super::chapter_shape::*;
use super::*;

const CRC_32: u32 = 0xBF;
const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63C0;
const TAG_EDITION_UID: u32 = 0x63C9;

fn row(uid: impl Into<Option<u64>>, start: u64, name: &str) -> ChapterRow {
    ChapterRow {
        uid: uid.into(),
        start: Duration::from_nanos(start),
        name: name.to_owned(),
    }
}

fn end(nanos: u64) -> Element {
    Element::uint(CHAPTER_TIME_END, nanos)
}

/// The Chapters that hold `children`
fn chapters_of(children: Vec<Element>) -> Chapters {
    Chapters::from_source(&Element::Master(CHAPTERS, children).data()).unwrap()
}

/// The data of a Chapters of one EditionEntry that holds `fields`
fn one_edition(fields: Vec<Element>) -> Vec<u8> {
    Element::Master(CHAPTERS, vec![edition(fields)]).data()
}

/// The ChapterUIDs of a plain list, in the element's order
fn uids_of(chapters: &Chapters) -> Vec<u64> {
    let ChapterShape::Plain(list) = chapters.shape() else {
        panic!("no plain list");
    };

    list.iter().map(|chapter| chapter.uid).collect()
}

/// A ChapterDisplay of a new chapter: a name whose language nobody stated.
/// A reader takes a name without a ChapLanguage for English (RFC 9559,
/// 5.1.7.1.4.11), so both languages say undetermined
fn new_display(name: &str) -> Element {
    Element::Master(
        CHAPTER_DISPLAY,
        vec![
            text(CHAP_STRING, name),
            text(CHAP_LANGUAGE, "und"),
            text(CHAP_LANGUAGE_BCP47, "und"),
        ],
    )
}

/// Three chapters of ten seconds each, in nanoseconds for short: 0 to 10,
/// 10 to 20 and 20 to 30. Each ends where the next starts
fn chained() -> Chapters {
    chapters_of(vec![edition(vec![
        atom(71, 0, vec![end(10), display("One")]),
        atom(72, 10, vec![end(20), display("Two")]),
        atom(73, 20, vec![end(30), display("Three")]),
    ])])
}

/// Three chapters whose ends leave gaps, and the last has none
fn with_gaps() -> Chapters {
    chapters_of(vec![edition(vec![
        atom(71, 0, vec![end(8), display("One")]),
        atom(72, 10, vec![end(18), display("Two")]),
        atom(73, 20, vec![display("Three")]),
    ])])
}

/// The source has what a plain list may hold: a CRC-32 in each master, a
/// Void in each and one between the chapters, an edition with a UID and a
/// flag, a chapter with a string UID, a physical equivalent and flags,
/// and a name in two languages with a country. The first chapter's start
/// and its end take eight bytes each where fewer would do, and stay as
/// they are written
#[test]
fn a_renamed_chapter_keeps_everything_else_it_and_its_list_hold() {
    let source = |name: &str| {
        let void = || Element::Data(VOID, vec![0; 5]);
        let named = Element::Checked(
            CHAPTER_DISPLAY,
            vec![
                text(CHAP_STRING, name),
                text(CHAP_LANGUAGE, "ger"),
                text(CHAP_LANGUAGE, "fre"),
                text(CHAP_LANGUAGE_BCP47, "de-AT"),
                text(CHAP_COUNTRY, "at"),
            ],
        );
        let first = Element::Checked(
            CHAPTER_ATOM,
            vec![
                Element::uint(CHAPTER_UID, 71),
                text(CHAPTER_STRING_UID, "first"),
                Element::Data(CHAPTER_TIME_START, vec![0; 8]),
                Element::Data(CHAPTER_TIME_END, 60_000_000_000_u64.to_be_bytes().to_vec()),
                Element::uint(CHAPTER_FLAG_HIDDEN, 0),
                Element::uint(CHAPTER_FLAG_ENABLED, 1),
                Element::uint(CHAPTER_PHYSICAL_EQUIV, 50),
                void(),
                named,
            ],
        );
        let second = atom(
            72,
            60_000_000_000,
            vec![end(95_000_000_000), display("Two")],
        );
        let edition = Element::Checked(
            EDITION_ENTRY,
            vec![
                Element::uint(EDITION_UID, 5),
                Element::uint(EDITION_FLAG_DEFAULT, 1),
                first,
                void(),
                second,
            ],
        );
        Element::Checked(CHAPTERS, vec![void(), edition]).data()
    };
    let chapters = Chapters::from_source(&source("Eins")).unwrap();

    let rows = [row(71, 0, "Anfang"), row(72, 60_000_000_000, "Two")];
    let renamed = Chapters::of_rows(Some(&chapters), &rows).unwrap();
    assert_eq!(renamed.data(), source("Anfang"));

    let as_they_are = [row(71, 0, "Eins"), row(72, 60_000_000_000, "Two")];
    let unchanged = Chapters::of_rows(Some(&chapters), &as_they_are).unwrap();
    assert_eq!(unchanged.data(), chapters.data());
}

#[test]
fn the_rows_are_written_in_the_order_of_their_times_and_rows_at_one_time_keep_their_order() {
    let source = chapters_of(vec![edition(vec![
        atom(71, 0, vec![display("One")]),
        atom(72, 10, vec![display("Two")]),
        atom(73, 20, vec![display("Three")]),
    ])]);

    let rows = [row(73, 5, "Three"), row(71, 5, "One"), row(72, 0, "Two")];
    let written = Chapters::of_rows(Some(&source), &rows).unwrap();

    let expected = one_edition(vec![
        atom(72, 0, vec![display("Two")]),
        atom(73, 5, vec![display("Three")]),
        atom(71, 5, vec![display("One")]),
    ]);
    assert_eq!(written.data(), expected);
}

/// A new chapter has a ChapterUID that is not 0 and that no other chapter
/// of the list has (RFC 9559, 5.1.7.1.4.1). Without a name it has no
/// ChapterDisplay
#[test]
fn a_row_without_a_uid_is_a_new_chapter_with_a_uid_of_its_own() {
    let source = chapters_of(vec![edition(vec![atom(71, 0, vec![display("One")])])]);

    let rows = [row(71, 0, "One"), row(None, 30, "Later"), row(None, 40, "")];
    let written = Chapters::of_rows(Some(&source), &rows).unwrap();

    let uids = uids_of(&written);
    let distinct: HashSet<u64> = uids.iter().copied().collect();
    assert_eq!((uids[0], uids.len(), distinct.len()), (71, 3, 3));
    assert!(!distinct.contains(&0));
    let expected = one_edition(vec![
        atom(71, 0, vec![display("One")]),
        atom(uids[1], 30, vec![new_display("Later")]),
        atom(uids[2], 40, vec![]),
    ]);
    assert_eq!(written.data(), expected);
}

#[test]
fn a_cleared_name_takes_the_display_away_and_a_first_name_adds_one() {
    let source = chapters_of(vec![edition(vec![
        atom(71, 0, vec![display("One")]),
        atom(72, 10, vec![]),
    ])]);

    let rows = [row(71, 0, ""), row(72, 10, "Named")];
    let written = Chapters::of_rows(Some(&source), &rows).unwrap();

    let expected = one_edition(vec![
        atom(71, 0, vec![]),
        atom(72, 10, vec![new_display("Named")]),
    ]);
    assert_eq!(written.data(), expected);
}

/// A ChapterDisplay may hold languages and no ChapString. The name joins
/// them
#[test]
fn a_name_joins_a_display_that_had_none() {
    let languages_alone = Element::Master(CHAPTER_DISPLAY, vec![text(CHAP_LANGUAGE, "ger")]);
    let source = chapters_of(vec![edition(vec![atom(71, 0, vec![languages_alone])])]);

    let written = Chapters::of_rows(Some(&source), &[row(71, 0, "Anfang")]).unwrap();

    let named = Element::Master(
        CHAPTER_DISPLAY,
        vec![text(CHAP_LANGUAGE, "ger"), text(CHAP_STRING, "Anfang")],
    );
    assert_eq!(written.data(), one_edition(vec![atom(71, 0, vec![named])]));
}

#[test]
fn chapters_that_each_end_where_the_next_starts_still_do_after_an_edit() {
    let source = chained();
    let written = |rows: &[ChapterRow]| Chapters::of_rows(Some(&source), rows).unwrap();

    // a moved start moves the end ahead of it
    let moved = written(&[row(71, 0, "One"), row(72, 15, "Two"), row(73, 20, "Three")]);
    let expected = one_edition(vec![
        atom(71, 0, vec![end(15), display("One")]),
        atom(72, 15, vec![end(20), display("Two")]),
        atom(73, 20, vec![end(30), display("Three")]),
    ]);
    assert_eq!(moved.data(), expected);

    // the chapter ahead of a removed one runs to the next
    let removed = written(&[row(71, 0, "One"), row(73, 20, "Three")]);
    let expected = one_edition(vec![
        atom(71, 0, vec![end(20), display("One")]),
        atom(73, 20, vec![end(30), display("Three")]),
    ]);
    assert_eq!(removed.data(), expected);

    // a new last chapter ends where the source's last chapter ended
    let rows = [
        row(71, 0, "One"),
        row(72, 10, "Two"),
        row(73, 20, "Three"),
        row(None, 25, "Four"),
    ];
    let added = written(&rows);
    let new = uids_of(&added)[3];
    let expected = one_edition(vec![
        atom(71, 0, vec![end(10), display("One")]),
        atom(72, 10, vec![end(20), display("Two")]),
        atom(73, 20, vec![end(25), display("Three")]),
        atom(new, 25, vec![end(30), new_display("Four")]),
    ]);
    assert_eq!(added.data(), expected);
}

/// The source's last chapter ends at 30. A last row that starts at 30 ends
/// there. One that starts later would end before it starts, so it states
/// no end
#[test]
fn a_last_row_that_starts_after_the_sources_last_end_states_none() {
    let source = chained();
    let last_of = |start: u64| {
        let rows = [
            row(71, 0, "One"),
            row(72, 10, "Two"),
            row(73, start, "Three"),
        ];
        Chapters::of_rows(Some(&source), &rows).unwrap()
    };

    let at_the_end = one_edition(vec![
        atom(71, 0, vec![end(10), display("One")]),
        atom(72, 10, vec![end(30), display("Two")]),
        atom(73, 30, vec![end(30), display("Three")]),
    ]);
    assert_eq!(last_of(30).data(), at_the_end);

    let past_the_end = one_edition(vec![
        atom(71, 0, vec![end(10), display("One")]),
        atom(72, 10, vec![end(31), display("Two")]),
        atom(73, 31, vec![display("Three")]),
    ]);
    assert_eq!(last_of(31).data(), past_the_end);
}

/// A chapter without an end gets one where the list's chapters each end at
/// the next: the end follows the start
#[test]
fn a_chained_list_of_one_chapter_gives_a_second_chapter_its_end() {
    let source = chapters_of(vec![edition(vec![atom(
        71,
        0,
        vec![end(30), display("One")],
    )])]);

    let rows = [row(71, 0, "One"), row(None, 12, "")];
    let written = Chapters::of_rows(Some(&source), &rows).unwrap();

    let new = uids_of(&written)[1];
    let expected = one_edition(vec![
        atom(71, 0, vec![end(12), display("One")]),
        atom(new, 12, vec![end(30)]),
    ]);
    assert_eq!(written.data(), expected);
}

#[test]
fn ends_of_another_shape_stay_through_a_rename_and_all_go_with_any_other_edit() {
    let source = with_gaps();
    let written = |rows: &[ChapterRow]| Chapters::of_rows(Some(&source), rows).unwrap();
    let without_ends = |third: Option<Element>, second_at: u64| {
        let mut atoms = vec![
            atom(71, 0, vec![display("One")]),
            atom(72, second_at, vec![display("Two")]),
        ];
        atoms.extend(third);
        one_edition(atoms)
    };
    let third = || atom(73, 20, vec![display("Three")]);

    let renamed = written(&[row(71, 0, "Eins"), row(72, 10, "Two"), row(73, 20, "Three")]);
    let expected = one_edition(vec![
        atom(71, 0, vec![end(8), display("Eins")]),
        atom(72, 10, vec![end(18), display("Two")]),
        third(),
    ]);
    assert_eq!(renamed.data(), expected);

    let moved = written(&[row(71, 0, "One"), row(72, 11, "Two"), row(73, 20, "Three")]);
    assert_eq!(moved.data(), without_ends(Some(third()), 11));

    let removed = written(&[row(71, 0, "One"), row(72, 10, "Two")]);
    assert_eq!(removed.data(), without_ends(None, 10));

    let rows = [
        row(71, 0, "One"),
        row(72, 10, "Two"),
        row(73, 20, "Three"),
        row(None, 25, ""),
    ];
    let added = written(&rows);
    let new = uids_of(&added)[3];
    let with_new = one_edition(vec![
        atom(71, 0, vec![display("One")]),
        atom(72, 10, vec![display("Two")]),
        third(),
        atom(new, 25, vec![]),
    ]);
    assert_eq!(added.data(), with_new);

    // a list whose last chapter states no end is no list of chapters that
    // each end at the next
    let open = chapters_of(vec![edition(vec![
        atom(71, 0, vec![end(10)]),
        atom(72, 10, vec![]),
    ])]);
    let moved = Chapters::of_rows(Some(&open), &[row(71, 0, ""), row(72, 12, "")]).unwrap();
    let expected = one_edition(vec![atom(71, 0, vec![]), atom(72, 12, vec![])]);
    assert_eq!(moved.data(), expected);
}

/// The source's chapters are held to the end rule in the order of their
/// times, whatever their order in the element. Its last chapter is the
/// last in time
#[test]
fn a_source_out_of_the_order_of_its_times_is_held_to_the_end_rule_by_its_times() {
    let source = chapters_of(vec![edition(vec![
        atom(72, 10, vec![end(20), display("Two")]),
        atom(73, 20, vec![end(30), display("Three")]),
        atom(71, 0, vec![end(10), display("One")]),
    ])]);

    let rows = [row(71, 0, "One"), row(72, 15, "Two"), row(73, 20, "Three")];
    let written = Chapters::of_rows(Some(&source), &rows).unwrap();

    let expected = one_edition(vec![
        atom(71, 0, vec![end(15), display("One")]),
        atom(72, 15, vec![end(20), display("Two")]),
        atom(73, 20, vec![end(30), display("Three")]),
    ]);
    assert_eq!(written.data(), expected);
}

/// A ChapterTimeEnd ahead of its ChapterTimeStart breaks RFC 9559,
/// 5.1.7.1.4.4. Rows that change no time leave it as the source has it
#[test]
fn rows_that_change_no_time_keep_an_end_that_lies_ahead_of_its_start() {
    let source = |name: &str| {
        one_edition(vec![
            atom(71, 0, vec![end(10), display(name)]),
            atom(72, 10, vec![end(5), display("Two")]),
        ])
    };
    let chapters = Chapters::from_source(&source("One")).unwrap();

    let own = [row(71, 0, "One"), row(72, 10, "Two")];
    let unchanged = Chapters::of_rows(Some(&chapters), &own).unwrap();
    assert_eq!(unchanged.data(), source("One"));

    let rows = [row(71, 0, "Eins"), row(72, 10, "Two")];
    let renamed = Chapters::of_rows(Some(&chapters), &rows).unwrap();
    assert_eq!(renamed.data(), source("Eins"));
}

/// A chapter that no row changes keeps its bytes. Its CRC-32 does not
/// match its data here, and stays as it is
#[test]
fn a_chapter_no_row_changes_is_written_byte_for_byte() {
    let untouched = Element::Master(
        CHAPTER_ATOM,
        vec![
            Element::Data(CRC_32, vec![1, 2, 3, 4]),
            Element::uint(CHAPTER_UID, 71),
            Element::uint(CHAPTER_TIME_START, 0),
            display("One"),
        ],
    );
    let source =
        |second: &str| one_edition(vec![untouched.clone(), atom(72, 10, vec![display(second)])]);
    let chapters = Chapters::from_source(&source("Two")).unwrap();

    let rows = [row(71, 0, "One"), row(72, 10, "Zwei")];
    let written = Chapters::of_rows(Some(&chapters), &rows).unwrap();

    assert_eq!(written.data(), source("Zwei"));
}

/// Each chapter stands where the source's chapter of its place stood. A
/// new chapter follows the source's last one, ahead of what the edition
/// holds after it
#[test]
fn what_an_edition_holds_between_and_after_its_chapters_stays_there() {
    let source = chapters_of(vec![edition(vec![
        atom(71, 0, vec![]),
        Element::uint(EDITION_UID, 5),
        atom(72, 10, vec![]),
        Element::uint(EDITION_FLAG_DEFAULT, 1),
    ])]);

    let rows = [
        row(71, 0, ""),
        row(72, 10, ""),
        row(None, 20, ""),
        row(None, 30, ""),
    ];
    let added = Chapters::of_rows(Some(&source), &rows).unwrap();
    let uids = uids_of(&added);
    let expected = one_edition(vec![
        atom(71, 0, vec![]),
        Element::uint(EDITION_UID, 5),
        atom(72, 10, vec![]),
        atom(uids[2], 20, vec![]),
        atom(uids[3], 30, vec![]),
        Element::uint(EDITION_FLAG_DEFAULT, 1),
    ]);
    assert_eq!(added.data(), expected);

    let removed = Chapters::of_rows(Some(&source), &[row(72, 10, "")]).unwrap();
    let expected = one_edition(vec![
        atom(72, 10, vec![]),
        Element::uint(EDITION_UID, 5),
        Element::uint(EDITION_FLAG_DEFAULT, 1),
    ]);
    assert_eq!(removed.data(), expected);
}

#[test]
fn an_edition_without_a_chapter_takes_the_rows_at_its_end() {
    let source = chapters_of(vec![edition(vec![Element::uint(EDITION_UID, 5)])]);

    let written = Chapters::of_rows(Some(&source), &[row(None, 0, "")]).unwrap();

    let new = uids_of(&written)[0];
    let expected = one_edition(vec![Element::uint(EDITION_UID, 5), atom(new, 0, vec![])]);
    assert_eq!(written.data(), expected);
}

#[test]
fn chapters_without_an_edition_get_one_of_nothing_but_the_rows() {
    let source = chapters_of(vec![Element::Data(VOID, vec![0; 3])]);

    let written = Chapters::of_rows(Some(&source), &[row(None, 0, "")]).unwrap();

    let new = uids_of(&written)[0];
    assert_eq!(written.data(), one_edition(vec![atom(new, 0, vec![])]));
}

/// A ChapterDisplay may state languages and no name. A row without a name
/// has nothing to take from it
#[test]
fn a_display_that_held_no_name_stays_under_a_row_without_one() {
    let languages_alone = || Element::Master(CHAPTER_DISPLAY, vec![text(CHAP_LANGUAGE, "ger")]);
    let source = chapters_of(vec![edition(vec![atom(71, 0, vec![languages_alone()])])]);

    let written = Chapters::of_rows(Some(&source), &[row(71, 5, "")]).unwrap();

    let expected = one_edition(vec![atom(71, 5, vec![languages_alone()])]);
    assert_eq!(written.data(), expected);
}

#[test]
fn a_list_without_ends_gets_none() {
    let source = chapters_of(vec![edition(vec![
        atom(71, 0, vec![display("One")]),
        atom(72, 10, vec![display("Two")]),
    ])]);

    let rows = [row(71, 0, "One"), row(72, 12, "Two"), row(None, 20, "")];
    let written = Chapters::of_rows(Some(&source), &rows).unwrap();

    let new = uids_of(&written)[2];
    let expected = one_edition(vec![
        atom(71, 0, vec![display("One")]),
        atom(72, 12, vec![display("Two")]),
        atom(new, 20, vec![]),
    ]);
    assert_eq!(written.data(), expected);
}

/// Chapters that are no plain list give a new list nothing: neither an
/// element of their editions nor an end
#[test]
fn a_list_over_no_plain_list_is_one_edition_of_nothing_but_its_chapters() {
    let two_editions = chapters_of(vec![
        edition(vec![
            Element::uint(EDITION_UID, 5),
            atom(71, 0, vec![end(10)]),
        ]),
        edition(vec![atom(72, 0, vec![end(10)])]),
    ]);

    for source in [None, Some(&two_editions)] {
        let rows = [row(None, 10, "Two"), row(None, 0, "One")];
        let written = Chapters::of_rows(source, &rows).unwrap();

        let uids = uids_of(&written);
        let expected = one_edition(vec![
            atom(uids[0], 0, vec![new_display("One")]),
            atom(uids[1], 10, vec![new_display("Two")]),
        ]);
        assert_eq!(written.data(), expected);
    }
}

/// The source's Chapters start with a CRC-32, and are no plain list. The
/// list's Chapters start with the CRC-32 of their own data (RFC 8794,
/// 11.3.1)
#[test]
fn a_list_over_checked_chapters_that_are_no_plain_list_starts_with_a_crc_32_of_its_own() {
    let two_editions = Element::Checked(
        CHAPTERS,
        vec![
            edition(vec![atom(71, 0, vec![])]),
            edition(vec![atom(72, 0, vec![])]),
        ],
    );
    let source = Chapters::from_source(&two_editions.data()).unwrap();

    let written = Chapters::of_rows(Some(&source), &[row(None, 5, "One")]).unwrap();

    let uids = uids_of(&written);
    let one = atom(uids[0], 5, vec![new_display("One")]);
    let expected = Element::Checked(CHAPTERS, vec![edition(vec![one])]);
    assert_eq!(written.data(), expected.data());
}

#[test]
fn no_row_gives_no_chapters() {
    let written = Chapters::of_rows(Some(&chained()), &[]).unwrap();

    assert!(written.is_empty());
}

#[test]
fn a_row_that_cannot_be_written_as_it_is_stated_is_refused() {
    let two_editions = chapters_of(vec![
        edition(vec![atom(71, 0, vec![])]),
        edition(vec![atom(72, 0, vec![])]),
    ]);
    let source = chained();
    let refused = |source: Option<&Chapters>, rows: &[ChapterRow]| {
        matches!(Chapters::of_rows(source, rows), Err(Error::Format(_)))
    };

    // a UID that is no chapter of a plain list of the source
    assert!(refused(Some(&source), &[row(99, 0, "")]));
    assert!(refused(Some(&two_editions), &[row(71, 0, "")]));
    assert!(refused(None, &[row(71, 0, "")]));

    // two rows of one chapter
    assert!(refused(Some(&source), &[row(71, 0, ""), row(71, 5, "")]));

    // a zero byte ends a string in the file (RFC 8794, 13), so the file
    // would hold another name than the row's
    assert!(refused(None, &[row(None, 0, "A\0B")]));

    // an unsigned integer takes eight bytes at most (RFC 8794, 7.2), and a
    // ChapterTimeStart counts nanoseconds
    let too_late = ChapterRow {
        uid: None,
        start: Duration::from_nanos(u64::MAX) + Duration::from_nanos(1),
        name: String::new(),
    };
    assert!(refused(None, &[too_late]));
}

#[test]
fn the_uids_of_chapters_are_those_of_each_edition_and_of_each_chapter_at_any_depth() {
    let chapters = chapters_of(vec![
        edition(vec![
            Element::uint(EDITION_UID, 5),
            atom(71, 0, vec![atom(72, 0, vec![atom(73, 0, vec![])])]),
        ]),
        edition(vec![atom(74, 0, vec![])]),
    ]);

    let expected = ChapterUids {
        editions: HashSet::from([5]),
        chapters: HashSet::from([71, 72, 73, 74]),
    };
    assert_eq!(chapters.uids(), expected);
}

/// A tag names an edition or a chapter by its UID, and a UID of 0 names
/// every one of the file (RFC 9559, 5.1.8.1.1.4 and 5.1.8.1.1.5). A Tag
/// whose every edition or every chapter is gone would describe the whole
/// file without them, so it goes
#[test]
fn a_tag_keeps_the_chapters_and_editions_the_output_holds_and_goes_without_any() {
    let of = |targets: &[(u32, u64)], comment: &str| {
        let targets = targets.iter().map(|(id, uid)| Element::uint(*id, *uid));
        tag(targets.collect(), &[("COMMENT", comment)])
    };
    let all = || {
        vec![
            of(&[(TAG_CHAPTER_UID, 71)], "of a kept chapter"),
            of(&[(TAG_CHAPTER_UID, 72)], "of a removed chapter"),
            of(&[(TAG_CHAPTER_UID, 71), (TAG_CHAPTER_UID, 72)], "of both"),
            of(&[(TAG_CHAPTER_UID, 0)], "of every chapter"),
            of(&[(TAG_EDITION_UID, 5)], "of the kept edition"),
            of(&[(TAG_EDITION_UID, 6)], "of another edition"),
            of(&[(TAG_EDITION_UID, 0)], "of every edition"),
            of(
                &[(TAG_EDITION_UID, 5), (TAG_CHAPTER_UID, 72)],
                "of the kept edition and a removed chapter",
            ),
            of(&[(TAG_TRACK_UID, 101)], "of a track"),
            of(&[], "of the file"),
        ]
    };
    let retained = |kept: &ChapterUids| {
        let mut tags = Tags::from_source(&Element::Master(TAGS, all()).data()).unwrap();
        tags.retain_chapters(kept).unwrap();
        tags.data().to_vec()
    };

    let kept = ChapterUids {
        editions: HashSet::from([5]),
        chapters: HashSet::from([71]),
    };
    let expected = vec![
        of(&[(TAG_CHAPTER_UID, 71)], "of a kept chapter"),
        of(&[(TAG_CHAPTER_UID, 71)], "of both"),
        of(&[(TAG_CHAPTER_UID, 0)], "of every chapter"),
        of(&[(TAG_EDITION_UID, 5)], "of the kept edition"),
        of(&[(TAG_EDITION_UID, 0)], "of every edition"),
        of(&[(TAG_TRACK_UID, 101)], "of a track"),
        of(&[], "of the file"),
    ];
    assert_eq!(retained(&kept), Element::Master(TAGS, expected).data());

    let no_chapters = vec![
        of(&[(TAG_TRACK_UID, 101)], "of a track"),
        of(&[], "of the file"),
    ];
    let none = ChapterUids::default();
    assert_eq!(retained(&none), Element::Master(TAGS, no_chapters).data());

    // an edition needs no EditionUID, so chapters alone say that the file
    // has an edition for a TagEditionUID of 0 to name
    let chapters_alone = ChapterUids {
        editions: HashSet::new(),
        chapters: HashSet::from([71]),
    };
    let expected = vec![
        of(&[(TAG_CHAPTER_UID, 71)], "of a kept chapter"),
        of(&[(TAG_CHAPTER_UID, 71)], "of both"),
        of(&[(TAG_CHAPTER_UID, 0)], "of every chapter"),
        of(&[(TAG_EDITION_UID, 0)], "of every edition"),
        of(&[(TAG_TRACK_UID, 101)], "of a track"),
        of(&[], "of the file"),
    ];
    let left = retained(&chapters_alone);
    assert_eq!(left, Element::Master(TAGS, expected).data());
}

/// A Tag and its Targets may each start with a CRC-32 of the rest (RFC
/// 8794, 11.3.1). Each is counted again over what stays
#[test]
fn a_tag_that_loses_a_chapter_has_its_crc_32s_counted_again() {
    let of = |uids: &[u64]| {
        let targets = uids.iter().map(|uid| Element::uint(TAG_CHAPTER_UID, *uid));
        let targets = Element::Checked(TARGETS, targets.collect());
        Element::Checked(TAG, vec![targets, simple_tag("COMMENT", "of two")])
    };
    let source = Element::Master(TAGS, vec![of(&[71, 72])]).data();
    let mut tags = Tags::from_source(&source).unwrap();

    let kept = ChapterUids {
        editions: HashSet::new(),
        chapters: HashSet::from([71]),
    };
    tags.retain_chapters(&kept).unwrap();

    assert_eq!(tags.data(), Element::Master(TAGS, vec![of(&[71])]).data());
}

/// The rows leave chapter 71 out and add a chapter. The tag of the
/// chapter that stays and the tag of its edition stay. The tag of the
/// chapter that goes goes with it
#[test]
fn the_tags_of_a_written_list_are_those_of_the_chapters_it_holds() {
    let source = chapters_of(vec![edition(vec![
        Element::uint(EDITION_UID, 5),
        atom(71, 0, vec![]),
        atom(72, 10, vec![]),
    ])]);
    let of = |id: u32, uid: u64| tag(vec![Element::uint(id, uid)], &[("COMMENT", "c")]);
    let all = vec![
        of(TAG_CHAPTER_UID, 71),
        of(TAG_CHAPTER_UID, 72),
        of(TAG_EDITION_UID, 5),
    ];
    let mut tags = Tags::from_source(&Element::Master(TAGS, all).data()).unwrap();

    let rows = [row(72, 10, ""), row(None, 20, "")];
    let written = Chapters::of_rows(Some(&source), &rows).unwrap();
    tags.retain_chapters(&written.uids()).unwrap();

    let left = vec![of(TAG_CHAPTER_UID, 72), of(TAG_EDITION_UID, 5)];
    assert_eq!(tags.data(), Element::Master(TAGS, left).data());
}
