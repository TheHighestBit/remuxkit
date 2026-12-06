use std::io::{self, Read};
use std::ops::Range;

use super::resync::goes_on_at;
use crate::block::{MAX_BLOCK_HEAD, block_head};
use crate::ebml::{Header, children, read_child_header, read_int, read_uint, read_vint};
use crate::read::{ends_cluster, too_large, unknown_size};
use crate::{Error, id};

/// The largest block a read takes. A frame of 8K video in a high quality
/// encode is a few MiB
const MOST_BLOCK_BYTES: u64 = 1 << 28;

/// The largest child of a BlockGroup, other than its Block, that a read
/// holds
const MOST_GROUP_CHILD_BYTES: u64 = 1 << 26;

/// The most bytes an element header takes: a 4-byte ID and an 8-byte size
pub(super) const MOST_HEADER_BYTES: u64 = 12;

/// How far a buffer grows ahead of the bytes read into it. A size field
/// may claim far more than the input holds
const GROWTH: usize = 1 << 20;

/// The BlockAddID of a BlockMore that states none
const DEFAULT_BLOCK_ADD_ID: u64 = 1;

/// Where a walk's bytes come from: a file that seeks, or a stream that
/// only reads on
pub(super) trait Input: Read {
    /// Passes over the next `count` bytes
    fn pass_over(&mut self, count: u64) -> io::Result<()>;

    /// Where the input stands, in bytes from its start, for `back_to`
    /// after a look ahead. `None` for an input that cannot go back
    fn mark(&mut self) -> io::Result<Option<u64>>;

    /// Puts the input back at `mark`, a place `mark` found or one that
    /// lies some bytes ahead of it
    fn back_to(&mut self, mark: u64) -> io::Result<()>;
}

/// Why the read of an element stopped
#[derive(Debug)]
pub(super) enum Stop {
    /// The input ends inside the element
    CutShort,
    Damaged(String),
    Io(io::Error),
}

impl From<Error> for Stop {
    fn from(error: Error) -> Stop {
        match error {
            Error::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof => Stop::CutShort,
            Error::Io(e) => Stop::Io(e),
            Error::Format(reason) => Stop::Damaged(reason),
            error @ Error::Track { .. } => Stop::Damaged(error.to_string()),
        }
    }
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Stop {
        Error::Io(error).into()
    }
}

/// What a block says of itself ahead of its frames
#[derive(Debug, Clone, Copy)]
pub(super) struct Found {
    pub(super) track: u64,
    /// Its cluster's Timestamp, in ticks
    pub(super) cluster: u64,
    /// Its cluster's Timestamp plus its own, in ticks. Below zero for a
    /// block before the Segment's start
    pub(super) ticks: i64,
}

/// What a walk does with a block it found
pub(super) enum Take {
    Read,
    PassOver,
    /// The walk ends at this block
    Stop,
}

/// A block the walk read. Its frames and its group's other children lie in
/// the walk's `Held`
#[derive(Debug, Clone, Copy)]
pub(super) struct Block {
    pub(super) track: u64,
    /// Its cluster's Timestamp, in ticks
    pub(super) cluster: u64,
    /// Its cluster's Timestamp plus its own, in ticks
    pub(super) ticks: i64,
    /// Whether it is a SimpleBlock
    pub(super) simple: bool,
    /// A SimpleBlock's flag
    pub(super) keyframe: bool,
    /// A SimpleBlock's flag
    pub(super) discardable: bool,
    pub(super) invisible: bool,
    pub(super) laced: bool,
    /// BlockDuration, in ticks
    pub(super) duration: Option<u64>,
    /// Nanoseconds
    pub(super) discard_padding: Option<i64>,
    /// Whether the walk holds a CodecState of its group
    pub(super) codec_state: bool,
}

/// The data of the block a walk read last. Each buffer is used again for
/// the next block
#[derive(Debug, Default)]
pub(super) struct Held {
    /// The block after its head: a lace's sizes, then the frames. It keeps
    /// its largest length, and its first `block_len` bytes are the block's
    block: Vec<u8>,
    block_len: usize,
    /// Where each frame lies in the block
    pub(super) frames: Vec<Range<usize>>,
    /// The data of the group's BlockAdditions
    pub(super) additions: Vec<u8>,
    /// Each BlockMore's BlockAddID, and where its BlockAdditional lies in
    /// `additions`
    pub(super) listed: Vec<(u64, Range<usize>)>,
    pub(super) codec_state: Vec<u8>,
    /// Each ReferenceBlock, in ticks from the block's time
    pub(super) references: Vec<i64>,
    /// The group's children that nothing else here holds, as stored
    pub(super) unnamed: Vec<u8>,
}

impl Held {
    /// The block after its head
    pub(super) fn block(&self) -> &[u8] {
        &self.block[..self.block_len]
    }

    /// Finds the frames of the block, laced as `lacing`, the lacing bits of
    /// its flags
    fn unlace(&mut self, lacing: u8) -> Result<(), Error> {
        unlace(&self.block[..self.block_len], lacing, &mut self.frames)
    }

    fn clear(&mut self) {
        self.block_len = 0;
        self.frames.clear();
        self.additions.clear();
        self.listed.clear();
        self.codec_state.clear();
        self.references.clear();
        self.unnamed.clear();
    }
}

/// The cluster a walk is in
#[derive(Debug, Clone, Copy)]
struct Cluster {
    /// Ticks. `None` until its Timestamp is read
    timestamp: Option<u64>,
    /// Its bytes still to read. `None` for a cluster of unknown size
    left: Option<u64>,
}

/// What one step of a walk came to
enum Step {
    /// Nothing to give yet
    On,
    Block(Block),
    End,
}

/// Walks a Segment's clusters from where its input stands, one block at a
/// time. The elements between the clusters are passed over, and so are the
/// children of a cluster that are no blocks
pub(super) struct Clusters<I> {
    pub(super) input: I,
    /// Where the input stands in the file, counted from what was read and
    /// passed over. The input is never asked
    at: u64,
    /// The file's length in bytes. `u64::MAX` for a stream, whose end
    /// shows only when it is reached
    len: u64,
    /// Where the Segment ends. `None` when its size is unknown, or once
    /// an element behind its stated end showed that size damaged
    end: Option<u64>,
    /// Where the Segment's stated size ends. `None` when it is unknown
    stated_end: Option<u64>,
    cluster: Option<Cluster>,
    /// A header read and held for the next step, with where it starts: one
    /// that ended a cluster of unknown size, or one the walk goes on with
    /// past a size that is damaged
    pending: Option<(Header, u64)>,
    /// The Timestamp of the cluster whose size the walk came to the end of
    /// last, while no other element followed it
    behind_cluster: Option<Option<u64>>,
    /// Where the element starts that the walk reads
    element_at: u64,
    /// The Segment ended, or a second one started
    ended: bool,
    pub(super) held: Held,
}

impl<I: Input> Clusters<I> {
    /// A walk of the file of `len` bytes on `input`, which stands at byte
    /// `at`, to where the Segment ends
    pub(super) fn new(input: I, at: u64, len: u64, end: Option<u64>) -> Clusters<I> {
        Clusters {
            input,
            at,
            len,
            end,
            stated_end: end,
            cluster: None,
            pending: None,
            behind_cluster: None,
            element_at: at,
            ended: false,
            held: Held::default(),
        }
    }

    /// How many bytes of the file the walk has passed
    pub(super) fn position(&self) -> u64 {
        self.at
    }

    /// Where the element starts that the walk read last, or failed on
    pub(super) fn element_at(&self) -> u64 {
        self.element_at
    }

    /// Where the element starts that the walk holds to go on with. The walk
    /// holds one after it stopped at a size that is damaged: a Cluster that
    /// starts inside a cluster, a block behind the end of its cluster, or an
    /// element behind the Segment's end
    pub(super) fn held_at(&self) -> Option<u64> {
        self.pending.as_ref().map(|(_, at)| *at)
    }

    /// The walk starts with the Cluster of `header`, which its caller read
    /// at byte `at`, and whose data the input reads next
    pub(super) fn start_in(&mut self, header: Header, at: u64) {
        self.pending = Some((header, at));
    }

    /// The walk goes on at byte `at`, where its caller has put the input.
    /// Ahead of the Segment's stated end, that end holds again
    pub(super) fn restart_at(&mut self, at: u64) {
        if self.stated_end.is_some_and(|end| at < end) {
            self.end = self.stated_end;
        }
        self.at = at;
        self.element_at = at;
        self.cluster = None;
        self.pending = None;
        self.behind_cluster = None;
        self.ended = false;
    }

    /// Whether the walk has come to its end
    pub(super) fn ended(&self) -> bool {
        self.ended
    }

    /// Enters the Cluster whose header the input reads next, and reads on
    /// to its Timestamp. Returns where the cluster's data starts. For a
    /// read that then goes straight to one block of the cluster, and
    /// passes over what lies ahead of it.
    ///
    /// The Timestamp should come first, and does not have to (RFC 9559,
    /// 5.1.3.1). Where a block lies ahead of it, the Timestamp is looked
    /// for behind that block as the walk looks for it, and the walk then
    /// stands at that block.
    ///
    /// Fails for an element that is no Cluster, and for a cluster that
    /// holds no block
    pub(super) fn enter_cluster(&mut self) -> Result<u64, Stop> {
        let header = self.header()?.ok_or(Stop::CutShort)?;
        if header.id != id::CLUSTER {
            let reason = format!("element {:#x} lies where a Cluster should", header.id);
            return Err(Stop::Damaged(reason));
        }

        let data_at = self.at;
        let mut cluster = Cluster {
            timestamp: None,
            left: header.size,
        };
        while cluster.timestamp.is_none() {
            let no_timestamp = || Stop::Damaged("a Cluster's Timestamp is not found".to_owned());
            if cluster.left == Some(0) {
                return Err(no_timestamp());
            }

            let field = self.header()?.ok_or(Stop::CutShort)?;
            let size = field.size.ok_or_else(|| unknown_size(field.id))?;
            let whole = field.len() as u64 + size;
            let behind = match cluster.left {
                Some(left) => Some(left.checked_sub(whole).ok_or_else(no_timestamp)?),
                None => None,
            };
            match field.id {
                id::TIMESTAMP => cluster.timestamp = Some(read_uint(self.small(size)?.get())?),
                id::SIMPLE_BLOCK | id::BLOCK_GROUP => {
                    let Some(after_header) = self.input.mark()? else {
                        let reason = "a block lies ahead of its cluster's Timestamp";
                        return Err(Stop::Damaged(reason.to_owned()));
                    };
                    cluster.timestamp = Some(self.timestamp_ahead(size, behind)?);
                    // a cue point may name this block, so the walk goes
                    // back to where it starts, with the cluster's bytes
                    // counted as they were
                    self.input.back_to(after_header - field.len() as u64)?;
                    self.at = self.element_at;
                    break;
                }
                id if cluster.left.is_none() && ends_cluster(id) => return Err(no_timestamp()),
                _ => self.pass_over(size)?,
            }
            cluster.left = behind;
        }
        self.cluster = Some(cluster);

        Ok(data_at)
    }

    /// Passes over what lies between where the walk stands in its cluster
    /// and byte `to`, where a child of that cluster starts. Fails when `to`
    /// lies behind the walk, or past the cluster
    pub(super) fn pass_over_in_cluster_to(&mut self, to: u64) -> Result<(), Stop> {
        let outside = || Stop::Damaged("a place in a Cluster lies outside of it".to_owned());
        let gap = to.checked_sub(self.at).ok_or_else(outside)?;
        let Some(cluster) = &mut self.cluster else {
            return Err(outside());
        };
        if let Some(left) = &mut cluster.left {
            *left = left.checked_sub(gap).ok_or_else(outside)?;
        }
        if to > self.len {
            return Err(Stop::CutShort);
        }

        self.pass_over(gap)
    }

    /// Ends the walk where it stands
    pub(super) fn end(&mut self) {
        self.cluster = None;
        self.pending = None;
        self.behind_cluster = None;
        self.ended = true;
    }

    /// The next block that `take` reads. `None` at the Segment's end, where
    /// a second Segment starts, and at the block `take` stops at
    pub(super) fn next(
        &mut self,
        take: &mut dyn FnMut(Found) -> Take,
    ) -> Result<Option<Block>, Stop> {
        loop {
            let step = match self.cluster {
                None => self.between_clusters()?,
                Some(cluster) => self.in_cluster(cluster, take)?,
            };
            match step {
                Step::On => {}
                Step::Block(block) => return Ok(Some(block)),
                Step::End => return Ok(None),
            }
        }
    }

    /// Reads the next header of the Segment's level, and enters the cluster
    /// it starts or passes its element over
    fn between_clusters(&mut self) -> Result<Step, Stop> {
        let behind_cluster = self.behind_cluster.take();
        let Some(header) = self.segment_header()? else {
            return Ok(Step::End);
        };

        // a block lies in a Cluster (RFC 9559, 5.1.3). One right behind a
        // cluster says that the cluster's size is too small. The walk goes
        // on in that cluster, which then ends as one of unknown size does
        let block = matches!(header.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP);
        if let (true, Some(timestamp)) = (block, behind_cluster) {
            self.cluster = Some(Cluster {
                timestamp,
                left: None,
            });
            self.pending = Some((header, self.element_at));
            let reason = "a block lies behind the end of its cluster";
            return Err(Stop::Damaged(reason.to_owned()));
        }

        match (header.id, header.size) {
            (id::CLUSTER, left) => {
                self.cluster = Some(Cluster {
                    timestamp: None,
                    left,
                });
            }
            (id::EBML | id::SEGMENT, _) => {
                self.ended = true;
                return Ok(Step::End);
            }
            (_, Some(size)) => {
                let to_end = self.len.saturating_sub(self.at);
                self.pass_over(size.min(to_end))?;
            }
            (other, None) => return Err(Stop::Damaged(unknown_size(other).to_string())),
        }

        Ok(Step::On)
    }

    /// The next header of the Segment's level. `None` past its end
    fn segment_header(&mut self) -> Result<Option<Header>, Stop> {
        if let Some((header, at)) = self.pending.take() {
            self.element_at = at;
            return Ok(Some(header));
        }

        if self.ended {
            return Ok(None);
        }
        if self.end.is_some_and(|end| self.at >= end) {
            return self.header_behind_the_segment();
        }

        self.header()
    }

    /// The header at the Segment's stated end, where the file goes on. An
    /// element there that a read goes on at (`goes_on_at`) says that the
    /// Segment's size is damaged. The walk holds it, and goes on to the
    /// file's end. Anything else ends the walk unread
    fn header_behind_the_segment(&mut self) -> Result<Option<Header>, Stop> {
        let at = self.at;
        let behind = match at < self.len {
            true => self.header(),
            false => Ok(None),
        };
        match behind {
            Ok(Some(header)) if goes_on_at(header.id) => {
                self.end = None;
                self.pending = Some((header, at));
                let reason = "an element of the Segment lies behind the Segment's end";
                return Err(Stop::Damaged(reason.to_owned()));
            }
            Err(Stop::Io(error)) => return Err(Stop::Io(error)),
            _ => {}
        }

        self.at = at;
        self.ended = true;

        Ok(None)
    }

    /// The header the input reads next, which starts an element. `None` at
    /// the input's end
    fn header(&mut self) -> Result<Option<Header>, Stop> {
        self.element_at = self.at;
        match Header::read(&mut self.input) {
            Ok(Some(header)) => {
                self.at += header.len() as u64;
                Ok(Some(header))
            }
            Ok(None) => Ok(None),
            // a header cut short by the file's end
            Err(Error::Format(_)) if self.at.saturating_add(MOST_HEADER_BYTES) > self.len => {
                Err(Stop::CutShort)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Reads the next child of `cluster`. A cluster of unknown size ends at
    /// the first element that cannot be its child
    fn in_cluster(
        &mut self,
        mut cluster: Cluster,
        take: &mut dyn FnMut(Found) -> Take,
    ) -> Result<Step, Stop> {
        // a cluster of unknown size ends with its Segment too (RFC 8794,
        // 6.2)
        let segment_ended = self.end.is_some_and(|end| self.at >= end);
        if cluster.left == Some(0) {
            self.cluster = None;
            self.behind_cluster = Some(cluster.timestamp);
            return Ok(Step::On);
        }
        if cluster.left.is_none() && segment_ended {
            self.cluster = None;
            return Ok(Step::On);
        }

        let field = match self.pending.take() {
            Some((header, at)) => {
                self.element_at = at;
                header
            }
            None => match self.header()? {
                Some(header) => header,
                None => {
                    return match cluster.left {
                        Some(_) => Err(Stop::CutShort),
                        None => {
                            self.cluster = None;
                            Ok(Step::On)
                        }
                    };
                }
            },
        };
        if cluster.left.is_none() && ends_cluster(field.id) {
            self.pending = Some((field, self.element_at));
            self.cluster = None;
            return Ok(Step::On);
        }
        // a Cluster holds no Cluster (RFC 9559, 5.1.3). One that starts
        // inside a cluster of a known size says that the size is damaged.
        // The walk holds it, and goes on with it
        if field.id == id::CLUSTER {
            self.pending = Some((field, self.element_at));
            self.cluster = None;
            let reason = "a Cluster starts inside a cluster";
            return Err(Stop::Damaged(reason.to_owned()));
        }

        let size = field.size.ok_or_else(|| unknown_size(field.id))?;
        let whole = field.len() as u64 + size;
        if let Some(left) = &mut cluster.left {
            *left = left.checked_sub(whole).ok_or_else(|| {
                Error::Format(format!("element {:#x} runs past its cluster", field.id))
            })?;
        }
        if self.element_at.saturating_add(whole) > self.len {
            return Err(Stop::CutShort);
        }

        let block = matches!(field.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP);
        if field.id == id::TIMESTAMP {
            cluster.timestamp = Some(read_uint(self.small(size)?.get())?);
        } else if block && cluster.timestamp.is_none() {
            // the Timestamp should come first, and does not have to (RFC
            // 9559, 5.1.3.1). The blocks ahead of it count from it too
            cluster.timestamp = Some(self.timestamp_ahead(size, cluster.left)?);
        }
        self.cluster = Some(cluster);
        let timestamp = cluster.timestamp.unwrap_or(0);
        match field.id {
            id::SIMPLE_BLOCK => self.simple_block(size, timestamp, take),
            id::BLOCK_GROUP => self.block_group(size, timestamp, take),
            id::TIMESTAMP => Ok(Step::On),
            _ => {
                self.pass_over(size)?;
                Ok(Step::On)
            }
        }
    }

    /// The Timestamp of the cluster the walk is in, looked for behind the
    /// block of `size` bytes whose data the input reads next. `left` is
    /// what the cluster holds behind that block. 0 for a cluster that has
    /// none. The input then stands where it stood. An input that cannot go
    /// back fails
    fn timestamp_ahead(&mut self, size: u64, left: Option<u64>) -> Result<u64, Stop> {
        let Some(mark) = self.input.mark()? else {
            let reason = "a block lies ahead of its cluster's Timestamp";
            return Err(Stop::Damaged(reason.to_owned()));
        };

        let found = self.timestamp_behind(size, left);
        self.input.back_to(mark)?;

        match found {
            Ok(found) => Ok(found.unwrap_or(0)),
            Err(Stop::Io(error)) => Err(Stop::Io(error)),
            // what cannot be read behind the block is met again by the walk
            Err(Stop::CutShort | Stop::Damaged(_)) => Ok(0),
        }
    }

    /// Reads on from a block of `size` bytes to its cluster's Timestamp.
    /// `None` when the cluster ends without one. The walk's count does not
    /// follow
    fn timestamp_behind(&mut self, size: u64, left: Option<u64>) -> Result<Option<u64>, Stop> {
        self.input.pass_over(size)?;
        let mut left = left;
        let mut at = self.at.saturating_add(size);
        while left != Some(0) && self.end.is_none_or(|end| at < end) {
            let Some(field) = Header::read(&mut self.input)? else {
                break;
            };
            if left.is_none() && ends_cluster(field.id) {
                break;
            }

            let size = field.size.ok_or_else(|| unknown_size(field.id))?;
            let whole = field.len() as u64 + size;
            if let Some(left) = &mut left {
                *left = left.checked_sub(whole).ok_or(Stop::CutShort)?;
            }
            if field.id == id::TIMESTAMP {
                let mut small = [0; 8];
                let len = usize::try_from(size).ok().filter(|len| *len <= 8);
                let len = len.ok_or_else(|| Stop::Damaged(format!("a number of {size} bytes")))?;
                self.input.read_exact(&mut small[..len])?;
                return Ok(Some(read_uint(&small[..len])?));
            }

            self.input.pass_over(size)?;
            at = at.saturating_add(whole);
        }

        Ok(None)
    }

    /// The SimpleBlock of `size` bytes, when `take` reads it
    fn simple_block(
        &mut self,
        size: u64,
        timestamp: u64,
        take: &mut dyn FnMut(Found) -> Take,
    ) -> Result<Step, Stop> {
        let (head_bytes, head_len) = self.head_bytes(size)?;
        let head = block_head(&head_bytes[..head_len])?;
        let rest = size - head_len as u64;
        let found = Found {
            track: head.track,
            cluster: timestamp,
            ticks: ticks(timestamp, head.timecode),
        };
        match take(found) {
            Take::Read => {}
            Take::PassOver => {
                self.pass_over(rest)?;
                return Ok(Step::On);
            }
            Take::Stop => return Ok(Step::End),
        }

        if size > MOST_BLOCK_BYTES {
            return Err(too_large(id::SIMPLE_BLOCK, MOST_BLOCK_BYTES).into());
        }

        self.held.clear();
        self.read_block(&head_bytes[head.length..head_len], rest)?;
        self.held.unlace(head.lacing())?;

        Ok(Step::Block(Block {
            track: found.track,
            cluster: found.cluster,
            ticks: found.ticks,
            simple: true,
            keyframe: head.keyframe(),
            discardable: head.discardable(),
            invisible: head.invisible(),
            laced: head.laced(),
            duration: None,
            discard_padding: None,
            codec_state: false,
        }))
    }

    /// The Block of the BlockGroup of `size` bytes and the group's other
    /// children, when `take` reads the block. The group is read child by
    /// child, so a block that is passed over is never read. A group without
    /// a Block is passed over
    fn block_group(
        &mut self,
        size: u64,
        timestamp: u64,
        take: &mut dyn FnMut(Found) -> Take,
    ) -> Result<Step, Stop> {
        self.held.clear();
        let mut left = size;
        let mut block = None;
        let (mut duration, mut discard_padding, mut codec_state) = (None, None, false);
        // a child that does not read ahead of the Block is damage only once
        // the block turns out to be read
        let mut unread = None;
        while left > 0 {
            let child = read_child_header(&mut self.input, &mut left)?;
            self.at += child.len() as u64;
            let size = child.size.unwrap_or(0);
            match child.id {
                id::BLOCK if block.is_none() => {
                    let (head_bytes, head_len) = self.head_bytes(size)?;
                    let head = block_head(&head_bytes[..head_len])?;
                    let rest = size - head_len as u64;
                    let found = Found {
                        track: head.track,
                        cluster: timestamp,
                        ticks: ticks(timestamp, head.timecode),
                    };
                    match take(found) {
                        Take::Read => {}
                        Take::PassOver => {
                            // the group's other children are passed over
                            // one by one, so that a size of the group that
                            // is damaged is found out here, where they do
                            // not fit, and not in whatever follows it
                            self.pass_over(rest)?;
                            while left > 0 {
                                let child = read_child_header(&mut self.input, &mut left)?;
                                self.at += child.len() as u64;
                                self.pass_over(child.size.unwrap_or(0))?;
                            }
                            return Ok(Step::On);
                        }
                        Take::Stop => return Ok(Step::End),
                    }

                    if let Some(unread) = unread.take() {
                        return Err(unread);
                    }
                    if size > MOST_BLOCK_BYTES {
                        return Err(too_large(id::BLOCK, MOST_BLOCK_BYTES).into());
                    }

                    self.read_block(&head_bytes[head.length..head_len], rest)?;
                    self.held.unlace(head.lacing())?;
                    block = Some((found, head.invisible(), head.laced()));
                }
                id::BLOCK_DURATION | id::REFERENCE_BLOCK | id::DISCARD_PADDING if size > 8 => {
                    self.pass_over(size)?;
                    let reason = format!("a number of {size} bytes");
                    match block {
                        None => unread = Some(Stop::Damaged(reason)),
                        Some(_) => return Err(Stop::Damaged(reason)),
                    }
                }
                id::BLOCK_DURATION => duration = Some(read_uint(self.small(size)?.get())?),
                id::REFERENCE_BLOCK => {
                    let reference = read_int(self.small(size)?.get())?;
                    self.held.references.push(reference);
                }
                id::DISCARD_PADDING => {
                    discard_padding = Some(read_int(self.small(size)?.get())?);
                }
                id::CODEC_STATE => {
                    self.held.codec_state.clear();
                    self.read_child(child, Kept::CodecState)?;
                    codec_state = true;
                }
                id::BLOCK_ADDITIONS => {
                    let from = self.held.additions.len();
                    self.read_child(child, Kept::Additions)?;
                    list_additions(&self.held.additions, from, &mut self.held.listed);
                }
                id::CRC_32 | id::VOID => self.pass_over(size)?,
                _ => {
                    child.write(&mut self.held.unnamed);
                    self.read_child(child, Kept::Unnamed)?;
                }
            }
        }

        let Some((found, invisible, laced)) = block else {
            return Ok(Step::On);
        };

        Ok(Step::Block(Block {
            track: found.track,
            cluster: found.cluster,
            ticks: found.ticks,
            simple: false,
            keyframe: false,
            discardable: false,
            invisible,
            laced,
            duration,
            discard_padding,
            codec_state,
        }))
    }

    /// The first bytes of a block of `size` bytes, which hold its head, and
    /// how many they are
    fn head_bytes(&mut self, size: u64) -> Result<([u8; MAX_BLOCK_HEAD], usize), Stop> {
        let mut bytes = [0; MAX_BLOCK_HEAD];
        let len = usize::try_from(size).map_or(MAX_BLOCK_HEAD, |size| size.min(MAX_BLOCK_HEAD));
        self.read(&mut bytes[..len])?;

        Ok((bytes, len))
    }

    /// Holds a block after its head: `start`, the bytes of it that came
    /// with the head, then the `rest` the input reads next. The buffer is
    /// filled by one read, and only grows
    fn read_block(&mut self, start: &[u8], rest: u64) -> Result<(), Stop> {
        let len = start.len() + rest as usize;
        let block = &mut self.held.block;
        if block.len() < start.len() {
            block.resize(start.len(), 0);
        }
        block[..start.len()].copy_from_slice(start);

        // the buffer grows as the bytes come, so a size that claims more
        // than the input holds costs no more than what is there
        let mut filled = start.len();
        while filled < len {
            let end = len.min(block.len().max(filled + GROWTH));
            if block.len() < end {
                block.resize(end, 0);
            }
            self.input.read_exact(&mut block[filled..end])?;
            filled = end;
        }
        self.at += rest;
        self.held.block_len = len;

        Ok(())
    }

    /// Appends the data of `child`, a group's child, to the buffer that
    /// keeps its kind
    fn read_child(&mut self, child: Header, kept: Kept) -> Result<(), Stop> {
        let size = child.size.unwrap_or(0);
        if size > MOST_GROUP_CHILD_BYTES {
            return Err(too_large(child.id, MOST_GROUP_CHILD_BYTES).into());
        }

        let buffer = match kept {
            Kept::CodecState => &mut self.held.codec_state,
            Kept::Additions => &mut self.held.additions,
            Kept::Unnamed => &mut self.held.unnamed,
        };
        let end = buffer.len() + size as usize;
        while buffer.len() < end {
            let from = buffer.len();
            buffer.resize(end.min(from + GROWTH), 0);
            self.input.read_exact(&mut buffer[from..])?;
        }
        self.at += size;

        Ok(())
    }

    /// The data of an element of `size` bytes that holds a number
    fn small(&mut self, size: u64) -> Result<Small, Stop> {
        let mut small = Small {
            bytes: [0; 8],
            len: usize::try_from(size).unwrap_or(usize::MAX),
        };
        if small.len > 8 {
            return Err(Stop::Damaged(format!("a number of {size} bytes")));
        }

        self.read(&mut small.bytes[..small.len])?;

        Ok(small)
    }

    fn read(&mut self, bytes: &mut [u8]) -> Result<(), Stop> {
        self.input.read_exact(bytes)?;
        self.at += bytes.len() as u64;

        Ok(())
    }

    fn pass_over(&mut self, count: u64) -> Result<(), Stop> {
        self.input.pass_over(count)?;
        self.at += count;

        Ok(())
    }
}

/// The buffer a child of a BlockGroup is kept in
enum Kept {
    CodecState,
    Additions,
    Unnamed,
}

/// The data of an element of up to eight bytes
struct Small {
    bytes: [u8; 8],
    len: usize,
}

impl Small {
    fn get(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// A block's time in ticks: its cluster's `timestamp` plus its own
/// `timecode`
fn ticks(timestamp: u64, timecode: i16) -> i64 {
    let timestamp = i64::try_from(timestamp).unwrap_or(i64::MAX);

    timestamp.saturating_add(timecode.into())
}

/// Adds to `listed` each BlockMore of the BlockAdditions whose data starts
/// at `from` in `additions`: its BlockAddID, and where its BlockAdditional
/// lies. Additions that cannot be read list none
fn list_additions(additions: &[u8], from: usize, listed: &mut Vec<(u64, Range<usize>)>) {
    let Ok(mores) = children(&additions[from..]) else {
        return;
    };
    for more in mores.iter().filter(|more| more.header.id == id::BLOCK_MORE) {
        let Ok(fields) = children(more.data) else {
            continue;
        };
        let add_id = fields.iter().find(|f| f.header.id == id::BLOCK_ADD_ID);
        let add_id = add_id.and_then(|field| read_uint(field.data).ok());
        let additional = fields.iter().find(|f| f.header.id == id::BLOCK_ADDITIONAL);
        if let Some(additional) = additional {
            let more_data = from + more.at + more.header.len();
            let start = more_data + additional.at + additional.header.len();
            let range = start..start + additional.data.len();
            listed.push((add_id.unwrap_or(DEFAULT_BLOCK_ADD_ID), range));
        }
    }
}

/// Fills `frames` with where each frame lies in `laced`, a block's data
/// after its head, laced as `lacing`, the lacing bits of its flags
fn unlace(laced: &[u8], lacing: u8, frames: &mut Vec<Range<usize>>) -> Result<(), Error> {
    let cut = || Error::Format("a laced block is cut short".to_owned());
    frames.clear();
    if lacing == 0 {
        frames.push(0..laced.len());
        return Ok(());
    }

    let (&last_index, mut rest) = laced.split_first().ok_or_else(cut)?;
    let count = usize::from(last_index) + 1;
    // each frame's size goes in as an empty range from 0, and the ranges
    // are laid out once the sizes are known
    match lacing {
        // Xiph: each size but the last as bytes that add up, 255 going on
        0x02 => {
            for _ in 1..count {
                let mut size = 0;
                loop {
                    let (&byte, after) = rest.split_first().ok_or_else(cut)?;
                    rest = after;
                    size += usize::from(byte);
                    if byte != 255 {
                        break;
                    }
                }

                frames.push(0..size);
            }
        }
        // EBML: the first size as a vint, each next one as a signed
        // difference from the one before. One frame codes no size
        0x06 if count > 1 => {
            let (first, length) = read_vint(rest).ok_or_else(cut)?;
            rest = &rest[usize::from(length)..];
            let mut size = i128::from(first);
            frames.push(0..size_of_lace(size)?);
            for _ in 2..count {
                let (raw, length) = read_vint(rest).ok_or_else(cut)?;
                rest = &rest[usize::from(length)..];
                let bias = (1i128 << (7 * u32::from(length) - 1)) - 1;
                size += i128::from(raw) - bias;
                frames.push(0..size_of_lace(size)?);
            }
        }
        0x06 => {}
        // fixed: every frame the same size
        _ => {
            if !rest.len().is_multiple_of(count) {
                return Err(Error::Format(format!(
                    "a block of {} bytes does not split into {count} frames of one size",
                    rest.len()
                )));
            }
            frames.resize(count - 1, 0..rest.len() / count);
        }
    }

    let mut at = laced.len() - rest.len();
    for frame in frames.iter_mut() {
        let end = at.checked_add(frame.end).filter(|&end| end <= laced.len());
        let end = end.ok_or_else(cut)?;
        *frame = at..end;
        at = end;
    }
    frames.push(at..laced.len());

    Ok(())
}

/// A frame size of EBML lacing. Fails for a negative one
fn size_of_lace(size: i128) -> Result<usize, Error> {
    usize::try_from(size).map_err(|_| Error::Format(format!("a laced frame of {size} bytes")))
}
