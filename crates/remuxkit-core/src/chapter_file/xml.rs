use std::collections::HashSet;
use std::fmt::Write;
use std::io;

use muxkit::Chapters;
use muxkit::ebml::{read_uint, readable_children, write_element, write_uint};
use muxkit::id::{self, Id};
use roxmltree::{Document, Node, ParsingOptions};

use super::ChapterFileError;
use super::text::{nanos_of_time, number_of};

/// The most masters that may lie around a master of chapters. A chapter
/// inside a chapter is one more. Each master is read and written by a call
/// inside the call of the master around it. Without a limit, chapters
/// nested deep enough would overflow the stack
pub(super) const MOST_NESTED: usize = 64;

/// How the value of an element of chapters is written in XML
#[derive(Clone, Copy, PartialEq, Eq)]
enum Value {
    /// Other elements
    Master,
    /// A whole number in decimal digits
    Uint,
    /// A count of nanoseconds, as `HH:MM:SS.nnnnnnnnn`
    Time,
    Text,
    /// Bytes, as hex digits
    Binary,
}

/// An element of chapters and the name Matroska's chapter XML gives it
struct Named {
    name: &'static str,
    id: Id,
    value: Value,
    /// The master that holds it
    inside: Id,
}

const fn named(name: &'static str, id: Id, value: Value, inside: Id) -> Named {
    Named {
        name,
        id,
        value,
        inside,
    }
}

/// The name of the document's root, which stands for the Chapters
const ROOT: &str = "Chapters";

/// Every element of chapters that the XML names. Some names differ from
/// the element's own: `ChapterTrackNumber` is the ChapterTrackUID,
/// `ChapLanguageIETF` the ChapLanguageBCP47 and `ChapterSegmentUID` the
/// ChapterSegmentUUID. A ChapterAtom is listed twice, since a chapter may
/// hold chapters
const ELEMENTS: &[Named] = &[
    named(
        "EditionEntry",
        id::EDITION_ENTRY,
        Value::Master,
        id::CHAPTERS,
    ),
    named(
        "EditionUID",
        id::EDITION_UID,
        Value::Uint,
        id::EDITION_ENTRY,
    ),
    named(
        "EditionFlagHidden",
        id::EDITION_FLAG_HIDDEN,
        Value::Uint,
        id::EDITION_ENTRY,
    ),
    named(
        "EditionFlagDefault",
        id::EDITION_FLAG_DEFAULT,
        Value::Uint,
        id::EDITION_ENTRY,
    ),
    named(
        "EditionFlagOrdered",
        id::EDITION_FLAG_ORDERED,
        Value::Uint,
        id::EDITION_ENTRY,
    ),
    named(
        "EditionDisplay",
        id::EDITION_DISPLAY,
        Value::Master,
        id::EDITION_ENTRY,
    ),
    named(
        "EditionString",
        id::EDITION_STRING,
        Value::Text,
        id::EDITION_DISPLAY,
    ),
    named(
        "EditionLanguageIETF",
        id::EDITION_LANGUAGE_IETF,
        Value::Text,
        id::EDITION_DISPLAY,
    ),
    named(
        "ChapterAtom",
        id::CHAPTER_ATOM,
        Value::Master,
        id::EDITION_ENTRY,
    ),
    named(
        "ChapterAtom",
        id::CHAPTER_ATOM,
        Value::Master,
        id::CHAPTER_ATOM,
    ),
    named("ChapterUID", id::CHAPTER_UID, Value::Uint, id::CHAPTER_ATOM),
    named(
        "ChapterStringUID",
        id::CHAPTER_STRING_UID,
        Value::Text,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterTimeStart",
        id::CHAPTER_TIME_START,
        Value::Time,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterTimeEnd",
        id::CHAPTER_TIME_END,
        Value::Time,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterFlagHidden",
        id::CHAPTER_FLAG_HIDDEN,
        Value::Uint,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterFlagEnabled",
        id::CHAPTER_FLAG_ENABLED,
        Value::Uint,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterSegmentUID",
        id::CHAPTER_SEGMENT_UUID,
        Value::Binary,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterSegmentEditionUID",
        id::CHAPTER_SEGMENT_EDITION_UID,
        Value::Uint,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterPhysicalEquiv",
        id::CHAPTER_PHYSICAL_EQUIV,
        Value::Uint,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterSkipType",
        id::CHAPTER_SKIP_TYPE,
        Value::Uint,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterTrack",
        id::CHAPTER_TRACK,
        Value::Master,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterTrackNumber",
        id::CHAPTER_TRACK_UID,
        Value::Uint,
        id::CHAPTER_TRACK,
    ),
    named(
        "ChapterDisplay",
        id::CHAPTER_DISPLAY,
        Value::Master,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterString",
        id::CHAP_STRING,
        Value::Text,
        id::CHAPTER_DISPLAY,
    ),
    named(
        "ChapterLanguage",
        id::CHAP_LANGUAGE,
        Value::Text,
        id::CHAPTER_DISPLAY,
    ),
    named(
        "ChapLanguageIETF",
        id::CHAP_LANGUAGE_BCP47,
        Value::Text,
        id::CHAPTER_DISPLAY,
    ),
    named(
        "ChapterCountry",
        id::CHAP_COUNTRY,
        Value::Text,
        id::CHAPTER_DISPLAY,
    ),
    named(
        "ChapterProcess",
        id::CHAP_PROCESS,
        Value::Master,
        id::CHAPTER_ATOM,
    ),
    named(
        "ChapterProcessCodecID",
        id::CHAP_PROCESS_CODEC_ID,
        Value::Uint,
        id::CHAP_PROCESS,
    ),
    named(
        "ChapterProcessPrivate",
        id::CHAP_PROCESS_PRIVATE,
        Value::Binary,
        id::CHAP_PROCESS,
    ),
    named(
        "ChapterProcessCommand",
        id::CHAP_PROCESS_COMMAND,
        Value::Master,
        id::CHAP_PROCESS,
    ),
    named(
        "ChapterProcessTime",
        id::CHAP_PROCESS_TIME,
        Value::Uint,
        id::CHAP_PROCESS_COMMAND,
    ),
    named(
        "ChapterProcessData",
        id::CHAP_PROCESS_DATA,
        Value::Binary,
        id::CHAP_PROCESS_COMMAND,
    ),
];

/// The Chapters that `text` states, a document of Matroska's chapter XML.
///
/// Each element of the XML is written as the element of Matroska it
/// names, in the document's order. A ChapterAtom without a ChapterUID gets
/// one drawn. Nothing else is added, and no value is held to what a
/// Matroska file allows, so the Chapters are what the document states.
///
/// Fails for a document that states no chapter
pub(super) fn chapters_of(text: &str) -> Result<Chapters, ChapterFileError> {
    refuse_deep_nesting(text)?;
    // an older MKVToolNix wrote the DOCTYPE that a newer one comments out
    let options = ParsingOptions {
        allow_dtd: true,
        ..ParsingOptions::default()
    };
    let document = Document::parse_with_options(text, options)
        .map_err(|error| ChapterFileError::Xml(error.to_string()))?;
    let root = document.root_element();
    let root_name = root.tag_name().name();
    if root_name != ROOT {
        return Err(ChapterFileError::XmlRoot {
            name: root_name.to_owned(),
        });
    }

    let stated = root.descendants();
    let stated = stated.filter(|node| node.tag_name().name() == "ChapterUID");
    let mut reading = Reading {
        document: &document,
        taken: stated.filter_map(|uid| number_of(&text_of(uid))).collect(),
        chapters: 0,
    };
    let data = reading.data_of(root, id::CHAPTERS, 0)?;
    if reading.chapters == 0 {
        return Err(ChapterFileError::NoChapter);
    }

    Chapters::from_source(&data).map_err(|error| ChapterFileError::Unwritable(error.to_string()))
}

/// Fails for a document whose elements lie deeper inside each other than
/// those of a document `xml_of` writes. roxmltree reads an element inside
/// an element by a call inside a call, and has no limit of its own.
///
/// Fails too for a DOCTYPE that declares anything. A declared entity may
/// hold elements, which the text would not show as nested. The DOCTYPE of
/// chapter XML names a file and declares nothing.
///
/// A text that is no XML passes. The parser says what is wrong with it
fn refuse_deep_nesting(text: &str) -> Result<(), ChapterFileError> {
    const PASSED_OVER: [(&str, &str); 3] = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")];

    let mut depth = 0_usize;
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        let mut passed_over = PASSED_OVER.iter();
        if let Some((open, close)) = passed_over.find(|(open, _)| rest.starts_with(open)) {
            let Some(end) = rest[open.len()..].find(close) else {
                break;
            };

            rest = &rest[open.len() + end + close.len()..];
            continue;
        }

        let Some((tag, declares)) = tag_at_start(rest) else {
            break;
        };

        if tag.starts_with("<!") && declares {
            let reason = "its DOCTYPE declares entities or elements, and those are not read";

            return Err(ChapterFileError::Xml(reason.to_owned()));
        }

        if tag.starts_with("</") {
            depth = depth.saturating_sub(1);
        } else if !tag.starts_with("<!") && !tag.ends_with("/>") {
            depth += 1;
        }

        // the Chapters are the first element, and the values of the deepest
        // master lie one below it
        if depth > MOST_NESTED + 2 {
            let before = &text[..text.len() - rest.len()];

            return Err(ChapterFileError::XmlTooDeep {
                line: 1 + before.matches('\n').count(),
            });
        }

        rest = &rest[tag.len()..];
    }

    Ok(())
}

/// The tag or the declaration that `text` starts with, up to its `>`, and
/// whether a `[` opens declarations inside it. A `>` and a `[` inside
/// quotes are part of a value. `None` for one that does not end
fn tag_at_start(text: &str) -> Option<(&str, bool)> {
    let mut quote = None;
    let mut declares = false;
    for (at, byte) in text.bytes().enumerate() {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'[') => declares = true,
            (None, b'>') => return Some((&text[..=at], declares)),
            (None, _) => {}
        }
    }

    None
}

/// The text an element of XML holds: its text and its CDATA sections, one
/// after another
fn text_of(node: Node) -> String {
    let texts = node.children().filter(|child| child.is_text());

    texts.filter_map(|text| text.text()).collect()
}

/// A read of a document of chapter XML
struct Reading<'d, 'input> {
    document: &'d Document<'input>,
    /// The ChapterUIDs the document states, and the ones drawn so far
    taken: HashSet<u64>,
    /// How many ChapterAtoms were read
    chapters: usize,
}

impl Reading<'_, '_> {
    /// The line of the document that `node` starts on, counted from 1
    fn line(&self, node: Node) -> usize {
        self.document.text_pos_at(node.range().start).row as usize
    }

    /// The data of the master `inside`, which `node` states. `depth` counts
    /// the masters around it
    fn data_of(
        &mut self,
        node: Node,
        inside: Id,
        depth: usize,
    ) -> Result<Vec<u8>, ChapterFileError> {
        let mut data = Vec::new();
        let mut has_uid = false;
        for child in node.children().filter(Node::is_element) {
            let name = child.tag_name().name();
            // MKVToolNix names a Void so, and writes none
            if name == "EBMLVoid" {
                continue;
            }

            let mut elements = ELEMENTS.iter();
            let named = elements.find(|element| element.name == name && element.inside == inside);
            let Some(element) = named else {
                return Err(ChapterFileError::XmlElement {
                    line: self.line(child),
                    name: name.to_owned(),
                    inside: node.tag_name().name().to_owned(),
                });
            };

            self.refuse_attributes(child, element)?;
            has_uid |= element.id == id::CHAPTER_UID;
            match element.value {
                Value::Master if depth == MOST_NESTED => {
                    return Err(ChapterFileError::XmlTooDeep {
                        line: self.line(child),
                    });
                }
                Value::Master => {
                    self.chapters += usize::from(element.id == id::CHAPTER_ATOM);
                    let inner = self.data_of(child, element.id, depth + 1)?;
                    write_element(&mut data, element.id, &inner);
                }
                Value::Uint => {
                    let value = number_of(&self.value_of(child)?);
                    let value = value.ok_or_else(|| self.no_value(child, "whole number"))?;
                    write_uint(&mut data, element.id, value);
                }
                Value::Time => {
                    let nanos = nanos_of_time(&self.value_of(child)?, &['.'], true);
                    let expected = "time as `HH:MM:SS.nnnnnnnnn`";
                    let nanos = nanos.ok_or_else(|| self.no_value(child, expected))?;
                    write_uint(&mut data, element.id, nanos);
                }
                Value::Text => {
                    write_element(&mut data, element.id, self.value_of(child)?.as_bytes())
                }
                Value::Binary => write_element(&mut data, element.id, &self.bytes_of(child)?),
            }
        }

        if inside == id::CHAPTER_ATOM && !has_uid {
            let mut with_uid = Vec::with_capacity(data.len() + 11);
            write_uint(&mut with_uid, id::CHAPTER_UID, self.drawn_uid()?);
            with_uid.extend(data);
            data = with_uid;
        }

        Ok(data)
    }

    /// A ChapterUID that is not 0 and that no chapter of the document has
    /// (RFC 9559, 5.1.7.1.4.1)
    fn drawn_uid(&mut self) -> Result<u64, ChapterFileError> {
        loop {
            let uid = getrandom::u64().map_err(io::Error::from)?;
            if uid != 0 && self.taken.insert(uid) {
                return Ok(uid);
            }
        }
    }

    /// The text of `node`, which holds a value and no element
    fn value_of(&self, node: Node) -> Result<String, ChapterFileError> {
        match node.children().find(Node::is_element) {
            None => Ok(text_of(node)),
            Some(element) => Err(ChapterFileError::XmlElement {
                line: self.line(element),
                name: element.tag_name().name().to_owned(),
                inside: node.tag_name().name().to_owned(),
            }),
        }
    }

    /// The bytes `node` states, as hex digits or as the text itself. Hex
    /// digits may stand in groups, each with or without `0x` ahead
    fn bytes_of(&self, node: Node) -> Result<Vec<u8>, ChapterFileError> {
        let text = self.value_of(node)?;
        // a value without a format is Base64 in MKVToolNix's files
        let format = node.attribute("format").unwrap_or("base64");
        if format.eq_ignore_ascii_case("ascii") {
            return Ok(text.trim().as_bytes().to_vec());
        }

        if !format.eq_ignore_ascii_case("hex") {
            return Err(ChapterFileError::XmlBinaryFormat {
                line: self.line(node),
                name: node.tag_name().name().to_owned(),
                format: format.to_owned(),
            });
        }

        let digits: String = text.split_whitespace().collect();
        let digits = digits.replace("0x", "").replace("0X", "");
        let pairs = digits.as_bytes().chunks(2).map(|pair| match pair {
            [high, low] => Some(hex_value(*high)? << 4 | hex_value(*low)?),
            _ => None,
        });
        let bytes: Option<Vec<u8>> = pairs.collect();

        bytes.ok_or_else(|| self.no_value(node, "hex digits in pairs"))
    }

    fn no_value(&self, node: Node, expected: &'static str) -> ChapterFileError {
        ChapterFileError::XmlValue {
            line: self.line(node),
            name: node.tag_name().name().to_owned(),
            expected,
        }
    }

    /// Fails for an attribute of `node` other than the `format` of bytes.
    /// MKVToolNix reads an attribute of a master as an element inside it,
    /// so one passed over would be a part of the chapters lost
    fn refuse_attributes(&self, node: Node, element: &Named) -> Result<(), ChapterFileError> {
        let is_format = |name: &str| element.value == Value::Binary && name == "format";
        let mut attributes = node.attributes();
        match attributes.find(|attribute| !is_format(attribute.name())) {
            None => Ok(()),
            Some(attribute) => Err(ChapterFileError::XmlAttribute {
                line: self.line(node),
                name: node.tag_name().name().to_owned(),
                attribute: attribute.name().to_owned(),
            }),
        }
    }
}

fn hex_value(digit: u8) -> Option<u8> {
    char::from(digit).to_digit(16).map(|value| value as u8)
}

/// `chapters` as a document of Matroska's chapter XML, which states any
/// chapters, a plain list or not.
///
/// The document is as MKVToolNix writes it, so its tools read it: the
/// byte order mark of UTF-8, the commented DOCTYPE, an indent of two
/// spaces, and the elements in the order of the Chapters. Lines end in a
/// line feed. A Void and a CRC-32 are left out. An element the XML has no
/// name for is left out too, and a comment in its place says so
pub fn xml_of(chapters: &Chapters) -> String {
    let mut xml = String::from(
        "\u{feff}<?xml version=\"1.0\"?>\n\
         <!-- <!DOCTYPE Chapters SYSTEM \"matroskachapters.dtd\"> -->\n",
    );
    write_master(&mut xml, ROOT, id::CHAPTERS, chapters.data(), 0);

    xml
}

/// Writes the master `id` of `data` as the element `name` of XML, and what
/// it holds, at `depth` masters deep
fn write_master(xml: &mut String, name: &str, id: Id, data: &[u8], depth: usize) {
    let indent = "  ".repeat(depth);
    let _ = writeln!(xml, "{indent}<{name}>");
    for child in readable_children(data) {
        let child_id = child.header.id;
        if child_id == id::VOID || child_id == id::CRC_32 {
            continue;
        }

        let mut elements = ELEMENTS.iter();
        let named = elements.find(|element| element.id == child_id && element.inside == id);
        let stated = match named {
            Some(element) if element.value == Value::Master && depth < MOST_NESTED => {
                write_master(xml, element.name, child_id, child.data, depth + 1);
                continue;
            }
            Some(element) => stated(element.value, child.data).map(|stated| (element.name, stated)),
            None => None,
        };
        let _ = match stated {
            Some((name, (attribute, value))) => {
                writeln!(xml, "{indent}  <{name}{attribute}>{value}</{name}>")
            }
            None => writeln!(
                xml,
                "{indent}  <!-- an element with the ID {child_id:#X} is left out -->"
            ),
        };
    }

    let _ = writeln!(xml, "{indent}</{name}>");
}

/// The value of an element's `data` as XML states it, behind the attribute
/// that says how it is stated. `None` for a master, and for data that is
/// no such value
fn stated(value: Value, data: &[u8]) -> Option<(&'static str, String)> {
    Some(match value {
        Value::Master => return None,
        Value::Uint => ("", read_uint(data).ok()?.to_string()),
        Value::Time => ("", time_of(read_uint(data).ok()?)),
        Value::Text => ("", escaped(data)),
        Value::Binary => {
            let digits = data.iter().map(|byte| format!("{byte:02x}"));

            (" format=\"hex\"", digits.collect())
        }
    })
}

/// A count of nanoseconds as `HH:MM:SS.nnnnnnnnn`, with more digits for
/// the hours past 99
fn time_of(nanos: u64) -> String {
    let seconds = nanos / 1_000_000_000;
    let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
    let (seconds, nanos) = (seconds % 60, nanos % 1_000_000_000);

    format!("{hours:02}:{minutes:02}:{seconds:02}.{nanos:09}")
}

/// The text of a string element's `data` as XML holds it. The text ends at
/// its first zero byte (RFC 8794, 13). A character XML 1.0 cannot hold is
/// left out. A carriage return is written by its number, since a reader of
/// XML turns a bare one into a line feed
fn escaped(data: &[u8]) -> String {
    let end = data.iter().position(|byte| *byte == 0);
    let text = String::from_utf8_lossy(&data[..end.unwrap_or(data.len())]);
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '\r' => escaped.push_str("&#13;"),
            '\t' | '\n' => escaped.push(character),
            '\u{fffe}' | '\u{ffff}' => {}
            control if control < ' ' => {}
            other => escaped.push(other),
        }
    }

    escaped
}
