use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io::{self, BufReader, Read, Seek};
use std::time::Duration;

use super::Mp4Error;
use super::clock::{Move, TimedBlock, TimedBlocks, TrackClock};
use super::payload::{
    PayloadChange, flip_signs, icpf_header_bytes, quicktime_text_frame, swap_bytes,
    timed_text_frame,
};

/// The read buffer under the reads, unless the reader is given another.
/// A gap between two blocks that is shorter than the buffer is read
/// through. A longer one is a seek. A seek past the buffer fills the
/// buffer anew. So a gap shorter than the buffer costs no more bytes read
/// through than skipped. On files whose tracks interleave a sample at a
/// time, every buffer from 0 to 4 MiB reads a sparse track alone in about
/// the time of the whole file
pub(crate) const READ_BUFFER: usize = 1 << 20;

/// The least buffer `buffer_of` gives
const LEAST_READ_BUFFER: usize = 16 << 10;

/// How many of its blocks, by their average size, `buffer_of` gives a
/// track's buffer room for
const BLOCKS_A_BUFFER: u64 = 16;

/// The largest block the reader reads. mkvmerge takes a sample of 100 MiB
/// or more as empty (`r_qtmp4.cpp:1459-1462`). ffmpeg refuses one past
/// 1 GiB
const MOST_BLOCK_BYTES: u64 = 256 << 20;

/// The blocks of one track to read, and how they become frames
#[derive(Debug, Clone)]
pub(crate) struct TrackBlocks<'a> {
    track_id: u32,
    blocks: TimedBlocks<'a>,
    payload: PayloadChange,
    /// The bytes of the blocks
    bytes: u64,
}

impl<'a> TrackBlocks<'a> {
    /// The blocks `clock` keeps of track `track_id`, `moved` added to
    /// their times. `payload` turns each into a frame
    pub(crate) fn new(
        track_id: u32,
        clock: &TrackClock<'a>,
        moved: Move,
        payload: PayloadChange,
    ) -> TrackBlocks<'a> {
        TrackBlocks {
            track_id,
            blocks: clock.blocks(moved),
            payload,
            bytes: clock.bytes(),
        }
    }

    /// `new`, with each chunk of a track packed by chunks cut into blocks
    /// that last `piece` (`TrackClock::blocks_cut_to`)
    pub(crate) fn cut_to(
        track_id: u32,
        clock: &TrackClock<'a>,
        moved: Move,
        payload: PayloadChange,
        piece: Duration,
    ) -> TrackBlocks<'a> {
        TrackBlocks {
            blocks: clock.blocks_cut_to(moved, piece),
            ..TrackBlocks::new(track_id, clock, moved, payload)
        }
    }
}

/// A buffer of about `BLOCKS_A_BUFFER` blocks of `clock`, for a reader of
/// the track whose file another reader reads through. Its blocks then come
/// from the system's cache, and the buffer holds little of the other
/// tracks' bytes
pub(crate) fn buffer_of(clock: &TrackClock) -> usize {
    let average = clock.bytes() / u64::from(clock.block_count().max(1));
    let wanted = usize::try_from(average.saturating_mul(BLOCKS_A_BUFFER));

    wanted.map_or(READ_BUFFER, |wanted| {
        wanted.clamp(LEAST_READ_BUFFER, READ_BUFFER)
    })
}

/// One frame of a track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Mp4Frame<'r> {
    pub(crate) track_id: u32,
    /// After the track's edit and the move, in nanoseconds
    pub(crate) time: i64,
    /// In nanoseconds
    pub(crate) duration: u64,
    pub(crate) keyframe: bool,
    pub(crate) data: &'r [u8],
}

/// A track being read: its blocks, and the next one
#[derive(Debug)]
struct ReadTrack<'a> {
    track_id: u32,
    blocks: TimedBlocks<'a>,
    payload: PayloadChange,
    next: Option<TimedBlock>,
}

/// The frames of several tracks of one file, read in the order their
/// bytes lie in the file, through one buffer. The reads run forward. A
/// gap shorter than the buffer is read through, a longer one is a seek. A
/// `tx3g` or QuickTime `text` sample of no text is read and makes no frame
#[derive(Debug)]
pub(crate) struct FileOrderReader<'a, R> {
    input: BufReader<R>,
    /// Where `input` is in the file
    position: u64,
    file_length: u64,
    tracks: Vec<ReadTrack<'a>>,
    /// Where the next block of each track starts, and the track's place in
    /// `tracks`. A track with no block left has none
    ahead: BinaryHeap<Reverse<(u64, usize)>>,
    /// The last block read, and the frame its text makes of it
    block: Vec<u8>,
    text: Vec<u8>,
    bytes_read: u64,
    bytes: u64,
}

impl<'a, R: Read + Seek> FileOrderReader<'a, R> {
    /// The reader of `tracks` of the file `input` reads, `file_length`
    /// bytes long. `input` may be anywhere in the file
    pub(crate) fn new(
        input: R,
        file_length: u64,
        tracks: Vec<TrackBlocks<'a>>,
    ) -> io::Result<Self> {
        Self::with_buffer(input, file_length, tracks, READ_BUFFER)
    }

    /// `new`, with a read buffer of `buffer` bytes
    pub(crate) fn with_buffer(
        input: R,
        file_length: u64,
        tracks: Vec<TrackBlocks<'a>>,
        buffer: usize,
    ) -> io::Result<Self> {
        let mut input = BufReader::with_capacity(buffer, input);
        let position = input.stream_position()?;
        let bytes = tracks.iter().map(|track| track.bytes).sum();
        let mut ahead = BinaryHeap::new();
        let tracks = (tracks.into_iter().enumerate())
            .map(|(place, track)| {
                let mut blocks = track.blocks;
                let next = blocks.next();
                if let Some(block) = &next {
                    ahead.push(Reverse((block.offset, place)));
                }

                ReadTrack {
                    track_id: track.track_id,
                    blocks,
                    payload: track.payload,
                    next,
                }
            })
            .collect();

        Ok(FileOrderReader {
            input,
            position,
            file_length,
            tracks,
            ahead,
            block: Vec::new(),
            text: Vec::new(),
            bytes_read: 0,
            bytes,
        })
    }

    /// The next frame in file order. `None` once every track is read
    pub(crate) fn next(&mut self) -> Result<Option<Mp4Frame<'_>>, Mp4Error> {
        let (track_id, block, from_text, skipped) = loop {
            let Some(Reverse((offset, place))) = self.ahead.pop() else {
                return Ok(None);
            };
            let track = &mut self.tracks[place];
            let block = track
                .next
                .take()
                .expect("a track ahead holds its next block");
            track.next = track.blocks.next();
            if let Some(next) = &track.next {
                self.ahead.push(Reverse((next.offset, place)));
            }

            let (track_id, payload) = (track.track_id, track.payload);
            if block.size > MOST_BLOCK_BYTES {
                let size = block.size;
                return Err(Mp4Error::SampleTooLarge { track_id, size });
            }

            if offset.saturating_add(block.size) > self.file_length {
                return Err(Mp4Error::SampleOutsideFile { track_id, offset });
            }

            self.read_block(offset, block.size)?;
            match payload {
                PayloadChange::Same => break (track_id, block, false, 0),
                PayloadChange::ByteSwapped { width } => {
                    swap_bytes(&mut self.block, width);
                    break (track_id, block, false, 0);
                }
                PayloadChange::SignFlipped => {
                    flip_signs(&mut self.block);
                    break (track_id, block, false, 0);
                }
                PayloadChange::TimedText => {
                    if timed_text_frame(&self.block, &mut self.text) {
                        break (track_id, block, true, 0);
                    }
                }
                PayloadChange::QuickTimeText => {
                    let framed = quicktime_text_frame(&self.block, &mut self.text);
                    if framed.map_err(|_| Mp4Error::UnreadText { track_id })? {
                        break (track_id, block, true, 0);
                    }
                }
                PayloadChange::IcpfHeaderDropped => {
                    break (track_id, block, false, icpf_header_bytes(&self.block));
                }
            }
        };

        Ok(Some(Mp4Frame {
            track_id,
            time: block.time,
            duration: block.duration,
            keyframe: block.keyframe,
            data: if from_text {
                &self.text
            } else {
                &self.block[skipped..]
            },
        }))
    }

    /// The time of the frame `next` gives next, in nanoseconds: its
    /// block's, after the track's edit and the move. `None` once every
    /// track is read. A reader of one track takes its turn by it among the
    /// readers of other tracks
    pub(crate) fn next_time(&self) -> Option<i64> {
        let Reverse((_, place)) = self.ahead.peek()?;

        self.tracks[*place].next.as_ref().map(|block| block.time)
    }

    /// The bytes of the blocks read so far, of every track
    pub(crate) fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// The bytes of the tracks' blocks, read or not: where `bytes_read`
    /// ends
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Reads the `size` bytes at `offset` into `self.block`
    fn read_block(&mut self, offset: u64, size: u64) -> io::Result<()> {
        let gap = offset.wrapping_sub(self.position);
        if offset > self.position && gap < self.input.capacity() as u64 {
            let passed = io::copy(&mut (&mut self.input).take(gap), &mut io::sink())?;
            if passed < gap {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        } else if offset != self.position {
            // the wrapped difference is the signed distance, back or ahead
            self.input.seek_relative(gap as i64)?;
        }

        // the size is below `MOST_BLOCK_BYTES`, so it fits a usize
        self.block.resize(size as usize, 0);
        self.input.read_exact(&mut self.block)?;
        self.position = offset + size;
        self.bytes_read += size;

        Ok(())
    }
}
