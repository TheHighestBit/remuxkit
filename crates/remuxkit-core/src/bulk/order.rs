//! What the sizes of tracks say of rows that only their order tells apart.
//! Two subtitles that differ in kind differ in size, so a file whose sizes
//! fall the other way has most likely swapped them

use std::collections::HashMap;
use std::fmt;

use super::rows::{BulkFile, Row};
use crate::estimate::encoded_size;
use crate::spec::{Encode, Intents, TrackRef};

/// The part of the larger size within which two sizes are alike. Different
/// sounds at one constant bitrate come to the same size
const ALIKE: f64 = 0.05;

/// How many times smaller or larger beside the others a track is that is of
/// another kind. Full subtitles and those for the hard of hearing are well
/// within it, and forced ones are far beyond it
const UNLIKE: f64 = 2.5;

/// The part of the full subtitles beside them up to which tracks are small,
/// as forced ones are. How many lines such a track has says nothing of its
/// kind, so two small ones are never unlike
const SMALL: f64 = 0.3;

/// The sizes that a question about the order shows
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderEvidence {
    /// The rows that their order tells apart, by their place among the
    /// rows, the first one first. An answer is for all of them
    pub rows: Vec<usize>,
    /// The files as most are, then those that fall another way, those with
    /// sizes unlike the others', those whose sizes are alike and those whose
    /// sizes are not known
    pub lines: Vec<SizeLine>,
    /// The files to leave out, where that is worth offering: of two tracks,
    /// those that have them the other way round, or in sizes unlike the
    /// others'. At least twice as many files are as usual. Empty where it is
    /// not
    pub skip: Vec<usize>,
    /// The name that the tracks share. `None` for tracks without one
    pub name: Option<String>,
}

/// Files whose sizes say the same. A file that falls another way than most
/// has a line of its own
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeLine {
    /// By their place in the selection
    pub files: Vec<usize>,
    /// The smallest and the largest size on each row. `None` where no size
    /// is known
    pub sizes: Vec<Option<(u64, u64)>>,
    pub order: SizeOrder,
}

/// What the sizes of a file say of its order
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeOrder {
    /// They fall as in most files
    Usual,
    OtherWay,
    /// They fall as in most files, but one is far smaller or larger beside
    /// the other, as the forced subtitles are where others have full ones
    Unlike,
    /// Two of them are too close to say anything
    Alike,
    Unknown,
}

/// `the other way round`. Empty for the usual order
impl fmt::Display for SizeOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SizeOrder::Usual => "",
            SizeOrder::OtherWay => "the other way round",
            SizeOrder::Unlike => "unlike the others",
            SizeOrder::Alike => "the sizes are alike and do not help",
            SizeOrder::Unknown => "the sizes are not known",
        })
    }
}

/// What the sizes say of the row at place `row` of `rows` and of those that
/// only their order tells it from. For a copy it is of the tracks that the
/// copies are made from. `rows` are the rows of `files`. `None`
/// for a row that the order does not decide
pub fn order_evidence(row: usize, rows: &[Row], files: &[BulkFile<'_>]) -> Option<OrderEvidence> {
    let asked = rows.get(row).filter(|row| row.by_order())?.key.of_order();
    let mut alike: Vec<usize> = (0..rows.len())
        .filter(|other| rows[*other].key.without_place() == asked)
        .collect();
    alike.sort_by_key(|row| rows[*row].key.place());

    // a file with as many as the others has one on each of the rows
    let members = &rows[*alike.first()?].members;
    let mut sizes: Vec<(usize, Vec<Option<u64>>)> = members
        .iter()
        .map(|(file, _)| (*file, Vec::new()))
        .collect();
    for row in &alike {
        let members: HashMap<usize, TrackRef> = rows[*row].members.iter().copied().collect();
        for (file, sizes) in &mut sizes {
            sizes.push(
                members
                    .get(file)
                    .and_then(|track| files[*file].size(*track)),
            );
        }
    }

    let mut files_of: HashMap<Vec<usize>, usize> = HashMap::new();
    for (_, sizes) in &sizes {
        if let Ok(fall) = fall_of(sizes) {
            *files_of.entry(fall).or_default() += 1;
        }
    }
    let count = |fall: &Vec<usize>| files_of.get(fall).copied().unwrap_or_default();
    let falls = sizes.iter().filter_map(|(_, sizes)| fall_of(sizes).ok());
    // the first of those that are as common
    let usual = falls.reduce(|usual, fall| match count(&fall) > count(&usual) {
        true => fall,
        false => usual,
    });

    let as_usual = sizes.iter().filter(|(_, sizes)| {
        let fall = fall_of(sizes).ok();
        fall.is_some() && fall == usual
    });
    let usual_parts = middle_parts(as_usual.map(|(_, sizes)| parts(sizes)).collect());

    let order = |sizes: &[Option<u64>]| match fall_of(sizes) {
        Ok(fall) if Some(&fall) == usual.as_ref() => {
            let mut beside = parts(sizes).into_iter().zip(&usual_parts);
            let is_unlike = |(part, usual): (f64, &f64)| {
                let (small, large) = (part.min(*usual), part.max(*usual));
                large > SMALL && large > small * UNLIKE
            };
            match beside.any(is_unlike) {
                true => SizeOrder::Unlike,
                false => SizeOrder::Usual,
            }
        }
        Ok(_) => SizeOrder::OtherWay,
        Err(why) => why,
    };
    let of = |wanted: SizeOrder| {
        let such = sizes
            .iter()
            .filter(move |(_, sizes)| order(sizes) == wanted);
        such.cloned().collect::<Vec<_>>()
    };
    let (usual, other_way) = (of(SizeOrder::Usual), of(SizeOrder::OtherWay));
    let unlike = of(SizeOrder::Unlike);
    let odd = || other_way.iter().chain(&unlike).map(|(file, _)| *file);
    let skipped = alike.len() == 2 && usual.len() >= 2 * odd().count();
    let mut skip: Vec<usize> = odd().filter(|_| skipped).collect();
    skip.sort_unstable();
    let name = members
        .first()
        .and_then(|(file, track)| files[*file].name(*track));

    Some(OrderEvidence {
        skip,
        name: name.map(str::to_owned),
        rows: alike,
        lines: (SizeLine::of(&usual, SizeOrder::Usual).into_iter())
            .chain(
                other_way
                    .chunks(1)
                    .filter_map(|one| SizeLine::of(one, SizeOrder::OtherWay)),
            )
            .chain(
                unlike
                    .chunks(1)
                    .filter_map(|one| SizeLine::of(one, SizeOrder::Unlike)),
            )
            .chain(SizeLine::of(&of(SizeOrder::Alike), SizeOrder::Alike))
            .chain(SizeLine::of(&of(SizeOrder::Unknown), SizeOrder::Unknown))
            .collect(),
    })
}

/// Each of `sizes` as a part of the largest. The length of an episode takes
/// no part in it. Empty where one is not known
fn parts(sizes: &[Option<u64>]) -> Vec<f64> {
    let known: Option<Vec<u64>> = sizes.iter().copied().collect();
    let known = known.unwrap_or_default();
    let largest = known.iter().copied().max().unwrap_or_default().max(1);

    known
        .iter()
        .map(|size| *size as f64 / largest as f64)
        .collect()
}

/// On each row, the part in the middle of those of all files
fn middle_parts(files: Vec<Vec<f64>>) -> Vec<f64> {
    let rows = files.first().map_or(0, Vec::len);
    let middle = |row: usize| {
        let mut parts: Vec<f64> = files.iter().map(|parts| parts[row]).collect();
        parts.sort_by(f64::total_cmp);
        parts[parts.len() / 2]
    };

    (0..rows).map(middle).collect()
}

/// The places of `sizes` from the smallest one to the largest. `Err` where
/// the sizes do not say, with the reason
fn fall_of(sizes: &[Option<u64>]) -> Result<Vec<usize>, SizeOrder> {
    let known: Option<Vec<u64>> = sizes.iter().copied().collect();
    let known = known.ok_or(SizeOrder::Unknown)?;
    let mut fall: Vec<usize> = (0..known.len()).collect();
    fall.sort_by_key(|place| known[*place]);

    let alike = fall.windows(2).any(|pair| {
        let (small, large) = (known[pair[0]], known[pair[1]]);
        (large - small) as f64 <= large as f64 * ALIKE
    });
    match alike {
        true => Err(SizeOrder::Alike),
        false => Ok(fall),
    }
}

impl SizeLine {
    /// The line of `files`, each with its sizes. `None` without a file
    fn of(files: &[(usize, Vec<Option<u64>>)], order: SizeOrder) -> Option<SizeLine> {
        let rows = files.first()?.1.len();
        let range = |row: usize| {
            let known = || files.iter().filter_map(|(_, sizes)| sizes[row]);
            Some((known().min()?, known().max()?))
        };

        Some(SizeLine {
            files: files.iter().map(|(file, _)| *file).collect(),
            sizes: (0..rows).map(range).collect(),
            order,
        })
    }
}

impl BulkFile<'_> {
    /// How big the track is in its file. A copy is as big as its encode is
    /// estimated to be
    fn size(&self, track: TrackRef) -> Option<u64> {
        let probe = self.context.sources.get(track.source)?;
        let (_, common) = probe.track(track.id)?;
        if !track.is_derived() {
            return probe.track_size(common);
        }

        let encode = self.spec.transform(track).and_then(Intents::audio_encode)?;
        encoded_size(&Encode::Audio(encode), common, probe)
    }
}
