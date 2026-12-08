use std::time::Duration;

use muxkit::ebml::{write_element, write_uint};
use muxkit::testing::Element;
use muxkit::{ChapterShape, Chapters, id};

use super::ChapterFileError;
use super::xml::{MOST_NESTED, chapters_of, xml_of};

fn text(id: u32, value: &str) -> Element {
    Element::Data(id, value.as_bytes().to_vec())
}

fn chapters(editions: Vec<Element>) -> Chapters {
    Chapters::from_source(&Element::Master(id::CHAPTERS, editions).data()).unwrap()
}

fn edition(fields: Vec<Element>) -> Element {
    Element::Master(id::EDITION_ENTRY, fields)
}

fn atom(fields: Vec<Element>) -> Element {
    Element::Master(id::CHAPTER_ATOM, fields)
}

/// A document with `inside` in its one edition
fn document(inside: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?>\n<Chapters>\n<EditionEntry>\n{inside}\n</EditionEntry>\n</Chapters>\n"
    )
}

/// The start and the name of each chapter of a plain list
fn starts_and_names(chapters: &Chapters) -> Vec<(Duration, String)> {
    let ChapterShape::Plain(list) = chapters.shape() else {
        panic!("no plain list: {:?}", chapters.shape());
    };
    let list = list.into_iter();

    list.map(|chapter| (chapter.start, chapter.name)).collect()
}

/// Chapters with every element the XML names, in the order mkvmerge wrote
/// them into a file made for this test. The second edition has the UIDs
/// mkvmerge drew for it [measured, MKVToolNix 100.0]
fn every_element() -> Chapters {
    let display = |name: &str, language: &str, rest: Vec<Element>| {
        let mut fields = vec![
            text(id::CHAP_STRING, name),
            text(id::CHAP_LANGUAGE, language),
        ];
        fields.extend(rest);

        Element::Master(id::CHAPTER_DISPLAY, fields)
    };
    let command = vec![
        Element::uint(id::CHAP_PROCESS_TIME, 1),
        Element::Data(id::CHAP_PROCESS_DATA, vec![1, 2, 3]),
    ];
    let process = vec![
        Element::uint(id::CHAP_PROCESS_CODEC_ID, 1),
        Element::Data(id::CHAP_PROCESS_PRIVATE, vec![0x0A, 0x0B]),
        Element::Master(id::CHAP_PROCESS_COMMAND, command),
    ];
    let segment: Vec<u8> = (0..16).map(|byte| byte * 0x11).collect();
    let first = atom(vec![
        Element::uint(id::CHAPTER_UID, 101),
        text(id::CHAPTER_STRING_UID, "intro"),
        Element::uint(id::CHAPTER_TIME_START, 0),
        Element::uint(id::CHAPTER_TIME_END, 1_500_000_000),
        Element::uint(id::CHAPTER_FLAG_HIDDEN, 1),
        Element::uint(id::CHAPTER_FLAG_ENABLED, 0),
        Element::Data(id::CHAPTER_SEGMENT_UUID, segment),
        Element::uint(id::CHAPTER_SEGMENT_EDITION_UID, 7),
        Element::uint(id::CHAPTER_PHYSICAL_EQUIV, 50),
        Element::uint(id::CHAPTER_SKIP_TYPE, 2),
        Element::Master(
            id::CHAPTER_TRACK,
            vec![Element::uint(id::CHAPTER_TRACK_UID, 1)],
        ),
        display(
            "One & \"two\" <three>",
            "eng",
            vec![
                text(id::CHAP_COUNTRY, "us"),
                text(id::CHAP_LANGUAGE_BCP47, "en-US"),
            ],
        ),
        display("Eins", "ger", vec![text(id::CHAP_LANGUAGE_BCP47, "de")]),
        Element::Master(id::CHAP_PROCESS, process),
        atom(vec![
            Element::uint(id::CHAPTER_UID, 102),
            Element::uint(id::CHAPTER_TIME_START, 250_000_000),
        ]),
    ]);
    let edition_display = vec![
        text(id::EDITION_STRING, "First cut"),
        text(id::EDITION_LANGUAGE_IETF, "en"),
    ];

    chapters(vec![
        edition(vec![
            Element::uint(id::EDITION_UID, 11),
            Element::uint(id::EDITION_FLAG_HIDDEN, 1),
            Element::uint(id::EDITION_FLAG_DEFAULT, 1),
            Element::uint(id::EDITION_FLAG_ORDERED, 1),
            Element::Master(id::EDITION_DISPLAY, edition_display),
            first,
        ]),
        edition(vec![
            Element::uint(id::EDITION_UID, 17_355_272_171_440_161_440),
            atom(vec![
                Element::uint(id::CHAPTER_TIME_START, 3_723_123_456_789),
                Element::uint(id::CHAPTER_UID, 14_720_099_289_569_458_771),
            ]),
        ]),
    ])
}

/// What mkvextract wrote of the file that holds the Chapters of
/// `every_element`, behind the byte order mark of UTF-8 and with the line
/// ends of Windows [measured, MKVToolNix 100.0]
const WRITTEN_BY_MKVEXTRACT: &str = r#"<?xml version="1.0"?>
<!-- <!DOCTYPE Chapters SYSTEM "matroskachapters.dtd"> -->
<Chapters>
  <EditionEntry>
    <EditionUID>11</EditionUID>
    <EditionFlagHidden>1</EditionFlagHidden>
    <EditionFlagDefault>1</EditionFlagDefault>
    <EditionFlagOrdered>1</EditionFlagOrdered>
    <EditionDisplay>
      <EditionString>First cut</EditionString>
      <EditionLanguageIETF>en</EditionLanguageIETF>
    </EditionDisplay>
    <ChapterAtom>
      <ChapterUID>101</ChapterUID>
      <ChapterStringUID>intro</ChapterStringUID>
      <ChapterTimeStart>00:00:00.000000000</ChapterTimeStart>
      <ChapterTimeEnd>00:00:01.500000000</ChapterTimeEnd>
      <ChapterFlagHidden>1</ChapterFlagHidden>
      <ChapterFlagEnabled>0</ChapterFlagEnabled>
      <ChapterSegmentUID format="hex">00112233445566778899aabbccddeeff</ChapterSegmentUID>
      <ChapterSegmentEditionUID>7</ChapterSegmentEditionUID>
      <ChapterPhysicalEquiv>50</ChapterPhysicalEquiv>
      <ChapterSkipType>2</ChapterSkipType>
      <ChapterTrack>
        <ChapterTrackNumber>1</ChapterTrackNumber>
      </ChapterTrack>
      <ChapterDisplay>
        <ChapterString>One &amp; "two" &lt;three&gt;</ChapterString>
        <ChapterLanguage>eng</ChapterLanguage>
        <ChapterCountry>us</ChapterCountry>
        <ChapLanguageIETF>en-US</ChapLanguageIETF>
      </ChapterDisplay>
      <ChapterDisplay>
        <ChapterString>Eins</ChapterString>
        <ChapterLanguage>ger</ChapterLanguage>
        <ChapLanguageIETF>de</ChapLanguageIETF>
      </ChapterDisplay>
      <ChapterProcess>
        <ChapterProcessCodecID>1</ChapterProcessCodecID>
        <ChapterProcessPrivate format="hex">0a0b</ChapterProcessPrivate>
        <ChapterProcessCommand>
          <ChapterProcessTime>1</ChapterProcessTime>
          <ChapterProcessData format="hex">010203</ChapterProcessData>
        </ChapterProcessCommand>
      </ChapterProcess>
      <ChapterAtom>
        <ChapterUID>102</ChapterUID>
        <ChapterTimeStart>00:00:00.250000000</ChapterTimeStart>
      </ChapterAtom>
    </ChapterAtom>
  </EditionEntry>
  <EditionEntry>
    <EditionUID>17355272171440161440</EditionUID>
    <ChapterAtom>
      <ChapterTimeStart>01:02:03.123456789</ChapterTimeStart>
      <ChapterUID>14720099289569458771</ChapterUID>
    </ChapterAtom>
  </EditionEntry>
</Chapters>
"#;

#[test]
fn chapters_are_written_as_the_xml_mkvextract_writes_of_them() {
    let xml = xml_of(&every_element());

    assert_eq!(xml, format!("\u{feff}{WRITTEN_BY_MKVEXTRACT}"));
}

/// Each element of the XML is the element of Matroska it names, with its
/// value, in the document's order. So the Chapters read of a document are
/// the ones it was written of, byte for byte
#[test]
fn a_written_document_reads_back_as_the_chapters_it_was_written_of() {
    let read = chapters_of(WRITTEN_BY_MKVEXTRACT).unwrap();

    assert_eq!(read, every_element());
}

/// mkvmerge read these times as 0.25 s, 1.5 s and 1:02:03.123456789, and
/// mkvextract wrote a time of a hundred hours with three digits for them
/// [measured, MKVToolNix 100.0]
#[test]
fn a_time_may_leave_out_its_hours_and_digits_of_its_fraction() {
    let times = [
        ("0:00.25", 250_000_000),
        ("00:00:01.5", 1_500_000_000),
        ("01:02:03.123456789", 3_723_123_456_789),
        ("100:00:00.000000001", 360_000_000_000_001),
        ("02:03", 123_000_000_000),
        (" 00:00:07 ", 7_000_000_000),
    ];

    for (time, nanos) in times {
        let atom =
            format!("<ChapterAtom><ChapterTimeStart>{time}</ChapterTimeStart></ChapterAtom>");
        let read = chapters_of(&document(&atom)).unwrap();

        let expected = [(Duration::from_nanos(nanos), String::new())];
        assert_eq!(starts_and_names(&read), expected, "{time}");
    }

    let written = xml_of(&chapters(vec![edition(vec![atom(vec![Element::uint(
        id::CHAPTER_TIME_START,
        360_000_000_000_001,
    )])])]));
    assert!(
        written.contains("<ChapterTimeStart>100:00:00.000000001</ChapterTimeStart>"),
        "{written}"
    );
}

/// A ChapterUID is not 0, and no two chapters have one (RFC 9559,
/// 5.1.7.1.4.1). A chapter that states one keeps it
#[test]
fn a_chapter_without_a_uid_gets_one_that_no_other_chapter_has() {
    let atoms = "<ChapterAtom><ChapterTimeStart>00:00:00</ChapterTimeStart></ChapterAtom>\
                 <ChapterAtom><ChapterUID>7</ChapterUID>\
                 <ChapterTimeStart>00:00:05</ChapterTimeStart></ChapterAtom>\
                 <ChapterAtom><ChapterTimeStart>00:00:09</ChapterTimeStart></ChapterAtom>";

    let read = chapters_of(&document(atoms)).unwrap();

    let ChapterShape::Plain(list) = read.shape() else {
        panic!("no plain list");
    };
    let uids: Vec<u64> = list.iter().map(|chapter| chapter.uid).collect();
    assert_eq!(uids[1], 7);
    assert!(uids[0] != 0 && uids[2] != 0, "{uids:?}");
    assert!(
        uids[0] != uids[2] && uids[0] != 7 && uids[2] != 7,
        "{uids:?}"
    );
}

/// mkvmerge kept the spaces and the line break of such a name, and
/// mkvextract wrote a name of no characters as an element without text
/// [measured, MKVToolNix 100.0]
#[test]
fn a_name_keeps_its_spaces_and_its_line_break_and_may_be_empty() {
    let named = |name: &str| {
        format!(
            "<ChapterAtom><ChapterTimeStart>00:00:00</ChapterTimeStart>\
             <ChapterDisplay><ChapterString>{name}</ChapterString></ChapterDisplay></ChapterAtom>"
        )
    };

    let read = chapters_of(&document(&named("  two  spaces\nand a line "))).unwrap();
    let expected = [(Duration::ZERO, "  two  spaces\nand a line ".to_owned())];
    assert_eq!(starts_and_names(&read), expected);
    assert!(xml_of(&read).contains("<ChapterString>  two  spaces\nand a line </ChapterString>"));

    let empty = chapters_of(&document(&named(""))).unwrap();
    assert!(xml_of(&empty).contains("<ChapterString></ChapterString>"));
    assert_eq!(chapters_of(&xml_of(&empty)).unwrap(), empty);
}

#[test]
fn a_name_reads_through_the_escapes_and_the_sections_xml_has_for_text() {
    let name = "a &amp; b &lt;c&gt; &#233;&#x41; <![CDATA[<d> & e]]><!-- no part of it --> f";
    let atom = format!(
        "<ChapterAtom><ChapterTimeStart>00:00:00</ChapterTimeStart>\
         <ChapterDisplay><ChapterString>{name}</ChapterString></ChapterDisplay></ChapterAtom>"
    );

    let read = chapters_of(&document(&atom)).unwrap();

    let expected = [(Duration::ZERO, "a & b <c> \u{e9}A <d> & e f".to_owned())];
    assert_eq!(starts_and_names(&read), expected);
}

/// A string of a Matroska file ends at its first zero byte (RFC 8794, 13).
/// A carriage return is written by its number, so that a reader of XML
/// does not turn it into a line feed
#[test]
fn a_written_name_ends_at_its_zero_byte_and_keeps_its_carriage_return() {
    let display = vec![Element::Data(id::CHAP_STRING, b"a\r\nb\0c".to_vec())];
    let of_file = chapters(vec![edition(vec![atom(vec![
        Element::uint(id::CHAPTER_UID, 1),
        Element::uint(id::CHAPTER_TIME_START, 0),
        Element::Master(id::CHAPTER_DISPLAY, display),
    ])])]);

    let xml = xml_of(&of_file);

    assert!(
        xml.contains("<ChapterString>a&#13;\nb</ChapterString>"),
        "{xml}"
    );
    let read = chapters_of(&xml).unwrap();
    assert_eq!(
        starts_and_names(&read),
        [(Duration::ZERO, "a\r\nb".to_owned())]
    );
}

/// mkvmerge read `01 02 03` as three bytes [measured, MKVToolNix 100.0].
/// A byte may have `0x` ahead of it too
#[test]
fn bytes_are_read_of_hex_digits_in_groups_and_of_plain_text() {
    let with = |attribute: &str, value: &str| {
        let atom = format!(
            "<ChapterAtom><ChapterUID>1</ChapterUID>\
             <ChapterTimeStart>00:00:00</ChapterTimeStart>\
             <ChapterSegmentUID{attribute}>{value}</ChapterSegmentUID></ChapterAtom>"
        );

        chapters_of(&document(&atom))
    };
    let holding = |bytes: &[u8]| {
        chapters(vec![edition(vec![atom(vec![
            Element::uint(id::CHAPTER_UID, 1),
            Element::uint(id::CHAPTER_TIME_START, 0),
            Element::Data(id::CHAPTER_SEGMENT_UUID, bytes.to_vec()),
        ])])])
    };

    let hex = " format=\"hex\"";
    assert_eq!(with(hex, "01 02 03").unwrap(), holding(&[1, 2, 3]));
    assert_eq!(
        with(hex, "\n 0x0a 0X0B\n fF ").unwrap(),
        holding(&[0x0A, 0x0B, 0xFF])
    );
    assert_eq!(with(hex, "").unwrap(), holding(&[]));
    assert_eq!(with(" format=\"ascii\"", " abc ").unwrap(), holding(b"abc"));

    for digits in ["012", "0g", "zz"] {
        let refused = with(hex, digits).unwrap_err();
        assert!(
            matches!(refused, ChapterFileError::XmlValue { line: 4, .. }),
            "{digits}: {refused:?}"
        );
    }

    // a value without a format is Base64 in MKVToolNix's files
    for attribute in ["", " format=\"base64\""] {
        let refused = with(attribute, "AQID").unwrap_err();
        assert!(
            matches!(&refused, ChapterFileError::XmlBinaryFormat { line: 4, format, .. } if format == "base64"),
            "{attribute}: {refused:?}"
        );
    }
}

/// A comment, a DOCTYPE and what MKVToolNix names a Void state nothing of
/// the chapters
#[test]
fn a_comment_a_doctype_and_a_void_are_passed_over() {
    let xml = "<?xml version=\"1.0\"?>\n\
               <!DOCTYPE Chapters SYSTEM \"matroskachapters.dtd\">\n\
               <!-- a comment -->\n\
               <Chapters><EBMLVoid>12</EBMLVoid><EditionEntry><!-- one more -->\
               <ChapterAtom><ChapterUID>1</ChapterUID><EBMLVoid/>\
               <ChapterTimeStart>00:00:04</ChapterTimeStart></ChapterAtom>\
               </EditionEntry></Chapters>";

    let read = chapters_of(xml).unwrap();

    let expected = chapters(vec![edition(vec![atom(vec![
        Element::uint(id::CHAPTER_UID, 1),
        Element::uint(id::CHAPTER_TIME_START, 4_000_000_000),
    ])])]);
    assert_eq!(read, expected);
}

/// The XML has no name for a Void, a CRC-32 or an element that is none of
/// chapters. The first two say nothing of the chapters. The third is left
/// out with a comment in its place, and so is an element that lies in a
/// master that does not hold it
#[test]
fn what_the_xml_has_no_name_for_is_left_out_of_a_written_document() {
    let of_file = Chapters::from_source(
        &Element::Checked(
            id::CHAPTERS,
            vec![edition(vec![
                Element::Data(id::VOID, vec![0; 4]),
                Element::uint(0x4444, 5),
                text(id::CHAP_STRING, "astray"),
                atom(vec![
                    Element::uint(id::CHAPTER_UID, 1),
                    Element::uint(id::CHAPTER_TIME_START, 0),
                ]),
            ])],
        )
        .data(),
    )
    .unwrap();

    let xml = xml_of(&of_file);

    let expected = "<Chapters>\n  <EditionEntry>\n    \
                    <!-- an element with the ID 0x4444 is left out -->\n    \
                    <!-- an element with the ID 0x85 is left out -->\n    \
                    <ChapterAtom>\n      <ChapterUID>1</ChapterUID>\n      \
                    <ChapterTimeStart>00:00:00.000000000</ChapterTimeStart>\n    \
                    </ChapterAtom>\n  </EditionEntry>\n</Chapters>\n";
    assert!(xml.ends_with(expected), "{xml}");
    assert_eq!(starts_and_names(&chapters_of(&xml).unwrap()).len(), 1);
}

#[test]
fn a_text_that_is_no_xml_or_no_document_of_chapters_is_refused() {
    let refused = chapters_of("<Chapters><EditionEntry></Chapters>").unwrap_err();
    assert!(matches!(refused, ChapterFileError::Xml(_)), "{refused:?}");

    let refused = chapters_of("<Tags><Tag/></Tags>").unwrap_err();
    assert!(
        matches!(&refused, ChapterFileError::XmlRoot { name } if name == "Tags"),
        "{refused:?}"
    );
}

#[test]
fn a_document_without_a_chapter_is_refused() {
    for xml in [
        "<Chapters/>",
        "<Chapters><EditionEntry><EditionUID>5</EditionUID></EditionEntry></Chapters>",
    ] {
        let refused = chapters_of(xml).unwrap_err();
        assert!(
            matches!(refused, ChapterFileError::NoChapter),
            "{xml}: {refused:?}"
        );
    }
}

/// An element is read where the master of its name holds it. Each of
/// these lies on line 6 of its document
#[test]
fn an_element_that_its_master_does_not_hold_is_refused_with_its_line() {
    let start = "<ChapterAtom><ChapterUID>1</ChapterUID>\n\
                 <ChapterTimeStart>00:00:00</ChapterTimeStart>\n";
    let cases = [
        // no element of chapters
        (
            format!("{start}<ChapterTitle>a</ChapterTitle></ChapterAtom>"),
            "ChapterTitle",
            "ChapterAtom",
        ),
        // an element of a ChapterDisplay
        (
            format!("{start}<ChapterString>a</ChapterString></ChapterAtom>"),
            "ChapterString",
            "ChapterAtom",
        ),
        // an element inside a value
        (
            format!("{start}<ChapterTimeEnd><b>1</b></ChapterTimeEnd></ChapterAtom>"),
            "b",
            "ChapterTimeEnd",
        ),
        // a name in letters of another case
        (
            format!("{start}<chapteratom/></ChapterAtom>"),
            "chapteratom",
            "ChapterAtom",
        ),
    ];

    for (atom, expected_name, expected_inside) in cases {
        let refused = chapters_of(&document(&atom)).unwrap_err();
        let ChapterFileError::XmlElement { line, name, inside } = &refused else {
            panic!("{atom}: {refused:?}");
        };
        assert_eq!(
            (*line, name.as_str(), inside.as_str()),
            (6, expected_name, expected_inside)
        );
    }
}

/// MKVToolNix reads an attribute of a master as an element inside it. So
/// an attribute is refused where it is not read: passed over, it would be
/// a part of the chapters lost
#[test]
fn an_attribute_other_than_the_format_of_bytes_is_refused_with_its_line() {
    let atoms = [
        "<ChapterAtom ChapterUID=\"5\"><ChapterTimeStart>00:00:00</ChapterTimeStart></ChapterAtom>",
        "<ChapterAtom><ChapterTimeStart format=\"hex\">00:00:00</ChapterTimeStart></ChapterAtom>",
    ];

    for atom in atoms {
        let refused = chapters_of(&document(atom)).unwrap_err();
        assert!(
            matches!(refused, ChapterFileError::XmlAttribute { line: 4, .. }),
            "{atom}: {refused:?}"
        );
    }
}

#[test]
fn a_value_that_is_no_number_or_no_time_is_refused_with_its_line() {
    let atoms = [
        "<ChapterUID>five</ChapterUID><ChapterTimeStart>00:00:00</ChapterTimeStart>",
        "<ChapterUID>-5</ChapterUID><ChapterTimeStart>00:00:00</ChapterTimeStart>",
        "<ChapterUID>18446744073709551616</ChapterUID><ChapterTimeStart>00:00:00</ChapterTimeStart>",
        "<ChapterUID></ChapterUID><ChapterTimeStart>00:00:00</ChapterTimeStart>",
        "<ChapterTimeStart>5</ChapterTimeStart>",
        "<ChapterTimeStart>00:60:00</ChapterTimeStart>",
        "<ChapterTimeStart>00:00:00,5</ChapterTimeStart>",
        "<ChapterTimeStart>00:00:00.1234567890</ChapterTimeStart>",
        "<ChapterTimeStart>5124096:00:00</ChapterTimeStart>",
        "<ChapterTimeStart>1500ms</ChapterTimeStart>",
    ];

    for atom in atoms {
        let refused =
            chapters_of(&document(&format!("<ChapterAtom>{atom}</ChapterAtom>"))).unwrap_err();
        assert!(
            matches!(refused, ChapterFileError::XmlValue { line: 4, .. }),
            "{atom}: {refused:?}"
        );
    }
}

/// A declared entity may hold elements, which would lie deeper than the
/// document's text shows. The DOCTYPE of chapter XML declares nothing
#[test]
fn a_doctype_that_declares_anything_is_refused() {
    let xml = "<?xml version=\"1.0\"?>\n\
               <!DOCTYPE Chapters [ <!ENTITY atom \"<ChapterAtom/>\"> ]>\n\
               <Chapters><EditionEntry>&atom;</EditionEntry></Chapters>";

    let refused = chapters_of(xml).unwrap_err();

    assert!(matches!(refused, ChapterFileError::Xml(_)), "{refused:?}");
}

/// What looks like a tag inside a comment or a CDATA section is none, and
/// counts for no depth
#[test]
fn tags_inside_a_comment_or_a_section_of_text_count_for_no_depth() {
    let tags = "<ChapterAtom>".repeat(4 * MOST_NESTED);
    let atom = format!(
        "<!-- {tags} --><ChapterAtom><ChapterUID>1</ChapterUID>\
         <ChapterTimeStart>00:00:03</ChapterTimeStart><ChapterDisplay>\
         <ChapterString><![CDATA[{tags}]]></ChapterString></ChapterDisplay></ChapterAtom>"
    );

    let read = chapters_of(&document(&atom)).unwrap();

    assert_eq!(starts_and_names(&read), [(Duration::from_secs(3), tags)]);
}

/// A chapter may hold chapters. A document is read by calls as deep as its
/// elements lie, so one past a depth no real chapters reach is refused,
/// and Chapters as deep are written to that depth
#[test]
fn chapters_inside_each_other_are_read_and_written_to_a_depth() {
    let nested = |depth: usize| {
        let open = "<ChapterAtom><ChapterUID>1</ChapterUID>\
                    <ChapterTimeStart>00:00:00</ChapterTimeStart>";

        document(&format!(
            "{}{}",
            open.repeat(depth),
            "</ChapterAtom>".repeat(depth)
        ))
    };

    // the Chapters and the edition are two of the masters around a chapter
    let deepest = chapters_of(&nested(MOST_NESTED - 1)).unwrap();
    assert_eq!(chapters_of(&xml_of(&deepest)).unwrap(), deepest);

    let refused = chapters_of(&nested(MOST_NESTED)).unwrap_err();
    assert!(
        matches!(refused, ChapterFileError::XmlTooDeep { line: 4 }),
        "{refused:?}"
    );
    let refused = chapters_of(&nested(100_000)).unwrap_err();
    assert!(
        matches!(refused, ChapterFileError::XmlTooDeep { line: 4 }),
        "{refused:?}"
    );

    // a chapter that holds nothing lies as deep as the values of the one around it
    let bare = |depth: usize| {
        let (open, close) = (
            "<ChapterAtom>".repeat(depth),
            "</ChapterAtom>".repeat(depth),
        );

        document(&format!("{open}{close}"))
    };
    let deepest = chapters_of(&bare(MOST_NESTED - 1)).unwrap();
    assert_eq!(chapters_of(&xml_of(&deepest)).unwrap(), deepest);
    let refused = chapters_of(&bare(MOST_NESTED)).unwrap_err();
    assert!(
        matches!(refused, ChapterFileError::XmlTooDeep { line: 4 }),
        "{refused:?}"
    );

    let mut deeper = Vec::new();
    write_uint(&mut deeper, id::CHAPTER_UID, 1);
    for _ in 0..1000 {
        let inner = std::mem::take(&mut deeper);
        write_element(&mut deeper, id::CHAPTER_ATOM, &inner);
    }
    let mut of_edition = Vec::new();
    write_element(&mut of_edition, id::EDITION_ENTRY, &deeper);
    let written = xml_of(&Chapters::from_source(&of_edition).unwrap());
    assert!(written.contains("is left out"));
    assert!(written.lines().count() < 4 * MOST_NESTED);
}
