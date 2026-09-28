use std::collections::{HashMap, HashSet};
use std::time::Duration;

use super::Error;
use super::ebml::{
    Child, Header, children, read_uint, rebuild, uint_child, write_element, write_uint,
    write_uint_like,
};
use super::id;

/// A track the copy keeps
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeptTrack {
    /// Its number in the source
    pub(crate) number: u64,
    /// Checked against the entry. A mismatch fails the copy
    pub(crate) uid: u64,
    /// Its blocks are handed out and their frames replaced
    pub(crate) rewritten: bool,
    pub(crate) mappings: MappingEdits,
}

/// What the copy changes of a track's block addition mappings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MappingEdits {
    /// The mappings of these BlockAddIDTypes are removed, with their
    /// BlockAdditions
    pub(crate) remove: Vec<u64>,
    /// Added after the entry's last field
    pub(crate) add: Vec<BlockAdditionMapping>,
    pub(crate) max_block_addition_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockAdditionMapping {
    pub(crate) name: Option<String>,
    pub(crate) id_type: u64,
    pub(crate) extra_data: Vec<u8>,
}

impl BlockAdditionMapping {
    fn write(&self, out: &mut Vec<u8>) {
        let mut data = Vec::new();
        if let Some(name) = &self.name {
            write_element(&mut data, id::BLOCK_ADD_ID_NAME, name.as_bytes());
        }
        write_uint(&mut data, id::BLOCK_ADD_ID_TYPE, self.id_type);
        write_element(&mut data, id::BLOCK_ADD_ID_EXTRA_DATA, &self.extra_data);
        write_element(out, id::BLOCK_ADDITION_MAPPING, &data);
    }
}

/// The kept tracks, and what the copy makes of the others
#[derive(Debug)]
pub(super) struct TrackSet {
    /// In output order. Output track n is the nth, as mkvmerge numbers
    /// tracks
    kept: Vec<KeptTrack>,
    /// Each kept track's place in `kept`, by its number in the source
    places: HashMap<u64, usize>,
    uids: HashSet<u64>,
    /// The BlockAddIDs of the removed mappings, once Tracks is
    /// read
    removed_additions: HashMap<u64, HashSet<u64>>,
    /// The rewritten tracks' DefaultDurations, once Tracks is read
    default_durations: HashMap<u64, Duration>,
    /// The rewritten tracks' CodecPrivates, once Tracks is read
    codec_privates: HashMap<u64, Vec<u8>>,
}

impl TrackSet {
    pub(super) fn new(kept: Vec<KeptTrack>) -> Result<TrackSet, Error> {
        let mut places = HashMap::new();
        for (place, track) in kept.iter().enumerate() {
            if places.insert(track.number, place).is_some() {
                return Err(Error::Format(format!(
                    "track {} is kept twice",
                    track.number
                )));
            }
        }
        let uids = kept.iter().map(|track| track.uid).collect();

        Ok(TrackSet {
            kept,
            places,
            uids,
            removed_additions: HashMap::new(),
            default_durations: HashMap::new(),
            codec_privates: HashMap::new(),
        })
    }

    /// The UIDs of the kept tracks
    pub(super) fn uids(&self) -> &HashSet<u64> {
        &self.uids
    }

    /// The UID of source track `number`. `None` when it is dropped
    pub(super) fn uid(&self, number: u64) -> Option<u64> {
        self.places.get(&number).map(|place| self.kept[*place].uid)
    }

    /// The output number of source track `number`. `None` when it is
    /// dropped
    pub(super) fn output(&self, number: u64) -> Option<u64> {
        self.places.get(&number).map(|place| *place as u64 + 1)
    }

    pub(super) fn rewritten(&self, number: u64) -> bool {
        self.places
            .get(&number)
            .is_some_and(|place| self.kept[*place].rewritten)
    }

    /// The BlockAddIDs whose BlockMores source track `number` loses.
    pub(super) fn removed_additions(&self, number: u64) -> Option<&HashSet<u64>> {
        self.removed_additions.get(&number)
    }

    /// Rewritten track `number`'s DefaultDuration. Zero when it has none
    pub(super) fn default_duration(&self, number: u64) -> Duration {
        self.default_durations
            .get(&number)
            .copied()
            .unwrap_or_default()
    }

    /// Rewritten track `number`'s CodecPrivate
    pub(super) fn codec_private(&self, number: u64) -> Option<&[u8]> {
        self.codec_privates.get(&number).map(Vec::as_slice)
    }

    /// Checks Tracks' `data` against the plan, and notes the rewritten
    /// tracks' DefaultDurations and CodecPrivates, and the BlockAddIDs of
    /// the mappings to remove
    pub(super) fn read_tracks(&mut self, data: &[u8]) -> Result<(), Error> {
        let entries = self.entries(data)?;
        for track in &self.kept {
            let fields = children(entries[&track.number].data)?;
            if track.rewritten
                && let Some(nanoseconds) = uint_child(&fields, id::DEFAULT_DURATION)?
            {
                let duration = Duration::from_nanos(nanoseconds);
                self.default_durations.insert(track.number, duration);
            }

            let codec_private = fields.iter().find(|f| f.header.id == id::CODEC_PRIVATE);
            if track.rewritten
                && let Some(field) = codec_private
            {
                let data = field.data.to_vec();
                self.codec_privates.insert(track.number, data);
            }

            let mut ids = HashSet::new();
            for mapping in fields {
                if mapping.header.id != id::BLOCK_ADDITION_MAPPING
                    || !track.mappings.remove.contains(&mapping_type(mapping.data)?)
                {
                    continue;
                }
                let fields = children(mapping.data)?;
                ids.extend(uint_child(&fields, id::BLOCK_ADD_ID_VALUE)?);
            }
            if !ids.is_empty() {
                self.removed_additions.insert(track.number, ids);
            }
        }

        Ok(())
    }

    /// Tracks with the kept entries in output order, where the first entry
    /// was, each with its output number
    pub(super) fn write_tracks(
        &self,
        out: &mut Vec<u8>,
        header: Header,
        data: &[u8],
    ) -> Result<(), Error> {
        let entries = self.entries(data)?;
        let mut first = true;
        rebuild(out, header, data, |out, child| {
            match child.header.id {
                id::TRACK_ENTRY if first => {
                    first = false;
                    for (place, track) in self.kept.iter().enumerate() {
                        let entry = &entries[&track.number];
                        self.write_entry(out, entry, place as u64 + 1, &track.mappings)?;
                    }
                }
                id::TRACK_ENTRY => {}
                _ => out.extend_from_slice(child.bytes),
            }
            Ok(())
        })
    }

    /// The entries of Tracks' `data` by number. A kept track without an
    /// entry, or whose entry has another UID, fails
    fn entries<'a>(&self, data: &'a [u8]) -> Result<HashMap<u64, Child<'a>>, Error> {
        let mut entries = HashMap::new();
        let mut uids = HashMap::new();
        for entry in children(data)? {
            if entry.header.id != id::TRACK_ENTRY {
                continue;
            }
            let fields = children(entry.data)?;
            let number = uint_child(&fields, id::TRACK_NUMBER)?
                .ok_or_else(|| Error::Format("a track entry has no TrackNumber".to_owned()))?;
            if entries.insert(number, entry).is_some() {
                return Err(Error::Format(format!(
                    "two track entries have number {number}"
                )));
            }
            uids.insert(number, uint_child(&fields, id::TRACK_UID)?);
        }

        for track in &self.kept {
            match uids.get(&track.number) {
                Some(uid) if *uid == Some(track.uid) => {}
                Some(_) => {
                    return Err(Error::Format(format!(
                        "the entry of track {} does not have UID {}",
                        track.number, track.uid
                    )));
                }
                None => {
                    return Err(Error::Format(format!(
                        "the source has no track {}",
                        track.number
                    )));
                }
            }
        }
        Ok(entries)
    }

    /// `entry` with its output number, `mappings` applied. A TrackOperation
    /// that names a dropped track is left out
    fn write_entry(
        &self,
        out: &mut Vec<u8>,
        entry: &Child,
        number: u64,
        mappings: &MappingEdits,
    ) -> Result<(), Error> {
        let fields = children(entry.data)?;
        let has_max = (fields.iter()).any(|f| f.header.id == id::MAX_BLOCK_ADDITION_ID);

        rebuild(out, entry.header, entry.data, |out, field| {
            match (field.header.id, mappings.max_block_addition_id) {
                (id::TRACK_NUMBER, _) => write_uint_like(out, &field, number),
                (id::TRACK_OPERATION, _) if !self.names_kept(field.data)? => {}
                (id::MAX_BLOCK_ADDITION_ID, Some(max)) => write_uint_like(out, &field, max),
                (id::BLOCK_ADDITION_MAPPING, _)
                    if mappings.remove.contains(&mapping_type(field.data)?) => {}
                _ => out.extend_from_slice(field.bytes),
            }
            // after the last field
            if field.at + field.bytes.len() == entry.data.len() {
                if let (false, Some(max)) = (has_max, mappings.max_block_addition_id) {
                    write_uint(out, id::MAX_BLOCK_ADDITION_ID, max);
                }
                for mapping in &mappings.add {
                    mapping.write(out);
                }
            }
            Ok(())
        })
    }

    /// Whether every track a TrackOperation's `data` names is kept
    fn names_kept(&self, data: &[u8]) -> Result<bool, Error> {
        for child in children(data)? {
            let kept = match child.header.id {
                id::TRACK_COMBINE_PLANES | id::TRACK_PLANE | id::TRACK_JOIN_BLOCKS => {
                    self.names_kept(child.data)?
                }
                id::TRACK_PLANE_UID | id::TRACK_JOIN_UID => {
                    self.uids.contains(&read_uint(child.data)?)
                }
                _ => true,
            };
            if !kept {
                return Ok(false);
            }
        }

        Ok(true)
    }

    /// Chapters without the dropped tracks: their UIDs are removed from
    /// every ChapterTrack that names a kept track. One that names dropped
    /// tracks alone stays as it is, since without it the chapter would
    /// apply to every track
    pub(super) fn write_chapters(
        &self,
        out: &mut Vec<u8>,
        header: Header,
        data: &[u8],
    ) -> Result<(), Error> {
        rebuild(out, header, data, |out, child| {
            self.write_chapter_child(out, child)
        })
    }

    fn write_chapter_child(&self, out: &mut Vec<u8>, child: Child) -> Result<(), Error> {
        match child.header.id {
            id::EDITION_ENTRY | id::CHAPTER_ATOM => {
                rebuild(out, child.header, child.data, |out, child| {
                    self.write_chapter_child(out, child)
                })
            }
            id::CHAPTER_TRACK => {
                let mut track = Vec::new();
                let mut kept = false;
                rebuild(&mut track, child.header, child.data, |out, field| {
                    if field.header.id == id::CHAPTER_TRACK_UID {
                        if !self.uids.contains(&read_uint(field.data)?) {
                            return Ok(());
                        }
                        kept = true;
                    }
                    out.extend_from_slice(field.bytes);
                    Ok(())
                })?;
                match kept {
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
}

/// The BlockAddIDType of a BlockAdditionMapping's `data`
fn mapping_type(data: &[u8]) -> Result<u64, Error> {
    Ok(uint_child(&children(data)?, id::BLOCK_ADD_ID_TYPE)?.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Element, track_entry};

    fn kept(order: &[u64]) -> TrackSet {
        TrackSet::new(order.iter().map(|&number| track(number)).collect()).unwrap()
    }

    /// Track `number` kept as it is
    fn track(number: u64) -> KeptTrack {
        KeptTrack {
            number,
            uid: uid(number),
            rewritten: false,
            mappings: MappingEdits::default(),
        }
    }

    fn uid(number: u64) -> u64 {
        100 + number
    }

    fn written(
        write: impl Fn(&mut Vec<u8>, Header, &[u8]) -> Result<(), Error>,
        element: &Element,
    ) -> Result<Vec<u8>, Error> {
        let bytes = element.bytes();
        let header = Header::parse(&bytes)?;
        let mut out = Vec::new();
        write(&mut out, header, &bytes[header.len()..])?;
        Ok(out)
    }

    /// A TrackOperation joining the blocks of the tracks `numbers` name
    fn joined(numbers: &[u64]) -> Element {
        let uids = numbers
            .iter()
            .map(|n| Element::uint(id::TRACK_JOIN_UID, uid(*n)));
        Element::Master(
            id::TRACK_OPERATION,
            vec![Element::Master(id::TRACK_JOIN_BLOCKS, uids.collect())],
        )
    }

    #[test]
    fn the_kept_entries_go_out_in_output_order_with_their_new_numbers() {
        let private = || Element::Data(id::CODEC_PRIVATE, vec![1, 2]);
        let input = Element::Checked(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), vec![private(), joined(&[3])]),
                track_entry(2, uid(2), Vec::new()),
                track_entry(3, uid(3), vec![joined(&[1, 2])]),
            ],
        );

        // track 2 is dropped, and so is the operation that names it
        let tracks = kept(&[3, 1]);
        let output = written(|o, h, d| tracks.write_tracks(o, h, d), &input);
        let expected = Element::Checked(
            id::TRACKS,
            vec![
                track_entry(1, uid(3), Vec::new()),
                track_entry(2, uid(1), vec![private(), joined(&[3])]),
            ],
        );
        assert_eq!(output.unwrap(), expected.bytes());
        assert_eq!(tracks.output(3), Some(1));
        assert_eq!(tracks.output(2), None);
    }

    #[test]
    fn an_entry_that_differs_from_the_plan_fails() {
        let input = Element::Master(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), Vec::new()),
                track_entry(2, 7, Vec::new()),
            ],
        );
        let refused = |order: &[u64], reason: &str| {
            let tracks = kept(order);
            let output = written(|o, h, d| tracks.write_tracks(o, h, d), &input);
            matches!(output, Err(Error::Format(r)) if r.contains(reason))
        };

        assert!(refused(
            &[1, 2],
            "the entry of track 2 does not have UID 102"
        ));
        assert!(refused(&[1, 3], "the source has no track 3"));
        assert!(matches!(
            TrackSet::new(vec![track(1); 2]),
            Err(Error::Format(_))
        ));
    }

    #[test]
    fn a_track_loses_and_gains_mappings() {
        const DVCC: u64 = 0x6476_6343;
        const DVVC: u64 = 0x6476_7643;
        const T35: u64 = 4;
        let mapping = |id_type, value: Option<u64>| {
            let value = value.map(|v| Element::uint(id::BLOCK_ADD_ID_VALUE, v));
            let fields = value.into_iter().chain([
                Element::uint(id::BLOCK_ADD_ID_TYPE, id_type),
                Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![1, 2]),
            ]);
            Element::Master(id::BLOCK_ADDITION_MAPPING, fields.collect())
        };
        let private = || Element::Data(id::CODEC_PRIVATE, vec![1, 2]);
        let input = Element::Master(
            id::TRACKS,
            vec![
                track_entry(
                    1,
                    uid(1),
                    vec![
                        Element::uint(id::MAX_BLOCK_ADDITION_ID, 4),
                        mapping(DVCC, None),
                        mapping(T35, Some(4)),
                        private(),
                    ],
                ),
                track_entry(2, uid(2), vec![mapping(DVCC, None)]),
            ],
        );

        let dolby_vision = BlockAdditionMapping {
            name: Some("Dolby Vision configuration".to_owned()),
            id_type: DVVC,
            extra_data: vec![3],
        };
        let one = KeptTrack {
            mappings: MappingEdits {
                remove: vec![DVCC, DVVC, T35],
                add: vec![dolby_vision.clone()],
                max_block_addition_id: Some(1),
            },
            ..track(1)
        };
        // track 2 keeps its mapping, and gets its MaxBlockAdditionID last
        let two = KeptTrack {
            mappings: MappingEdits {
                add: vec![dolby_vision],
                max_block_addition_id: Some(1),
                ..MappingEdits::default()
            },
            ..track(2)
        };
        let mut tracks = TrackSet::new(vec![one, two]).unwrap();
        let output = written(|o, h, d| tracks.write_tracks(o, h, d), &input);

        let added = Element::Master(
            id::BLOCK_ADDITION_MAPPING,
            vec![
                Element::Data(
                    id::BLOCK_ADD_ID_NAME,
                    b"Dolby Vision configuration".to_vec(),
                ),
                Element::uint(id::BLOCK_ADD_ID_TYPE, DVVC),
                Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![3]),
            ],
        );
        let max = Element::uint(id::MAX_BLOCK_ADDITION_ID, 1);
        let expected = Element::Master(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), vec![max.clone(), private(), added.clone()]),
                track_entry(2, uid(2), vec![mapping(DVCC, None), max, added]),
            ],
        );
        assert_eq!(output.unwrap(), expected.bytes());

        // the BlockMores of track 1's T.35 mapping go with it
        let bytes = input.bytes();
        let data = &bytes[Header::parse(&bytes).unwrap().len()..];
        tracks.read_tracks(data).unwrap();
        assert_eq!(tracks.removed_additions(1), Some(&HashSet::from([4])));
        assert_eq!(tracks.removed_additions(2), None);
    }

    #[test]
    fn a_dropped_track_leaves_the_chapters_that_name_it() {
        let chapter_track = |numbers: &[u64]| {
            let uids = numbers
                .iter()
                .map(|n| Element::uint(id::CHAPTER_TRACK_UID, uid(*n)));
            Element::Master(id::CHAPTER_TRACK, uids.collect())
        };
        let atom = |children: Vec<Element>| Element::Checked(id::CHAPTER_ATOM, children);
        let chapters = |one: Vec<Element>, two: Vec<Element>, nested: Vec<Element>| {
            let edition = Element::Master(
                id::EDITION_ENTRY,
                vec![atom(one), atom([two, vec![atom(nested)]].concat())],
            );
            Element::Master(id::CHAPTERS, vec![edition])
        };
        let input = chapters(
            vec![chapter_track(&[2])],
            vec![chapter_track(&[2, 3])],
            vec![Element::Data(id::VOID, vec![0; 2]), chapter_track(&[2])],
        );

        // a chapter of track 2 alone keeps naming it, so it applies to no
        // kept track
        let tracks = kept(&[1, 3]);
        let output = written(|o, h, d| tracks.write_chapters(o, h, d), &input);
        let expected = chapters(
            vec![chapter_track(&[2])],
            vec![chapter_track(&[3])],
            vec![Element::Data(id::VOID, vec![0; 2]), chapter_track(&[2])],
        );
        assert_eq!(output.unwrap(), expected.bytes());

        // with every track kept, the chapters are the same bytes
        let tracks = kept(&[1, 2, 3]);
        let output = written(|o, h, d| tracks.write_chapters(o, h, d), &input);
        assert_eq!(output.unwrap(), input.bytes());
    }
}
