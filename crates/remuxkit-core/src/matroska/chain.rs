use std::io::{BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;

use super::Error;
use super::ebml::Header;
use super::id;
use super::index::cued_clusters;
use super::layout::{Placed, read_placed};
use super::read::end_of_unknown_size;

/// The largest Cues a read takes for the places of the clusters
const MOST_CUES_BYTES: u64 = 256 << 20;

/// How many cue positions are tried, from the last, for the start of a
/// Cluster
const MOST_CUES_TRIED: usize = 64;

/// Where the data of `segment` ends in a file of `len` bytes. A Segment of
/// unknown size ends with the file. The end may lie past the file's
pub(super) fn segment_end(segment: Placed, len: u64) -> u64 {
    segment.end().unwrap_or(len)
}

/// Steps over the top-level elements from `from` to `end`, one after
/// another, and gives each to `visit`.
///
/// An element of unknown size ends where an element that cannot be its
/// child starts. Its end is read only when `visit` goes on past it. A
/// header that cannot be read fails the walk. Returns where the walk ended.
/// That is `end`, or past it when the last element runs over. When `visit`
/// breaks, it is the start of the element it broke at
pub(super) fn walk_chain<R: Read + Seek>(
    input: &mut BufReader<R>,
    from: u64,
    end: u64,
    mut visit: impl FnMut(&mut BufReader<R>, Placed) -> Result<ControlFlow<()>, Error>,
) -> Result<u64, Error> {
    let mut at = from;
    while at < end {
        input.seek(SeekFrom::Start(at))?;
        let header = Header::read(input)?
            .ok_or_else(|| Error::Format("the file ends inside its Segment".to_owned()))?;
        let element = Placed { at, header };
        if visit(input, element)?.is_break() {
            return Ok(at);
        }

        at = element_end(input, element, end)?;
    }

    Ok(at)
}

/// Where `element` ends. An element of unknown size ends where an element
/// that cannot be its child starts, or at `end`
pub(super) fn element_end<R: Read + Seek>(
    input: &mut BufReader<R>,
    element: Placed,
    end: u64,
) -> Result<u64, Error> {
    let header = element.header;
    match header.size {
        Some(size) => (element.data_at().checked_add(size))
            .ok_or_else(|| Error::Format(format!("element {:#x} is too large", header.id))),
        None => end_of_unknown_size(input, element.data_at(), end),
    }
}

/// What the Cues tell of the clusters
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct CuedClusters {
    /// Where the last Cluster the Cues name starts in the file. Else where
    /// the first Cluster does
    pub(super) last: u64,
    /// Where each cue position lies in the file, in order. A position may
    /// name bytes where no Cluster starts
    pub(super) positions: Vec<u64>,
}

impl CuedClusters {
    /// What the Cues `cues` tell. The Segment's data runs from
    /// `segment_data` to `end`. Its first Cluster is at `first_cluster`. A
    /// cue position where no Cluster starts is passed over for `last`. So
    /// are the positions before the last `MOST_CUES_TRIED`. Cues of unknown
    /// size tell nothing. Nor do Cues too large to read
    pub(super) fn read<R: Read + Seek>(
        input: &mut BufReader<R>,
        cues: Option<Placed>,
        segment_data: u64,
        first_cluster: u64,
        end: u64,
    ) -> Result<CuedClusters, Error> {
        let data = match cues.filter(|cues| cues.header.size.is_some()) {
            Some(cues) => read_placed(input, cues, MOST_CUES_BYTES)?,
            None => None,
        };
        let relative = data.as_deref().map(cued_clusters).transpose()?;
        let positions: Vec<u64> = (relative.unwrap_or_default().into_iter())
            .filter_map(|position| segment_data.checked_add(position))
            .filter(|at| *at >= first_cluster && *at < end)
            .collect();

        let mut last = first_cluster;
        for &at in positions.iter().rev().take(MOST_CUES_TRIED) {
            if cluster_at(input, at)?.is_some() {
                last = at;
                break;
            }
        }

        Ok(CuedClusters { last, positions })
    }

    /// Whether a cue position names `at`, and a Cluster starts there
    pub(super) fn cluster_starts_at<R: Read + Seek>(
        &self,
        input: &mut BufReader<R>,
        at: u64,
    ) -> Result<bool, Error> {
        if self.positions.binary_search(&at).is_err() {
            return Ok(false);
        }

        Ok(cluster_at(input, at)?.is_some())
    }

    pub(super) fn position_at_or_before(&self, at: u64) -> Option<u64> {
        let up_to = self.positions.partition_point(|position| *position <= at);
        up_to.checked_sub(1).map(|n| self.positions[n])
    }
}

/// The Cluster whose header starts at `at` on `input`. `None` when another
/// element or no header starts there
pub(super) fn cluster_at<R: Read + Seek>(
    input: &mut BufReader<R>,
    at: u64,
) -> Result<Option<Placed>, Error> {
    input.seek(SeekFrom::Start(at))?;
    let header = Header::read(input).ok().flatten();
    let cluster = header.filter(|header| header.id == id::CLUSTER);

    Ok(cluster.map(|header| Placed { at, header }))
}
