use std::collections::{HashMap, HashSet};

use super::Error;
use super::ebml::{Child, Header, children, read_uint, rebuild, uint_child, write_uint_like};
use super::id;

/// A track the copy keeps
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeptTrack {
    /// Its number in the source
    pub(crate) number: u64,
    /// Checked against the entry. A mismatch fails the copy
    pub(crate) uid: u64,
    /// Its blocks are handed out and their frames replaced
    pub(crate) rewritten: bool,
    // TODO: the mapping edits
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

        Ok(TrackSet { kept, places, uids })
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
                        self.write_entry(out, &entries[&track.number], place as u64 + 1)?;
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

    /// `entry` with its output number. A TrackOperation that names a
    /// dropped track is left out
    fn write_entry(&self, out: &mut Vec<u8>, entry: &Child, number: u64) -> Result<(), Error> {
        rebuild(out, entry.header, entry.data, |out, field| {
            match field.header.id {
                id::TRACK_NUMBER => write_uint_like(out, &field, number),
                id::TRACK_OPERATION if !self.names_kept(field.data)? => {}
                _ => out.extend_from_slice(field.bytes),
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
    /// every ChapterTrack, and a ChapterTrack left empty is left out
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
                if kept {
                    out.extend(track);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Element, track_entry};

    fn kept(order: &[u64]) -> TrackSet {
        let tracks = order.iter().map(|&number| KeptTrack {
            number,
            uid: uid(number),
            rewritten: false,
        });
        TrackSet::new(tracks.collect()).unwrap()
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
        let twice = KeptTrack {
            number: 1,
            uid: uid(1),
            rewritten: false,
        };
        assert!(matches!(
            TrackSet::new(vec![twice; 2]),
            Err(Error::Format(_))
        ));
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

        let tracks = kept(&[1, 3]);
        let output = written(|o, h, d| tracks.write_chapters(o, h, d), &input);
        let expected = chapters(
            Vec::new(),
            vec![chapter_track(&[3])],
            vec![Element::Data(id::VOID, vec![0; 2])],
        );
        assert_eq!(output.unwrap(), expected.bytes());

        // with every track kept, the chapters are the same bytes
        let tracks = kept(&[1, 2, 3]);
        let output = written(|o, h, d| tracks.write_chapters(o, h, d), &input);
        assert_eq!(output.unwrap(), input.bytes());
    }
}
