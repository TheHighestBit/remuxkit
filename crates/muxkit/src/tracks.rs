use std::collections::BTreeMap;

use super::ebml::{Child, children, first_child, read_uint, rebuild, write_element, write_uint};
use super::id::{self, Id};
use super::{Edit, Error, Language, TrackFlag};

/// What an edit sets in a track's entry. Each field set is written,
/// whatever its value, in place of the entry's own
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntryEdits {
    pub flags: BTreeMap<TrackFlag, bool>,
    pub name: Edit<String>,
    /// Written as LanguageBCP47 and as the legacy Language element
    pub language: Option<Language>,
}

impl EntryEdits {
    /// Whether an edit replaces or removes the entry's field `id`
    pub(super) fn replaces(&self, id: Id) -> bool {
        let flag = self.flags.keys().any(|flag| flag_id(*flag) == id);
        let name = id == id::NAME && self.name != Edit::Keep;
        let language = matches!(id, id::LANGUAGE | id::LANGUAGE_BCP47) && self.language.is_some();

        flag || name || language
    }

    /// Writes the fields the edits set
    pub(super) fn write(&self, out: &mut Vec<u8>) {
        for (_, field) in self.fields() {
            out.extend(field);
        }
    }

    /// The fields the edits set, each with its ID
    pub(super) fn fields(&self) -> Vec<(Id, Vec<u8>)> {
        let text = |id, value: &str| {
            let mut field = Vec::new();
            write_element(&mut field, id, value.as_bytes());
            (id, field)
        };
        let mut fields: Vec<(Id, Vec<u8>)> = (self.flags.iter())
            .map(|(&flag, &set)| {
                let mut field = Vec::new();
                write_uint(&mut field, flag_id(flag), u64::from(set));
                (flag_id(flag), field)
            })
            .collect();
        if let Edit::Set(name) = &self.name {
            fields.push(text(id::NAME, name));
        }

        if let Some(language) = &self.language {
            fields.push(text(id::LANGUAGE, &language.iso_639_2));
            fields.push(text(id::LANGUAGE_BCP47, &language.bcp47));
        }

        fields
    }
}

/// The element of `flag` in a TrackEntry
fn flag_id(flag: TrackFlag) -> Id {
    match flag {
        TrackFlag::Default => id::FLAG_DEFAULT,
        TrackFlag::Forced => id::FLAG_FORCED,
        TrackFlag::HearingImpaired => id::FLAG_HEARING_IMPAIRED,
        TrackFlag::VisualImpaired => id::FLAG_VISUAL_IMPAIRED,
        TrackFlag::Commentary => id::FLAG_COMMENTARY,
        TrackFlag::Original => id::FLAG_ORIGINAL,
        TrackFlag::TextDescriptions => id::FLAG_TEXT_DESCRIPTIONS,
    }
}

/// What a writer changes of a track's block addition mappings
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MappingEdits {
    /// The mappings of these BlockAddIDTypes are removed, with their
    /// BlockAdditions
    pub remove: Vec<u64>,
    /// Added after the entry's last field
    pub add: Vec<BlockAdditionMapping>,
    pub max_block_addition_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockAdditionMapping {
    /// BlockAddIDValue: the BlockAddID of the BlockMores the mapping is
    /// for. `None` for a mapping that says something of the track as a
    /// whole
    pub id_value: Option<u64>,
    pub name: Option<String>,
    pub id_type: u64,
    /// Written when it holds a byte
    pub extra_data: Vec<u8>,
}

impl BlockAdditionMapping {
    pub fn write(&self, out: &mut Vec<u8>) {
        let mut data = Vec::new();
        if let Some(value) = self.id_value {
            write_uint(&mut data, id::BLOCK_ADD_ID_VALUE, value);
        }
        if let Some(name) = &self.name {
            write_element(&mut data, id::BLOCK_ADD_ID_NAME, name.as_bytes());
        }
        write_uint(&mut data, id::BLOCK_ADD_ID_TYPE, self.id_type);
        if !self.extra_data.is_empty() {
            write_element(&mut data, id::BLOCK_ADD_ID_EXTRA_DATA, &self.extra_data);
        }
        write_element(out, id::BLOCK_ADDITION_MAPPING, &data);
    }
}

/// Whether every track a TrackOperation's `data` names is one `kept`
/// takes
pub(super) fn operation_names_kept(data: &[u8], kept: &dyn Fn(u64) -> bool) -> Result<bool, Error> {
    for child in children(data)? {
        let names_kept = match child.header.id {
            id::TRACK_COMBINE_PLANES | id::TRACK_PLANE | id::TRACK_JOIN_BLOCKS => {
                operation_names_kept(child.data, kept)?
            }
            id::TRACK_PLANE_UID | id::TRACK_JOIN_UID => kept(read_uint(child.data)?),
            _ => true,
        };
        if !names_kept {
            return Ok(false);
        }
    }

    Ok(true)
}

/// `child`, a child of Chapters, of an EditionEntry or of a ChapterAtom,
/// without the tracks `kept` does not take: their UIDs are removed from
/// every ChapterTrack that names a kept track. One that names dropped
/// tracks alone stays as it is, since without it the chapter would apply
/// to every track
pub(super) fn write_chapter_child(
    out: &mut Vec<u8>,
    child: Child,
    kept: &dyn Fn(u64) -> bool,
) -> Result<(), Error> {
    match child.header.id {
        id::EDITION_ENTRY | id::CHAPTER_ATOM => {
            rebuild(out, child.header, child.data, |out, child| {
                write_chapter_child(out, child, kept)
            })
        }
        id::CHAPTER_TRACK => {
            let mut track = Vec::new();
            let mut names_kept = false;
            rebuild(&mut track, child.header, child.data, |out, field| {
                if field.header.id == id::CHAPTER_TRACK_UID {
                    if !kept(read_uint(field.data)?) {
                        return Ok(());
                    }
                    names_kept = true;
                }
                out.extend_from_slice(field.bytes);
                Ok(())
            })?;
            match names_kept {
                true => out.extend(track),
                false => out.extend_from_slice(child.bytes),
            }
            Ok(())
        }
        _ => {
            out.extend_from_slice(child.bytes);
            Ok(())
        }
    }
}

/// `child`, a child of Chapters, of an EditionEntry or of a ChapterAtom,
/// with each ChapterTrackUID of `from` naming `to`
pub(super) fn write_retargeted_chapter_child(
    out: &mut Vec<u8>,
    child: Child,
    from: u64,
    to: u64,
) -> Result<(), Error> {
    match child.header.id {
        id::EDITION_ENTRY | id::CHAPTER_ATOM | id::CHAPTER_TRACK => {
            rebuild(out, child.header, child.data, |out, child| {
                write_retargeted_chapter_child(out, child, from, to)
            })
        }
        id::CHAPTER_TRACK_UID if read_uint(child.data)? == from => {
            write_uint(out, id::CHAPTER_TRACK_UID, to);
            Ok(())
        }
        _ => {
            out.extend_from_slice(child.bytes);
            Ok(())
        }
    }
}

/// The CodecPrivate of `entry`, the data of a TrackEntry. `None` when the
/// entry has none
pub fn codec_private(entry: &[u8]) -> Result<Option<&[u8]>, Error> {
    let found = first_child(entry, id::CODEC_PRIVATE)?;

    Ok(found.map(|field| field.data))
}

/// The CodecID of `entry`, the data of a TrackEntry. `None` when the entry
/// has none
pub fn codec_id(entry: &[u8]) -> Result<Option<&[u8]>, Error> {
    let found = first_child(entry, id::CODEC_ID)?;

    Ok(found.map(|field| field.data))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No rule orders a master's children, so the order is this crate's
    /// choice. It is pinned so that the bytes an edit writes do not change
    /// when the variants of `TrackFlag` are put in another order
    #[test]
    fn an_entrys_flags_are_written_in_one_order_each_as_its_own_element() {
        let set_last_first = [
            TrackFlag::TextDescriptions,
            TrackFlag::Original,
            TrackFlag::Commentary,
            TrackFlag::VisualImpaired,
            TrackFlag::HearingImpaired,
            TrackFlag::Forced,
            TrackFlag::Default,
        ];
        let edits = EntryEdits {
            flags: set_last_first
                .into_iter()
                .map(|flag| (flag, true))
                .collect(),
            ..EntryEdits::default()
        };

        let written: Vec<Id> = edits.fields().into_iter().map(|(id, _)| id).collect();
        let expected = [
            id::FLAG_DEFAULT,
            id::FLAG_FORCED,
            id::FLAG_HEARING_IMPAIRED,
            id::FLAG_VISUAL_IMPAIRED,
            id::FLAG_COMMENTARY,
            id::FLAG_ORIGINAL,
            id::FLAG_TEXT_DESCRIPTIONS,
        ];
        assert_eq!(written, expected);
    }
}
