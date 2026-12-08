use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

use super::super::attachments::{AddedFile, MediaTypeOf, stream};
use super::super::chapters::ChapterUids;
use super::super::check::{crc_holds_in, crc_holds_to};
use super::super::ebml::{
    Child, Header, Rebuilt, children, find_child, read_child_header, read_uint, readable_children,
    rebuild_to_end, uint_child, write_element, write_master,
};
use super::super::id::{self, Id};
use super::super::identify::read_fields_of_each;
use super::super::layout::{Layout, Placed, passed_over, read_placed};
use super::super::tags::{TagEdits, Tags};
use super::super::{Edit, Error, TrackFlag};
use super::chapter_elements::{chapters_dropped, chapters_listed, chapters_replaced};
use super::writes::{Piece, Write, in_one_block};
use super::{AttachmentChanges, ChapterEdit, InPlaceEdits, TrackEdit, refused};

/// The largest Info an edit reads
const MOST_INFO_BYTES: u64 = 1 << 20;

/// The largest Tracks, Chapters or Tags an edit reads. A FLAC track's
/// CodecPrivate may hold cover art
pub(super) const MOST_MASTER_BYTES: u64 = 64 << 20;

/// The largest EBML header an edit reads
const MOST_EBML_HEADER_BYTES: u64 = 1 << 10;

/// The DocTypeVersion of LanguageBCP47, of the five newer flags and of
/// ChapLanguageBCP47
const NEWER_DOC_TYPE_VERSION: u64 = 4;

/// A top-level element an edit writes
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct NewElement {
    pub(super) header: Header,
    pub(super) data: Vec<Piece>,
}

impl NewElement {
    /// The element `bytes` hold, its header included
    pub(super) fn from_bytes(bytes: Vec<u8>) -> Result<NewElement, Error> {
        let header = Header::parse(&bytes)?;

        Ok(NewElement {
            header,
            data: vec![Piece::Bytes(bytes[header.len()..].to_vec())],
        })
    }

    pub(super) fn data_length(&self) -> u64 {
        self.data.iter().map(Piece::length).sum()
    }

    /// The bytes the element takes, its header included
    pub(super) fn length(&self) -> u64 {
        self.header.len() as u64 + self.data_length()
    }

    /// This element with a size field one byte longer. `None` when the
    /// size takes eight bytes already
    pub(super) fn widened(&self) -> Option<NewElement> {
        (self.header.size_length < 8).then(|| NewElement {
            header: Header {
                size_length: self.header.size_length + 1,
                ..self.header
            },
            data: self.data.clone(),
        })
    }

    pub(super) fn header_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.header.write(&mut bytes);
        bytes
    }

    /// The header, then the data
    pub(super) fn pieces(&self) -> Vec<Piece> {
        let mut pieces = vec![Piece::Bytes(self.header_bytes())];
        pieces.extend(self.data.iter().cloned());
        pieces
    }

    /// The whole element as bytes. `None` when a piece is read from a file
    pub(super) fn bytes(&self) -> Option<Vec<u8>> {
        let mut bytes = self.header_bytes();
        for piece in &self.data {
            let Piece::Bytes(data) = piece else {
                return None;
            };
            bytes.extend(data);
        }

        Some(bytes)
    }
}

/// What an edit makes of the instances of one top-level element
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Replacement {
    pub(super) id: Id,
    /// Every instance the edit turns into a Void, in file order
    pub(super) old: Vec<Placed>,
    /// `None` leaves no instance
    pub(super) new: Option<NewElement>,
    /// Whether the new element goes into free room, where a SeekHead lists
    /// it, though its bytes fit over the old one's. An element that no
    /// SeekHead lists stays unlisted when it is changed in its own bytes
    pub(super) listed_anew: bool,
}

/// What `edits` change in the file `layout` describes, before any of it is
/// placed
#[derive(Debug, Default)]
pub(super) struct Changes {
    pub(super) replacements: Vec<Replacement>,
    /// Changes of a field's value in its own bytes
    pub(super) in_place: Vec<Write>,
}

/// The elements `edits` change in the file `input` reads. A master that
/// starts with a CRC-32 is changed only when its data matches it, as RFC
/// 8794, 14.2, asks. One that does not match fails the edit
pub(super) fn changes<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    edits: &InPlaceEdits,
    media_type: MediaTypeOf,
) -> Result<Changes, Error> {
    let mut changes = Changes::default();
    changes
        .replacements
        .extend(info_with_title(input, layout, &edits.title)?);
    changes
        .replacements
        .extend(tracks_with(input, layout, &edits.tracks)?);
    let tracks_are_newer = edits.tracks.iter().any(writes_a_newer_element);
    if tracks_are_newer {
        changes.in_place.extend(doc_type_version(input, layout)?);
    }

    let mut deleted = HashSet::new();
    if let Some(attachments) = &edits.attachments {
        let (replacement, uids) = attachments_with(input, layout, attachments, media_type)?;
        changes.replacements.extend(replacement);
        deleted = uids;
    }

    let chapters = match &edits.chapters {
        ChapterEdit::Keep => None,
        ChapterEdit::List(rows) if !rows.is_empty() => Some(chapters_listed(input, layout, rows)?),
        ChapterEdit::Element(chapters) if !chapters.is_empty() => {
            Some(chapters_replaced(input, layout, chapters)?)
        }
        ChapterEdit::Drop | ChapterEdit::List(_) | ChapterEdit::Element(_) => {
            Some(chapters_dropped(layout))
        }
    };
    if chapters.as_ref().is_some_and(|new| new.adds_bcp47) && !tracks_are_newer {
        changes.in_place.extend(doc_type_version(input, layout)?);
    }

    // the editions and the chapters whose tags stay. `None` leaves every
    // tag of a chapter as it is
    let kept_chapters = chapters.map(|new| {
        changes.replacements.extend(new.replacement);
        new.uids
    });
    let tags = tags_without(input, layout, kept_chapters.as_ref(), &deleted)?;
    changes.replacements.extend(tags);

    Ok(changes)
}

/// The data of `element`, read whole. Fails when it is larger than `most`
/// bytes
pub(super) fn read_whole<R: Read + Seek>(
    input: &mut BufReader<R>,
    element: Placed,
    most: u64,
) -> Result<Vec<u8>, Error> {
    read_placed(input, element, most)?.ok_or_else(|| {
        let id = element.header.id;
        refused(format!("element {id:#x} is larger than {most} bytes"))
    })
}

/// The instances of an element an edit keeps, each with what was read of
/// it, and the leftovers it turns into Voids
struct Instances<T> {
    kept: Vec<(Placed, T)>,
    leftovers: Vec<Placed>,
}

/// Splits `instances` into those to keep and the leftovers of a stopped
/// edit. Each instance comes with the keys of what it holds, and two that
/// share a key collide. A stopped edit leaves its new instance listed by a
/// SeekHead and the old one unlisted. So an unlisted instance that
/// collides with a listed one is a leftover. Any other collision fails
fn without_leftovers<T>(
    layout: &Layout,
    name: &str,
    instances: Vec<(Placed, HashSet<u64>, T)>,
) -> Result<Instances<T>, Error> {
    let listed_keys: Vec<HashSet<u64>> = (instances.iter())
        .filter(|(element, ..)| layout.is_listed(*element))
        .map(|(_, keys, _)| keys.clone())
        .collect();
    let is_leftover = |(element, keys, _): &(Placed, HashSet<u64>, T)| {
        !layout.is_listed(*element) && listed_keys.iter().any(|listed| !listed.is_disjoint(keys))
    };
    let (leftovers, kept): (Vec<_>, Vec<_>) = instances.into_iter().partition(is_leftover);

    let collides = (0..kept.len()).any(|i| {
        let later = &kept[i + 1..];
        later
            .iter()
            .any(|(_, keys, _)| !keys.is_disjoint(&kept[i].1))
    });
    if collides {
        return Err(refused(format!(
            "the file has {name} elements that hold the same entries"
        )));
    }

    Ok(Instances {
        kept: kept.into_iter().map(|(at, _, value)| (at, value)).collect(),
        leftovers: leftovers.into_iter().map(|(at, ..)| at).collect(),
    })
}

/// Info with its Title set or removed. `None` when the title stays
fn info_with_title<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    title: &Edit<String>,
) -> Result<Option<Replacement>, Error> {
    if *title == Edit::Keep {
        return Ok(None);
    }

    // any two Info collide
    let instances = editable(layout, id::INFO).map(|info| (info, HashSet::from([0]), ()));
    let Instances { kept, leftovers } = without_leftovers(layout, "Info", instances.collect())?;
    let [(info, ())] = kept[..] else {
        return Err(refused("the file has no Info".to_owned()));
    };

    let data = read_whole(input, info, MOST_INFO_BYTES)?;
    crc_holds_in(&data, info)?;
    let mut written = false;
    let mut write_title = |out: &mut Vec<u8>| {
        if let (Edit::Set(title), false) = (title, written) {
            write_element(out, id::TITLE, title.as_bytes());
            written = true;
        }
    };
    let mut body = Vec::new();
    let header = rebuild_to_end(&mut body, info.header, &data, |out, rebuilt| {
        match rebuilt {
            Rebuilt::Child(child) if child.header.id == id::TITLE => write_title(out),
            Rebuilt::Child(child) => out.extend_from_slice(child.bytes),
            Rebuilt::End => write_title(out),
        }
        Ok(())
    })?;

    let mut old = vec![info];
    old.extend(leftovers);
    old.sort_by_key(|element| element.at);
    Ok(Some(Replacement {
        id: id::INFO,
        old,
        new: Some(NewElement {
            header,
            data: vec![Piece::Bytes(body)],
        }),
        listed_anew: false,
    }))
}

/// Tracks with each entry `tracks` names edited. Several Tracks become one.
/// Fails when an edited track has no entry, or an entry of another UID
fn tracks_with<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    tracks: &[TrackEdit],
) -> Result<Option<Replacement>, Error> {
    if tracks.is_empty() {
        return Ok(None);
    }

    let mut instances = Vec::new();
    for element in editable(layout, id::TRACKS) {
        let data = read_whole(input, element, MOST_MASTER_BYTES)?;
        let keys = entry_keys(&data)?;
        instances.push((element, keys, data));
    }

    let Instances { kept, leftovers } = without_leftovers(layout, "Tracks", instances)?;
    let Some((first, _)) = kept.first() else {
        return Err(refused("the file has no Tracks".to_owned()));
    };

    let mut found = vec![false; tracks.len()];
    let mut data = Vec::new();
    let mut crc = false;
    for (n, (element, element_data)) in kept.iter().enumerate() {
        crc_holds_in(element_data, *element)?;
        let fields = children(element_data)?;
        crc |= n == 0 && fields.first().is_some_and(|c| c.header.id == id::CRC_32);
        for field in fields.iter().filter(|f| f.header.id != id::CRC_32) {
            let at = element.data_at() + field.at as u64;
            match field.header.id {
                id::TRACK_ENTRY => edited_entry(&mut data, field, at, tracks, &mut found)?,
                _ => data.extend_from_slice(field.bytes),
            }
        }
    }

    if let Some(missing) = (tracks.iter().zip(&found)).find(|(_, found)| !**found) {
        let label = &missing.0.label;
        return Err(refused(format!("the file has no entry of {label}")));
    }

    let mut bytes = Vec::new();
    write_master(&mut bytes, first.header, crc, &data);
    let mut old: Vec<Placed> = kept.iter().map(|(element, _)| *element).collect();
    old.extend(leftovers);
    old.sort_by_key(|element| element.at);

    Ok(Some(Replacement {
        id: id::TRACKS,
        old,
        new: Some(NewElement::from_bytes(bytes)?),
        listed_anew: false,
    }))
}

/// The TrackNumbers and TrackUIDs of the entries in a Tracks' `data`. A
/// UID is kept apart from the numbers by its top bit
fn entry_keys(data: &[u8]) -> Result<HashSet<u64>, Error> {
    let mut keys = HashSet::new();
    for entry in children(data)? {
        if entry.header.id != id::TRACK_ENTRY {
            continue;
        }

        let fields = children(entry.data)?;
        keys.extend(uint_child(&fields, id::TRACK_NUMBER)?);
        let uid = uint_child(&fields, id::TRACK_UID)?;
        keys.extend(uid.map(|uid| uid | 1 << 63));
    }

    Ok(keys)
}

/// Writes `entry`, edited when `tracks` names it. Each edit applies to the
/// first entry of its number alone. `found` marks the edits applied. A
/// field an edit sets takes the place of the entry's own. A field the entry
/// lacks goes at its end. `at` is where the entry starts in the file. An
/// edited entry that starts with a CRC-32 has to match it
fn edited_entry(
    out: &mut Vec<u8>,
    entry: &Child,
    at: u64,
    tracks: &[TrackEdit],
    found: &mut [bool],
) -> Result<(), Error> {
    let fields = children(entry.data)?;
    let number = uint_child(&fields, id::TRACK_NUMBER)?;
    let edit = (tracks.iter().enumerate())
        .find(|(n, track)| !found[*n] && number.is_some() && track.number == number);
    let Some((n, track)) = edit else {
        out.extend_from_slice(entry.bytes);
        return Ok(());
    };

    let uid = uint_child(&fields, id::TRACK_UID)?;
    if track.uid.is_some() && uid != track.uid {
        let label = &track.label;
        return Err(refused(format!("the entry of {label} has another UID")));
    }

    found[n] = true;
    let header = entry.header;
    crc_holds_in(entry.data, Placed { at, header })?;
    let mut set = track.entry.fields();
    let mut body = Vec::new();
    let header = rebuild_to_end(&mut body, entry.header, entry.data, |out, rebuilt| {
        match rebuilt {
            Rebuilt::Child(field) if track.entry.replaces(field.header.id) => {
                let id = field.header.id;
                if let Some(at) = set.iter().position(|(set_id, _)| *set_id == id) {
                    out.extend(set.remove(at).1);
                }
            }
            Rebuilt::Child(field) => out.extend_from_slice(field.bytes),
            Rebuilt::End => {
                for (_, field) in set.drain(..) {
                    out.extend(field);
                }
            }
        }
        Ok(())
    })?;
    header.write(out);
    out.extend(body);

    Ok(())
}

/// Whether the edit of `track` writes an element of Matroska version 4:
/// LanguageBCP47, or one of the five newer flags
fn writes_a_newer_element(track: &TrackEdit) -> bool {
    let newer = |flag: &TrackFlag| !matches!(flag, TrackFlag::Default | TrackFlag::Forced);

    track.entry.language.is_some() || track.entry.flags.keys().any(newer)
}

/// The DocTypeVersion raised to 4 in its own bytes, for an edit that
/// writes an element of Matroska version 4. `None` when it is 4 or more
/// already.
///
/// A header that starts with a CRC-32 has to match it, and gets the CRC-32
/// of its new data in the same write. Fails when that write would lie in
/// two blocks of the drive, where a stop could leave one without the other
fn doc_type_version<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
) -> Result<Option<Write>, Error> {
    let ebml = layout.ebml;
    let data = read_whole(input, ebml, MOST_EBML_HEADER_BYTES)?;
    let fields = children(&data)?;
    let Some(version) = find_child(&fields, id::DOC_TYPE_VERSION) else {
        return Err(refused(
            "the EBML header has no DocTypeVersion to raise".to_owned(),
        ));
    };
    // without data it has its default value, 1 (RFC 8794, 6 and 11.2.7), and
    // no bytes to hold a higher one
    if version.data.is_empty() {
        return Err(refused(
            "the EBML header's DocTypeVersion has no data, so it cannot be raised in its own \
             bytes"
                .to_owned(),
        ));
    }
    if read_uint(version.data)? >= NEWER_DOC_TYPE_VERSION {
        return Ok(None);
    }

    let length = version.data.len();
    let value = NEWER_DOC_TYPE_VERSION.to_be_bytes()[8 - length.min(8)..].to_vec();
    let value_at = version.at + version.header.len();
    let crc = fields.first().filter(|first| first.header.id == id::CRC_32);
    let Some(crc) = crc.filter(|crc| crc.data.len() == 4) else {
        return Ok(Some(Write {
            at: ebml.data_at() + value_at as u64,
            pieces: vec![Piece::Bytes(value)],
        }));
    };

    crc_holds_in(&data, ebml)?;
    let mut new = data.clone();
    new[value_at..value_at + length].copy_from_slice(&value);
    let crc_at = crc.header.len();
    let computed = crc32fast::hash(&new[crc_at + 4..]).to_le_bytes();
    new[crc_at..crc_at + 4].copy_from_slice(&computed);

    // the CRC-32 and the version go out as one write of the bytes from the
    // first to the last
    let end = value_at + length;
    let at = ebml.data_at() + crc_at as u64;
    if !in_one_block(at, (end - crc_at) as u64) {
        return Err(refused(
            "the EBML header's CRC-32 and its DocTypeVersion lie in two blocks of the drive, \
             so a stop between them would leave a header that does not match its CRC-32"
                .to_owned(),
        ));
    }

    Ok(Some(Write {
        at,
        pieces: vec![Piece::Bytes(new[crc_at..end].to_vec())],
    }))
}

/// The CRC-32 of spans of a file, each hashed on its own from the bytes
/// written here. The bytes are the file's, one after another
struct SpanCrcs {
    /// Where the next byte written lies in the file
    at: u64,
    /// Where each span starts and ends, in file order, with the CRC-32 of
    /// its bytes so far. No two overlap
    spans: Vec<(u64, u64, crc32fast::Hasher)>,
    /// How many spans are hashed whole
    whole: usize,
}

impl io::Write for SpanCrcs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = self.at + bytes.len() as u64;
        while let Some((span_start, span_end, hasher)) = self.spans.get_mut(self.whole) {
            let (from, to) = ((*span_start).max(self.at), (*span_end).min(end));
            if from < to {
                hasher.update(&bytes[(from - self.at) as usize..(to - self.at) as usize]);
            }

            if *span_end > end {
                break;
            }

            self.whole += 1;
        }

        self.at = end;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Fails when the Attachments `element` does not match the CRC-32 it
/// starts with. The data that CRC-32 hashes starts at `hashed_from`.
/// `known` gains the CRC-32 of each of `files` by where the file starts,
/// hashed in the same pass. So the new CRC-32 takes no second read of a
/// file that stays
fn verified_file_crcs<R: Read + Seek>(
    input: &mut BufReader<R>,
    element: Placed,
    hashed_from: u64,
    files: &[FoundFile],
    known: &mut HashMap<u64, crc32fast::Hasher>,
) -> Result<(), Error> {
    let span = |file: &FoundFile| {
        let (at, hasher) = (file.element.at, crc32fast::Hasher::new());
        (at, at + file.element.len(), hasher)
    };
    let mut crcs = SpanCrcs {
        at: hashed_from,
        spans: files.iter().map(span).collect(),
        whole: 0,
    };
    crc_holds_to(input, element, &mut crcs)?;
    let whole = crcs.spans.into_iter().take(crcs.whole);
    known.extend(whole.map(|(at, _, hasher)| (at, hasher)));

    Ok(())
}

/// The CRC-32 element at the start of a master. `pieces` hold its data.
/// `known` holds the CRC-32 of a kept piece by where it starts in the file
fn crc_of<R: Read + Seek>(
    input: &mut BufReader<R>,
    pieces: &[Piece],
    known: &HashMap<u64, crc32fast::Hasher>,
) -> Result<Vec<u8>, Error> {
    let mut hasher = crc32fast::Hasher::new();
    let mut sink = std::io::sink();
    for piece in pieces {
        match piece {
            Piece::Bytes(bytes) => hasher.update(bytes),
            Piece::Kept { from, length } => match known.get(from) {
                Some(crc) => hasher.combine(crc),
                None => {
                    input.seek(SeekFrom::Start(*from))?;
                    stream(input, &mut sink, *length, &mut hasher)?;
                }
            },
            Piece::Attached { path, length } => {
                stream(&mut File::open(path)?, &mut sink, *length, &mut hasher)?;
            }
        }
    }

    let mut element = Vec::new();
    write_element(&mut element, id::CRC_32, &hasher.finalize().to_le_bytes());
    Ok(element)
}

/// Where the data starts that the CRC-32 at the start of `master` hashes.
/// `None` for a master that starts with none
fn hashed_from<R: Read + Seek>(
    input: &mut BufReader<R>,
    master: Placed,
) -> Result<Option<u64>, Error> {
    let Some(mut left) = master.header.size.filter(|size| *size > 0) else {
        return Ok(None);
    };

    input.seek(SeekFrom::Start(master.data_at()))?;
    let first = passed_over(read_child_header(input, &mut left).map(Some))?;
    let crc = first.filter(|first| first.id == id::CRC_32);

    Ok(crc.map(|crc| master.data_at() + crc.len() as u64 + crc.size.unwrap_or(0)))
}

/// An AttachedFile of the file, read without its data
struct FoundFile {
    /// Counted from 1 over every instance, in the order they were found
    place: u64,
    element: Placed,
    uid: Option<u64>,
}

/// One Attachments without the deleted files, and with the added ones after
/// the rest. Several Attachments become one. Returns the FileUIDs of the
/// deleted files too
fn attachments_with<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    changes: &AttachmentChanges,
    media_type: MediaTypeOf,
) -> Result<(Option<Replacement>, HashSet<u64>), Error> {
    let mut instances = Vec::new();
    let mut place = 0;
    for element in layout.all_as_found(id::ATTACHMENTS) {
        let crc = hashed_from(input, element)?;
        let mut files = Vec::new();
        let read = read_fields_of_each(input, element, id::ATTACHED_FILE, &[id::FILE_DATA])?;
        for (child, fields) in read {
            place += 1;
            let uid = uint_child(&readable_children(&fields.kept), id::FILE_UID)?;
            files.push(FoundFile {
                place,
                element: child,
                uid,
            });
        }

        let uids = files.iter().filter_map(|file| file.uid).collect();
        instances.push((element, uids, (crc, files)));
    }

    let mut deleted_uids = HashSet::new();
    for deleted in &changes.deleted {
        let mut found = instances.iter().flat_map(|(element, _, (_, files))| {
            (files.iter()).map(move |file| (layout.is_searched(*element), file))
        });
        let place = deleted.place;
        let Some((searched, found)) = found.find(|(_, file)| file.place == place) else {
            return Err(refused(format!("the file has no attachment {place}")));
        };
        if searched {
            return Err(refused(format!(
                "attachment {place} lies in Attachments no SeekHead lists, which an edit in \
                 place leaves as they are"
            )));
        }

        if deleted.uid.is_some() && found.uid != deleted.uid {
            let place = deleted.place;
            return Err(refused(format!("attachment {place} has another UID")));
        }

        deleted_uids.extend(found.uid);
    }

    instances.retain(|(element, ..)| !layout.is_searched(*element));
    let Instances { kept, leftovers } = without_leftovers(layout, "Attachments", instances)?;
    let mut known = HashMap::new();
    for (element, (crc, files)) in &kept {
        if let Some(hashed_from) = crc {
            verified_file_crcs(input, *element, *hashed_from, files, &mut known)?;
        }
    }

    let crc = kept.first().is_some_and(|(_, (crc, _))| crc.is_some());
    let is_deleted = |file: &FoundFile| {
        let place = changes.deleted.iter().any(|d| d.place == file.place);
        place || file.uid.is_some_and(|uid| deleted_uids.contains(&uid))
    };
    let mut data = Vec::new();
    let mut taken: HashSet<u64> = HashSet::new();
    for file in kept.iter().flat_map(|(_, (_, files))| files) {
        taken.extend(file.uid);
        if !is_deleted(file) {
            let header = file.element.header;
            data.push(Piece::Kept {
                from: file.element.at,
                length: header.len() as u64 + header.size.unwrap_or(0),
            });
        }
    }

    for added in &changes.added {
        let file = AddedFile::open(added, &mut taken, media_type)?;
        data.push(Piece::Bytes(file.head));
        data.push(Piece::Attached {
            path: added.path.clone(),
            length: file.length,
        });
    }

    let mut old: Vec<Placed> = kept.iter().map(|(element, _)| *element).collect();
    old.extend(leftovers);
    old.sort_by_key(|element| element.at);
    if data.is_empty() {
        let replacement = (!old.is_empty()).then_some(Replacement {
            id: id::ATTACHMENTS,
            old,
            new: None,
            listed_anew: false,
        });
        return Ok((replacement, deleted_uids));
    }

    if crc {
        let element = crc_of(input, &data, &known)?;
        data.insert(0, Piece::Bytes(element));
    }

    let length = data.iter().map(Piece::length).sum();
    let header = Header::new(id::ATTACHMENTS, length);
    let new = NewElement { header, data };
    let replacement = Replacement {
        id: id::ATTACHMENTS,
        old,
        new: Some(new),
        listed_anew: false,
    };
    Ok((Some(replacement), deleted_uids))
}

/// The elements `id` of the file that an edit may write. An element only
/// the search of the file's end found is for reading alone
pub(super) fn editable(layout: &Layout, id: Id) -> impl Iterator<Item = Placed> {
    layout
        .all(id)
        .filter(|element| !layout.is_searched(*element))
}

/// The Tags without some targets. With `kept_chapters` the targets of the
/// chapters and the editions it does not hold go. So do the targets of the
/// attachments `deleted` names. A Tag left without its targets of one kind
/// goes. Several Tags become one, and a Tag that two of them hold is
/// written once (`Tags::write`). `None` when nothing changes
fn tags_without<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    kept_chapters: Option<&ChapterUids>,
    deleted: &HashSet<u64>,
) -> Result<Option<Replacement>, Error> {
    let old: Vec<Placed> = editable(layout, id::TAGS).collect();
    if (kept_chapters.is_none() && deleted.is_empty()) || old.is_empty() {
        return Ok(None);
    }

    let mut tags = Tags::default();
    let (mut track_uids, mut attachment_uids) = (HashSet::new(), HashSet::new());
    let mut crcs = Vec::new();
    for element in &old {
        let data = read_whole(input, *element, MOST_MASTER_BYTES)?;
        crcs.push(crc_holds_in(&data, *element));
        tags.read(element.header, &data)?;
        target_uids(&data, id::TAG_TRACK_UID, &mut track_uids);
        target_uids(&data, id::TAG_ATTACHMENT_UID, &mut attachment_uids);
    }

    let kept_attachments = &attachment_uids - deleted;
    let edits = TagEdits::new(&track_uids, kept_chapters, Some(&kept_attachments));
    if old.len() == 1 && !tags.change(&edits)? {
        return Ok(None);
    }

    let mut bytes = Vec::new();
    let remains = tags.write(&mut bytes, &edits)?;

    // the Tags change, so each has to match its CRC-32. So has a Tag that
    // changes inside them
    crcs.into_iter().collect::<Result<(), Error>>()?;
    tags.changed_tags_match_their_crcs(&edits)?;
    let new = remains.then(|| NewElement::from_bytes(bytes)).transpose()?;
    Ok(Some(Replacement {
        id: id::TAGS,
        old,
        new,
        listed_anew: false,
    }))
}

/// Adds to `uids` the value of every target `id` in `data`, the data of a
/// Tags
fn target_uids(data: &[u8], target: Id, uids: &mut HashSet<u64>) {
    let tags = readable_children(data);
    for tag in tags.iter().filter(|t| t.header.id == id::TAG) {
        let fields = readable_children(tag.data);
        for targets in fields.iter().filter(|f| f.header.id == id::TARGETS) {
            let named = readable_children(targets.data);
            let values = named.iter().filter(|n| n.header.id == target);
            uids.extend(values.filter_map(|value| read_uint(value.data).ok()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::SpanCrcs;

    #[test]
    fn spans_are_hashed_on_their_own_whatever_the_parts_written() {
        let bytes: Vec<u8> = (0..5000u32).map(|n| (n * 7 + n / 251) as u8).collect();
        // the bytes start at 100 in their file. Two spans touch, a gap
        // follows, and the last span ends past the bytes
        let spans = [
            (100, 101),
            (101, 1300),
            (2000, 4096),
            (4096, 5100),
            (5100, 5200),
        ];
        for part in [1, 7, 1024, 4096, 5000] {
            let mut crcs = SpanCrcs {
                at: 100,
                spans: (spans.iter())
                    .map(|&(start, end)| (start, end, crc32fast::Hasher::new()))
                    .collect(),
                whole: 0,
            };
            for part in bytes.chunks(part) {
                crcs.write_all(part).unwrap();
            }

            assert_eq!(crcs.whole, 4, "the bytes end at 5100, in parts of {part}");
            for (start, end, hasher) in crcs.spans.into_iter().take(4) {
                let span = &bytes[(start - 100) as usize..(end - 100) as usize];
                let crc = crc32fast::hash(span);
                assert_eq!(
                    hasher.finalize(),
                    crc,
                    "{start} to {end} in parts of {part}"
                );
            }
        }
    }
}
