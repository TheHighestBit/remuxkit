use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Error;
use crate::check::crc_holds_in;
use crate::ebml::{
    Child, Header, Rebuilt, children, read_uint, readable_children, rebuild_to_end, write_crc,
    write_element, write_uint,
};
use crate::layout::Placed;
use crate::{id, uids};

/// The language of a name whose language nobody stated, as a ChapLanguage
/// and as a ChapLanguageBCP47 hold it
const UNDETERMINED: &[u8] = b"und";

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

/// A row of the list of chapters an edit writes
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChapterRow {
    /// The ChapterUID of the chapter of the source whose other elements the
    /// row keeps. `None` is a new chapter, whose UID is drawn
    pub uid: Option<u64>,
    pub start: Duration,
    /// Empty is a chapter without a name
    pub name: String,
}

/// The UIDs a tag names the editions and the chapters of a file by
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChapterUids {
    pub editions: HashSet<u64>,
    pub chapters: HashSet<u64>,
}

impl ChapterUids {
    /// Whether a TagEditionUID of `uid` names an edition of these. A UID of
    /// 0 names every edition of a file (RFC 9559, 5.1.8.1.1.4), so it
    /// names one where the file has a chapter at all
    pub(crate) fn hold_edition(&self, uid: u64) -> bool {
        match uid {
            0 => !self.editions.is_empty() || !self.chapters.is_empty(),
            uid => self.editions.contains(&uid),
        }
    }

    /// Whether a TagChapterUID of `uid` names a chapter of these. A UID of
    /// 0 names every chapter of a file (RFC 9559, 5.1.8.1.1.5)
    pub(crate) fn hold_chapter(&self, uid: u64) -> bool {
        match uid {
            0 => !self.chapters.is_empty(),
            uid => self.chapters.contains(&uid),
        }
    }
}

/// A chapter of a plain list, as its ChapterAtom states it
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatedChapter {
    uid: u64,
    /// In nanoseconds, as a ChapterTimeStart counts whatever the
    /// TimestampScale (RFC 9559, 5.1.7.1.4.3)
    start: u64,
    /// In nanoseconds
    end: Option<u64>,
    name: String,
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
        let chapters = chapters.into_iter().map(|chapter| PlainChapter {
            uid: chapter.uid,
            start: Duration::from_nanos(chapter.start),
            name: chapter.name,
        });
        return ChapterShape::Plain(chapters.collect());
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

/// Whether the Chapters whose data is `edited` hold a ChapLanguageBCP47, an
/// element of Matroska version 4, that those of `source` do not. A chapter
/// is told by its UID. It holds one where it has more of them than the
/// chapter of `source` has
pub(crate) fn adds_bcp47(source: &[u8], edited: &[u8]) -> bool {
    let of_source = bcp47_by_chapter(source);
    let mut of_edited = bcp47_by_chapter(edited).into_iter();

    of_edited.any(|(uid, count)| count > of_source.get(&uid).copied().unwrap_or(0))
}

/// The count of ChapLanguageBCP47 elements in the ChapterDisplays of each
/// chapter of the Chapters whose data is `data`, by the chapter's UID. A
/// chapter inside a chapter counts on its own. Chapters without a UID
/// count together under 0, which is no chapter's UID
fn bcp47_by_chapter(data: &[u8]) -> HashMap<u64, usize> {
    let editions = readable_children(data);
    let editions = (editions.iter()).filter(|child| child.header.id == id::EDITION_ENTRY);
    let mut atoms: Vec<&[u8]> = Vec::new();
    for edition in editions {
        let fields = readable_children(edition.data).into_iter();
        let inside = fields.filter(|field| field.header.id == id::CHAPTER_ATOM);
        atoms.extend(inside.map(|atom| atom.data));
    }

    let mut counts = HashMap::new();
    while let Some(atom) = atoms.pop() {
        let (mut uid, mut count) = (0, 0);
        for field in readable_children(atom) {
            match field.header.id {
                id::CHAPTER_UID => uid = read_uint(field.data).unwrap_or(0),
                id::CHAPTER_ATOM => atoms.push(field.data),
                id::CHAPTER_DISPLAY => {
                    let inside = readable_children(field.data).into_iter();
                    count += inside
                        .filter(|field| field.header.id == id::CHAP_LANGUAGE_BCP47)
                        .count();
                }
                _ => {}
            }
        }
        *counts.entry(uid).or_default() += count;
    }

    counts
}

/// Fails where an edit changes a master that does not match the CRC-32 it
/// starts with. RFC 8794, 14.2, asks that of a change in place. `source` is
/// the data of a file's Chapters, which starts at byte `source_at` of the
/// file. `edited` is the data that takes its place.
///
/// The masters are the EditionEntry of a plain list, its chapters and their
/// ChapterDisplays. A chapter is told by its UID. A master that `edited`
/// holds with the same bytes is not changed. A master that `edited` leaves
/// out goes whole, and is not held to its CRC-32
pub(crate) fn changed_masters_match_their_crcs(
    source: &[u8],
    edited: &[u8],
    source_at: u64,
) -> Result<(), Error> {
    // an edit writes none of the elements of chapters that are no plain
    // list
    if PlainSource::read(source).is_none() {
        return Ok(());
    }

    fn first<'a>(data: &'a [u8], id: id::Id) -> Option<Child<'a>> {
        let mut children = readable_children(data).into_iter();

        children.find(|child| child.header.id == id)
    }

    fn atoms<'a>(edition: &'a [u8]) -> impl Iterator<Item = (Option<u64>, Child<'a>)> {
        let atoms = readable_children(edition).into_iter();
        let atoms = atoms.filter(|child| child.header.id == id::CHAPTER_ATOM);

        atoms.map(|atom| {
            let uid = first(atom.data, id::CHAPTER_UID);
            (uid.and_then(|uid| read_uint(uid.data).ok()), atom)
        })
    }

    let editions = (
        first(source, id::EDITION_ENTRY),
        first(edited, id::EDITION_ENTRY),
    );
    let (Some(edition), Some(edited_edition)) = editions else {
        return Ok(());
    };

    if edition.bytes == edited_edition.bytes {
        return Ok(());
    }

    let crc_holds = |master: &Child, at: u64| {
        let header = master.header;

        crc_holds_in(master.data, Placed { at, header })
    };
    let edition_at = source_at + edition.at as u64;
    crc_holds(&edition, edition_at)?;

    let edited_atoms: HashMap<u64, Child> = atoms(edited_edition.data)
        .filter_map(|(uid, atom)| Some((uid?, atom)))
        .collect();
    for (uid, atom) in atoms(edition.data) {
        let Some(edited_atom) = uid.and_then(|uid| edited_atoms.get(&uid)) else {
            continue;
        };

        if edited_atom.bytes == atom.bytes {
            continue;
        }

        let atom_at = edition_at + edition.header.len() as u64 + atom.at as u64;
        crc_holds(&atom, atom_at)?;

        let displays = (
            first(atom.data, id::CHAPTER_DISPLAY),
            first(edited_atom.data, id::CHAPTER_DISPLAY),
        );
        if let (Some(display), Some(edited_display)) = displays
            && display.bytes != edited_display.bytes
        {
            let display_at = atom_at + atom.header.len() as u64 + display.at as u64;
            crc_holds(&display, display_at)?;
        }
    }

    Ok(())
}

/// Every EditionUID and every ChapterUID of the Chapters whose data is
/// `data`, with those of a chapter inside a chapter. A master that does
/// not read whole gives the UIDs ahead of the fault
pub(crate) fn uids(data: &[u8]) -> ChapterUids {
    let mut uids = ChapterUids::default();
    let editions = readable_children(data);
    for edition in editions
        .iter()
        .filter(|child| child.header.id == id::EDITION_ENTRY)
    {
        let mut masters = Vec::new();
        for child in readable_children(edition.data) {
            match child.header.id {
                id::EDITION_UID => uids.editions.extend(read_uint(child.data).ok()),
                id::CHAPTER_ATOM => masters.push(child.data),
                _ => {}
            }
        }

        while let Some(atom) = masters.pop() {
            for child in readable_children(atom) {
                match child.header.id {
                    id::CHAPTER_UID => uids.chapters.extend(read_uint(child.data).ok()),
                    id::CHAPTER_ATOM => masters.push(child.data),
                    _ => {}
                }
            }
        }
    }

    uids
}

/// The chapters of the Chapters whose data is `data`. `None` when they
/// are no plain list
fn plain_list(data: &[u8]) -> Option<Vec<StatedChapter>> {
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
fn plain_chapter(data: &[u8]) -> Option<StatedChapter> {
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

    Some(StatedChapter {
        uid: uid?,
        start: start?,
        end,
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

/// A chapter of a source's plain list, with the element that states it
struct SourceChapter<'a> {
    stated: StatedChapter,
    atom: Child<'a>,
}

/// The plain list of a source's Chapters
struct PlainSource<'a> {
    /// The data of the Chapters
    data: &'a [u8],
    /// In the element's order
    chapters: Vec<SourceChapter<'a>>,
}

impl<'a> PlainSource<'a> {
    /// The plain list of the Chapters whose data is `data`. `None` for
    /// chapters that are no plain list, and for Chapters without an
    /// EditionEntry
    fn read(data: &'a [u8]) -> Option<PlainSource<'a>> {
        let stated = plain_list(data)?;
        let is = |id| move |child: &Child| child.header.id == id;
        let edition = children(data)
            .ok()?
            .into_iter()
            .find(is(id::EDITION_ENTRY))?;
        let atoms = children(edition.data)
            .ok()?
            .into_iter()
            .filter(is(id::CHAPTER_ATOM));
        let chapters = stated
            .into_iter()
            .zip(atoms)
            .map(|(stated, atom)| SourceChapter { stated, atom });

        Some(PlainSource {
            data,
            chapters: chapters.collect(),
        })
    }

    /// The data of the Chapters with `atoms` in place of its ChapterAtoms.
    /// Each stands where the source's chapter of its place stood, and
    /// those past the source's last chapter follow it. What else the
    /// Chapters and its EditionEntry hold stays where it is, and a CRC-32
    /// either starts with is counted again
    fn with_atoms(&self, atoms: &[Vec<u8>]) -> Result<Vec<u8>, Error> {
        let mut data = Vec::new();
        let chapters = Header::new(id::CHAPTERS, 0);
        rebuild_to_end(&mut data, chapters, self.data, |out, rebuilt| {
            match rebuilt {
                Rebuilt::Child(edition) if edition.header.id == id::EDITION_ENTRY => {
                    let mut left = atoms.iter();
                    let mut stood = 0;
                    let mut body = Vec::new();
                    let own = |out: &mut Vec<u8>, rebuilt| {
                        let here = match rebuilt {
                            Rebuilt::Child(Child { header, bytes, .. })
                                if header.id != id::CHAPTER_ATOM =>
                            {
                                out.extend_from_slice(bytes);
                                0
                            }
                            Rebuilt::Child(_) => {
                                stood += 1;
                                match stood == self.chapters.len() {
                                    true => usize::MAX,
                                    false => 1,
                                }
                            }
                            // an edition without a chapter takes them at
                            // its end
                            Rebuilt::End => usize::MAX,
                        };
                        for atom in left.by_ref().take(here) {
                            out.extend_from_slice(atom);
                        }
                        Ok(())
                    };
                    let header = rebuild_to_end(&mut body, edition.header, edition.data, own)?;
                    header.write(out);
                    out.extend(body);
                }
                Rebuilt::Child(other) => out.extend_from_slice(other.bytes),
                Rebuilt::End => {}
            }
            Ok(())
        })?;

        Ok(data)
    }
}

/// A row of an edit, with what it is written from
struct PlacedRow<'r, 's, 'a> {
    /// In nanoseconds
    start: u64,
    row: &'r ChapterRow,
    /// The chapter of the source that the row names
    chapter: Option<&'s SourceChapter<'a>>,
}

/// The data of a Chapters that holds `rows` as one plain list, in the
/// order of their times. Rows at one time keep their order. `source` is
/// the data of the Chapters the list is written over, empty for none.
///
/// - A row with the UID of a chapter of `source` is that chapter's
///   ChapterAtom, with its start and its name set to the row's. What else
///   the atom holds stays. An atom the row changes nothing of is written
///   byte for byte.
/// - A changed name takes the place of the ChapString in the chapter's
///   ChapterDisplay. The display's languages and countries stay. A chapter
///   that had no ChapterDisplay gets one, as a new chapter does.
/// - A cleared name takes the chapter's ChapterDisplay away. A
///   ChapterDisplay that held no name stays.
/// - A row without a UID is a new ChapterAtom: a ChapterUID drawn at
///   random, the start, and a ChapterDisplay of the name in an
///   undetermined language. Without a language a reader takes the name
///   for English (RFC 9559, 5.1.7.1.4.11). A new chapter without a name
///   has no ChapterDisplay.
/// - A plain list of `source` keeps what else its Chapters and its
///   EditionEntry hold. Over chapters that are no plain list, and over no
///   chapters, the list is one EditionEntry of nothing but its chapters.
///   Chapters that start with a CRC-32 still start with one.
/// - The ends follow `ends_of`.
///
/// No row gives no chapters: empty data. `placed` says which rows fail
pub(crate) fn data_of_rows(source: &[u8], rows: &[ChapterRow]) -> Result<Vec<u8>, Error> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    // a drawn UID is none the source has. A tag of a chapter that goes
    // then names no new chapter
    let mut taken = uids(source).chapters;
    let source_data = source;
    let source = PlainSource::read(source);
    let of_source: &[SourceChapter] = source.as_ref().map_or(&[], |source| &source.chapters);
    let by_uid: HashMap<u64, &SourceChapter> = (of_source.iter())
        .map(|chapter| (chapter.stated.uid, chapter))
        .collect();

    let mut named = HashSet::new();
    let mut in_time = Vec::with_capacity(rows.len());
    for row in rows {
        in_time.push(placed(row, &by_uid, &mut named)?);
    }
    in_time.sort_by_key(|row| row.start);

    let ends = ends_of(of_source, &in_time);
    let mut atoms = Vec::with_capacity(in_time.len());
    for (placed, end) in in_time.iter().zip(ends) {
        let name = &placed.row.name;
        let mut atom = Vec::new();
        match placed.chapter {
            Some(chapter) => write_edited_atom(&mut atom, chapter, placed.start, name, end)?,
            None => {
                // a ChapterUID is not 0 (RFC 9559, 5.1.7.1.4.1). It names
                // one chapter, so no two chapters share one
                let uid = uids::drawn(|uid| taken.contains(&uid))?;
                taken.insert(uid);
                write_new_atom(&mut atom, uid, placed.start, name, end);
            }
        }
        atoms.push(atom);
    }

    match source {
        Some(source) => source.with_atoms(&atoms),
        None => {
            let mut edition = Vec::new();
            write_element(&mut edition, id::EDITION_ENTRY, &atoms.concat());

            Ok(checked_as(source_data, edition))
        }
    }
}

/// `data`, the data of a Chapters, with the CRC-32 of it ahead where the
/// Chapters whose data is `source` start with a CRC-32 and `data` does not
pub(crate) fn checked_as(source: &[u8], data: Vec<u8>) -> Vec<u8> {
    let starts_with_crc = |data: &[u8]| {
        let first = readable_children(data).into_iter().next();

        first.is_some_and(|first| first.header.id == id::CRC_32)
    };
    if !starts_with_crc(source) || starts_with_crc(&data) {
        return data;
    }

    let mut checked = Vec::with_capacity(data.len() + 6);
    write_crc(&mut checked, &data);
    checked.extend(data);

    checked
}

/// Whether `rows` state the plain list of the Chapters whose data is
/// `source` as it is. Each chapter then has a row with its UID, its start
/// and its name, the chapters lie in the order of their times, and no
/// other row is there
pub(crate) fn rows_state_the_list_of(source: &[u8], rows: &[ChapterRow]) -> bool {
    let ChapterShape::Plain(list) = shape(source) else {
        return false;
    };
    let mut in_time: Vec<&ChapterRow> = rows.iter().collect();
    in_time.sort_by_key(|row| row.start);
    let same = |(row, chapter): (&&ChapterRow, &PlainChapter)| {
        row.uid == Some(chapter.uid) && row.start == chapter.start && row.name == chapter.name
    };

    in_time.len() == list.len() && in_time.iter().zip(&list).all(same)
}

/// `row` with its start in nanoseconds and the chapter it names. `by_uid`
/// holds the chapters of the source's plain list. `named` holds the UIDs
/// of the rows before this one, and takes this row's.
///
/// Fails for a start past the nanoseconds a ChapterTimeStart counts. Fails
/// for a name that holds a zero byte: a zero byte ends a string in the
/// file (RFC 8794, 13), so the file would hold another name. Fails for a
/// UID that is no chapter of the source's plain list. Fails for a UID that
/// a row before this one has
fn placed<'r, 's, 'a>(
    row: &'r ChapterRow,
    by_uid: &HashMap<u64, &'s SourceChapter<'a>>,
    named: &mut HashSet<u64>,
) -> Result<PlacedRow<'r, 's, 'a>, Error> {
    let refused = |why: String| Err(Error::Format(why));
    let Ok(start) = u64::try_from(row.start.as_nanos()) else {
        return refused("a chapter starts past what a ChapterTimeStart holds".to_owned());
    };

    if row.name.contains('\0') {
        return refused("a chapter's name holds a zero byte".to_owned());
    }

    let chapter = match row.uid {
        None => None,
        Some(uid) => {
            let Some(chapter) = by_uid.get(&uid) else {
                return refused(format!(
                    "a row names the chapter of ChapterUID {uid}, and the source's list has none"
                ));
            };

            if !named.insert(uid) {
                return refused(format!("two rows name the chapter of ChapterUID {uid}"));
            }

            Some(*chapter)
        }
    };

    Ok(PlacedRow {
        start,
        row,
        chapter,
    })
}

/// Where each row of `rows` ends, in nanoseconds. `None` is a chapter
/// without an end. The rows are in the order of their times. `of_source`
/// are the chapters of the list the rows are written over.
///
/// - Rows that only rename the source's chapters keep each end as the
///   source states it.
/// - Any other edit goes by the shape of the source's ends. Where each
///   chapter of the source ends at the start of the next in time, each row
///   ends at the start of the next row. The last row ends where the
///   source's last chapter ends. A last row that starts after that end has
///   none.
/// - Ends stated in another way no longer fit beside a changed start, a
///   new row or a chapter without a row. Such an edit removes every end.
/// - Over a source without an end, no row gets one.
///
/// A row gets an end it did not have only as a new chapter: where a row
/// of a chapter is given one, every chapter of the source states one
fn ends_of(of_source: &[SourceChapter], rows: &[PlacedRow]) -> Vec<Option<u64>> {
    let renames = |row: &PlacedRow| {
        let chapter = row.chapter;
        chapter.is_some_and(|chapter| chapter.stated.start == row.start)
    };
    // no two rows name one chapter, so as many rows as chapters name each
    if rows.len() == of_source.len() && rows.iter().all(renames) {
        let own = |row: &PlacedRow| row.chapter.and_then(|chapter| chapter.stated.end);
        return rows.iter().map(own).collect();
    }

    let mut in_time: Vec<&StatedChapter> =
        (of_source.iter()).map(|chapter| &chapter.stated).collect();
    in_time.sort_by_key(|chapter| chapter.start);
    let each_ends_at_the_next = (in_time.windows(2)).all(|pair| pair[0].end == Some(pair[1].start));
    let last_end = in_time.last().and_then(|last| last.end);
    let Some(last_end) = last_end.filter(|_| each_ends_at_the_next) else {
        return vec![None; rows.len()];
    };

    let starts = rows.iter().map(|row| row.start);
    let next_starts = starts.clone().skip(1).map(Some).chain([None]);
    let ends = starts.zip(next_starts).map(|(start, next)| match next {
        Some(next) => Some(next),
        None => (start <= last_end).then_some(last_end),
    });

    ends.collect()
}

/// The ChapterAtom of `chapter` as an edit leaves it. `start` and `end`
/// are in nanoseconds. A field the edit does not change keeps its bytes.
/// An end takes the place of the one the chapter states, and `ends_of`
/// gives an end to no chapter that states none
fn write_edited_atom(
    out: &mut Vec<u8>,
    chapter: &SourceChapter,
    start: u64,
    name: &str,
    end: Option<u64>,
) -> Result<(), Error> {
    let stated = &chapter.stated;
    debug_assert!(end.is_none() || stated.end.is_some());
    if start == stated.start && name == stated.name && end == stated.end {
        out.extend_from_slice(chapter.atom.bytes);
        return Ok(());
    }

    let mut displayed = false;
    let mut body = Vec::new();
    let fields = |out: &mut Vec<u8>, rebuilt| {
        let field: Child = match rebuilt {
            Rebuilt::Child(field) => field,
            Rebuilt::End if !displayed && !name.is_empty() => {
                write_new_display(out, name);
                return Ok(());
            }
            Rebuilt::End => return Ok(()),
        };
        match field.header.id {
            id::CHAPTER_TIME_START if start != stated.start => {
                write_uint(out, id::CHAPTER_TIME_START, start);
            }
            id::CHAPTER_TIME_END if end != stated.end => {
                if let Some(end) = end {
                    write_uint(out, id::CHAPTER_TIME_END, end);
                }
            }
            id::CHAPTER_DISPLAY => {
                displayed = true;
                match name {
                    _ if name == stated.name => out.extend_from_slice(field.bytes),
                    "" => {}
                    _ => write_renamed_display(out, field, name)?,
                }
            }
            _ => out.extend_from_slice(field.bytes),
        }
        Ok(())
    };
    let header = rebuild_to_end(&mut body, chapter.atom.header, chapter.atom.data, fields)?;
    header.write(out);
    out.extend(body);

    Ok(())
}

/// The ChapterDisplay `display` with `name` as its ChapString. What else
/// it holds stays
fn write_renamed_display(out: &mut Vec<u8>, display: Child, name: &str) -> Result<(), Error> {
    let mut named = false;
    let mut body = Vec::new();
    let fields = |out: &mut Vec<u8>, rebuilt| {
        match rebuilt {
            Rebuilt::Child(Child { header, bytes, .. }) if header.id != id::CHAP_STRING => {
                out.extend_from_slice(bytes);
            }
            Rebuilt::Child(_) | Rebuilt::End if !named => {
                write_element(out, id::CHAP_STRING, name.as_bytes());
                named = true;
            }
            Rebuilt::Child(_) | Rebuilt::End => {}
        }
        Ok(())
    };
    let header = rebuild_to_end(&mut body, display.header, display.data, fields)?;
    header.write(out);
    out.extend(body);

    Ok(())
}

/// A ChapterDisplay of `name` in an undetermined language
fn write_new_display(out: &mut Vec<u8>, name: &str) {
    let mut display = Vec::new();
    write_element(&mut display, id::CHAP_STRING, name.as_bytes());
    write_element(&mut display, id::CHAP_LANGUAGE, UNDETERMINED);
    write_element(&mut display, id::CHAP_LANGUAGE_BCP47, UNDETERMINED);
    write_element(out, id::CHAPTER_DISPLAY, &display);
}

/// A ChapterAtom of a new chapter. Without a name it has no ChapterDisplay
fn write_new_atom(out: &mut Vec<u8>, uid: u64, start: u64, name: &str, end: Option<u64>) {
    let mut atom = Vec::new();
    write_uint(&mut atom, id::CHAPTER_UID, uid);
    write_uint(&mut atom, id::CHAPTER_TIME_START, start);
    if let Some(end) = end {
        write_uint(&mut atom, id::CHAPTER_TIME_END, end);
    }

    if !name.is_empty() {
        write_new_display(&mut atom, name);
    }

    write_element(out, id::CHAPTER_ATOM, &atom);
}
