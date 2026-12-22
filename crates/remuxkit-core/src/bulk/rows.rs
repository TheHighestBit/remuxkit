//! The rows of a selection: which track of each file stands for the same
//! thing as those of the others

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use super::key::{CopyFormat, RowKey};
use crate::plan::PlanContext;
use crate::spec::{Intents, RemuxSpec, TrackRef};

/// A file of the selection
#[derive(Debug, Clone, Copy)]
pub struct BulkFile<'a> {
    pub context: &'a PlanContext,
    pub spec: &'a RemuxSpec,
    /// Every track of the file, kept or not, in the order its own rows show
    /// them: borrowed tracks and encoded copies too
    pub order: &'a [TrackRef],
}

/// The tracks that one edit reaches
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub key: RowKey,
    /// The file's place in the selection, and its track. A file is here
    /// once at most
    pub members: Vec<(usize, TrackRef)>,
    /// The files whose tracks of this row cannot be told apart, and those
    /// tracks. An edit on the row leaves a question in each
    pub unclear: Vec<(usize, Vec<TrackRef>)>,
}

impl Row {
    /// Whether nothing but its order matches a track of one file to that of
    /// another. The first edit on such a row asks
    pub fn by_order(&self) -> bool {
        let nth_copy = self.key.copy.and_then(|copy| copy.nth);

        (self.key.twin.nth.is_some() || nth_copy.is_some()) && self.members.len() > 1
    }

    /// How many files have such a track, those that are unclear included
    fn files(&self) -> usize {
        self.members.len() + self.unclear.len()
    }
}

/// The rows of `files`, by kind. The rows that every file has come first, in
/// the order of the first file. The others follow by falling count. A copy's
/// row stands under that of the track it is made from.
///
/// A track is on one row, unless its file is unclear. Files without such a
/// track do not count when the rows are told apart
pub fn rows(files: &[BulkFile<'_>]) -> Vec<Row> {
    let mut alike = Alike::default();
    for (place, file) in files.iter().enumerate() {
        for track in file.in_file_order(|track| !track.is_derived()) {
            if let Some(key) = file.key(track) {
                alike.add(key, place, track);
            }
        }
    }
    let mut own: Vec<Row> = (alike.of_keys.into_iter())
        .flat_map(|(key, tracks)| told_apart(key, tracks, files))
        .collect();
    own.sort_by_key(|row| row.rank(files));

    let mut copies: Vec<Vec<Row>> = own.iter().map(|_| Vec::new()).collect();
    let mut all_copies = copy_rows(files, &own);
    all_copies.sort_by_key(|row| row.rank(files));
    for copy in all_copies {
        let made_from = |row: &Row| copy.key.is_made_from(&row.key);
        if let Some(under) = own.iter().rposition(made_from) {
            copies[under].push(copy);
        }
    }

    (own.into_iter().zip(copies))
        .flat_map(|(row, copies)| std::iter::once(row).chain(copies))
        .collect()
}

/// The tracks of each file with one key
type TracksByFile = Vec<(usize, Vec<TrackRef>)>;

/// The tracks that have the same key, in the order the keys were first seen
#[derive(Default)]
struct Alike {
    of_keys: Vec<(RowKey, TracksByFile)>,
    places: HashMap<RowKey, usize>,
}

impl Alike {
    /// Tracks of one file are added one after the other
    fn add(&mut self, key: RowKey, file: usize, track: TrackRef) {
        let place = *self.places.entry(key).or_insert_with_key(|key| {
            self.of_keys.push((key.clone(), Vec::new()));
            self.of_keys.len() - 1
        });

        let files = &mut self.of_keys[place].1;
        match files.last_mut() {
            Some((last, tracks)) if *last == file => tracks.push(track),
            _ => files.push((file, vec![track])),
        }
    }
}

/// The rows of `tracks`, which all have `key`. Where one file has several of
/// them, they are told apart by their names. The order counts only among
/// tracks with the same name, or with none
fn told_apart(key: RowKey, tracks: TracksByFile, files: &[BulkFile<'_>]) -> Vec<Row> {
    let nth_twin = |key: &mut RowKey, nth| key.twin.nth = nth;
    let name = |file: usize, track: TrackRef| files[file].name(track);
    let names_beside_others: HashSet<Option<&str>> = (tracks.iter())
        .filter(|(_, alike)| alike.len() > 1)
        .flat_map(|(file, alike)| alike.iter().map(|track| name(*file, *track)))
        .collect();
    if names_beside_others.len() < 2 {
        return numbered(key, tracks, nth_twin);
    }

    let mut by_name = Alike::default();
    for (file, alike) in tracks {
        for track in alike {
            let mut key = key.clone();
            key.twin.name = name(file, track).map(str::to_owned);
            by_name.add(key, file, track);
        }
    }

    (by_name.of_keys.into_iter())
        .flat_map(|(key, tracks)| numbered(key, tracks, nth_twin))
        .collect()
}

/// The rows of `tracks`, which have `key` and which nothing but their order
/// tells apart. `set_nth` puts a track's place in that order into the key,
/// from 1, or `None` for the only one. The files whose number of tracks is
/// not the most common one are unclear. All are when two numbers are as
/// common
fn numbered(
    key: RowKey,
    tracks: TracksByFile,
    set_nth: impl Fn(&mut RowKey, Option<u16>),
) -> Vec<Row> {
    let mut files_with: HashMap<usize, usize> = HashMap::new();
    for (_, alike) in &tracks {
        *files_with.entry(alike.len()).or_default() += 1;
    }
    let most = files_with.values().copied().max().unwrap_or_default();
    let mut usual = (files_with.into_iter())
        .filter(|(_, files)| *files == most)
        .map(|(number, _)| number);
    let (Some(usual), None) = (usual.next(), usual.next()) else {
        return vec![Row {
            key,
            members: Vec::new(),
            unclear: tracks,
        }];
    };

    let (clear, unclear): (TracksByFile, TracksByFile) =
        (tracks.into_iter()).partition(|(_, alike)| alike.len() == usual);
    let row = |at: usize| {
        let nth = u16::try_from(at + 1).unwrap_or(u16::MAX);
        let mut key = key.clone();
        set_nth(&mut key, (usual > 1).then_some(nth));

        Row {
            key,
            members: clear
                .iter()
                .map(|(file, alike)| (*file, alike[at]))
                .collect(),
            unclear: unclear.clone(),
        }
    };

    (0..usual).map(row).collect()
}

/// The rows of the encoded copies in `files`. `own` holds the rows of the
/// tracks they are made from. A copy of a track that is unclear is unclear
/// too
fn copy_rows(files: &[BulkFile<'_>], own: &[Row]) -> Vec<Row> {
    let mut keys: HashMap<(usize, TrackRef), (RowKey, bool)> = HashMap::new();
    for row in own {
        for member in &row.members {
            keys.insert(*member, (row.key.clone(), true));
        }
        for (file, alike) in &row.unclear {
            let mut key = row.key.clone();
            key.twin.nth = None;
            keys.extend(
                alike
                    .iter()
                    .map(|track| ((*file, *track), (key.clone(), false))),
            );
        }
    }

    let (mut clear, mut unclear) = (Alike::default(), Alike::default());
    for (place, file) in files.iter().enumerate() {
        for track in file.in_file_order(TrackRef::is_derived) {
            let Some((key, is_clear)) = keys.get(&(place, track.base())) else {
                continue;
            };
            let key = RowKey {
                copy: Some(file.copy_format(track)),
                ..key.clone()
            };
            match is_clear {
                true => clear.add(key, place, track),
                false => unclear.add(key, place, track),
            }
        }
    }

    let nth_copy = |key: &mut RowKey, nth| {
        if let Some(copy) = &mut key.copy {
            copy.nth = nth;
        }
    };
    let mut rows = Vec::new();
    for (key, tracks) in clear.of_keys {
        let at = unclear.of_keys.iter().position(|(other, _)| *other == key);
        let unclear = at.map(|at| unclear.of_keys.swap_remove(at).1);
        let mut alike = numbered(key, tracks, nth_copy);
        for row in &mut alike {
            row.unclear.extend(unclear.iter().flatten().cloned());
            row.unclear.sort_unstable();
        }
        rows.extend(alike);
    }
    rows.extend((unclear.of_keys.into_iter()).map(|(key, unclear)| Row {
        key,
        members: Vec::new(),
        unclear,
    }));

    rows
}

impl BulkFile<'_> {
    /// The tracks that `are` asks for, by their place in the file. No edit
    /// moves them there
    fn in_file_order(&self, are: impl Fn(TrackRef) -> bool) -> Vec<TrackRef> {
        let mut tracks: Vec<TrackRef> = (self.order.iter().copied())
            .filter(|track| are(*track))
            .collect();
        tracks.sort_unstable();

        tracks
    }

    fn key(&self, track: TrackRef) -> Option<RowKey> {
        RowKey::of(track, self.context.sources.get(track.source)?)
    }

    /// The name the track has in its file
    fn name(&self, track: TrackRef) -> Option<&str> {
        let (_, common) = self.context.sources.get(track.source)?.track(track.id)?;

        common.title.as_deref().filter(|name| !name.is_empty())
    }

    /// What the encoded copy `track` is encoded to
    fn copy_format(&self, track: TrackRef) -> CopyFormat {
        let encode = self.spec.transform(track).and_then(Intents::audio_encode);
        let source = self.context.sources.get(track.source);
        let channels = source.and_then(|probe| probe.audio(track.id)?.channels);

        CopyFormat {
            codec: encode.map(|encode| encode.codec),
            channels: encode.and_then(|encode| encode.encoded_channels(channels)),
            nth: None,
        }
    }
}

impl Row {
    /// Where the row stands among those of its kind
    fn rank(&self, files: &[BulkFile<'_>]) -> impl Ord + use<> {
        let members = self.members.iter().copied();
        let unclear = self.unclear.iter();
        let unclear = unclear.flat_map(|(file, alike)| alike.iter().map(|track| (*file, *track)));
        // the first file with such a track, and the track's place there
        let first = (members.chain(unclear))
            .map(|(file, track)| {
                let order = files[file].order;
                (file, order.iter().position(|shown| *shown == track))
            })
            .min();
        let in_every_file = self.files() == files.len();
        let count = if in_every_file {
            usize::MAX
        } else {
            self.files()
        };

        (
            self.key.kind() as u8,
            Reverse(count),
            first,
            self.key.twin.nth,
        )
    }
}
