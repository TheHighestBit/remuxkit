use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::time::SystemTime;

use super::super::Error;
use super::super::attachments::{AddedFile, stream};
use super::super::ebml::{
    Child, Header, Rebuilt, children, find_child, read_uint, readable_children, rebuild_to_end,
    uint_child, write_element, write_master,
};
use super::super::id::{self, Id};
use super::super::identify::{read_children, read_fields};
use super::super::layout::{Layout, Placed, read_placed};
use super::super::tags::{TagEdits, Tags};
use super::writes::{Piece, Write};
use super::{AttachmentChanges, InPlaceEdits, TrackEdit, refused};
use crate::spec::{Edit, TrackFlag};

/// The largest Info an edit reads
const MOST_INFO_BYTES: u64 = 1 << 20;

/// The largest Tracks, Chapters or Tags an edit reads. A FLAC track's
/// CodecPrivate may hold cover art
const MOST_MASTER_BYTES: u64 = 64 << 20;

/// The largest EBML header an edit reads
const MOST_EBML_HEADER_BYTES: u64 = 1 << 10;

/// The DocTypeVersion of LanguageBCP47 and of the five newer flags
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
}

/// What `edits` change in the file `layout` describes, before any of it is
/// placed
#[derive(Debug, Default)]
pub(super) struct Changes {
    pub(super) replacements: Vec<Replacement>,
    /// Changes of a field's value in its own bytes
    pub(super) in_place: Vec<Write>,
}

/// The elements `edits` change in the file `input` reads
pub(super) fn changes<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    edits: &InPlaceEdits,
) -> Result<Changes, Error> {
    let mut changes = Changes::default();
    changes
        .replacements
        .extend(info_with_title(input, layout, &edits.title)?);
    changes
        .replacements
        .extend(tracks_with(input, layout, &edits.tracks)?);
    changes
        .in_place
        .extend(doc_type_version(input, layout, &edits.tracks)?);

    let mut deleted = HashSet::new();
    if let Some(attachments) = &edits.attachments {
        let (replacement, uids) = attachments_with(input, layout, attachments)?;
        changes.replacements.extend(replacement);
        deleted = uids;
    }

    if edits.drop_chapters {
        changes
            .replacements
            .extend(chapters_dropped(input, layout)?);
    }

    changes
        .replacements
        .extend(tags_without(input, layout, edits.drop_chapters, &deleted)?);

    Ok(changes)
}

/// The data of `element`, read whole. Fails when it is larger than `most`
/// bytes
fn read_whole<R: Read + Seek>(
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
    let instances = (layout.all(id::INFO)).map(|info| (info, HashSet::from([0]), ()));
    let Instances { kept, leftovers } = without_leftovers(layout, "Info", instances.collect())?;
    let [(info, ())] = kept[..] else {
        return Err(refused("the file has no Info".to_owned()));
    };

    let data = read_whole(input, info, MOST_INFO_BYTES)?;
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
    for element in layout.all(id::TRACKS) {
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
    for (n, (_, element_data)) in kept.iter().enumerate() {
        let fields = children(element_data)?;
        crc |= n == 0 && fields.first().is_some_and(|c| c.header.id == id::CRC_32);
        for field in fields.iter().filter(|f| f.header.id != id::CRC_32) {
            match field.header.id {
                id::TRACK_ENTRY => edited_entry(&mut data, field, tracks, &mut found)?,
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
/// lacks goes at its end
fn edited_entry(
    out: &mut Vec<u8>,
    entry: &Child,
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

/// The DocTypeVersion raised to 4 in its own bytes. An edit that writes
/// LanguageBCP47 or one of the five newer flags needs it. `None` when it is
/// 4 or more already, or no edit needs it
fn doc_type_version<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    tracks: &[TrackEdit],
) -> Result<Option<Write>, Error> {
    let newer = |flag: &TrackFlag| !matches!(flag, TrackFlag::Default | TrackFlag::Forced);
    let needs =
        |track: &TrackEdit| track.entry.language.is_some() || track.entry.flags.keys().any(newer);
    if !tracks.iter().any(needs) {
        return Ok(None);
    }

    let ebml = layout.ebml;
    let data = read_whole(input, ebml, MOST_EBML_HEADER_BYTES)?;
    let fields = children(&data)?;
    let Some(version) = find_child(&fields, id::DOC_TYPE_VERSION) else {
        return Err(refused(
            "the EBML header has no DocTypeVersion to raise".to_owned(),
        ));
    };
    if read_uint(version.data)? >= NEWER_DOC_TYPE_VERSION || version.data.is_empty() {
        return Ok(None);
    }

    let length = version.data.len();
    let value = NEWER_DOC_TYPE_VERSION.to_be_bytes()[8 - length.min(8)..].to_vec();
    let at = ebml.data_at() + (version.at + version.header.len()) as u64;

    Ok(Some(Write {
        at,
        pieces: vec![Piece::Bytes(value)],
    }))
}

/// The CRC-32 element at the start of a master whose data `pieces` hold
fn crc_of<R: Read + Seek>(input: &mut BufReader<R>, pieces: &[Piece]) -> Result<Vec<u8>, Error> {
    let mut hasher = crc32fast::Hasher::new();
    let mut sink = std::io::sink();
    for piece in pieces {
        match piece {
            Piece::Bytes(bytes) => hasher.update(bytes),
            Piece::Kept { from, length } => {
                input.seek(SeekFrom::Start(*from))?;
                stream(input, &mut sink, *length, &mut hasher)?;
            }
            Piece::Attached { path, length } => {
                stream(&mut File::open(path)?, &mut sink, *length, &mut hasher)?;
            }
        }
    }

    let mut element = Vec::new();
    write_element(&mut element, id::CRC_32, &hasher.finalize().to_le_bytes());
    Ok(element)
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
) -> Result<(Option<Replacement>, HashSet<u64>), Error> {
    let mut instances = Vec::new();
    let mut place = 0;
    for element in layout.all_as_found(id::ATTACHMENTS) {
        let children = read_children(input, element)?;
        let crc = children.first().is_some_and(|c| c.header.id == id::CRC_32);
        let mut files = Vec::new();
        for child in children {
            if child.header.id != id::ATTACHED_FILE {
                continue;
            }

            place += 1;
            let fields = read_fields(input, child, &[id::FILE_DATA])?;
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
        let files = instances.iter().flat_map(|(.., (_, files))| files);
        let found = files.into_iter().find(|file| file.place == deleted.place);
        let Some(found) = found else {
            let place = deleted.place;
            return Err(refused(format!("the file has no attachment {place}")));
        };
        if deleted.uid.is_some() && found.uid != deleted.uid {
            let place = deleted.place;
            return Err(refused(format!("attachment {place} has another UID")));
        }

        deleted_uids.extend(found.uid);
    }

    let Instances { kept, leftovers } = without_leftovers(layout, "Attachments", instances)?;
    let crc = kept.first().is_some_and(|(_, (crc, _))| *crc);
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
        let file = AddedFile::open(added, &mut taken)?;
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
        });
        return Ok((replacement, deleted_uids));
    }

    if crc {
        let element = crc_of(input, &data)?;
        data.insert(0, Piece::Bytes(element));
    }

    let length = data.iter().map(Piece::length).sum();
    let header = Header::new(id::ATTACHMENTS, length);
    let new = NewElement { header, data };
    let replacement = Replacement {
        id: id::ATTACHMENTS,
        old,
        new: Some(new),
    };
    Ok((Some(replacement), deleted_uids))
}

/// Every Chapters of the file, to turn into Voids. One found by the search
/// of the file's end goes only when its data reads as chapters, since the
/// bytes of a frame may look like one
fn chapters_dropped<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
) -> Result<Option<Replacement>, Error> {
    let mut old = Vec::new();
    for chapters in layout.all(id::CHAPTERS) {
        let walked = layout
            .first_cluster
            .is_none_or(|cluster| chapters.at < cluster);
        if walked || layout.is_listed(chapters) || reads_as_chapters(input, chapters)? {
            old.push(chapters);
        }
    }

    Ok((!old.is_empty()).then_some(Replacement {
        id: id::CHAPTERS,
        old,
        new: None,
    }))
}

/// Whether the data of `chapters` is whole and holds editions alone
fn reads_as_chapters<R: Read + Seek>(
    input: &mut BufReader<R>,
    chapters: Placed,
) -> Result<bool, Error> {
    let Some(data) = read_placed(input, chapters, MOST_MASTER_BYTES)? else {
        return Ok(false);
    };
    let Ok(editions) = children(&data) else {
        return Ok(false);
    };
    let edition = |c: &Child| matches!(c.header.id, id::EDITION_ENTRY | id::CRC_32 | id::VOID);

    Ok(!editions.is_empty() && editions.iter().all(edition))
}

/// The Tags without some targets. With `drop_chapters` the targets of the
/// chapters go. So do the targets of the attachments `deleted` names. A Tag
/// left without its targets of one kind goes. Several Tags become one.
/// `None` when nothing changes
fn tags_without<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    drop_chapters: bool,
    deleted: &HashSet<u64>,
) -> Result<Option<Replacement>, Error> {
    let old: Vec<Placed> = layout.all(id::TAGS).collect();
    if (!drop_chapters && deleted.is_empty()) || old.is_empty() {
        return Ok(None);
    }

    let mut tags = Tags::default();
    let mut old_bytes = Vec::new();
    let (mut track_uids, mut attachment_uids) = (HashSet::new(), HashSet::new());
    for element in &old {
        let data = read_whole(input, *element, MOST_MASTER_BYTES)?;
        tags.read(element.header, &data)?;
        target_uids(&data, id::TAG_TRACK_UID, &mut track_uids);
        target_uids(&data, id::TAG_ATTACHMENT_UID, &mut attachment_uids);
        element.header.write(&mut old_bytes);
        old_bytes.extend(data);
    }

    let kept_attachments = &attachment_uids - deleted;
    let edits = TagEdits {
        output_uids: &track_uids,
        drop_chapters,
        attachment_uids: Some(&kept_attachments),
        statistics: Default::default(),
        spliced: Vec::new(),
        date: SystemTime::now(),
    };
    let mut bytes = Vec::new();
    let remains = tags.write(&mut bytes, &edits)?;
    if remains && old.len() == 1 && bytes == old_bytes {
        return Ok(None);
    }

    let new = remains.then(|| NewElement::from_bytes(bytes)).transpose()?;
    Ok(Some(Replacement {
        id: id::TAGS,
        old,
        new,
    }))
}

/// Adds to `uids` the value of every target `id` of the Tags whose data is
/// `data`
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
