use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ebml::{children, read_uint, readable_children};
use crate::id;

/// What a Chapters element is to an editor of its chapters
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChapterShape {
    /// One edition of chapters that have a time and one name at most, in
    /// the element's order
    Plain(Vec<PlainChapter>),
    /// Chapters an editor leaves as they are. A chapter inside a chapter is
    /// counted too
    Other { editions: u64, chapters: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlainChapter {
    pub uid: u64,
    pub start: Duration,
    /// Empty for a chapter without a name
    pub name: String,
}

/// The shape of the Chapters whose data is `data`. The chapters are a
/// plain list when all of this holds:
///
/// - There is one EditionEntry at most. It is neither hidden nor ordered.
///   Beside its chapters it holds nothing but an EditionUID and an
///   EditionFlagDefault.
/// - A chapter has one ChapterUID and one ChapterTimeStart. It may have a
///   ChapterTimeEnd, a ChapterStringUID, a ChapterPhysicalEquiv, a
///   ChapterFlagHidden of 0, a ChapterFlagEnabled of 1 and one
///   ChapterDisplay. It holds nothing else, so no chapter of its own.
/// - A ChapterDisplay has one ChapString at most. Beside it the display
///   holds nothing but its languages and its countries.
/// - No ChapterUID is 0, and no two chapters have the same one.
///
/// A Void and a CRC-32 are passed over. Any other element makes the
/// chapters `Other`: one this crate does not know may change what a
/// chapter is. So does an element that does not read
pub(crate) fn shape(data: &[u8]) -> ChapterShape {
    if let Some(chapters) = plain_list(data) {
        return ChapterShape::Plain(chapters);
    }

    let children = readable_children(data);
    let editions = children
        .iter()
        .filter(|child| child.header.id == id::EDITION_ENTRY);

    ChapterShape::Other {
        editions: editions.clone().count() as u64,
        chapters: editions.map(|edition| chapters_in(edition.data)).sum(),
    }
}

/// How many ChapterAtoms the EditionEntry whose data is `edition` holds,
/// with those inside a ChapterAtom. A master that does not read whole
/// gives the chapters ahead of the fault
fn chapters_in(edition: &[u8]) -> u64 {
    let mut count = 0;
    let mut masters = vec![edition];
    while let Some(data) = masters.pop() {
        for child in readable_children(data) {
            if child.header.id == id::CHAPTER_ATOM {
                count += 1;
                masters.push(child.data);
            }
        }
    }

    count
}

/// The chapters of the Chapters whose data is `data`. `None` when they
/// are no plain list
fn plain_list(data: &[u8]) -> Option<Vec<PlainChapter>> {
    let mut editions = Vec::new();
    for child in children(data).ok()? {
        match child.header.id {
            id::EDITION_ENTRY => editions.push(child),
            id::VOID | id::CRC_32 => {}
            _ => return None,
        }
    }

    let edition = match editions[..] {
        [] => return Some(Vec::new()),
        [edition] => edition,
        _ => return None,
    };
    let mut chapters = Vec::new();
    for field in children(edition.data).ok()? {
        match field.header.id {
            id::CHAPTER_ATOM => chapters.push(plain_chapter(field.data)?),
            id::EDITION_FLAG_HIDDEN | id::EDITION_FLAG_ORDERED
                if flag(field.data, false) == Some(false) => {}
            id::EDITION_UID | id::EDITION_FLAG_DEFAULT | id::VOID | id::CRC_32 => {}
            _ => return None,
        }
    }

    let mut uids = HashSet::new();
    let told_apart = (chapters.iter()).all(|chapter| chapter.uid != 0 && uids.insert(chapter.uid));

    told_apart.then_some(chapters)
}

/// The chapter of the ChapterAtom whose data is `data`. `None` when it is
/// no chapter of a plain list
fn plain_chapter(data: &[u8]) -> Option<PlainChapter> {
    let (mut uid, mut start, mut end, mut name) = (None, None, None, None);
    for field in children(data).ok()? {
        match field.header.id {
            id::CHAPTER_UID if uid.is_none() => uid = Some(read_uint(field.data).ok()?),
            id::CHAPTER_TIME_START if start.is_none() => {
                start = Some(read_uint(field.data).ok()?);
            }
            id::CHAPTER_TIME_END if end.is_none() => end = Some(read_uint(field.data).ok()?),
            id::CHAPTER_DISPLAY if name.is_none() => name = Some(plain_name(field.data)?),
            id::CHAPTER_FLAG_HIDDEN if flag(field.data, false) == Some(false) => {}
            id::CHAPTER_FLAG_ENABLED if flag(field.data, true) == Some(true) => {}
            id::CHAPTER_STRING_UID | id::CHAPTER_PHYSICAL_EQUIV | id::VOID | id::CRC_32 => {}
            _ => return None,
        }
    }

    Some(PlainChapter {
        uid: uid?,
        // a ChapterTimeStart counts nanoseconds, whatever the
        // TimestampScale (RFC 9559, 5.1.7.1.4.3)
        start: Duration::from_nanos(start?),
        name: name.unwrap_or_default(),
    })
}

/// The name of the ChapterDisplay whose data is `data`, empty without a
/// ChapString. `None` when the display is none of a plain list
fn plain_name(data: &[u8]) -> Option<String> {
    let mut name = None;
    for field in children(data).ok()? {
        match field.header.id {
            id::CHAP_STRING if name.is_none() => name = Some(text(field.data)),
            id::CHAP_LANGUAGE
            | id::CHAP_LANGUAGE_BCP47
            | id::CHAP_COUNTRY
            | id::VOID
            | id::CRC_32 => {}
            _ => return None,
        }
    }

    Some(name.unwrap_or_default())
}

/// The value of a flag whose data is `data`. An element without data has
/// its default value (RFC 8794, 6.1). `None` for a value that is neither 0
/// nor 1
fn flag(data: &[u8], default: bool) -> Option<bool> {
    if data.is_empty() {
        return Some(default);
    }

    match read_uint(data).ok()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// The text of a string element whose data is `data`. A zero byte ends the
/// text, and what follows it is ignored (RFC 8794, 13)
pub(crate) fn text(data: &[u8]) -> String {
    let end = data.iter().position(|b| *b == 0).unwrap_or(data.len());

    String::from_utf8_lossy(&data[..end]).into_owned()
}
