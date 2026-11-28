use std::collections::VecDeque;
use std::io::{self, Read};

use super::block::{block_data, block_head, write_block, write_frame};
use super::ebml::{
    Header, child, children, read_int, read_uint, rebuild, uint_child, write_int, write_uint,
};
use super::id;
use super::read::{DEFAULT_TIMESTAMP_SCALE, cut_short, read_data, timestamp_scale, unknown_size};
use super::{Error, Frame};

/// What the reader of an encoded stream finds, in the stream's order
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Encoded {
    /// One entry of the stream's Tracks
    Entry {
        /// The track's number in the stream
        number: u64,
        /// The data of its TrackEntry
        data: Vec<u8>,
    },
    Block(EncodedBlock),
}

/// One block of an encoded stream
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedBlock {
    /// Its track's number in the stream
    pub track: u64,
    /// Its time in the stream's ticks. It is its cluster's Timestamp plus
    /// the block's timecode
    pub ticks: u64,
    /// The stream's TimestampScale, the nanoseconds one tick lasts
    pub timestamp_scale: u64,
    /// Its time in the output's ticks, when a carry has given it one. A
    /// carried block takes the time of its source frame. `ticks` holds
    /// that time rounded to the stream's ticks
    pub exact_time: Option<u64>,
    /// Its SimpleBlock or BlockGroup, as the stream has it
    pub element: Vec<u8>,
}

impl EncodedBlock {
    pub fn frame(&self) -> Result<Frame<'_>, Error> {
        let data = block_data(&child(&self.element, 0)?)?;

        Ok(&data[block_head(data)?.length..])
    }

    /// The block with `frame` in place of its own frame, at `exact_time`
    /// ticks of the output. `None` keeps the block's own time
    pub fn with_frame(&self, frame: Frame, exact_time: Option<u64>) -> Result<EncodedBlock, Error> {
        let mut element = Vec::with_capacity(frame.len() + 16);
        write_block(
            &mut element,
            &child(&self.element, 0)?,
            self.track,
            Some(frame),
            None,
        )?;

        Ok(EncodedBlock {
            track: self.track,
            ticks: self.ticks,
            timestamp_scale: self.timestamp_scale,
            exact_time,
            element,
        })
    }
}

/// A Matroska stream read once from its start to its end, as an encode
/// writes one to a pipe. Its Info, its Tracks and its clusters are read,
/// and its other elements are passed over
pub struct EncodedStream<R> {
    input: R,
    /// Info's
    timestamp_scale: u64,
    /// What the element read last holds and `next` has not given yet
    queued: VecDeque<Encoded>,
}

impl<R: Read> EncodedStream<R> {
    /// Reads the EBML header and the Segment's header
    pub fn open(mut input: R) -> Result<EncodedStream<R>, Error> {
        let header = Header::read(&mut input)?
            .filter(|h| h.id == id::EBML)
            .ok_or_else(|| Error::Format("the encoded stream is not an EBML file".to_owned()))?;
        read_data(&mut input, header)?;
        Header::read(&mut input)?
            .filter(|h| h.id == id::SEGMENT)
            .ok_or_else(|| {
                Error::Format("no Segment follows the encoded stream's EBML header".to_owned())
            })?;

        Ok(EncodedStream {
            input,
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
            queued: VecDeque::new(),
        })
    }

    /// The next entry or block. `None` at the end of the stream. A stream
    /// that ends inside an element fails
    #[expect(
        clippy::should_implement_trait,
        reason = "a failed read ends the stream, which an Iterator of Results would not say"
    )]
    pub fn next(&mut self) -> Result<Option<Encoded>, Error> {
        loop {
            if let Some(queued) = self.queued.pop_front() {
                return Ok(Some(queued));
            }
            let Some(header) = Header::read(&mut self.input)? else {
                return Ok(None);
            };

            match header.id {
                id::INFO => {
                    let data = read_data(&mut self.input, header)?;
                    self.timestamp_scale = timestamp_scale(&data)?;
                }
                id::TRACKS => {
                    let data = read_data(&mut self.input, header)?;
                    self.queue_entries(&data)?;
                }
                id::CLUSTER => {
                    let data = read_data(&mut self.input, header)?;
                    self.queue_blocks(&data)?;
                }
                _ => self.skip(header)?,
            }
        }
    }

    /// Queues the entries of Tracks' `data`
    fn queue_entries(&mut self, data: &[u8]) -> Result<(), Error> {
        for entry in children(data)? {
            if entry.header.id != id::TRACK_ENTRY {
                continue;
            }
            let number =
                uint_child(&children(entry.data)?, id::TRACK_NUMBER)?.ok_or_else(|| {
                    Error::Format("an entry of the encoded stream has no TrackNumber".to_owned())
                })?;
            self.queued.push_back(Encoded::Entry {
                number,
                data: entry.data.to_vec(),
            });
        }

        Ok(())
    }

    /// Queues the blocks of a cluster's `data`
    fn queue_blocks(&mut self, data: &[u8]) -> Result<(), Error> {
        let fields = children(data)?;
        let timestamp = uint_child(&fields, id::TIMESTAMP)?.ok_or_else(|| {
            Error::Format("a cluster of the encoded stream has no Timestamp".to_owned())
        })?;
        for field in fields {
            if !matches!(field.header.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP) {
                continue;
            }
            let head = block_head(block_data(&field)?)?;
            self.queued.push_back(Encoded::Block(EncodedBlock {
                track: head.track,
                ticks: timestamp.saturating_add_signed(head.timecode.into()),
                timestamp_scale: self.timestamp_scale,
                exact_time: None,
                element: field.bytes.to_vec(),
            }));
        }

        Ok(())
    }

    /// Reads past the element of `header`
    fn skip(&mut self, header: Header) -> Result<(), Error> {
        let size = header.size.ok_or_else(|| unknown_size(header.id))?;
        let skipped = io::copy(&mut (&mut self.input).take(size), &mut io::sink())?;
        if skipped < size {
            return Err(cut_short(header.id));
        }

        Ok(())
    }
}

/// How many later blocks of its track a video block waits for before it
/// is placed. A decoder reorders 16 pictures at most
const REORDERED_BLOCKS: usize = 16;

/// The blocks of one video track that wait for their place, in the order
/// the encode returned them.
///
/// An encode returns blocks in decode order. A block's time may be later
/// than the times of the blocks that follow it. Placed by its own time, it
/// could land in a cluster that starts after those blocks. So a block is
/// placed by its placement time. That is the earliest time among the
/// block and the 16 blocks that follow it. A placement time is never
/// earlier than the one before it
#[derive(Debug)]
pub(super) struct PlacementQueue<B> {
    /// Each waiting block with its time
    waiting: VecDeque<(u64, B)>,
    /// The placement time of the block placed last
    latest_placement: u64,
}

/// A spliced block with its placement time
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Placed<B> {
    /// Its placement time, in the output's ticks
    pub(super) placement: u64,
    /// The block's own time
    pub(super) time: u64,
    pub(super) block: B,
}

impl<B> Default for PlacementQueue<B> {
    fn default() -> PlacementQueue<B> {
        PlacementQueue {
            waiting: VecDeque::new(),
            latest_placement: 0,
        }
    }
}

impl<B> PlacementQueue<B> {
    /// Adds `block`, which the encode returned with `time`. Gives the
    /// first waiting block once 16 blocks have followed it
    pub(super) fn push(&mut self, time: u64, block: B) -> Option<Placed<B>> {
        self.waiting.push_back((time, block));
        if self.waiting.len() <= REORDERED_BLOCKS {
            return None;
        }

        self.pop()
    }

    /// The first waiting block, whether 16 blocks have followed it or
    /// not. `None` when no block waits
    pub(super) fn pop(&mut self) -> Option<Placed<B>> {
        // the queue holds the first block and at most 16 after it
        let earliest = self.waiting.iter().map(|(time, _)| *time).min()?;
        let (time, block) = self.waiting.pop_front()?;
        self.latest_placement = self.latest_placement.max(earliest);

        Some(Placed {
            placement: self.latest_placement,
            time,
            block,
        })
    }

    /// Keeps every later placement time at or after `time`
    pub(super) fn place_no_earlier_than(&mut self, time: u64) {
        self.latest_placement = self.latest_placement.max(time);
    }
}

/// A block of an encoded stream as the output has it, placed in a cluster
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SplicedBlock {
    /// Its placement time, in the output's ticks. When the cluster is
    /// written, the block goes before the first input block that starts
    /// after this time. An audio block's placement time is its own time
    pub(super) placement: u64,
    /// Its time in the output's ticks
    pub(super) time: u64,
    /// Its track's number in the output
    pub(super) track: u64,
    /// Whether it is a keyframe of a video track. Each one gets a cue
    /// point
    pub(super) is_video_keyframe: bool,
    /// Its SimpleBlock or BlockGroup
    pub(super) element: Vec<u8>,
}

/// Where a spliced block goes among the clusters the copy holds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SplicedInto {
    /// The held cluster at place `at`, `timecode` ticks after its Timestamp
    Held { at: usize, timecode: i16 },
    /// A new cluster for the block, inserted at place `at`. `timecode` is
    /// the block's time after the new cluster's `timestamp`
    NewCluster {
        at: usize,
        timestamp: u64,
        timecode: i16,
    },
}

/// The cluster that takes a spliced block at `time`. `clusters` gives the
/// place and the Timestamp of each held cluster, in file order.
///
/// A block stores its time in 16 bits, as ticks after its cluster's
/// Timestamp. The block goes into the latest cluster that starts at or
/// before `time`, when those bits reach that far. Otherwise it goes into
/// the next cluster, with a negative time. When neither is in reach, the
/// block gets a cluster of its own between the two. The clusters of an
/// audio file are often further apart than a block's 16 bits can count in
/// the file's short ticks
pub(super) fn cluster_in_reach(
    clusters: impl IntoIterator<Item = (usize, u64)>,
    time: u64,
) -> SplicedInto {
    let (mut before, mut after) = (None, None);
    for (at, timestamp) in clusters {
        if timestamp <= time {
            before = Some((at, timestamp));
        } else if after.is_none() {
            after = Some((at, timestamp));
        }
    }

    if let Some((at, timestamp)) = before
        && let Ok(timecode) = i16::try_from(time - timestamp)
    {
        return SplicedInto::Held { at, timecode };
    }
    if let Some((at, timestamp)) = after
        && let Ok(timecode) = i16::try_from(-i128::from(timestamp - time))
    {
        return SplicedInto::Held { at, timecode };
    }

    let at = before.map_or(0, |(at, _)| at + 1);

    SplicedInto::NewCluster {
        at,
        timestamp: time,
        timecode: 0,
    }
}

/// The cluster that takes a video block at `time` whose placement time is
/// `placement`. `clusters` gives the place and the Timestamp of each held
/// cluster, in file order.
///
/// The block goes into the latest cluster, in file order, that starts at
/// or before `placement`. A block stores its time in 16 bits, as ticks
/// after its cluster's Timestamp. When `time` is out of their reach from
/// that cluster, the block gets a new cluster right after it, at
/// `placement`. When the ticks are so short that 16 bits do not reach
/// from `placement` to `time`, the new cluster is at `time`.
///
/// Unlike an audio block, a video block never goes into a later cluster.
/// A later cluster may already hold later blocks of its track
pub(super) fn cluster_at_or_before(
    clusters: impl IntoIterator<Item = (usize, u64)>,
    placement: u64,
    time: u64,
) -> SplicedInto {
    let before = clusters
        .into_iter()
        .filter(|(_, timestamp)| *timestamp <= placement)
        .last();
    let timecode_after = |timestamp: u64| {
        let ticks = i128::from(time) - i128::from(timestamp);
        i16::try_from(ticks).ok()
    };

    if let Some((at, timestamp)) = before
        && let Some(timecode) = timecode_after(timestamp)
    {
        return SplicedInto::Held { at, timecode };
    }

    let at = before.map_or(0, |(at, _)| at + 1);
    let (timestamp, timecode) = match timecode_after(placement) {
        Some(timecode) => (placement, timecode),
        None => (time, 0),
    };

    SplicedInto::NewCluster {
        at,
        timestamp,
        timecode,
    }
}

/// `ticks` of `from_scale` nanoseconds each, counted in ticks of
/// `to_scale` nanoseconds, to the nearest tick
pub(super) fn retimed(ticks: u64, from_scale: u64, to_scale: u64) -> u64 {
    let nanoseconds = u128::from(ticks) * u128::from(from_scale);
    let to_scale = u128::from(to_scale.max(1));

    u64::try_from((nanoseconds + to_scale / 2) / to_scale).unwrap_or(u64::MAX)
}

/// `block` as a block of output track `track`, `timecode` ticks after its
/// cluster's Timestamp. The output's ticks last `timestamp_scale`
/// nanoseconds. A BlockDuration and a ReferenceBlock count ticks, so they
/// are counted anew. A DiscardPadding counts nanoseconds, so it stays
pub(super) fn write_spliced(
    out: &mut Vec<u8>,
    block: &EncodedBlock,
    track: u64,
    timecode: i16,
    timestamp_scale: u64,
) -> Result<(), Error> {
    let element = child(&block.element, 0)?;
    if element.header.id == id::SIMPLE_BLOCK {
        return write_frame(out, &element, track, Some(timecode), None);
    }

    rebuild(out, element.header, element.data, |out, field| {
        match field.header.id {
            id::BLOCK => write_frame(out, &field, track, Some(timecode), None)?,
            id::BLOCK_DURATION => {
                let ticks = read_uint(field.data)?;
                let duration = retimed(ticks, block.timestamp_scale, timestamp_scale);
                write_uint(out, id::BLOCK_DURATION, duration);
            }
            // how far the referenced block lies from this one, before it
            // or after it
            id::REFERENCE_BLOCK => {
                let ticks = read_int(field.data)?;
                let apart = retimed(ticks.unsigned_abs(), block.timestamp_scale, timestamp_scale);
                let apart = i64::try_from(apart).unwrap_or(i64::MAX);
                write_int(out, id::REFERENCE_BLOCK, apart * ticks.signum());
            }
            _ => out.extend_from_slice(field.bytes),
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{
        Element, block_group, cluster, matroska, seek_head, simple_block, tag, track_entry,
    };

    /// A stream of two tracks at 500 000 ns a tick. It starts with elements
    /// the copy has no use for. It has two clusters, the second with a
    /// CRC-32
    fn stream() -> Vec<u8> {
        let info = vec![Element::uint(id::TIMESTAMP_SCALE, 500_000)];
        let second = vec![
            Element::uint(id::TIMESTAMP, 64),
            block_group(1, -4, b"three", vec![Element::uint(id::BLOCK_DURATION, 6)]),
        ];
        matroska(vec![
            seek_head(&[(id::INFO, 0)]),
            Element::Data(id::VOID, vec![0; 20]),
            Element::Master(id::INFO, info),
            Element::Master(
                id::TRACKS,
                vec![
                    track_entry(1, 11, Vec::new()),
                    track_entry(2, 12, Vec::new()),
                ],
            ),
            Element::Master(id::TAGS, vec![tag(Vec::new(), &[("ENCODER", "e")])]),
            cluster(
                0,
                vec![simple_block(1, 0, b"one"), simple_block(2, 32, b"two")],
            ),
            Element::Checked(id::CLUSTER, second),
        ])
    }

    fn read(stream: &[u8]) -> Result<Vec<Encoded>, Error> {
        let mut stream = EncodedStream::open(stream)?;
        let mut found = Vec::new();
        while let Some(next) = stream.next()? {
            found.push(next);
        }

        Ok(found)
    }

    fn refused(stream: &[u8], reason: &str) -> bool {
        matches!(read(stream), Err(Error::Format(r)) if r.contains(reason))
    }

    #[test]
    fn a_stream_gives_its_entries_then_its_blocks_with_their_times() {
        let entry = |number, uid| Encoded::Entry {
            number,
            data: track_entry(number, uid, Vec::new()).data(),
        };
        let block = |track, ticks, element: Element| {
            Encoded::Block(EncodedBlock {
                track,
                ticks,
                timestamp_scale: 500_000,
                exact_time: None,
                element: element.bytes(),
            })
        };
        let last = block_group(1, -4, b"three", vec![Element::uint(id::BLOCK_DURATION, 6)]);

        assert_eq!(
            read(&stream()).unwrap(),
            [
                entry(1, 11),
                entry(2, 12),
                block(1, 0, simple_block(1, 0, b"one")),
                block(2, 32, simple_block(2, 32, b"two")),
                block(1, 60, last),
            ]
        );
    }

    #[test]
    fn a_stream_cut_short_or_not_matroska_fails() {
        let whole = stream();
        assert!(refused(&whole[..whole.len() - 3], "the file ends inside"));
        assert!(refused(
            b"RIFF....WAVE",
            "the encoded stream is not an EBML file"
        ));
        assert!(refused(&[], "the encoded stream is not an EBML file"));

        // an element the copy passes over, cut short
        let passed_over = matroska(vec![Element::Data(id::VOID, vec![0; 20])]);
        let cut = &passed_over[..passed_over.len() - 3];
        assert!(refused(cut, "the file ends inside element 0xec"));

        // a stream that ends between two elements has ended
        let one_cluster = matroska(vec![cluster(0, vec![simple_block(1, 0, b"one")])]);
        assert_eq!(read(&one_cluster).unwrap().len(), 1);
    }

    fn held(at: usize, timecode: i16) -> SplicedInto {
        SplicedInto::Held { at, timecode }
    }

    fn new_cluster(at: usize, timestamp: u64, timecode: i16) -> SplicedInto {
        SplicedInto::NewCluster {
            at,
            timestamp,
            timecode,
        }
    }

    /// The placement time and the own time of each block that waits in
    /// `queue`, in the order the blocks leave it
    fn placements<B>(queue: &mut PlacementQueue<B>) -> Vec<(u64, u64)> {
        std::iter::from_fn(|| queue.pop())
            .map(|placed| (placed.placement, placed.time))
            .collect()
    }

    #[test]
    fn a_block_goes_into_the_cluster_in_reach_of_its_time() {
        // the places skip the elements held between the clusters
        let placed = |time| cluster_in_reach([(0, 1000), (2, 40_000), (3, 150_000)], time);

        assert_eq!(placed(1000), held(0, 0));
        assert_eq!(placed(33_767), held(0, 32_767));
        assert_eq!(placed(33_768), held(2, -6232), "out of reach");
        assert_eq!(placed(40_000), held(2, 0));
        assert_eq!(placed(990), held(0, -10), "before the first");
        assert_eq!(placed(117_232), held(3, -32_768));

        // between two clusters and in reach of neither, and past the last
        assert_eq!(placed(100_000), new_cluster(3, 100_000, 0));
        assert_eq!(placed(182_768), new_cluster(4, 182_768, 0));
        assert_eq!(cluster_in_reach([], 7), new_cluster(0, 7, 0));
    }

    #[test]
    fn a_video_block_waits_for_the_16_blocks_that_follow_it() {
        let mut queue = PlacementQueue::default();
        let placed = |placement, time| Placed {
            placement,
            time,
            block: time,
        };

        // a keyframe at 80, then the frame shown before it, as a stream
        // that starts on an open GOP has them
        assert_eq!(queue.push(80, 80), None);
        assert_eq!(queue.push(40, 40), None);
        for time in (120..=640).step_by(40) {
            assert_eq!(queue.push(time, time), None, "{time}");
        }

        // the 17th block lets the first go, placed by the earliest time
        assert_eq!(queue.push(680, 680), Some(placed(40, 80)));
        assert_eq!(queue.push(720, 720), Some(placed(40, 40)));
        assert_eq!(queue.push(760, 760), Some(placed(120, 120)));

        // a stream's end lets the rest go in the order they came
        let expected: Vec<_> = (160..=760).step_by(40).map(|time| (time, time)).collect();
        assert_eq!(placements(&mut queue), expected);
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn a_placement_time_is_never_earlier_than_the_one_before_it() {
        let mut queue = PlacementQueue::default();
        for time in [200, 100, 300] {
            assert_eq!(queue.push(time, ()), None);
        }

        assert_eq!(placements(&mut queue), [(100, 200), (100, 100), (300, 300)]);

        // a block earlier than the last placement time is placed at that
        // time
        assert_eq!(queue.push(250, ()), None);
        assert_eq!(placements(&mut queue), [(300, 250)]);

        queue.place_no_earlier_than(900);
        assert_eq!(queue.push(400, ()), None);
        assert_eq!(placements(&mut queue), [(900, 400)]);
    }

    #[test]
    fn a_video_block_goes_into_the_latest_cluster_at_or_before_its_placement() {
        let placed =
            |placement, time| cluster_at_or_before([(0, 0), (1, 1000), (3, 2000)], placement, time);

        assert_eq!(placed(1000, 1000), held(1, 0));
        assert_eq!(placed(1999, 1999), held(1, 999));
        // a block shown after the next cluster starts stays with the
        // blocks that follow it, which are shown before that
        assert_eq!(placed(960, 1080), held(0, 1080));
        // the place skips the element held between two clusters
        assert_eq!(placed(2000, 2040), held(3, 40));

        // "the latest" is meant in file order when Timestamps go back
        let back = [(0, 0), (1, 1000), (2, 500), (3, 2000)];
        assert_eq!(cluster_at_or_before(back, 1200, 1240), held(2, 740));
    }

    #[test]
    fn a_video_block_out_of_reach_gets_a_cluster_at_its_placement_time() {
        // the cluster before it starts too far back
        let placed =
            |placement, time| cluster_at_or_before([(0, 1000), (2, 90_000)], placement, time);
        assert_eq!(placed(33_700, 33_767), held(0, 32_767));
        assert_eq!(placed(33_700, 33_768), new_cluster(1, 33_700, 68));
        // no cluster starts at or before it
        assert_eq!(placed(500, 620), new_cluster(0, 500, 120));
        assert_eq!(cluster_at_or_before([], 7, 9), new_cluster(0, 7, 2));

        // ticks so short that 16 bits do not span the frames a block waits
        // for: the cluster is at the block's own time
        let short_ticks = |placement, time| cluster_at_or_before([(0, 0)], placement, time);
        assert_eq!(short_ticks(41_000, 700_000), new_cluster(1, 700_000, 0));
    }

    #[test]
    fn a_time_is_counted_in_the_outputs_ticks_to_the_nearest_tick() {
        assert_eq!(retimed(500, 1_000_000, 20_832), 24_002);
        assert_eq!(retimed(800, 1_000_000, 20_832), 38_402);
        assert_eq!(retimed(7, 1_000_000, 1_000_000), 7);
        assert_eq!(retimed(3, 500_000, 1_000_000), 2, "half a tick rounds up");
        assert_eq!(retimed(u64::MAX, 2, 1), u64::MAX);
    }

    #[test]
    fn a_block_gets_its_track_its_time_and_its_duration_in_the_outputs_ticks() {
        let padding = 13_854_167_u32.to_be_bytes().to_vec();
        let padding = Element::Data(id::DISCARD_PADDING, padding);
        let written = |element: Element, track, timecode| {
            let block = EncodedBlock {
                track: 1,
                ticks: 0,
                timestamp_scale: 1_000_000,
                exact_time: None,
                element: element.bytes(),
            };
            let mut out = Vec::new();
            write_spliced(&mut out, &block, track, timecode, 20_832).unwrap();
            out
        };

        assert_eq!(
            written(simple_block(1, 20, b"frame"), 3, -9598),
            simple_block(3, -9598, b"frame").bytes()
        );
        // a track number of two bytes
        assert_eq!(
            written(simple_block(1, 20, b"frame"), 200, 7),
            simple_block(200, 7, b"frame").bytes()
        );

        // 6 ms are 288 ticks of 20 832 ns. The padding is in nanoseconds
        let group = |track, timecode, duration| {
            let rest = vec![Element::uint(id::BLOCK_DURATION, duration), padding.clone()];
            block_group(track, timecode, b"last", rest)
        };
        assert_eq!(written(group(1, 20, 6), 3, 100), group(3, 100, 288).bytes());

        // a block 42 ms before this one is 2016 ticks before it
        let referring = |track, timecode, ticks: &[u8]| {
            let reference = Element::Data(id::REFERENCE_BLOCK, ticks.to_vec());
            block_group(track, timecode, b"later", vec![reference])
        };
        assert_eq!(
            written(referring(1, 20, &[0xD6]), 3, 100),
            referring(3, 100, &[0xF8, 0x20]).bytes()
        );
    }

    #[test]
    fn a_signed_integer_is_written_in_as_few_bytes_as_it_takes() {
        let written = |value: i64| {
            let mut out = Vec::new();
            write_int(&mut out, id::REFERENCE_BLOCK, value);
            out
        };
        assert_eq!(written(-42), [0xFB, 0x81, 0xD6]);
        assert_eq!(written(127), [0xFB, 0x81, 0x7F]);
        assert_eq!(written(128), [0xFB, 0x82, 0x00, 0x80]);
        assert_eq!(written(-129), [0xFB, 0x82, 0xFF, 0x7F]);
        for value in [0, -1, 1, -128, 300, -2016, i64::MIN, i64::MAX] {
            let element = written(value);
            assert_eq!(read_int(&element[2..]).unwrap(), value);
        }
        assert_eq!(read_int(&[]).unwrap(), 0);
    }
}
