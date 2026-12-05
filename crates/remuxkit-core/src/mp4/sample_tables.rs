use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;

use super::Mp4Error;
use super::boxes::{BoxPath, Container, Fields, u32_at};
use super::top_level::MOST_MOVIE_BYTES;

/// The most entries the list of a track's sample sizes, or of its sync
/// samples, takes from fragments: as many as an `stsz` holds in the
/// largest `moov` the reader reads. A `trun` can name samples without a
/// byte of its own for each
const MOST_LISTED_SAMPLES: usize = (MOST_MOVIE_BYTES / 4) as usize;

/// From `stts`: `count` samples that each last `delta` ticks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimeRun {
    count: u32,
    delta: u32,
}

/// From `ctts`: `count` samples that each present `offset` ticks after
/// they decode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompositionOffsetRun {
    count: u32,
    offset: i32,
}

/// From `stsc`: the chunks from `first_chunk` up to the next run's first
/// hold `samples_per_chunk` samples each
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChunkRun {
    /// From 1
    first_chunk: u32,
    samples_per_chunk: u32,
}

/// From `sbgp`: `count` samples, each in a `rap ` group or each not
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GroupRun {
    count: u32,
    random_access: bool,
}

/// A run of `count()` samples that share one value of a table
trait SampleRun {
    fn count(&self) -> u32;

    fn count_mut(&mut self) -> &mut u32;
}

impl SampleRun for TimeRun {
    fn count(&self) -> u32 {
        self.count
    }

    fn count_mut(&mut self) -> &mut u32 {
        &mut self.count
    }
}

impl SampleRun for CompositionOffsetRun {
    fn count(&self) -> u32 {
        self.count
    }

    fn count_mut(&mut self) -> &mut u32 {
        &mut self.count
    }
}

impl SampleRun for GroupRun {
    fn count(&self) -> u32 {
        self.count
    }

    fn count_mut(&mut self) -> &mut u32 {
        &mut self.count
    }
}

/// Cuts `runs` to their first `samples` samples. Returns how many of them
/// the runs hold
fn truncate_runs<R: SampleRun>(runs: &mut Vec<R>, samples: u32) -> u32 {
    let mut left = samples;
    runs.retain_mut(|run| {
        let kept = run.count().min(left);
        *run.count_mut() = kept;
        left -= kept;
        kept > 0
    });

    samples - left
}

/// Where a track's decode times leave the sum of the durations ahead:
/// sample `sample`, from 0, decodes `ticks` later than that. A fragment
/// whose `tfdt` lies past the samples ahead of it makes one
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimeJump {
    sample: u32,
    ticks: u64,
}

/// One sample of a run of a fragment
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RunSample {
    pub(super) duration: u32,
    pub(super) size: u32,
    pub(super) composition_offset: i32,
    pub(super) sync: bool,
}

/// The samples of one run of a fragment
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RunSamples {
    /// A sample for each entry of the `trun`
    Listed(Vec<RunSample>),
    /// `count` samples of a `trun` that states no field of them: each is
    /// `sample`, but that the first is a sync sample or not by
    /// `first_is_sync`. They cost the tables no more than one sample does,
    /// where the samples ahead of them are of their size and all sync
    /// samples
    Alike {
        count: u32,
        sample: RunSample,
        first_is_sync: bool,
    },
}

impl RunSamples {
    pub(super) fn count(&self) -> u32 {
        match self {
            // a `trun` counts its samples in 32 bits
            RunSamples::Listed(samples) => samples.len() as u32,
            RunSamples::Alike { count, .. } => *count,
        }
    }

    /// The bytes of the samples together
    pub(super) fn bytes(&self) -> u64 {
        match self {
            RunSamples::Listed(samples) => (samples.iter())
                .map(|sample| u64::from(sample.size))
                .fold(0, u64::saturating_add),
            RunSamples::Alike { count, sample, .. } => u64::from(*count) * u64::from(sample.size),
        }
    }

    /// How long the samples last together, in the `mdhd` timescale
    pub(super) fn duration(&self) -> u64 {
        match self {
            RunSamples::Listed(samples) => (samples.iter())
                .map(|sample| u64::from(sample.duration))
                .fold(0, u64::saturating_add),
            RunSamples::Alike { count, sample, .. } => {
                u64::from(*count) * u64::from(sample.duration)
            }
        }
    }

    /// Each sample's size, in order
    fn sizes(&self) -> impl Iterator<Item = u32> + '_ {
        let (listed, alike): (&[RunSample], Option<(u32, u32)>) = match self {
            RunSamples::Listed(samples) => (samples, None),
            RunSamples::Alike { count, sample, .. } => (&[], Some((*count, sample.size))),
        };
        let alike = alike
            .into_iter()
            .flat_map(|(count, size)| (0..count).map(move |_| size));

        listed.iter().map(|sample| sample.size).chain(alike)
    }

    /// The one size every sample has. `None` when they differ, and for no
    /// samples
    fn one_size(&self) -> Option<u32> {
        match self {
            RunSamples::Listed(samples) => {
                let size = samples.first()?.size;
                samples
                    .iter()
                    .all(|sample| sample.size == size)
                    .then_some(size)
            }
            RunSamples::Alike { count, sample, .. } => (*count > 0).then_some(sample.size),
        }
    }

    /// The samples as runs of ones that are sync samples and ones that are
    /// not: how many, and which
    fn sync_runs(&self) -> Vec<(u32, bool)> {
        let mut runs: Vec<(u32, bool)> = Vec::new();
        let mut push = |count: u32, sync: bool| match runs.last_mut() {
            Some((ahead, of)) if *of == sync => *ahead += count,
            _ if count > 0 => runs.push((count, sync)),
            _ => {}
        };
        match self {
            RunSamples::Listed(samples) => {
                for sample in samples {
                    push(1, sample.sync);
                }
            }
            RunSamples::Alike {
                count,
                sample,
                first_is_sync,
            } => {
                push((*count).min(1), *first_is_sync);
                push(count.saturating_sub(1), sample.sync);
            }
        }

        runs
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SampleSizes {
    /// From `stsz`: every sample takes `size` bytes
    Constant { size: u32, count: u32 },
    /// From `stsz`, a size a sample
    Listed(Vec<u32>),
    /// From `stz2`: `bits` a size, 4, 8 or 16. Two 4-bit sizes share a
    /// byte, the first in its high bits
    Packed {
        bits: u8,
        count: u32,
        bytes: Vec<u8>,
    },
}

impl SampleSizes {
    fn count(&self) -> u32 {
        match self {
            SampleSizes::Constant { count, .. } | SampleSizes::Packed { count, .. } => *count,
            // the `stsz` count bounds the list
            SampleSizes::Listed(sizes) => sizes.len() as u32,
        }
    }

    /// The size of sample `number`, from 0. 0 past the table
    fn size(&self, number: u32) -> u32 {
        let number = number as usize;
        match self {
            SampleSizes::Constant { size, .. } => *size,
            SampleSizes::Listed(sizes) => sizes.get(number).copied().unwrap_or(0),
            SampleSizes::Packed { bits: 4, bytes, .. } => {
                let byte = bytes.get(number / 2).copied().unwrap_or(0);
                u32::from(if number.is_multiple_of(2) {
                    byte >> 4
                } else {
                    byte & 0xF
                })
            }
            SampleSizes::Packed { bits: 8, bytes, .. } => {
                bytes.get(number).copied().map_or(0, u32::from)
            }
            SampleSizes::Packed { bytes, .. } => (bytes.get(number * 2..))
                .and_then(<[u8]>::first_chunk::<2>)
                .map_or(0, |size| u16::from_be_bytes(*size).into()),
        }
    }

    /// The bytes of samples `from` up to `to`, from 0
    fn total(&self, from: u32, to: u32) -> u64 {
        match self {
            SampleSizes::Constant { size, .. } => u64::from(to - from) * u64::from(*size),
            _ => (from..to).map(|number| u64::from(self.size(number))).sum(),
        }
    }
}

/// The sample counts of a track's tables, when they disagree
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct SampleCountMismatch {
    /// The samples `stsz` or `stz2` gives a size
    pub(crate) sized: u32,
    /// The samples `stts` gives a duration
    pub(crate) timed: u64,
    /// The samples `stsc` puts in the chunks of `stco` or `co64`
    pub(crate) chunked: u64,
}

impl SampleCountMismatch {
    /// Whether `stts` gives a duration to fewer samples than `stsz` gives a
    /// size and the chunks hold. The reader leaves the samples past the
    /// durations out. ffmpeg keeps them, each with the last duration
    /// (`mov.c`, `mov_build_index`)
    pub(crate) fn durations_run_short(&self) -> bool {
        self.timed < u64::from(self.sized).min(self.chunked)
    }
}

/// The three counts: "3 sizes, 2 durations, 3 in chunks"
impl fmt::Display for SampleCountMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let SampleCountMismatch {
            sized,
            timed,
            chunked,
        } = self;

        write!(f, "{sized} sizes, {timed} durations, {chunked} in chunks")
    }
}

/// A track's sample tables, kept as their runs
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SampleTables {
    times: Vec<TimeRun>,
    composition_offsets: Vec<CompositionOffsetRun>,
    /// From `stss`: sample numbers from 1, in order. `None` makes every
    /// sample a sync sample
    sync: Option<Vec<u32>>,
    random_access: Vec<GroupRun>,
    chunk_runs: Vec<ChunkRun>,
    /// The sample descriptions the runs of `stsc` name, from 1, each once
    /// and in order
    descriptions: Vec<u32>,
    sizes: SampleSizes,
    /// From `stco` or `co64`: where each chunk starts in the file
    chunks: Vec<u64>,
    count: u32,
    mismatch: Option<SampleCountMismatch>,
    /// From the `tfdt` of fragments, in the order of their samples
    jumps: Vec<TimeJump>,
    /// Whether the samples of a fragment follow the tables' own. Each
    /// table then holds the track's samples and no more
    has_fragments: bool,
    /// When the last sample ends decoding, in the `mdhd` timescale, for a
    /// track with fragments
    samples_end: u64,
    /// When the next sample decodes unless its fragment says: at
    /// `samples_end`, or later by the samples of no bytes that fragments
    /// held since
    decode_end: u64,
    /// The bytes of the samples that runs of `RunSamples::Alike` added
    alike_bytes: u64,
}

/// One sample of a track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample {
    /// Where its bytes start in the file
    pub(crate) offset: u64,
    pub(crate) size: u32,
    /// The sum of the durations of the samples before it, in the `mdhd`
    /// timescale
    pub(crate) decode_time: u64,
    /// Its `stts` delta, in the `mdhd` timescale
    pub(crate) duration: u32,
    /// From `ctts`, signed in either version as mkvmerge and ffmpeg read
    /// it. The presentation time is the decode time plus this
    pub(crate) composition_offset: i32,
    /// In `stss`, or in a `rap ` sample group. Every sample is a sync
    /// sample without an `stss`
    pub(crate) sync: bool,
    /// Its chunk's index in `stco` or `co64`, from 0
    pub(crate) chunk: u32,
}

impl SampleTables {
    /// The sample descriptions the runs of `stsc` name, from 1, each once
    /// and in order
    pub(super) fn descriptions(&self) -> &[u32] {
        &self.descriptions
    }

    /// The samples the track has: the least of the counts its tables give
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// The counts of the tables, when they disagree. The track has the
    /// least of them, so no sample lacks a size, a duration or a chunk.
    /// mkvmerge drops the samples past the durations (`r_qtmp4.cpp:2642-2646`),
    /// and ffmpeg those past the chunks (`mov.c`, `mov_build_index`)
    pub(crate) fn mismatch(&self) -> Option<SampleCountMismatch> {
        self.mismatch
    }

    /// Whether the samples of a fragment follow the tables' own
    pub(crate) fn has_fragments(&self) -> bool {
        self.has_fragments
    }

    /// The bytes of the samples that fragments added without a field of
    /// their own in a `trun`. A file holds no more of them than its length
    pub(super) fn alike_bytes(&self) -> u64 {
        self.alike_bytes
    }

    /// The size `stsz` gives every sample, when it gives them one
    pub(crate) fn constant_size(&self) -> Option<u32> {
        match self.sizes {
            SampleSizes::Constant { size, .. } => Some(size),
            _ => None,
        }
    }

    /// The `stts` delta that the most samples take. Of two that as many
    /// take, the shorter, as mkvmerge picks it (`r_qtmp4.cpp:2422-2430`).
    /// `None` when every delta is 0
    pub(crate) fn most_common_duration(&self) -> Option<u32> {
        let mut samples_by_delta: BTreeMap<u32, u64> = BTreeMap::new();
        for run in self.times.iter().filter(|run| run.delta > 0) {
            *samples_by_delta.entry(run.delta).or_default() += u64::from(run.count);
        }

        (samples_by_delta.into_iter())
            .max_by_key(|&(delta, samples)| (samples, Reverse(delta)))
            .map(|(delta, _)| delta)
    }

    /// When the track's last sample ends decoding, in the `mdhd`
    /// timescale. The first sample of a fragment without a `tfdt` decodes
    /// then. The tables are made ready for a fragment's samples
    /// (`follow_with_fragments`)
    pub(super) fn decode_end(&mut self) -> u64 {
        self.follow_with_fragments();

        self.decode_end
    }

    /// Makes each table hold the track's samples and no more, so that a
    /// sample added to each has one number in all of them. The tables of
    /// `moov` agree on their count here: a track whose tables disagree
    /// takes no fragments. A table may still hold a different count where
    /// it holds less than a value a sample: the composition offsets, the
    /// sync samples, the `rap ` groups, and a run of `stsc` past the last
    /// chunk
    fn follow_with_fragments(&mut self) {
        if self.has_fragments {
            return;
        }

        let count = self.count;
        truncate_runs(&mut self.times, count);
        let offsets = truncate_runs(&mut self.composition_offsets, count);
        if offsets < count {
            self.composition_offsets.push(CompositionOffsetRun {
                count: count - offsets,
                offset: 0,
            });
        }

        truncate_runs(&mut self.random_access, count);
        if let Some(sync) = &mut self.sync {
            sync.truncate(sync.partition_point(|&number| number <= count));
        }

        // a fragment's run is the chunk after the last one a run of
        // `stsc` covers, so the chunks hold no other
        if self.chunk_runs.is_empty() {
            self.chunks.clear();
        }

        let chunk_count = self.chunks.len();
        self.chunk_runs
            .retain(|run| run.first_chunk as usize <= chunk_count);
        let sizes = std::mem::replace(&mut self.sizes, SampleSizes::Listed(Vec::new()));
        self.sizes = match sizes {
            SampleSizes::Constant { size, .. } => SampleSizes::Constant { size, count },
            SampleSizes::Listed(mut sizes) => {
                sizes.truncate(count as usize);
                SampleSizes::Listed(sizes)
            }
            packed @ SampleSizes::Packed { .. } => {
                SampleSizes::Listed((0..count).map(|number| packed.size(number)).collect())
            }
        };
        self.samples_end = self.decode_time_at(RunPlace::of(&self.times, count));
        self.decode_end = self.samples_end;
        self.has_fragments = true;
    }

    /// Adds `samples`, the samples of one run of a fragment, after the
    /// track's samples so far. Their bytes lie one after another from
    /// `offset` in the file, and the first decodes at `decode_time`, which
    /// is not before `decode_end`. The run is a chunk of the track.
    ///
    /// Returns false, with nothing added, where the track would hold more
    /// than `u32::MAX` samples, or its list of sizes or of sync samples
    /// more than `MOST_LISTED_SAMPLES` entries
    pub(super) fn add_run(&mut self, offset: u64, decode_time: u64, samples: &RunSamples) -> bool {
        self.follow_with_fragments();
        let added = samples.count();
        let Some(count) = self.count.checked_add(added) else {
            return false;
        };
        if added == 0 {
            return true;
        }

        let sync_runs = samples.sync_runs();
        if !self.lists_take(samples, &sync_runs) {
            return false;
        }

        let first = self.count;
        self.add_sizes(samples);
        self.add_sync_samples(&sync_runs);
        if decode_time > self.samples_end {
            self.jumps.push(TimeJump {
                sample: first,
                ticks: decode_time - self.samples_end,
            });
        }

        let mut time = |count: u32, delta: u32| match self.times.last_mut() {
            Some(run) if run.delta == delta => run.count += count,
            _ => self.times.push(TimeRun { count, delta }),
        };
        let mut composition = |count: u32, offset: i32| match self.composition_offsets.last_mut() {
            Some(run) if run.offset == offset => run.count += count,
            _ => self
                .composition_offsets
                .push(CompositionOffsetRun { count, offset }),
        };
        match samples {
            RunSamples::Listed(samples) => {
                for sample in samples {
                    time(1, sample.duration);
                    composition(1, sample.composition_offset);
                }
            }
            RunSamples::Alike { sample, .. } => {
                time(added, sample.duration);
                composition(added, sample.composition_offset);
            }
        }

        if let RunSamples::Alike { .. } = samples {
            self.alike_bytes = self.alike_bytes.saturating_add(samples.bytes());
        }

        self.chunks.push(offset);
        let run_of_this_size =
            (self.chunk_runs.last()).is_some_and(|run| run.samples_per_chunk == added);
        if !run_of_this_size {
            self.chunk_runs.push(ChunkRun {
                first_chunk: self.chunks.len() as u32,
                samples_per_chunk: added,
            });
        }

        self.count = count;
        self.samples_end = (decode_time.max(self.samples_end)).saturating_add(samples.duration());
        self.decode_end = self.samples_end;

        true
    }

    /// Lets the next sample decode no earlier than `decode_time`: samples
    /// of no bytes, which make no sample of the track, last until then
    pub(super) fn decode_from(&mut self, decode_time: u64) {
        self.follow_with_fragments();
        self.decode_end = self.decode_end.max(decode_time);
    }

    /// Whether the list of the track's sizes and the list of its sync
    /// samples each hold no more than `MOST_LISTED_SAMPLES` entries with
    /// `samples` after the track's own. `sync_runs` are the samples'
    /// (`RunSamples::sync_runs`). One size stands for all while every
    /// sample has it, and no list of sync samples for every sample being
    /// one
    fn lists_take(&self, samples: &RunSamples, sync_runs: &[(u32, bool)]) -> bool {
        let first = self.count as usize;
        let added = samples.count() as usize;
        let one_size = samples.one_size();
        let sizes_listed = match &self.sizes {
            SampleSizes::Constant { size, .. } if one_size == Some(*size) => 0,
            _ if first == 0 && one_size.is_some() => 0,
            SampleSizes::Constant { .. } => first + added,
            SampleSizes::Listed(sizes) => sizes.len() + added,
            // `follow_with_fragments` lists the sizes of `stz2`
            SampleSizes::Packed { .. } => return false,
        };

        let sync_added: usize = (sync_runs.iter().filter(|(_, sync)| *sync))
            .map(|(count, _)| *count as usize)
            .sum();
        let sync_listed = match &self.sync {
            None if sync_added == added => 0,
            None => first + sync_added,
            Some(sync) => sync.len() + sync_added,
        };

        sizes_listed <= MOST_LISTED_SAMPLES && sync_listed <= MOST_LISTED_SAMPLES
    }

    /// Puts the sizes of `samples` after those of the track's samples
    fn add_sizes(&mut self, samples: &RunSamples) {
        let first = self.count;
        let count = first + samples.count();
        let one_size = samples.one_size();
        let stays_one = match &self.sizes {
            SampleSizes::Constant { size, .. } => one_size == Some(*size),
            _ => false,
        };
        // a track whose first samples are a fragment's
        if let Some(size) = one_size.filter(|_| stays_one || first == 0) {
            self.sizes = SampleSizes::Constant { size, count };
            return;
        }

        if let SampleSizes::Constant { size, .. } = self.sizes {
            self.sizes = SampleSizes::Listed(vec![size; first as usize]);
        }

        if let SampleSizes::Listed(sizes) = &mut self.sizes {
            sizes.extend(samples.sizes());
        }
    }

    /// Puts the sync samples of `sync_runs`, the runs of a fragment's
    /// samples that are sync samples and that are not, after the track's
    fn add_sync_samples(&mut self, sync_runs: &[(u32, bool)]) {
        if self.sync.is_none() && sync_runs.iter().all(|(_, sync)| *sync) {
            return;
        }

        // without a list every sample so far is a sync sample
        let first = self.count;
        let list = self.sync.get_or_insert_with(|| (1..=first).collect());
        let mut number = first;
        for &(count, sync) in sync_runs {
            if sync {
                list.extend(number + 1..=number + count);
            }

            number += count;
        }
    }

    /// The samples in decode order
    pub(crate) fn samples(&self) -> Samples<'_> {
        self.samples_from(0)
    }

    /// The chunks that hold the track's samples, in order. A chunk of no
    /// samples is passed over
    pub(crate) fn chunks(&self) -> Chunks<'_> {
        Chunks {
            tables: self,
            chunk: 0,
            chunk_run: 0,
            next: 0,
            time: RunPlace::of(&self.times, 0),
            decode_time: 0,
            jump_at: 0,
            composition: RunPlace::of(&self.composition_offsets, 0),
            sync_at: 0,
            group: RunPlace::of(&self.random_access, 0),
        }
    }

    /// The samples in decode order from sample `number`, from 0. Finding
    /// it walks the tables' runs, not the samples before it
    pub(crate) fn samples_from(&self, number: u32) -> Samples<'_> {
        let mut samples = Samples {
            tables: self,
            next: number.min(self.count),
            chunk: 0,
            chunk_run: 0,
            left_in_chunk: 0,
            offset: 0,
            time: RunPlace::default(),
            decode_time: 0,
            jump_at: 0,
            composition: RunPlace::default(),
            sync_at: 0,
            group: RunPlace::default(),
        };
        if samples.next < self.count {
            samples.place(samples.next);
        }

        samples
    }

    /// The chunk that holds sample `number`, its run in `stsc`, and the
    /// samples of the chunk ahead of it
    fn chunk_of(&self, number: u32) -> Option<(usize, usize, u32)> {
        let mut first_sample = 0u64;
        for (run, chunks) in self.chunk_spans().enumerate() {
            let per_chunk = u64::from(self.chunk_runs[run].samples_per_chunk);
            let samples = (chunks.end - chunks.start).saturating_mul(per_chunk);
            let within = u64::from(number) - first_sample;
            if within < samples {
                let chunk = chunks.start + within / per_chunk;
                return Some((chunk as usize, run, (within % per_chunk) as u32));
            }

            first_sample += samples;
        }

        None
    }

    /// The chunks each run of `stsc` covers, from 0, cut at the last chunk
    fn chunk_spans(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        let chunk_count = self.chunks.len() as u64;
        let starts = self
            .chunk_runs
            .iter()
            .map(|run| u64::from(run.first_chunk) - 1);
        let ends = (self.chunk_runs.iter().skip(1))
            .map(|run| u64::from(run.first_chunk) - 1)
            .chain([chunk_count]);

        (starts.zip(ends)).map(move |(start, end)| start.min(chunk_count)..end.min(chunk_count))
    }

    /// The decode time of the sample at `place` in `stts`: the sum of the
    /// durations of the samples ahead of it. Fewer than `u32::MAX`
    /// samples are ahead, so the sum fits
    fn decode_time_at(&self, place: RunPlace) -> u64 {
        let (whole_runs, from_its_run) = self.times.split_at(place.run);
        let in_whole_runs: u64 = (whole_runs.iter())
            .map(|run| u64::from(run.count) * u64::from(run.delta))
            .sum();
        let in_its_run = (from_its_run.first()).map_or(0, |run| {
            u64::from(run.count - place.left) * u64::from(run.delta)
        });

        in_whole_runs + in_its_run
    }
}

/// A place in a table of runs: the next sample's run, and the samples of
/// that run from the next one on
#[derive(Debug, Clone, Copy, Default)]
struct RunPlace {
    run: usize,
    left: u32,
}

impl RunPlace {
    /// The place of sample `number` in `runs`. Past the runs, the run is
    /// their count and no sample is left
    fn of(runs: &[impl SampleRun], number: u32) -> RunPlace {
        let mut first = 0u64;
        for (run, counted) in runs.iter().enumerate() {
            let within = u64::from(number) - first;
            if within < u64::from(counted.count()) {
                let left = counted.count() - within as u32;
                return RunPlace { run, left };
            }

            first += u64::from(counted.count());
        }

        RunPlace {
            run: runs.len(),
            left: 0,
        }
    }

    /// The run of the next sample, with the place moved past that sample.
    /// `None` past the runs
    fn next_sample_run<'r, R: SampleRun>(&mut self, runs: &'r [R]) -> Option<&'r R> {
        let run = self.peek(runs)?;
        self.left -= 1;

        Some(run)
    }

    /// The run of the next sample. `None` past the runs
    fn peek<'r, R: SampleRun>(&mut self, runs: &'r [R]) -> Option<&'r R> {
        loop {
            let run = runs.get(self.run)?;
            if self.left > 0 {
                return Some(run);
            }

            self.run += 1;
            self.left = runs.get(self.run).map_or(0, SampleRun::count);
        }
    }

    /// Moves the place past the next `samples` samples. `each` is given each
    /// run they lie in, with how many of them lie there
    fn advance<R: SampleRun>(
        &mut self,
        runs: &[R],
        mut samples: u32,
        mut each: impl FnMut(&R, u32),
    ) {
        while samples > 0 {
            let Some(run) = self.peek(runs) else {
                return;
            };
            let taken = self.left.min(samples);
            each(run, taken);
            self.left -= taken;
            samples -= taken;
        }
    }
}

/// A track's samples in decode order
#[derive(Debug, Clone)]
pub(crate) struct Samples<'a> {
    tables: &'a SampleTables,
    /// The next sample's number, from 0
    next: u32,
    /// The next sample's chunk, from 0, and its run in `stsc`
    chunk: usize,
    chunk_run: usize,
    /// The samples of the chunk from the next one on
    left_in_chunk: u32,
    /// Where the next sample starts in the file
    offset: u64,
    /// The next sample's place in `stts`
    time: RunPlace,
    /// The durations of the samples ahead of the next one, and the jumps
    /// ahead of it
    decode_time: u64,
    /// The first jump that is not ahead of the next sample
    jump_at: usize,
    /// The next sample's place in `ctts`. Past the runs, an offset is 0
    composition: RunPlace,
    /// Where in `stss` the next sample's number is looked for
    sync_at: usize,
    /// The next sample's place in the `rap ` groups. Past the runs, a
    /// sample is in none
    group: RunPlace,
}

impl Samples<'_> {
    /// Sets each table's place to sample `number`, which the track has
    fn place(&mut self, number: u32) {
        let tables = self.tables;
        if let Some((chunk, run, ahead)) = tables.chunk_of(number) {
            self.chunk = chunk;
            self.chunk_run = run;
            self.left_in_chunk = tables.chunk_runs[run].samples_per_chunk - ahead;
            let start = tables.chunks.get(chunk).copied().unwrap_or(0);
            self.offset = start.saturating_add(tables.sizes.total(number - ahead, number));
        }

        self.time = RunPlace::of(&tables.times, number);
        self.jump_at = tables.jumps.partition_point(|jump| jump.sample < number);
        let jumped: u64 = (tables.jumps[..self.jump_at].iter())
            .map(|jump| jump.ticks)
            .sum();
        self.decode_time = tables.decode_time_at(self.time).saturating_add(jumped);
        self.composition = RunPlace::of(&tables.composition_offsets, number);
        self.group = RunPlace::of(&tables.random_access, number);
        if let Some(sync) = &tables.sync {
            self.sync_at = sync.partition_point(|&sync| sync <= number);
        }
    }
}

impl Iterator for Samples<'_> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        let tables = self.tables;
        if self.next >= tables.count {
            return None;
        }

        let number = self.next;
        // past chunks of no samples
        while self.left_in_chunk == 0 {
            self.chunk += 1;
            let next_run = tables.chunk_runs.get(self.chunk_run + 1);
            if next_run.is_some_and(|run| run.first_chunk as usize - 1 <= self.chunk) {
                self.chunk_run += 1;
            }

            self.offset = *tables.chunks.get(self.chunk)?;
            self.left_in_chunk = tables.chunk_runs.get(self.chunk_run)?.samples_per_chunk;
        }

        let jump = tables.jumps.get(self.jump_at);
        if let Some(jump) = jump.filter(|jump| jump.sample == number) {
            self.decode_time = self.decode_time.saturating_add(jump.ticks);
            self.jump_at += 1;
        }

        let duration = self.time.next_sample_run(&tables.times)?.delta;
        let composition_offset = (self.composition)
            .next_sample_run(&tables.composition_offsets)
            .map_or(0, |run| run.offset);
        let random_access = (self.group)
            .next_sample_run(&tables.random_access)
            .is_some_and(|run| run.random_access);
        let listed = tables.sync.as_ref().is_none_or(|sync| {
            // the count is a u32, so the number from 1 is one too
            let from_one = number + 1;
            while sync.get(self.sync_at).is_some_and(|&sync| sync < from_one) {
                self.sync_at += 1;
            }

            sync.get(self.sync_at) == Some(&from_one)
        });

        let size = tables.sizes.size(number);
        let sample = Sample {
            offset: self.offset,
            size,
            decode_time: self.decode_time,
            duration,
            composition_offset,
            sync: listed || random_access,
            chunk: self.chunk as u32,
        };
        self.next += 1;
        self.left_in_chunk -= 1;
        self.offset = self.offset.saturating_add(u64::from(size));
        // at most u32::MAX samples of at most u32::MAX ticks each, and
        // the jumps of a fragmented track
        self.decode_time = self.decode_time.saturating_add(duration.into());

        Some(sample)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = (self.tables.count - self.next) as usize;

        (left, Some(left))
    }
}

/// The samples of one chunk
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChunkSamples {
    /// Where its first sample starts in the file
    pub(crate) offset: u64,
    /// The number of its first sample, from 0
    pub(crate) first_sample: u32,
    pub(crate) samples: u32,
    /// The bytes `stsz` or `stz2` gives its samples
    pub(crate) size: u64,
    /// The decode time of its first sample, in the `mdhd` timescale
    pub(crate) decode_time: u64,
    /// The sum of its samples' durations, in the `mdhd` timescale
    pub(crate) duration: u64,
    /// The composition offset of its first sample
    pub(crate) composition_offset: i32,
    /// Whether its first sample is a sync sample
    pub(crate) sync: bool,
}

/// A track's chunks in order. Each step moves the tables' places by a
/// chunk's samples, so a chunk costs the runs it spans, not its samples
#[derive(Debug, Clone)]
pub(crate) struct Chunks<'a> {
    tables: &'a SampleTables,
    /// The next chunk's index, from 0, and its run in `stsc`
    chunk: usize,
    chunk_run: usize,
    /// The number of the next chunk's first sample, from 0
    next: u32,
    time: RunPlace,
    decode_time: u64,
    /// The first jump that is not ahead of the next chunk
    jump_at: usize,
    composition: RunPlace,
    /// Where in `stss` the next chunk's first sample is looked for
    sync_at: usize,
    group: RunPlace,
}

impl Iterator for Chunks<'_> {
    type Item = ChunkSamples;

    fn next(&mut self) -> Option<ChunkSamples> {
        let tables = self.tables;
        while self.next < tables.count {
            let chunk = self.chunk;
            let offset = *tables.chunks.get(chunk)?;
            let next_run = tables.chunk_runs.get(self.chunk_run + 1);
            if next_run.is_some_and(|run| run.first_chunk as usize - 1 <= chunk) {
                self.chunk_run += 1;
            }

            self.chunk += 1;
            let per_chunk = tables.chunk_runs.get(self.chunk_run)?.samples_per_chunk;
            let samples = per_chunk.min(tables.count - self.next);
            if samples == 0 {
                continue;
            }

            let first = self.next;
            let composition_offset = (self.composition)
                .peek(&tables.composition_offsets)
                .map_or(0, |run| run.offset);
            let random_access = (self.group)
                .peek(&tables.random_access)
                .is_some_and(|run| run.random_access);
            let listed = tables.sync.as_ref().is_none_or(|sync| {
                let from_one = first + 1;
                while sync.get(self.sync_at).is_some_and(|&sync| sync < from_one) {
                    self.sync_at += 1;
                }

                sync.get(self.sync_at) == Some(&from_one)
            });

            let mut duration = 0u64;
            (self.time).advance(&tables.times, samples, |run, taken| {
                duration += u64::from(run.delta) * u64::from(taken);
            });
            self.composition
                .advance(&tables.composition_offsets, samples, |_, _| {});
            self.group
                .advance(&tables.random_access, samples, |_, _| {});
            // a fragment's run is a chunk, so a jump lies at a chunk's start
            while let Some(jump) = tables.jumps.get(self.jump_at)
                && jump.sample <= first
            {
                self.decode_time = self.decode_time.saturating_add(jump.ticks);
                self.jump_at += 1;
            }

            let decode_time = self.decode_time;
            self.decode_time = self.decode_time.saturating_add(duration);
            self.next += samples;

            return Some(ChunkSamples {
                offset,
                first_sample: first,
                samples,
                size: tables.sizes.total(first, first + samples),
                decode_time,
                duration,
                composition_offset,
                sync: listed || random_access,
            });
        }

        None
    }
}

/// The sample tables in `stbl`, in a file of `file_length` bytes. A size
/// that `stsz` gives every sample counts no more samples than the file
/// holds of that size. Its count is not bounded by its box, so a forged
/// one would cost a walk of 2^32 samples
pub(super) fn parse_stbl(stbl: &Container, file_length: u64) -> Result<SampleTables, Mp4Error> {
    let path = stbl.path;
    let times = parse_stts(stbl.required(b"stts")?, &path.child(b"stts"))?;
    let composition_offsets = match stbl.first(b"ctts") {
        Some(body) => parse_ctts(body, &path.child(b"ctts"))?,
        None => Vec::new(),
    };
    let sync = match stbl.first(b"stss") {
        Some(body) => parse_stss(body, &path.child(b"stss"))?,
        None => None,
    };
    let stsc = stbl.required(b"stsc")?;
    let chunk_runs = parse_stsc(stsc, &path.child(b"stsc"))?;
    let descriptions = stsc_descriptions(stsc, &path.child(b"stsc"))?;
    let sizes = match (stbl.first(b"stsz"), stbl.first(b"stz2")) {
        (Some(body), _) => parse_stsz(body, &path.child(b"stsz"))?,
        (None, Some(body)) => parse_stz2(body, &path.child(b"stz2"))?,
        (None, None) => return Err(path.malformed("it has no stsz or stz2 box")),
    };
    let chunks = match (stbl.first(b"stco"), stbl.first(b"co64")) {
        (Some(body), _) => parse_stco(body, &path.child(b"stco"))?,
        (None, Some(body)) => parse_co64(body, &path.child(b"co64"))?,
        (None, None) => return Err(path.malformed("it has no stco or co64 box")),
    };
    let random_access = random_access_runs(stbl)?;

    let mut tables = SampleTables {
        times,
        composition_offsets,
        sync,
        random_access,
        chunk_runs,
        descriptions,
        sizes,
        chunks,
        count: 0,
        mismatch: None,
        jumps: Vec::new(),
        has_fragments: false,
        samples_end: 0,
        decode_end: 0,
        alike_bytes: 0,
    };
    let sized = match tables.sizes {
        SampleSizes::Constant { size, count } => {
            (u64::from(count)).min(file_length / u64::from(size)) as u32
        }
        _ => tables.sizes.count(),
    };
    let timed: u64 = tables.times.iter().map(|run| u64::from(run.count)).sum();
    let chunked = (tables.chunk_spans().zip(&tables.chunk_runs))
        .map(|(chunks, run)| {
            (chunks.end - chunks.start).saturating_mul(run.samples_per_chunk.into())
        })
        .fold(0u64, u64::saturating_add);
    // the least of the three, which `sized` bounds
    tables.count = timed.min(chunked).min(u64::from(sized)) as u32;
    if timed != u64::from(sized) || chunked != u64::from(sized) {
        tables.mismatch = Some(SampleCountMismatch {
            sized,
            timed,
            chunked,
        });
    }

    Ok(tables)
}

/// The bytes of the entries of a full box that holds a 32-bit count, then
/// that many entries of `width` bytes
fn table_entries<'a>(body: &'a [u8], path: &BoxPath, width: usize) -> Result<&'a [u8], Mp4Error> {
    let mut fields = Fields::new(body, path);
    fields.version_and_flags()?;
    let count = fields.u32()?;

    fields.entries(count, width)
}

fn parse_stts(body: &[u8], path: &BoxPath) -> Result<Vec<TimeRun>, Mp4Error> {
    let runs = table_entries(body, path, 8)?.as_chunks::<8>().0.iter();

    Ok(runs
        .map(|run| TimeRun {
            count: u32_at(run, 0),
            delta: u32_at(run, 4),
        })
        .collect())
}

fn parse_ctts(body: &[u8], path: &BoxPath) -> Result<Vec<CompositionOffsetRun>, Mp4Error> {
    let runs = table_entries(body, path, 8)?.as_chunks::<8>().0.iter();

    Ok(runs
        .map(|run| CompositionOffsetRun {
            count: u32_at(run, 0),
            offset: u32_at(run, 4) as i32,
        })
        .collect())
}

/// The sync sample numbers in `stss`, from 1 and in order. mkvmerge sorts
/// the table, and makes every sample a sync sample when it is empty
/// (`r_qtmp4.cpp:1430, 2869-2874`). So an empty table gives `None`
fn parse_stss(body: &[u8], path: &BoxPath) -> Result<Option<Vec<u32>>, Mp4Error> {
    let numbers = table_entries(body, path, 4)?.as_chunks::<4>().0.iter();
    let mut numbers: Vec<u32> = numbers.copied().map(u32::from_be_bytes).collect();
    numbers.sort_unstable();

    Ok((!numbers.is_empty()).then_some(numbers))
}

fn parse_stsc(body: &[u8], path: &BoxPath) -> Result<Vec<ChunkRun>, Mp4Error> {
    let runs: Vec<ChunkRun> = (table_entries(body, path, 12)?.as_chunks::<12>().0.iter())
        .map(|run| ChunkRun {
            first_chunk: u32_at(run, 0),
            samples_per_chunk: u32_at(run, 4),
        })
        .collect();

    // mkvmerge leaves the chunks ahead of the first run empty, and ffmpeg
    // gives them the first run's samples
    if let Some(first) = runs.first()
        && first.first_chunk != 1
    {
        return Err(path.malformed(format!(
            "its first run starts at chunk {}, not 1",
            first.first_chunk
        )));
    }

    if let Some(pair) = runs
        .windows(2)
        .find(|pair| pair[1].first_chunk <= pair[0].first_chunk)
    {
        return Err(path.malformed(format!(
            "a run starts at chunk {} after a run from chunk {}",
            pair[1].first_chunk, pair[0].first_chunk
        )));
    }

    Ok(runs)
}

/// The sample descriptions the runs of an `stsc` name, each once and in
/// order
fn stsc_descriptions(body: &[u8], path: &BoxPath) -> Result<Vec<u32>, Mp4Error> {
    let runs = table_entries(body, path, 12)?.as_chunks::<12>().0.iter();
    let named: BTreeSet<u32> = runs.map(|run| u32_at(run, 8)).collect();

    Ok(named.into_iter().collect())
}

fn parse_stsz(body: &[u8], path: &BoxPath) -> Result<SampleSizes, Mp4Error> {
    let mut fields = Fields::new(body, path);
    fields.version_and_flags()?;
    let size = fields.u32()?;
    let count = fields.u32()?;
    if size != 0 {
        return Ok(SampleSizes::Constant { size, count });
    }

    let sizes = fields.entries(count, 4)?;

    Ok(SampleSizes::Listed(
        (sizes.as_chunks::<4>().0.iter())
            .copied()
            .map(u32::from_be_bytes)
            .collect(),
    ))
}

fn parse_stz2(body: &[u8], path: &BoxPath) -> Result<SampleSizes, Mp4Error> {
    let mut fields = Fields::new(body, path);
    fields.version_and_flags()?;
    fields.skip(3)?;
    let bits = fields.u8()?;
    let count = fields.u32()?;
    if !matches!(bits, 4 | 8 | 16) {
        return Err(path.malformed(format!("its sizes take {bits} bits, not 4, 8 or 16")));
    }

    let length = (u64::from(count) * u64::from(bits)).div_ceil(8);
    let room = fields.rest();
    if length > room.len() as u64 {
        return Err(path.malformed(format!(
            "{count} sizes of {bits} bits do not fit in its last {} bytes",
            room.len()
        )));
    }

    Ok(SampleSizes::Packed {
        bits,
        count,
        bytes: room[..length as usize].to_vec(),
    })
}

fn parse_stco(body: &[u8], path: &BoxPath) -> Result<Vec<u64>, Mp4Error> {
    let offsets = table_entries(body, path, 4)?.as_chunks::<4>().0.iter();

    Ok(offsets
        .map(|offset| u64::from(u32::from_be_bytes(*offset)))
        .collect())
}

fn parse_co64(body: &[u8], path: &BoxPath) -> Result<Vec<u64>, Mp4Error> {
    let offsets = table_entries(body, path, 8)?.as_chunks::<8>().0.iter();

    Ok(offsets.copied().map(u64::from_be_bytes).collect())
}

/// The runs of samples in a `rap ` sample group or in none, from each
/// `sbgp` of that type in file order. A sample is in a group when its
/// description is one of the `rap ` descriptions of the `sgpd`s, as
/// mkvmerge reads them (`r_qtmp4.cpp:2884-2906`)
fn random_access_runs(stbl: &Container) -> Result<Vec<GroupRun>, Mp4Error> {
    let sgpd = stbl.path.child(b"sgpd");
    let mut descriptions = 0u64;
    for body in stbl.all(b"sgpd") {
        let mut fields = Fields::new(body, &sgpd);
        let (version, _) = fields.version_and_flags()?;
        if &fields.fourcc()?.0 != b"rap " {
            continue;
        }

        let default_length = if version >= 1 { fields.u32()? } else { 1 };
        if version >= 2 {
            // the description of samples no `sbgp` maps
            fields.skip(4)?;
        }

        let count = fields.u32()?;
        // a description of no default length starts with its own 4-byte length
        let least = if default_length == 0 {
            4
        } else {
            default_length
        };
        let room = fields.rest().len() as u64;
        if u64::from(count) * u64::from(least) > room {
            return Err(sgpd.malformed(format!(
                "{count} descriptions of {least} bytes or more do not fit in its last {room} bytes"
            )));
        }

        descriptions += u64::from(count);
    }

    let sbgp = stbl.path.child(b"sbgp");
    let mut runs = Vec::new();
    for body in stbl.all(b"sbgp") {
        let mut fields = Fields::new(body, &sbgp);
        let (version, _) = fields.version_and_flags()?;
        if &fields.fourcc()?.0 != b"rap " {
            continue;
        }

        if version == 1 {
            // the grouping type's parameter
            fields.skip(4)?;
        }

        let count = fields.u32()?;
        let entries = fields.entries(count, 8)?;
        runs.extend(entries.as_chunks::<8>().0.iter().map(|run| {
            let description = u64::from(u32_at(run, 4));
            GroupRun {
                count: u32_at(run, 0),
                random_access: (1..=descriptions).contains(&description),
            }
        }));
    }

    Ok(runs)
}
