use std::iter::{Skip, Take};
use std::ops::Range;
use std::time::Duration;

use super::edits::{EditList, MediaEdit};
use super::movie::{Refusal, Track};
use super::sample_tables::{Chunks, Sample, SampleTables, Samples};

pub(super) const NANOS_PER_SECOND: u32 = 1_000_000_000;

pub(super) const MICROS_PER_SECOND: u32 = 1_000_000;

/// How a track's samples become blocks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Packing {
    /// A block a sample
    Samples,
    /// A block a chunk, each sample of `sample_bytes` bytes. mkvmerge packs
    /// PCM this way when `stsz` gives every sample one size
    /// (`r_qtmp4.cpp:2823-2854`)
    Chunks { sample_bytes: u32 },
    /// A block a chunk, of the bytes the tables give its samples: PCM
    /// whose samples are not all of one size. ffmpeg writes a fragmented
    /// QuickTime file so, a sample a frame in the `moov` and a sample a
    /// packet in the fragments, where a fragment's run is a chunk. A cut
    /// of a chunk falls between two frames of `frame_bytes`
    SizedChunks { frame_bytes: u32 },
}

/// `ticks` of `timescale` in whole nanoseconds, rounded toward 0 as
/// mkvmerge turns every time of an MP4 (`r_qtmp4.cpp:2441-2453`). It
/// saturates
pub(crate) fn truncated_nanos(ticks: i128, timescale: u32) -> i64 {
    let nanos = ticks.saturating_mul(NANOS_PER_SECOND.into()) / i128::from(timescale.max(1));

    nanos.clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

/// The tick of `timescale` nearest to `micros`, a time in whole
/// microseconds, in nanoseconds. A half tick rounds away from 0, as
/// ffmpeg's `av_rescale_q` rounds. The tick's nanoseconds are rounded
/// toward 0, as `truncated_nanos` turns a tick
pub(crate) fn nanos_of_nearest_tick(micros: i64, timescale: u32) -> i64 {
    let ticks = rescaled_to_nearest(micros.unsigned_abs(), timescale, MICROS_PER_SECOND);
    let ticks = if micros < 0 { -ticks } else { ticks };

    truncated_nanos(ticks, timescale)
}

/// `nanos`, a time on the reader's clock of a track of `timescale`, in
/// milliseconds as ffmpeg rounds the whole ticks of the time. ffmpeg counts
/// a track's times in ticks, and rounds a tick to the nearest millisecond,
/// a half up (`av_rescale_q`).
///
/// The reader truncates a sample's decode time, its composition offset and
/// its edit's media time to the nanosecond each. So its time can lie a
/// nanosecond or two off the tick, and a time half a millisecond in would
/// round down. The time is taken to its nearest tick first
pub(crate) fn millis_of_nearest_tick(nanos: u64, timescale: u32) -> u64 {
    let timescale = timescale.max(1);
    let ticks = rescaled_to_nearest(nanos, timescale, NANOS_PER_SECOND);
    let ticks = u64::try_from(ticks).unwrap_or(u64::MAX);

    u64::try_from(rescaled_to_nearest(ticks, 1000, timescale)).unwrap_or(u64::MAX)
}

/// One block of a track before its edit, in the `mdhd` timescale
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TickedBlock {
    offset: u64,
    size: u64,
    decode_time: u64,
    composition_offset: i32,
    duration: u64,
    sync: bool,
}

impl TickedBlock {
    /// The presentation time in nanoseconds. The decode time and the
    /// composition offset are each turned to nanoseconds, then summed, as
    /// mkvmerge times a sample (`r_qtmp4.cpp:2487-2491`)
    fn presented(&self, timescale: u32) -> i64 {
        let decoded = truncated_nanos(self.decode_time.into(), timescale);
        let offset = truncated_nanos(self.composition_offset.into(), timescale);

        decoded.saturating_add(offset)
    }

    /// The duration in whole nanoseconds, rounded toward 0
    fn lasting(&self, timescale: u32) -> u64 {
        truncated_nanos(self.duration.into(), timescale).max(0) as u64
    }
}

/// A track's blocks in decode order, before its edit
#[derive(Debug, Clone)]
enum TickedBlocks<'a> {
    Samples(Samples<'a>),
    Chunks {
        chunks: Skip<Chunks<'a>>,
        /// `None` takes a chunk's bytes from its samples' sizes
        sample_bytes: Option<u32>,
    },
}

impl<'a> TickedBlocks<'a> {
    /// The blocks of `tables` packed by `packing`, from block `number`, from
    /// 0. A chunk is reached by passing over those ahead of it
    fn from(tables: &'a SampleTables, packing: Packing, number: u32) -> TickedBlocks<'a> {
        match packing {
            Packing::Samples => TickedBlocks::Samples(tables.samples_from(number)),
            Packing::Chunks { sample_bytes } => TickedBlocks::Chunks {
                chunks: tables.chunks().skip(number as usize),
                sample_bytes: Some(sample_bytes),
            },
            Packing::SizedChunks { .. } => TickedBlocks::Chunks {
                chunks: tables.chunks().skip(number as usize),
                sample_bytes: None,
            },
        }
    }
}

impl Iterator for TickedBlocks<'_> {
    type Item = TickedBlock;

    fn next(&mut self) -> Option<TickedBlock> {
        match self {
            TickedBlocks::Samples(samples) => samples.next().map(|sample| TickedBlock {
                offset: sample.offset,
                size: sample.size.into(),
                decode_time: sample.decode_time,
                composition_offset: sample.composition_offset,
                duration: sample.duration.into(),
                sync: sample.sync,
            }),
            TickedBlocks::Chunks {
                chunks,
                sample_bytes,
            } => chunks.next().map(|chunk| TickedBlock {
                offset: chunk.offset,
                size: match sample_bytes {
                    Some(bytes) => u64::from(chunk.samples) * u64::from(*bytes),
                    None => chunk.size,
                },
                decode_time: chunk.decode_time,
                composition_offset: chunk.composition_offset,
                duration: chunk.duration,
                sync: chunk.sync,
            }),
        }
    }
}

/// The one clock of an MP4 track. Its blocks are timed by mkvmerge's rule
/// for the track's edit (`r_qtmp4.cpp:2685-2788`):
///
/// - without an edit list the times stay;
/// - one media edit moves every time back by its media time. Nothing is
///   trimmed, and its duration is not read;
/// - after an empty edit, the media edit keeps the blocks from the sync
///   sample before its media time up to its end. The empty edit's duration
///   delays them. A block ahead of the media time lands before the empty
///   edit ends, which can be before 0.
///
/// An edit that keeps no block leaves every block at its own time, as
/// mkvmerge does. The duration mkvmerge gives the last block, and a block
/// whose duration is 0, is an average of the others. Here each block lasts
/// its own `stts` deltas.
///
/// A sample of no bytes makes no block. Its time still counts in the edit,
/// in the track's start and end, and in the move. Its number counts in
/// `stss`. mkvmerge keeps such a sample in its index
/// (`r_qtmp4.cpp:2551-2559`, `2857-2867`)
#[derive(Debug, Clone)]
pub(crate) struct TrackClock<'a> {
    tables: &'a SampleTables,
    edits: EditList,
    /// The `mdhd` timescale and the `mvhd` one
    timescale: u32,
    movie_timescale: u32,
    packing: Packing,
    /// The samples or chunks the edit keeps, by their number from 0 in
    /// decode order. Those of no bytes among them make no block
    kept: Range<u32>,
    /// The blocks the edit keeps
    block_count: u32,
    /// What the edit adds to each kept block's presentation time, in
    /// nanoseconds
    shift: i64,
    /// The earliest presentation time of the kept blocks after the edit, in
    /// nanoseconds. `None` without kept blocks
    start: Option<i64>,
    /// The latest end of the kept blocks after the edit, in nanoseconds: a
    /// block's presentation time plus its duration. `None` without kept
    /// blocks
    end: Option<i64>,
    /// The bytes of the kept blocks
    bytes: u64,
}

impl<'a> TrackClock<'a> {
    /// The clock of `track` in a movie of `movie_timescale`, its samples
    /// packed by `packing`. Fails with the track's refusal
    pub(crate) fn of(
        track: &'a Track,
        movie_timescale: u32,
        packing: Packing,
    ) -> Result<TrackClock<'a>, Refusal> {
        if let Some(refusal) = track.refusal {
            return Err(refusal);
        }

        let tables = &track.tables;
        let timescale = track.media.timescale;
        let block_count = match packing {
            Packing::Samples => tables.count(),
            Packing::Chunks { .. } | Packing::SizedChunks { .. } => tables.chunks().count() as u32,
        };
        let whole = || (0..block_count, 0);
        let (kept, shift) = match track.edits {
            EditList::Absent => whole(),
            EditList::Media(edit) => {
                let edited = kept_by_edit(tables, packing, timescale, 0, None);
                let shift = -truncated_nanos(edit.media_time.into(), timescale);
                (edited, shift)
            }
            EditList::Delayed { empty, media } => {
                let MediaEdit {
                    segment_duration,
                    media_time,
                } = media;
                let starts = truncated_nanos(media_time.into(), timescale);
                let lasts = truncated_nanos(segment_duration.into(), movie_timescale);
                let ends = (lasts != 0).then(|| starts.saturating_add(lasts));
                let edited = kept_by_edit(tables, packing, timescale, starts, ends);
                let delay = truncated_nanos(empty.into(), movie_timescale);
                (edited, delay.saturating_sub(starts))
            }
            EditList::Unsupported(refusal) => return Err(Refusal::Edits(refusal)),
        };
        let (kept, shift) = if kept.is_empty() {
            whole()
        } else {
            (kept, shift)
        };

        let mut clock = TrackClock {
            tables,
            edits: track.edits,
            timescale,
            movie_timescale,
            packing,
            kept,
            block_count: 0,
            shift,
            start: None,
            end: None,
            bytes: 0,
        };
        for block in clock.ticked_blocks() {
            let time = block.presented(timescale).saturating_add(shift);
            let ends_at = time.saturating_add_unsigned(block.lasting(timescale));
            clock.start = Some(clock.start.map_or(time, |start| start.min(time)));
            clock.end = Some(clock.end.map_or(ends_at, |end| end.max(ends_at)));
            clock.bytes = clock.bytes.saturating_add(block.size);
            clock.block_count += u32::from(block.size > 0);
        }

        Ok(clock)
    }

    /// The earliest time of the track's kept blocks after its edit, in
    /// nanoseconds. `None` when it keeps no block
    pub(crate) fn start(&self) -> Option<i64> {
        self.start
    }

    /// The latest end of the track's kept blocks after its edit, in
    /// nanoseconds: a block's time plus its duration. `None` when it keeps
    /// no block
    pub(crate) fn end(&self) -> Option<i64> {
        self.end
    }

    /// How many blocks the edit keeps
    pub(crate) fn block_count(&self) -> u32 {
        self.block_count
    }

    /// The bytes of the blocks the edit keeps
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The blocks the edit keeps, in decode order, with `moved` added to
    /// each time
    pub(crate) fn blocks(&self, moved: Move) -> TimedBlocks<'a> {
        TimedBlocks {
            blocks: self.ticked_blocks(),
            timescale: self.timescale,
            shift: self.shift.saturating_add(moved.nanos),
            cut: None,
            rest: None,
        }
    }

    /// `blocks`, with each chunk of a track packed by chunks cut into
    /// blocks that last `piece`. The last block of a chunk takes what is
    /// left of it, which is less than two pieces. A chunk shorter than two
    /// pieces is one block. So is each block of a track packed by samples
    pub(crate) fn blocks_cut_to(&self, moved: Move, piece: Duration) -> TimedBlocks<'a> {
        let cut = match self.packing {
            Packing::Samples => None,
            Packing::Chunks { sample_bytes }
            | Packing::SizedChunks {
                frame_bytes: sample_bytes,
            } => {
                let ticks =
                    piece.as_nanos() * u128::from(self.timescale) / u128::from(NANOS_PER_SECOND);
                let piece_ticks = u64::try_from(ticks).unwrap_or(u64::MAX).max(1);

                Some(ChunkCut {
                    sample_bytes,
                    piece_ticks,
                })
            }
        };

        TimedBlocks {
            cut,
            ..self.blocks(moved)
        }
    }

    fn ticked_blocks(&self) -> Take<TickedBlocks<'a>> {
        let from = TickedBlocks::from(self.tables, self.packing, self.kept.start);

        from.take(self.kept.len())
    }

    /// The middle of the first kept block's display before the edit, in
    /// nanoseconds: its presentation time in the media plus half its
    /// duration. `None` when the edit keeps the track from its first block
    pub(crate) fn first_block_middle_in_media(&self) -> Option<i64> {
        if self.kept.start == 0 {
            return None;
        }

        let block = self.ticked_blocks().next()?;
        let presented = block.presented(self.timescale);

        Some(presented.saturating_add_unsigned(block.lasting(self.timescale) / 2))
    }

    /// Why ffmpeg's encode of the track would not keep the times this
    /// clock gives it. `None` when it keeps them. The carry pairs encoded
    /// frames with source frames by these times.
    ///
    /// A track without an edit list keeps them. So does a track of one
    /// media edit whose media time is the earliest presentation time of
    /// the media and whose end lies past every frame's start. ffmpeg then
    /// keeps every frame and starts the first at the edit's start. ffmpeg
    /// drops a frame outside the edit (`mov.c:4429-4466`). ffmpeg rounds
    /// the edit's duration to the nearest tick of the media (`mov.c:3948`)
    pub(crate) fn carry_edit_refusal(&self) -> Option<CarryEditRefusal> {
        let edit = match self.edits {
            EditList::Media(edit) => edit,
            EditList::Delayed { .. } => return Some(CarryEditRefusal::EmptyEdit),
            EditList::Absent | EditList::Unsupported(_) => return None,
        };

        let presented =
            |sample: Sample| i128::from(sample.decode_time) + i128::from(sample.composition_offset);
        let (mut earliest, mut latest) = (i128::MAX, i128::MIN);
        for sample in self.tables.samples() {
            earliest = earliest.min(presented(sample));
            latest = latest.max(presented(sample));
        }

        let media_time = i128::from(edit.media_time);
        if earliest != i128::MAX && earliest != media_time {
            return Some(CarryEditRefusal::MovedStart);
        }

        let lasts =
            rescaled_to_nearest(edit.segment_duration, self.timescale, self.movie_timescale);
        if latest >= media_time.saturating_add(lasts) {
            return Some(CarryEditRefusal::TrimmedEnd);
        }

        None
    }
}

/// `ticks` of `from` in ticks of `to`, rounded to the nearest, as ffmpeg's
/// `av_rescale` rounds
pub(super) fn rescaled_to_nearest(ticks: u64, to: u32, from: u32) -> i128 {
    let from = i128::from(from.max(1));

    (i128::from(ticks) * i128::from(to) + from / 2) / from
}

/// The blocks a media edit of `tables` keeps, by mkvmerge's rule: from the
/// sync block at or before the first block that ends past `starts`, up to
/// the first block from there presented at `ends` or later. The times are
/// the blocks' own, in nanoseconds. Without `ends` the edit runs to the
/// last block. Empty when no block ends past `starts`
fn kept_by_edit(
    tables: &SampleTables,
    packing: Packing,
    timescale: u32,
    starts: i64,
    ends: Option<i64>,
) -> Range<u32> {
    let mut last_sync = None;
    let mut first = None;
    for (number, block) in (0..).zip(TickedBlocks::from(tables, packing, 0)) {
        if block.sync {
            last_sync = Some(number);
        }

        // a block of a duration ends a nanosecond before the next starts
        let lasting = block.lasting(timescale) as i64;
        let ends_at = block.presented(timescale).saturating_add(lasting);
        let last_nanosecond = ends_at - i64::from(lasting > 0);
        if last_nanosecond >= starts {
            first = Some(last_sync.unwrap_or(0));
            break;
        }
    }

    let Some(first) = first else {
        return 0..0;
    };
    let mut end = first;
    for block in TickedBlocks::from(tables, packing, first) {
        if ends.is_some_and(|ends| block.presented(timescale) >= ends) {
            break;
        }

        end += 1;
    }

    first..end
}

/// Why ffmpeg's encode of a video track would not keep the times the
/// reader gives it
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CarryEditRefusal {
    #[error("the track's edit list starts it after an empty edit")]
    EmptyEdit,
    #[error("the track's edit list does not start the media at its first frame")]
    MovedStart,
    #[error("the track's edit list ends before the media's last frame")]
    TrimmedEnd,
}

/// The move that brings the earliest kept time of a set of tracks to 0, as
/// mkvmerge moves the tracks it reads of one file (`r_qtmp4.cpp:363-406`)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Move {
    /// Added to every time, in nanoseconds
    pub(crate) nanos: i64,
}

impl Move {
    /// The move of `clocks`. A clock that keeps no block takes no part. 0
    /// without one that keeps a block
    #[cfg(test)]
    pub(crate) fn of<'c, 'a: 'c>(clocks: impl IntoIterator<Item = &'c TrackClock<'a>>) -> Move {
        Move::of_starts(clocks.into_iter().filter_map(TrackClock::start))
    }

    /// The move of tracks whose kept blocks start at `starts`, each the
    /// track's start after its edit in nanoseconds. 0 without a start
    pub(crate) fn of_starts(starts: impl IntoIterator<Item = i64>) -> Move {
        let earliest = starts.into_iter().min();

        Move {
            nanos: earliest.map_or(0, |earliest| earliest.saturating_neg()),
        }
    }
}

/// `moved_nanos`, the move of the tracks of a file, made longer where it
/// leaves a track that starts at `start_nanos` before 0. The longer move
/// starts the track at 0. `moved_nanos` as it is without a start
pub(crate) fn lengthened_to_start_at_0(moved_nanos: i64, start_nanos: Option<i64>) -> i64 {
    start_nanos.map_or(moved_nanos, |start| moved_nanos.max(start.saturating_neg()))
}

/// One block of a track on its clock
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimedBlock {
    /// Where its bytes start in the file
    pub(crate) offset: u64,
    pub(crate) size: u64,
    /// The presentation time after the edit and the move, in nanoseconds.
    /// 0 or later on a track among those the move was taken of
    pub(crate) time: i64,
    /// In nanoseconds
    pub(crate) duration: u64,
    pub(crate) keyframe: bool,
}

/// How the chunks of a track packed by chunks are cut into blocks
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChunkCut {
    sample_bytes: u32,
    /// The ticks of the track's timescale that a cut block lasts
    piece_ticks: u64,
}

impl ChunkCut {
    /// The first block of `chunk`, and what is left of the chunk behind
    /// it. A chunk shorter than two pieces is one block. A block is cut
    /// between two samples
    fn first_of(self, chunk: TickedBlock) -> (TickedBlock, Option<TickedBlock>) {
        let sample_bytes = u64::from(self.sample_bytes.max(1));
        let samples = chunk.size / sample_bytes;
        // the samples of a piece, at the ticks a sample of the chunk lasts
        let piece = match chunk.duration {
            0 => 0,
            ticks => u128::from(self.piece_ticks) * u128::from(samples) / u128::from(ticks),
        };
        let piece = u64::try_from(piece).unwrap_or(u64::MAX);
        if piece == 0 || samples < piece.saturating_mul(2) {
            return (chunk, None);
        }

        let size = piece * sample_bytes;
        let duration = u128::from(chunk.duration) * u128::from(piece) / u128::from(samples);
        // a part of the chunk's own duration
        let duration = duration as u64;
        let first = TickedBlock {
            size,
            duration,
            ..chunk
        };
        let rest = TickedBlock {
            offset: chunk.offset + size,
            size: chunk.size - size,
            decode_time: chunk.decode_time.saturating_add(duration),
            duration: chunk.duration - duration,
            ..chunk
        };

        (first, Some(rest))
    }
}

/// The blocks a track's edit keeps, in decode order, on its clock
#[derive(Debug, Clone)]
pub(crate) struct TimedBlocks<'a> {
    blocks: Take<TickedBlocks<'a>>,
    timescale: u32,
    /// The edit's shift and the move, in nanoseconds
    shift: i64,
    /// How each chunk is cut into blocks. `None` leaves each whole
    cut: Option<ChunkCut>,
    /// What is left of the chunk being cut
    rest: Option<TickedBlock>,
}

impl Iterator for TimedBlocks<'_> {
    type Item = TimedBlock;

    fn next(&mut self) -> Option<TimedBlock> {
        let block = match self.rest.take() {
            Some(rest) => rest,
            None => self.blocks.find(|block| block.size > 0)?,
        };
        let block = match self.cut {
            None => block,
            Some(cut) => {
                let (first, rest) = cut.first_of(block);
                self.rest = rest;
                first
            }
        };

        Some(TimedBlock {
            offset: block.offset,
            size: block.size,
            time: block.presented(self.timescale).saturating_add(self.shift),
            duration: block.lasting(self.timescale),
            keyframe: block.sync,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        // a cut makes more blocks than the track has chunks
        let most = self.blocks.size_hint().1.filter(|_| self.cut.is_none());

        (0, most)
    }
}
