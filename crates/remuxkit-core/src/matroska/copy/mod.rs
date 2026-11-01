mod attachments;
#[cfg(test)]
mod edits_tests;
#[cfg(test)]
mod video_splice_tests;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::attachments::AttachmentEdits;
use super::ebml::{
    Child, Header, Rebuilt, child, children, first_child, read_uint, read_vint, rebuild,
    rebuild_to_end, uint_child, vint_length, write_element, write_uint, write_uint_like,
    write_vint, write_void,
};
use super::feed::{FeedPart, write_feed_cluster, write_feed_start};
use super::flac::FlacTotals;
use super::id::{self, Id};
use super::index::{CuedBlock, Cues, Found, SEEK_HEAD_SPAN, listed, seek_entries, write_seek_head};
use super::info::{self, BlockSpan, InfoFields, InfoWritten};
use super::splice::{
    EncodedBlock, Placed, PlacementQueue, SplicedBlock, SplicedInto, cluster_at_or_before,
    cluster_in_reach, retimed, write_spliced,
};
use super::tags::{Statistics, TagEdits, Tags};
use super::tracks::{OutputTrack, TrackSet, codec_private};
use super::{Error, Frame, FrameBuf};
use crate::spec::Edit;
use attachments::SourceAttachments;

/// The input is read and the output written through buffers this big
const BUFFER: usize = 1 << 20;

/// Info and Tracks are each followed by a Void of at least this many bytes,
/// so that an edit in place has room to change them
const ROOM: u64 = 1024;

/// The Void after Tracks is this many bytes longer for each spliced audio
/// track. The copy writes Tracks before ffmpeg has written the track's
/// entry, and writes it again into the same bytes at the end. ffmpeg's
/// audio entries take 70 to 113 bytes
const SPLICED_AUDIO_ROOM: u64 = 1024;

/// The Void after Tracks is this many bytes longer for each spliced video
/// track. ffmpeg's entries of x265 tracks take 2.6 to 2.9 KB. Their
/// CodecPrivate holds x265's settings
const SPLICED_VIDEO_ROOM: u64 = 8 * 1024;

/// An element read whole past this size is taken for a damaged size
const MAX_READ: u64 = 1 << 28;

/// The most buffers of written clusters kept to read and rebuild later
/// clusters in
const SPARE_CLUSTER_BUFFERS: usize = 2;

/// A spare cluster buffer larger than this is freed when it holds more
/// than twice the room a cluster needs. Clusters usually take a few MB
const LARGE_CLUSTER_BUFFER: usize = 32 << 20;

/// Holding more than this for frames still to come fails the copy
/// since it indicates a malformed file with keyframes too far apart.
const MAX_HELD: u64 = 1 << 30;

/// The bits of a block's flags that say how its frames are laced. Both
/// are 0 for a block of one frame
const LACED: u8 = 0x06;

/// The longest block head: an eight-byte track number, the timecode and
/// the flags
pub(super) const MAX_BLOCK_HEAD: usize = 8 + 2 + 1;

/// Matroska's TimestampScale where Info gives none: a tick lasts a
/// millisecond
pub(super) const DEFAULT_TIMESTAMP_SCALE: u64 = 1_000_000;

/// A fed audio track with no block for this long has ended. The copy then
/// ends its feed. ffmpeg keeps an encode's last blocks until its feed
/// ends. The clusters those blocks go into are held until then.
///
/// A video track's feed ends with the file. A still picture or a jump in
/// the times leaves a video track without a block for longer than this
const FEED_END_GAP: Duration = Duration::from_secs(10);

/// What the copy changes besides the frames
#[derive(Debug, Clone, Default)]
pub(crate) struct CopyEdits {
    /// The output's tracks in output order. The input's other tracks are
    /// left out: their entries, blocks, cue points, tags, ChapterTrack UIDs
    /// and TrackOperations
    pub(crate) tracks: Vec<OutputTrack>,
    /// The input numbers of the tracks the copy feeds to an encode. The
    /// track a spliced track is made of is fed whether it is listed here
    /// or not
    pub(crate) fed: Vec<u64>,
    /// How a message names each fed track, by its input number
    pub(crate) names: BTreeMap<u64, String>,
    /// The input numbers of the fed tracks whose frames the copy hands
    /// out beside their feed. A carry reads the metadata of each frame
    pub(crate) carried: Vec<u64>,
    pub(crate) drop_chapters: bool,
    pub(crate) title: Edit<String>,
    /// `None` keeps the source's attachments as they are, where they are
    pub(crate) attachments: Option<AttachmentEdits>,
}

/// A block of a rewritten track, handed out for its frame to be replaced
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Block<'a> {
    /// Its number in the source
    pub(crate) track: u64,
    /// The block's place among its track's blocks, from 0, in file order
    pub(crate) decoded: u64,
    /// Its cluster's Timestamp plus its own, in the segment's ticks
    pub(crate) timestamp: u64,
    /// Its track's CodecPrivate, which says how the frame is read
    pub(crate) codec_private: Option<&'a [u8]>,
    /// Its track's CodecID, which names the frame's codec
    pub(crate) codec_id: Option<&'a [u8]>,
    pub(crate) frame: Frame<'a>,
}

/// Where a block handed out and not replaced yet is
#[derive(Debug, Clone, Copy)]
struct Handed {
    /// The number of its held cluster
    cluster: u64,
    /// Where its SimpleBlock or BlockGroup starts in the cluster's data
    at: usize,
}

/// A cluster read and not written yet
struct Cluster {
    /// Counted from 0 in file order
    number: u64,
    /// Its position in the source's Segment. `None` for a cluster the copy
    /// made for spliced blocks
    source: Option<u64>,
    header: Header,
    data: Vec<u8>,
    timestamp: u64,
    /// Where the rewritten tracks' blocks still to hand out start in `data`
    blocks: VecDeque<usize>,
    /// Blocks handed out whose frames have not come back
    waiting: usize,
    /// The new frames, by where their block starts in `data`
    frames: HashMap<usize, FrameBuf>,
    /// The blocks of encoded streams placed in the cluster, in the order
    /// of their placement times
    spliced: Vec<SplicedBlock>,
}

/// What waits to be written, in file order
enum Held {
    Cluster(Cluster),
    /// A top-level element behind a cluster that waits, and its data
    Element(Header, Vec<u8>),
    /// The output's Attachments, streamed from the files when written
    Attachments,
}

impl Cluster {
    /// Whether a block of a rewritten track is still to hand out, or its
    /// new frame still to come back
    fn awaits_frames(&self) -> bool {
        self.has_block_to_hand_out() || self.waiting > 0
    }

    /// Whether a block of a rewritten track is still to hand out
    fn has_block_to_hand_out(&self) -> bool {
        !self.blocks.is_empty()
    }
}

impl Held {
    /// The Timestamp of a held cluster
    fn timestamp(&self) -> Option<u64> {
        match self {
            Held::Cluster(cluster) => Some(cluster.timestamp),
            Held::Element(..) | Held::Attachments => None,
        }
    }

    fn len(&self) -> u64 {
        match self {
            Held::Cluster(cluster) => {
                let spliced: usize = cluster.spliced.iter().map(|b| b.element.len()).sum();
                (cluster.data.len() + spliced) as u64
            }
            Held::Element(header, data) => (header.len() + data.len()) as u64,
            Held::Attachments => 0,
        }
    }
}

/// What the copy knows of an encode that runs beside it
#[derive(Debug, Default)]
struct EncodeState {
    /// The start of the encode's feed is queued
    feed_started: bool,
    /// The time of the first block of the source track the encode reads,
    /// once a cluster with one is read
    first_fed: Option<u64>,
    /// The time of the latest block of that track read so far
    last_fed: Option<u64>,
    /// The track had no block for `FEED_END_GAP`, so the feed has ended
    feed_ended: bool,
    /// The encoded stream has ended, so no block of it is still to come
    ended: bool,
}

/// What the blocks of a spliced track add up to
#[derive(Debug, Default)]
struct SplicedCounts {
    statistics: Statistics,
    /// Of a FLAC track, for its STREAMINFO
    flac: Option<FlacTotals>,
}

/// The Tracks the copy wrote when it met the element. It is written again
/// at the end, into the same bytes, with the entries of the spliced tracks
#[derive(Debug)]
struct TracksWritten {
    /// The source's Tracks
    header: Header,
    data: Vec<u8>,
    /// Where the element starts in the output, once it is written
    at: Option<u64>,
    /// The bytes that the element and the Void after it take
    reserved: u64,
}

/// A Matroska file copied element by element. The blocks of the rewritten
/// tracks are handed out, and their new frames taken back
pub(crate) struct Copier {
    input: BufReader<File>,
    /// Where the input is read up to, as of the last cluster read
    input_position: u64,
    output: BufWriter<File>,
    output_path: PathBuf,
    written: u64,
    /// Where the Segment's header is in the output, to write its size last
    segment_header: u64,
    /// Where the Segment's data starts in the output. The SeekHead's span
    /// comes first
    segment_data: u64,
    /// Where the Segment's data starts in the input
    segment_start: u64,
    /// Where the Segment ends in the input. `None` when it runs to the end
    /// of the file
    segment_end: Option<u64>,
    ended: bool,
    info: InfoFields,
    info_written: Option<InfoWritten>,
    tracks: TrackSet,
    drop_chapters: bool,
    /// `None` when the copy keeps the source's attachments as they are
    attachments: Option<AttachmentEdits>,
    source_attachments: SourceAttachments,
    /// How a message names each fed track, by its input number
    names: BTreeMap<u64, String>,
    /// The fed tracks whose frames go out with their feed parts
    carried: Vec<u64>,
    /// Info, Tracks and Chapters met so far. A later copy is left out
    met: Vec<Id>,
    /// The header that ended a cluster of unknown size, and its position
    pending: Option<(Header, u64)>,
    /// The source's first SeekHead has a CRC-32, so the output SeekHead should too
    seek_head_crc: bool,
    /// The entries of the source's SeekHeads
    seek_entries: Vec<(Id, u64)>,
    /// Where the source's SeekHeads and Cues read so far are
    seek_heads_read: Vec<u64>,
    cues_read: Vec<u64>,
    cues: Cues,
    tags: Tags,
    /// Of the rewritten tracks, by source number
    statistics: HashMap<u64, Statistics>,
    /// When the output's blocks start and end
    span: BlockSpan,
    /// Of each spliced track, by its UID
    spliced: HashMap<u64, SplicedCounts>,
    /// The encodes, each by the source track it reads
    encodes: BTreeMap<u64, EncodeState>,
    /// The feed parts queued since the last `take_feed_parts`
    feed_parts: Vec<FeedPart>,
    /// The source tracks whose feeds ended since the last
    /// `take_ended_feeds`
    ended_feeds: Vec<u64>,
    /// The latest placement time of a block spliced for each spliced
    /// track, by the source track its encode reads and its number in the
    /// encoded stream. A video block that got a new cluster counts at
    /// that cluster's Timestamp when it is later
    latest_spliced: HashMap<(u64, u64), u64>,
    /// The returned blocks of each spliced video track that wait for
    /// their place, by the source track its encode reads and its number
    /// in the encoded stream
    waiting_video: BTreeMap<(u64, u64), PlacementQueue<EncodedBlock>>,
    /// `None` when the output has no spliced track, or before Tracks is met
    tracks_written: Option<TracksWritten>,
    /// The output's elements a SeekHead lists, and where they are
    listed: Vec<(Id, u64)>,
    warnings: Vec<String>,
    /// Clusters wait here in file order until all their new frames are
    /// back. A frame may come back after later blocks are handed out
    held: VecDeque<Held>,
    held_bytes: u64,
    max_held: u64,
    clusters: u64,
    /// Info's, for the seconds a failure names. Spliced blocks are retimed
    /// to it
    timestamp_scale: u64,
    /// By track and decode number
    handed: HashMap<(u64, u64), Handed>,
    /// Blocks handed out so far, by track
    decoded: HashMap<u64, u64>,
    /// The last cluster written, header included, for the next PrevSize
    prev_size: Option<u64>,
    /// The buffers of written clusters, for the next clusters read and
    /// rebuilt
    spare_cluster_buffers: Vec<Vec<u8>>,
}

impl Copier {
    pub(crate) fn open(
        input: &Path,
        output_path: &Path,
        edits: CopyEdits,
    ) -> Result<Copier, Error> {
        let kept = edits.tracks.iter().filter_map(OutputTrack::kept);
        let statistics = kept
            .filter(|track| track.rewritten)
            .map(|track| (track.number, Statistics::default()))
            .collect();
        let tracks = TrackSet::new(edits.tracks, &edits.fed)?;
        let encodes = (tracks.fed())
            .map(|from| (from, EncodeState::default()))
            .collect();
        let mut input = BufReader::with_capacity(BUFFER, File::open(input)?);
        let mut source_attachments = SourceAttachments::default();
        if edits.attachments.is_some() {
            source_attachments = SourceAttachments::find(&mut input)?;
            input.seek(SeekFrom::Start(0))?;
        }

        let mut output = BufWriter::with_capacity(BUFFER, File::create(output_path)?);

        let header = Header::read(&mut input)?
            .filter(|h| h.id == id::EBML)
            .ok_or_else(|| Error::Format("the input is not an EBML file".to_owned()))?;
        let data = read_data(&mut input, header)?;
        let mut head = Vec::new();
        write_ebml_header(&mut head, header, &data)?;

        let segment = Header::read(&mut input)?
            .filter(|h| h.id == id::SEGMENT)
            .ok_or_else(|| Error::Format("no Segment follows the EBML header".to_owned()))?;
        let segment_start = input.stream_position()?;
        let segment_header = head.len() as u64;
        Header::sized_later(id::SEGMENT).write(&mut head);
        let segment_data = head.len() as u64;
        // the SeekHead goes here last
        write_void(&mut head, SEEK_HEAD_SPAN);
        output.write_all(&head)?;

        Ok(Copier {
            input_position: segment_start,
            input,
            output,
            output_path: output_path.to_owned(),
            written: head.len() as u64,
            segment_header,
            segment_data,
            segment_start,
            segment_end: segment.size.map(|size| segment_start + size),
            ended: false,
            info: InfoFields {
                title: edits.title,
                ..InfoFields::new()?
            },
            info_written: None,
            tracks,
            drop_chapters: edits.drop_chapters,
            attachments: edits.attachments,
            source_attachments,
            names: edits.names,
            carried: edits.carried,
            met: Vec::new(),
            pending: None,
            seek_head_crc: false,
            seek_entries: Vec::new(),
            seek_heads_read: Vec::new(),
            cues_read: Vec::new(),
            cues: Cues::default(),
            tags: Tags::default(),
            statistics,
            span: BlockSpan::default(),
            spliced: HashMap::new(),
            encodes,
            feed_parts: Vec::new(),
            ended_feeds: Vec::new(),
            latest_spliced: HashMap::new(),
            waiting_video: BTreeMap::new(),
            tracks_written: None,
            listed: Vec::new(),
            warnings: Vec::new(),
            held: VecDeque::new(),
            held_bytes: 0,
            max_held: MAX_HELD,
            clusters: 0,
            timestamp_scale: DEFAULT_TIMESTAMP_SCALE,
            handed: HashMap::new(),
            decoded: HashMap::new(),
            prev_size: None,
            spare_cluster_buffers: Vec::new(),
        })
    }

    /// The next block of a rewritten track. Reads clusters until one has a
    /// block to hand out. `None` at the end of the input
    pub(crate) fn next(&mut self) -> Result<Option<Block<'_>>, Error> {
        let has_block =
            |held: &Held| matches!(held, Held::Cluster(cluster) if cluster.has_block_to_hand_out());
        while !self.held.iter().any(has_block) {
            if !self.read_next_cluster()? {
                return Ok(None);
            }
        }

        self.next_block()
    }

    /// The next block of a rewritten track in the clusters read so far.
    /// `None` once each of their blocks is handed out
    pub(crate) fn next_block(&mut self) -> Result<Option<Block<'_>>, Error> {
        let found = self.held.iter_mut().find_map(|held| match held {
            Held::Cluster(cluster) => Some((cluster.blocks.pop_front()?, cluster)),
            Held::Element(..) | Held::Attachments => None,
        });
        let Some((at, cluster)) = found else {
            return Ok(None);
        };

        cluster.waiting += 1;
        let data = block_data(&child(&cluster.data, at)?)?;
        let head = block_head(data)?;
        let decoded = self.decoded.entry(head.track).or_default();
        let codec = self.tracks.frame_codec(head.track);
        let block = Block {
            track: head.track,
            decoded: *decoded,
            timestamp: cluster
                .timestamp
                .saturating_add_signed(head.timecode.into()),
            codec_private: codec.and_then(|codec| codec.codec_private.as_deref()),
            codec_id: codec.and_then(|codec| codec.codec_id.as_deref()),
            frame: &data[head.length..],
        };
        *decoded += 1;
        let handed = Handed {
            cluster: cluster.number,
            at,
        };
        self.handed.insert((block.track, block.decoded), handed);

        Ok(Some(block))
    }

    /// The new frame of block `decoded` of track `track`, counted in file
    /// order. A block not handed out, or replaced already, fails
    pub(crate) fn replace(
        &mut self,
        track: u64,
        decoded: u64,
        frame: FrameBuf,
    ) -> Result<(), Error> {
        let Some(handed) = self.handed.remove(&(track, decoded)) else {
            return Err(Error::Format(format!(
                "block {decoded} of track {track} was not handed out, or was replaced already"
            )));
        };

        let cluster = self
            .held
            .iter_mut()
            .find_map(|held| match held {
                Held::Cluster(cluster) if cluster.number == handed.cluster => Some(cluster),
                _ => None,
            })
            .expect("a block handed out waits in its cluster");
        cluster.frames.insert(handed.at, frame);
        cluster.waiting -= 1;
        Ok(())
    }

    /// Takes `entry`, the data of the entry that track `number` has in the
    /// encoded stream of source track `from`. The copy makes the track's
    /// entry in the output of it. A track the output does not take fails
    pub(crate) fn take_encoded_entry(
        &mut self,
        from: u64,
        number: u64,
        entry: &[u8],
    ) -> Result<(), Error> {
        let (uid, is_flac) = self.tracks.take_encoded_entry(from, number, entry)?;
        let counts = self.spliced.entry(uid).or_default();
        counts.flac = is_flac.then(FlacTotals::default);

        Ok(())
    }

    /// The feed parts queued since the last call, in the order to write
    /// them. Each feed is a Matroska stream, and starts with the first
    /// cluster the copy reads
    pub(crate) fn take_feed_parts(&mut self) -> Vec<FeedPart> {
        std::mem::take(&mut self.feed_parts)
    }

    /// The source tracks whose feeds ended since the last call. A feed
    /// ends once its track has had no block for `FEED_END_GAP`. A feed
    /// still open at the end of the input is not listed. It ends with the
    /// input
    pub(crate) fn take_ended_feeds(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.ended_feeds)
    }

    /// Takes `block`, a block of the encoded stream of source track
    /// `from`, for the output. An audio block goes into the held cluster
    /// of its time, and is written with that cluster. A video block first
    /// waits for the 16 blocks that follow it. A block of a track the
    /// output does not take fails
    pub(crate) fn splice(&mut self, from: u64, block: EncodedBlock) -> Result<(), Error> {
        let Some(output) = self.tracks.spliced_output(from, block.track) else {
            return Err(Error::Format(format!(
                "the encode of track {from} wrote a block of track {}, which the output does not \
                 take",
                block.track
            )));
        };
        let scale = self.timestamp_scale;
        let time = match block.exact_time {
            Some(time) => time,
            None => retimed(block.ticks, block.timestamp_scale, scale),
        };

        let element = child(&block.element, 0)?;
        let frame = block.frame()?;
        let duration = match block_duration(&element)? {
            Some(ticks) => Duration::from_nanos(ticks.saturating_mul(block.timestamp_scale)),
            None => output.default_duration,
        };
        let starts = Duration::from_nanos(time.saturating_mul(scale));
        self.count_spliced(output.uid, starts, duration, frame)?;

        let placed = match output.is_video {
            true => {
                let queue = self.waiting_video.entry((from, block.track)).or_default();
                queue.push(time, block)
            }
            false => Some(Placed {
                placement: time,
                time,
                block,
            }),
        };

        match placed {
            Some(placed) => self.place_spliced(from, placed),
            None => Ok(()),
        }
    }

    /// Puts a spliced block of the encoded stream of source track `from`
    /// into the held cluster it belongs in. It is written with that
    /// cluster
    fn place_spliced(&mut self, from: u64, placed: Placed<EncodedBlock>) -> Result<(), Error> {
        let Placed {
            placement,
            time,
            block,
        } = placed;
        let Some(output) = self.tracks.spliced_output(from, block.track) else {
            unreachable!("`splice` takes only the blocks of a track the output takes");
        };
        let scale = self.timestamp_scale;

        let clusters =
            (self.held.iter().enumerate()).filter_map(|(at, held)| Some((at, held.timestamp()?)));
        let into = match output.is_video {
            true => cluster_at_or_before(clusters, placement, time),
            false => cluster_in_reach(clusters, time),
        };
        let (at, timecode) = self.make_cluster_if_new(into);
        let is_video_keyframe = output.is_video && is_keyframe(&child(&block.element, 0)?)?;
        let mut written = Vec::with_capacity(block.element.len() + 8);
        write_spliced(&mut written, &block, output.number, timecode, scale)?;
        self.held_bytes += written.len() as u64;
        let Held::Cluster(cluster) = &mut self.held[at] else {
            unreachable!("`make_cluster_if_new` gives the place of a cluster");
        };
        let after = cluster
            .spliced
            .partition_point(|b| b.placement <= placement);
        let spliced = SplicedBlock {
            placement,
            time,
            track: output.number,
            is_video_keyframe,
            element: written,
        };
        cluster.spliced.insert(after, spliced);

        // a new cluster for a video block can start after the block's
        // placement time. No later block of the track may be placed
        // before that cluster's Timestamp
        let earliest_next_placement = match output.is_video {
            true => placement.max(cluster.timestamp),
            false => placement,
        };
        if let Some(queue) = self.waiting_video.get_mut(&(from, block.track)) {
            queue.place_no_earlier_than(earliest_next_placement);
        }

        let latest = self.latest_spliced.entry((from, block.track)).or_default();
        *latest = (*latest).max(earliest_next_placement);

        self.check_held()
    }

    /// Places the video blocks that still wait for the blocks that follow
    /// them. `from` is the source track whose encoded stream has ended.
    /// With `from` as `None`, the waiting blocks of every encode are
    /// placed
    fn place_waiting_video(&mut self, from: Option<u64>) -> Result<(), Error> {
        let tracks: Vec<(u64, u64)> = (self.waiting_video.keys().copied())
            .filter(|(source, _)| from.is_none_or(|from| *source == from))
            .collect();
        for (source, number) in tracks {
            let queue = &(source, number);
            while let Some(placed) =
                (self.waiting_video.get_mut(queue)).and_then(PlacementQueue::pop)
            {
                self.place_spliced(source, placed)?;
            }
        }

        Ok(())
    }

    /// Notes that the encoded stream of source track `from` has ended. Its
    /// video blocks that still wait are placed. No cluster waits for a
    /// block of the stream from here on
    pub(crate) fn note_encode_ended(&mut self, from: u64) -> Result<(), Error> {
        self.place_waiting_video(Some(from))?;
        if let Some(encode) = self.encodes.get_mut(&from) {
            encode.ended = true;
        }

        Ok(())
    }

    /// The place in `held` and the block's timecode for `into`. For a
    /// `SplicedInto::NewCluster`, the cluster is made here and inserted
    /// into `held` at that place
    fn make_cluster_if_new(&mut self, into: SplicedInto) -> (usize, i16) {
        let (at, timestamp, timecode) = match into {
            SplicedInto::Held { at, timecode } => return (at, timecode),
            SplicedInto::NewCluster {
                at,
                timestamp,
                timecode,
            } => (at, timestamp, timecode),
        };

        let mut data = Vec::new();
        write_uint(&mut data, id::TIMESTAMP, timestamp);
        let cluster = Cluster {
            // no block of it is handed out, so its number is never looked up
            number: u64::MAX,
            source: None,
            header: Header::new(id::CLUSTER, 0),
            data,
            timestamp,
            blocks: VecDeque::new(),
            waiting: 0,
            frames: HashMap::new(),
            spliced: Vec::new(),
        };
        let held = Held::Cluster(cluster);
        self.held_bytes += held.len();
        self.held.insert(at, held);

        (at, timecode)
    }

    /// Counts a block of the spliced track `uid`, for the track's
    /// statistics. `time` is the block's time in the Segment
    fn count_spliced(
        &mut self,
        uid: u64,
        time: Duration,
        duration: Duration,
        frame: Frame,
    ) -> Result<(), Error> {
        let counts = self.spliced.entry(uid).or_default();
        let mut duration = duration;
        if let Some(flac) = &mut counts.flac
            && let Some(lasts) = flac.add(frame)?
            && duration.is_zero()
        {
            duration = lasts;
        }
        counts.statistics.add(time, duration, frame.len() as u64);
        self.span.add(time, duration);

        Ok(())
    }

    /// Where the input is read up to, as of the last cluster read
    pub(crate) fn input_position(&self) -> u64 {
        self.input_position
    }

    /// The nanoseconds one tick of the input lasts. The output's ticks
    /// last as long
    pub(crate) fn timestamp_scale(&self) -> u64 {
        self.timestamp_scale
    }

    /// The CodecPrivate of the entry of source track `from`, a track an
    /// encode reads. `None` before Tracks is read, and for an entry
    /// without one
    pub(crate) fn fed_codec_private(&self, from: u64) -> Result<Option<&[u8]>, Error> {
        match self.tracks.fed_entry(from) {
            Some(entry) => codec_private(entry),
            None => Ok(None),
        }
    }

    /// Copies what is left and writes the Cues and the Tags, then the
    /// SeekHead and the Segment's size. A block handed out and not
    /// replaced, or one never handed out, fails. A spliced track without a
    /// block fails.
    pub(crate) fn finish(mut self) -> Result<Vec<String>, Error> {
        if let Some((track, decoded)) = self.handed.keys().min() {
            return Err(Error::Format(format!(
                "block {decoded} of track {track} was never replaced"
            )));
        }
        // `finish` runs after every encoded stream has ended, so no cluster
        // waits for an encode
        self.place_waiting_video(None)?;
        for encode in self.encodes.values_mut() {
            encode.ended = true;
        }

        if let Some(Block { track, decoded, .. }) = self.next()? {
            return Err(Error::Format(format!(
                "block {decoded} of track {track} was never handed out"
            )));
        }
        self.flush()?;
        for (from, number) in self.tracks.spliced_tracks() {
            if !self.latest_spliced.contains_key(&(from, number)) {
                return Err(Error::Format(format!(
                    "the encode of track {from} wrote no block of its track {number}"
                )));
            }
        }

        let mut cues = Vec::new();
        if self.cues.write(&mut cues)? {
            self.note(id::CUES);
            self.write(&cues)?;
        }
        let rewritten = (self.statistics.iter())
            .filter_map(|(number, statistics)| Some((self.tracks.uid(*number)?, *statistics)));
        let spliced = (self.spliced.iter()).map(|(uid, counts)| (*uid, counts.statistics));
        if self.attachments.is_some() && !self.source_attachments.placed {
            return Err(Error::Format(
                "the source has no Tracks to put the attachments after".to_owned(),
            ));
        }

        let attachment_uids: Option<HashSet<u64>> =
            (self.attachments.as_ref()).map(|edits| edits.kept.iter().copied().collect());
        let edits = TagEdits {
            output_uids: self.tracks.uids(),
            drop_chapters: self.drop_chapters,
            attachment_uids: attachment_uids.as_ref(),
            statistics: rewritten.chain(spliced).collect(),
            spliced: self.tracks.spliced_uids(),
            date: self.info.date,
        };
        let mut tags = Vec::new();
        if self.tags.write(&mut tags, &edits)? {
            self.note(id::TAGS);
            self.write(&tags)?;
        }

        self.write_spliced_tracks()?;
        if let Some(written) = &self.info_written {
            let scale = self.timestamp_scale;
            written.write_again(&mut self.output, &self.info, &self.span, scale)?;
        }

        let mut seek_head = Vec::new();
        write_seek_head(&mut seek_head, &self.listed, self.seek_head_crc)?;
        self.output.seek(SeekFrom::Start(self.segment_data))?;
        self.output.write_all(&seek_head)?;

        let mut header = Vec::new();
        let size = self.written - self.segment_data;
        Header::sized_later(id::SEGMENT)
            .resized(size)
            .write(&mut header);
        self.output.seek(SeekFrom::Start(self.segment_header))?;
        self.output.write_all(&header)?;
        self.output.flush()?;

        self.check_seek_head()?;
        Ok(self.warnings)
    }

    /// Writes Tracks again where the copy first wrote it, now with the
    /// entries of the spliced tracks. The Void after it takes the rest of
    /// the bytes reserved for Tracks and its first Void
    fn write_spliced_tracks(&mut self) -> Result<(), Error> {
        if self.tracks.spliced_count() == 0 {
            return Ok(());
        }

        let Some(TracksWritten {
            header,
            data,
            at: Some(at),
            reserved,
        }) = &self.tracks_written
        else {
            return Err(Error::Format(
                "the source has no Tracks to add the encoded tracks to".to_owned(),
            ));
        };
        let flac_totals: HashMap<u64, FlacTotals> = (self.spliced.iter())
            .filter_map(|(uid, counts)| Some((*uid, counts.flac?)))
            .collect();
        let mut bytes = Vec::new();
        self.tracks
            .write_tracks(&mut bytes, *header, data, Some(&flac_totals))?;

        // a Void takes two bytes at least
        match reserved.checked_sub(bytes.len() as u64) {
            Some(0) => {}
            Some(rest @ 2..) => write_void(&mut bytes, rest as usize),
            Some(_) | None => {
                return Err(Error::Format(format!(
                    "Tracks with the encoded tracks takes {} bytes, more than the {reserved} \
                     reserved for it",
                    bytes.len()
                )));
            }
        }

        self.output.seek(SeekFrom::Start(*at))?;
        self.output.write_all(&bytes)?;

        Ok(())
    }

    /// Reads the SeekHead written back: each entry must land on its element
    fn check_seek_head(&self) -> Result<(), Error> {
        let mut output = BufReader::new(File::open(&self.output_path)?);
        output.seek(SeekFrom::Start(self.segment_data))?;
        let Some(header) = Header::read(&mut output)?.filter(|h| h.id == id::SEEK_HEAD) else {
            return Ok(());
        };

        let data = read_data(&mut output, header)?;
        for (target, position) in seek_entries(&data)? {
            output.seek(SeekFrom::Start(self.segment_data + position))?;
            if !Header::read(&mut output)?.is_some_and(|h| h.id == target) {
                return Err(Error::Format(format!(
                    "the SeekHead written puts {target:#x} at {position}, where it is not"
                )));
            }
        }
        Ok(())
    }

    /// Copies top-level elements until a cluster is read and held. First
    /// writes what is held, up to the first cluster that waits for a frame
    /// or an encoded block. `false` at the end of the Segment
    pub(crate) fn read_next_cluster(&mut self) -> Result<bool, Error> {
        self.flush()?;
        while let Some((header, at)) = self.next_header()? {
            match header.id {
                id::CLUSTER => {
                    if self.clusters == 0 {
                        self.read_listed()?;
                    }
                    let cluster = self.read_cluster(header, at)?;
                    self.input_position = self.input.stream_position()?;
                    self.hold(Held::Cluster(cluster))?;
                    return Ok(true);
                }
                id::SEGMENT => {
                    return Err(Error::Format("the file has a second Segment".to_owned()));
                }
                id::SEEK_HEAD if self.clusters == 0 => {
                    let data = read_data(&mut self.input, header)?;
                    let read = self.read_seek_head(at, &data);
                    self.leave_out_damaged(id::SEEK_HEAD, at, read)?;
                }
                id::SEEK_HEAD => self.skip(header)?,
                id::CUES => self.cues_met(header, at)?,
                id::ATTACHMENTS if self.attachments.is_some() => {
                    self.attachments_met(header, at)?
                }
                id::TAGS => {
                    let data = read_data(&mut self.input, header)?;
                    self.tags.read(header, &data)?;
                }
                _ => self.pass_element(header)?,
            }
        }

        Ok(false)
    }

    /// Follows the SeekHeads' entries for SeekHeads and Cues not read yet,
    /// before the first cluster goes out. An entry whose element is not
    /// there is passed over with a warning
    fn read_listed(&mut self) -> Result<(), Error> {
        let back = self.input.stream_position()?;
        let mut next = 0;
        while let Some(&(target, position)) = self.seek_entries.get(next) {
            next += 1;
            let read = match target {
                id::SEEK_HEAD => self.seek_heads_read.contains(&position),
                id::CUES => self.cues_read.contains(&position),
                id::INFO | id::TRACKS => self.met.contains(&target),
                _ => continue,
            };
            if read {
                continue;
            }

            self.input
                .seek(SeekFrom::Start(self.segment_start + position))?;
            let found = Header::read(&mut self.input).ok().flatten();
            let Some(header) = found.filter(|h| h.id == target) else {
                self.warnings.push(format!(
                    "the source's SeekHead puts element {target:#x} at {position}, where it is not"
                ));
                continue;
            };
            if target == id::CUES {
                self.cues_read.push(position);
            }
            let read = read_data(&mut self.input, header).and_then(|data| match target {
                id::SEEK_HEAD => self.read_seek_head(position, &data),
                id::CUES => self.cues.read(header, &data),
                id::INFO => timestamp_scale(&data).map(|scale| self.timestamp_scale = scale),
                _ => self.tracks.read_tracks(&data),
            });
            match target {
                id::SEEK_HEAD | id::CUES => self.leave_out_damaged(target, position, read)?,
                _ => read?,
            }
        }

        self.input.seek(SeekFrom::Start(back))?;
        Ok(())
    }

    /// Takes a source SeekHead's entries. The output gets its own SeekHead
    fn read_seek_head(&mut self, at: u64, data: &[u8]) -> Result<(), Error> {
        let first = self.seek_heads_read.is_empty();
        self.seek_heads_read.push(at);
        let entries = seek_entries(data)?;
        if first {
            let crc = children(data)?.first().map(|c| c.header.id);
            self.seek_head_crc = crc == Some(id::CRC_32);
        }

        self.seek_entries.extend(entries);
        Ok(())
    }

    /// `read` of the source's SeekHead or Cues at `at`. One that cannot be
    /// read is left out with a warning, since it doesn't affect the final
    /// output's correctness.
    fn leave_out_damaged(&mut self, id: Id, at: u64, read: Result<(), Error>) -> Result<(), Error> {
        match read {
            Err(Error::Format(reason)) => {
                let name = if id == id::CUES { "Cues" } else { "SeekHead" };
                self.warnings.push(format!(
                    "the source's {name} at {at} is damaged and left out: {reason}"
                ));
                Ok(())
            }
            read => read,
        }
    }

    /// Reads Cues met before the clusters, to write them after. Cues after
    /// the clusters were read up front if a SeekHead lists them, and are
    /// left out if none does: the blocks they name are written already
    fn cues_met(&mut self, header: Header, at: u64) -> Result<(), Error> {
        if self.cues_read.contains(&at) {
            return self.skip(header);
        }
        if self.clusters > 0 {
            self.warnings.push(
                "the source has Cues after its clusters that no SeekHead lists, \
                 which the copy leaves out"
                    .to_owned(),
            );
            return self.skip(header);
        }

        let data = read_data(&mut self.input, header)?;
        self.cues_read.push(at);
        let read = self.cues.read(header, &data);
        self.leave_out_damaged(id::CUES, at, read)
    }

    fn skip(&mut self, header: Header) -> Result<(), Error> {
        let size = header.size.ok_or_else(|| unknown_size(header.id))?;
        let size = i64::try_from(size).map_err(|_| too_large(header.id, MAX_READ))?;
        self.input.seek_relative(size)?;
        Ok(())
    }

    /// Remembers where the output has a top-level element a SeekHead lists
    fn note(&mut self, id: Id) {
        if listed(id) {
            self.listed.push((id, self.written - self.segment_data));
        }
    }

    /// Copies `header`'s element, or holds it when a cluster before it waits.
    /// A later Info, Tracks or Chapters is left out, and so are dropped
    /// chapters. Info and Tracks get room after them
    fn pass_element(&mut self, header: Header) -> Result<(), Error> {
        if matches!(header.id, id::INFO | id::TRACKS | id::CHAPTERS) {
            if self.met.contains(&header.id) || (header.id == id::CHAPTERS && self.drop_chapters) {
                return self.skip(header);
            }
            self.met.push(header.id);
        } else if self.held.is_empty() {
            return self.copy_element(header);
        }

        let data = read_data(&mut self.input, header)?;
        match header.id {
            id::INFO => self.timestamp_scale = timestamp_scale(&data)?,
            id::TRACKS => {
                self.tracks.read_tracks(&data)?;
                if self.tracks.spliced_count() > 0 {
                    self.tracks_written = Some(TracksWritten {
                        header,
                        data: data.clone(),
                        at: None,
                        reserved: 0,
                    });
                }
            }
            _ => {}
        }
        self.place(header, data)?;
        match header.id {
            id::INFO => self.room(ROOM).map(|_| ()),
            id::TRACKS => {
                let video = self.tracks.spliced_video_count() as u64;
                let audio = self.tracks.spliced_count() as u64 - video;
                let spliced_room = SPLICED_AUDIO_ROOM * audio
                    + SPLICED_VIDEO_ROOM * video
                    + self.tracks.spliced_edits_len();
                let room = self.room(ROOM + spliced_room)?;
                if let Some(written) = &mut self.tracks_written {
                    written.reserved += room;
                }

                self.place_attachments()
            }
            _ => Ok(()),
        }
    }

    /// Writes `header`'s element, or holds it when a cluster before it waits
    fn place(&mut self, header: Header, data: Vec<u8>) -> Result<(), Error> {
        match self.held.is_empty() {
            true => self.write_element(header, &data),
            false => self.hold(Held::Element(header, data)),
        }
    }

    /// A Void of `length` bytes. If a source already has enough room,
    /// it is left in place. Returns the bytes the Void takes
    fn room(&mut self, length: u64) -> Result<u64, Error> {
        if let Some((header, at)) = self.next_header()? {
            let found = header.size.map(|size| header.len() as u64 + size);
            match (header.id, found) {
                (id::VOID, Some(found)) if found >= length => {
                    self.pending = Some((header, at));
                    return Ok(found);
                }
                (id::VOID, Some(_)) => self.skip(header)?,
                _ => self.pending = Some((header, at)),
            }
        }

        // the Void's size takes two bytes up to 16 KB, and eight past that
        let size_length: u8 = if length - 3 < (1 << 14) - 1 { 2 } else { 8 };
        let size = length - 1 - u64::from(size_length);
        let void = Header {
            id: id::VOID,
            size: Some(size),
            size_length,
        };
        self.place(void, vec![0; size as usize])?;

        Ok(length)
    }

    /// Queues `held` to be written in file order. Past `max_held` the copy
    /// fails
    fn hold(&mut self, held: Held) -> Result<(), Error> {
        self.held_bytes += held.len();
        self.held.push_back(held);

        self.check_held()
    }

    /// Fails when more than `max_held` bytes wait to be written. The error
    /// names what the first held cluster waits for. That is the frames of
    /// a rewritten track or the blocks of an encode
    fn check_held(&self) -> Result<(), Error> {
        if self.held_bytes <= self.max_held {
            return Ok(());
        }

        let mut timestamps = self.held.iter().filter_map(Held::timestamp);
        let first = timestamps.next().unwrap_or_default();
        let span = timestamps
            .next_back()
            .unwrap_or(first)
            .saturating_sub(first);
        let span = Duration::from_nanos(span.saturating_mul(self.timestamp_scale));
        let secs = span.as_secs_f64();
        let megabytes = self.max_held >> 20;
        let awaits_frames = matches!(
            self.held.front(),
            Some(Held::Cluster(cluster)) if cluster.awaits_frames()
        );
        Err(Error::Format(match self.awaited_encode() {
            Some(from) if !awaits_frames => format!(
                "the encode of {} is {secs:.1} s behind, with over {megabytes} MB of the file \
                 held",
                fed_name(&self.names, from)
            ),
            _ => format!(
                "frames {secs:.1} s back are still to come, with over {megabytes} MB of the \
                 file held: the track's keyframes are too far apart"
            ),
        }))
    }

    /// The source track of an encode that may still return a block for the
    /// first held cluster. `None` when no encode does.
    ///
    /// A cluster ends where the next one starts. An encode may still return
    /// a block for it when three things hold. The track the encode reads
    /// has started by the cluster's end, a tick of rounding allowed. The
    /// encoded stream has not ended. And no block at or after the
    /// cluster's end is spliced yet for a track of that stream. The last
    /// cluster read has no known end, so it waits for every encode that
    /// has started
    fn awaited_encode(&self) -> Option<u64> {
        let mut clusters = self.held.iter().filter_map(Held::timestamp);
        clusters.next()?;
        let end = clusters.next();
        let tracks = self.tracks.spliced_tracks();

        self.encodes.iter().find_map(|(from, encode)| {
            if encode.ended {
                return None;
            }
            let first_fed = encode.first_fed?;
            let Some(end) = end else {
                return Some(*from);
            };
            if first_fed > end.saturating_add(1) {
                return None;
            }

            let mut of_encode = tracks.iter().filter(|(of, _)| of == from);
            let behind = |track| {
                self.latest_spliced
                    .get(track)
                    .is_none_or(|time| *time < end)
            };
            of_encode.any(behind).then_some(*from)
        })
    }

    /// Writes what is held from the front, up to the first cluster with a
    /// block still to hand out, a frame still to come back, or a block of
    /// an encode still to come
    fn flush(&mut self) -> Result<(), Error> {
        while let Some(front) = self.held.front() {
            if let Held::Cluster(cluster) = front
                && (cluster.awaits_frames() || self.awaited_encode().is_some())
            {
                break;
            }

            let held = self.held.pop_front().expect("the front is there");
            self.held_bytes -= held.len();
            match held {
                Held::Cluster(cluster) => self.write_cluster(cluster)?,
                Held::Element(header, data) => self.write_element(header, &data)?,
                Held::Attachments => self.write_attachments()?,
            }
        }

        Ok(())
    }

    /// The next header inside the Segment, and its position there. `None`
    /// once the Segment ends
    fn next_header(&mut self) -> Result<Option<(Header, u64)>, Error> {
        if let Some(pending) = self.pending.take() {
            return Ok(Some(pending));
        }
        if self.ended {
            return Ok(None);
        }

        let at = self.input.stream_position()?;
        if self.segment_end.is_some_and(|end| at >= end) {
            self.ended = true;
            self.after_segment()?;
            return Ok(None);
        }
        let Some(header) = Header::read(&mut self.input)? else {
            if self.segment_end.is_some() {
                return Err(Error::Format("the file ends before its Segment".to_owned()));
            }
            self.ended = true;
            return Ok(None);
        };

        let end = header.size.map(|size| at + header.len() as u64 + size);
        if let (Some(end), Some(segment_end)) = (end, self.segment_end)
            && end > segment_end
        {
            return Err(Error::Format(format!(
                "element {:#x} runs past the Segment",
                header.id
            )));
        }
        Ok(Some((header, at - self.segment_start)))
    }

    /// What follows the Segment is left out. A second Segment fails, and
    /// anything but Voids is a warning
    fn after_segment(&mut self) -> Result<(), Error> {
        loop {
            let at = self.input.stream_position()?;
            let header = match Header::read(&mut self.input) {
                Ok(None) => return Ok(()),
                Ok(Some(header)) => Some(header),
                // bytes that are no element
                Err(Error::Format(_)) => None,
                Err(error) => return Err(error),
            };

            match header {
                Some(header) if header.id == id::SEGMENT => {
                    return Err(Error::Format("the file has a second Segment".to_owned()));
                }
                Some(header) if header.id == id::VOID && header.size.is_some() => {
                    self.skip(header)?;
                }
                _ => {
                    let left = self.input.get_ref().metadata()?.len().saturating_sub(at);
                    self.warnings.push(format!(
                        "the source has {left} bytes after its Segment, which the copy leaves out"
                    ));
                    return Ok(());
                }
            }
        }
    }

    fn copy_element(&mut self, header: Header) -> Result<(), Error> {
        let size = header.size.ok_or_else(|| unknown_size(header.id))?;
        self.note(header.id);
        let mut bytes = Vec::new();
        header.write(&mut bytes);
        self.write(&bytes)?;

        let copied = io::copy(&mut (&mut self.input).take(size), &mut self.output)?;
        self.written += copied;
        if copied < size {
            return Err(cut_short(header.id));
        }
        Ok(())
    }

    /// A buffer of a written cluster for `len` bytes, or a new one. A kept
    /// buffer larger than `LARGE_CLUSTER_BUFFER` and more than twice `len`
    /// is freed instead. The buffer of one far larger cluster then does not
    /// stay for the rest of the copy
    fn spare_cluster_buffer(&mut self, len: usize) -> Vec<u8> {
        match self.spare_cluster_buffers.pop() {
            Some(buffer) if buffer.capacity() <= (2 * len).max(LARGE_CLUSTER_BUFFER) => buffer,
            _ => Vec::new(),
        }
    }

    fn read_cluster(&mut self, header: Header, source: u64) -> Result<Cluster, Error> {
        let data = match header.size {
            Some(size) => {
                let buffer = self.spare_cluster_buffer(size as usize);
                read_data_into(&mut self.input, header, buffer)?
            }
            None => self.read_unsized_cluster()?,
        };

        let mut timestamp = None;
        let mut blocks = VecDeque::new();
        // the blocks of each track an encode reads, and their timecodes
        let mut fed_blocks: HashMap<u64, Vec<Child>> = HashMap::new();
        let mut fed_timecodes = Vec::new();
        for child in children(&data)? {
            match child.header.id {
                id::TIMESTAMP => timestamp = Some(read_uint(child.data)?),
                id::SIMPLE_BLOCK | id::BLOCK_GROUP => {
                    let head = block_head(block_data(&child)?)?;
                    if self.encodes.contains_key(&head.track) {
                        fed_blocks.entry(head.track).or_default().push(child);
                        fed_timecodes.push((head.track, head.timecode));
                    }
                    if !self.tracks.rewritten(head.track) {
                        continue;
                    }
                    refuse_laced(&head)?;
                    blocks.push_back(child.at);
                }
                _ => {}
            }
        }

        let timestamp =
            timestamp.ok_or_else(|| Error::Format("a cluster has no Timestamp".to_owned()))?;
        for (track, timecode) in fed_timecodes {
            let time = timestamp.saturating_add_signed(timecode.into());
            let Some(encode) = self.encodes.get_mut(&track) else {
                continue;
            };
            if encode.feed_ended {
                return Err(Error::Format(format!(
                    "{} resumes after more than {} s without a block",
                    fed_name(&self.names, track),
                    FEED_END_GAP.as_secs()
                )));
            }

            encode.first_fed = Some(encode.first_fed.map_or(time, |first| first.min(time)));
            encode.last_fed = Some(encode.last_fed.map_or(time, |last| last.max(time)));
        }

        // after the cluster's own blocks are counted, so a track with a
        // block in this cluster is not quiet
        self.end_quiet_feeds(timestamp);
        self.queue_feed_parts(timestamp, &fed_blocks)?;

        let number = self.clusters;
        self.clusters += 1;
        Ok(Cluster {
            number,
            source: Some(source),
            header,
            timestamp,
            data,
            blocks,
            waiting: 0,
            frames: HashMap::new(),
            spliced: Vec::new(),
        })
    }

    /// Ends the feed of each audio track that has had no block for more
    /// than `FEED_END_GAP`. `timestamp` is the Timestamp of the cluster
    /// read last. A track with no block yet keeps its feed, and so does a
    /// video track
    fn end_quiet_feeds(&mut self, timestamp: u64) {
        let gap = FEED_END_GAP.as_nanos() / u128::from(self.timestamp_scale.max(1));
        let gap = u64::try_from(gap).unwrap_or(u64::MAX);
        for (track, encode) in &mut self.encodes {
            let quiet = encode
                .last_fed
                .is_some_and(|last| timestamp > last.saturating_add(gap));
            if quiet && !encode.feed_ended && !self.tracks.fed_is_video(*track) {
                encode.feed_ended = true;
                self.ended_feeds.push(*track);
            }
        }
    }

    /// Queues the feed part of each encode for a cluster at `timestamp`.
    /// `fed_blocks` holds the cluster's blocks of each track an encode
    /// reads. Every feed starts with the first cluster read, whether its
    /// track has a block there or not. An encode whose track starts late
    /// then has a stream to open
    fn queue_feed_parts(
        &mut self,
        timestamp: u64,
        fed_blocks: &HashMap<u64, Vec<Child>>,
    ) -> Result<(), Error> {
        for (track, encode) in &mut self.encodes {
            let mut bytes = Vec::new();
            if !encode.feed_started {
                let entry = self.tracks.fed_entry(*track).ok_or_else(|| {
                    Error::Format("the source has no Tracks before its first cluster".to_owned())
                })?;
                write_feed_start(&mut bytes, self.timestamp_scale, entry)?;
                encode.feed_started = true;
            }

            let blocks = fed_blocks.get(track).map(Vec::as_slice).unwrap_or_default();
            if !blocks.is_empty() {
                write_feed_cluster(&mut bytes, timestamp, blocks)?;
            }

            let frames = match self.carried.contains(track) {
                true => carried_frames(timestamp, blocks)?,
                false => Vec::new(),
            };
            if !bytes.is_empty() {
                self.feed_parts.push(FeedPart {
                    from: *track,
                    bytes,
                    block_count: blocks.len() as u64,
                    frames,
                });
            }
        }

        Ok(())
    }

    /// The children of a cluster of unknown size, up to the first element
    /// that cannot be one
    fn read_unsized_cluster(&mut self) -> Result<Vec<u8>, Error> {
        let mut data = Vec::new();
        while let Some((header, at)) = self.next_header()? {
            if ends_cluster(header.id) {
                self.pending = Some((header, at));
                break;
            }
            header.write(&mut data);
            data.extend(read_data(&mut self.input, header)?);
            if data.len() as u64 > MAX_READ {
                return Err(too_large(id::CLUSTER, MAX_READ));
            }
        }

        Ok(data)
    }

    /// `cluster` with its new frames and track numbers, and its Position
    /// and PrevSize true. Where its cued blocks went goes to the Cues, and
    /// its rewritten blocks to the statistics. Each spliced block placed
    /// in it goes before the first of its own blocks that starts later. A
    /// cluster left without a block is left out
    fn write_cluster(&mut self, cluster: Cluster) -> Result<(), Error> {
        let position = self.written - self.segment_data;
        let cued = cluster.source.filter(|source| self.cues.names(*source));
        let prev_size = self.prev_size;
        let scale = self.timestamp_scale;
        // without a video track to seek by, the first block each spliced
        // track has in the cluster gets a cue point
        let cue_first_blocks = !self.tracks.has_video();
        let mut number = 0;

        // each cued block, and where it went
        let mut found = Vec::new();
        let mut ranks: HashMap<(u64, u64), usize> = HashMap::new();
        // the cue points of the spliced blocks
        let mut added: Vec<(u64, Found)> = Vec::new();
        let mut write_spliced_block = |out: &mut Vec<u8>, block: &SplicedBlock, number| {
            // a spliced video track gets a cue point for each of its
            // keyframes
            let cued_as_first =
                cue_first_blocks && !added.iter().any(|(_, at)| at.track == block.track);
            if block.is_video_keyframe || cued_as_first {
                let at = Found {
                    cluster: position,
                    relative: out.len() as u64,
                    number,
                    track: block.track,
                };
                added.push((block.time, at));
            }

            out.extend_from_slice(&block.element);
        };
        let mut spliced = cluster.spliced.iter().peekable();
        let mut body = self.spare_cluster_buffer(cluster.data.len());
        let header = rebuild_to_end(&mut body, cluster.header, &cluster.data, |out, rebuilt| {
            let Rebuilt::Child(child) = rebuilt else {
                for block in spliced.by_ref() {
                    number += 1;
                    write_spliced_block(out, block, number);
                }
                return Ok(());
            };
            match (child.header.id, prev_size) {
                (id::POSITION, _) => write_uint_like(out, &child, position),
                (id::PREV_SIZE, Some(size)) => write_uint_like(out, &child, size),
                (id::SIMPLE_BLOCK | id::BLOCK_GROUP, _) => {
                    let data = block_data(&child)?;
                    let head = block_head(data)?;
                    let Some(track) = self.tracks.output(head.track) else {
                        return Ok(());
                    };
                    let time = cluster
                        .timestamp
                        .saturating_add_signed(head.timecode.into());
                    while let Some(block) = spliced.next_if(|block| block.placement < time) {
                        number += 1;
                        write_spliced_block(out, block, number);
                    }

                    number += 1;
                    if let Some(source) = cued {
                        let rank = ranks.entry((head.track, time)).or_default();
                        let block = CuedBlock {
                            cluster: source,
                            relative: child.at as u64,
                            track: head.track,
                            time,
                            rank: *rank,
                        };
                        *rank += 1;
                        // from the cluster's data, its CRC-32 included
                        let at = Found {
                            cluster: position,
                            relative: out.len() as u64,
                            number,
                            track,
                        };
                        found.push((block, at));
                    }
                    let frame = cluster.frames.get(&child.at).map(Vec::as_slice);
                    // a time past the end of time leaves the block uncounted
                    let starts = time.checked_mul(scale).map(Duration::from_nanos);
                    let lasts = match block_duration(&child)? {
                        Some(ticks) => ticks.checked_mul(scale).map(Duration::from_nanos),
                        None => {
                            let frames = laced_frames(data, &head);
                            self.tracks.default_duration(head.track).checked_mul(frames)
                        }
                    };
                    if let (Some(starts), Some(lasts)) = (starts, lasts) {
                        self.span.add(starts, lasts);
                        if let Some(statistics) = self.statistics.get_mut(&head.track) {
                            let bytes = frame.unwrap_or(&data[head.length..]).len();
                            statistics.add(starts, lasts, bytes as u64);
                        }
                    }

                    let removed = self.tracks.removed_additions(head.track);
                    match frame {
                        None if track == head.track && removed.is_none() => {
                            out.extend_from_slice(child.bytes);
                        }
                        frame => write_block(out, &child, track, frame, removed)?,
                    }
                }
                _ => out.extend_from_slice(child.bytes),
            }
            Ok(())
        })?;
        if number > 0 {
            for (block, at) in found {
                self.cues.found(block, at);
            }
            for (time, at) in added {
                self.cues.add(time, at);
            }

            let mut header_bytes = Vec::new();
            header.write(&mut header_bytes);
            self.prev_size = Some((header_bytes.len() + body.len()) as u64);
            self.write(&header_bytes)?;
            self.write(&body)?;
        }

        for buffer in [cluster.data, body] {
            if self.spare_cluster_buffers.len() < SPARE_CLUSTER_BUFFERS {
                self.spare_cluster_buffers.push(buffer);
            }
        }

        Ok(())
    }

    /// `header`'s element, with the copy's Info fields and the track set's
    /// changes to Tracks and Chapters
    fn write_element(&mut self, header: Header, data: &[u8]) -> Result<(), Error> {
        self.note(header.id);
        let mut bytes = Vec::new();
        match header.id {
            id::INFO => {
                // the Duration counted at the end goes into these bytes
                let duration = info::duration(data)?;
                self.info.write(&mut bytes, header, data, duration)?;
                self.info_written = Some(InfoWritten {
                    header,
                    data: data.to_vec(),
                    at: self.written,
                    length: bytes.len(),
                    duration,
                });
            }
            id::TRACKS => {
                self.tracks.write_tracks(&mut bytes, header, data, None)?;
                if let Some(written) = &mut self.tracks_written {
                    written.at = Some(self.written);
                    written.reserved += bytes.len() as u64;
                }
            }
            id::CHAPTERS => self.tracks.write_chapters(&mut bytes, header, data)?,
            _ => {
                header.write(&mut bytes);
                self.write(&bytes)?;
                return self.write(data);
            }
        }

        self.write(&bytes)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.output.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }
}

/// How a message names fed track `number`, of the names in `names`
fn fed_name(names: &BTreeMap<u64, String>, number: u64) -> String {
    (names.get(&number).cloned()).unwrap_or_else(|| format!("track {number}"))
}

/// Info's TimestampScale, nanoseconds per tick
pub(super) fn timestamp_scale(info: &[u8]) -> Result<u64, Error> {
    match first_child(info, id::TIMESTAMP_SCALE)? {
        Some(scale) => read_uint(scale.data),
        None => Ok(DEFAULT_TIMESTAMP_SCALE),
    }
}

/// The EBML header, with DocTypeVersion at least 4 and EBMLMaxSizeLength
/// at least 8: BlockAdditionMapping is a version 4 element, and the
/// Segment's size takes eight bytes. A missing DocTypeVersion is added
/// after DocType. A WebM input's DocType becomes matroska, since the copy
/// may write elements that WebM leaves out
fn write_ebml_header(out: &mut Vec<u8>, header: Header, data: &[u8]) -> Result<(), Error> {
    let fields = children(data)?;
    let doc_type = (fields.iter())
        .find(|c| c.header.id == id::DOC_TYPE)
        .ok_or_else(|| Error::Format("the EBML header has no DocType".to_owned()))?;
    let doc_type = String::from_utf8_lossy(doc_type.data);
    let doc_type = doc_type.trim_end_matches('\0');
    if !matches!(doc_type, "matroska" | "webm") {
        return Err(Error::Format(format!(
            "the input is {doc_type:?}, not matroska"
        )));
    }
    let webm = doc_type == "webm";
    let versioned = fields.iter().any(|c| c.header.id == id::DOC_TYPE_VERSION);

    rebuild(out, header, data, |out, child| {
        match child.header.id {
            id::DOC_TYPE => {
                if webm {
                    write_element(out, id::DOC_TYPE, b"matroska");
                } else {
                    out.extend_from_slice(child.bytes);
                }
                if !versioned {
                    write_uint(out, id::DOC_TYPE_VERSION, 4);
                }
            }
            id::DOC_TYPE_VERSION => {
                write_uint_like(out, &child, read_uint(child.data)?.max(4));
            }
            id::EBML_MAX_SIZE_LENGTH => {
                write_uint_like(out, &child, read_uint(child.data)?.max(8));
            }
            _ => out.extend_from_slice(child.bytes),
        }
        Ok(())
    })
}

/// `element`, a SimpleBlock or a BlockGroup, as a block of `track`, with
/// `frame` in place of its own where given, and without the BlockMores
/// whose BlockAddIDs `removed` holds
pub(super) fn write_block(
    out: &mut Vec<u8>,
    element: &Child,
    track: u64,
    frame: Option<Frame>,
    removed: Option<&HashSet<u64>>,
) -> Result<(), Error> {
    if element.header.id == id::SIMPLE_BLOCK {
        return write_frame(out, element, track, None, frame);
    }

    rebuild(out, element.header, element.data, |out, child| {
        match (child.header.id, removed) {
            (id::BLOCK, _) => write_frame(out, &child, track, None, frame)?,
            (id::BLOCK_ADDITIONS, Some(removed)) => write_additions(out, &child, removed)?,
            _ => out.extend_from_slice(child.bytes),
        }
        Ok(())
    })
}

/// `element`, a BlockAdditions, without the BlockMores whose BlockAddIDs
/// `removed` holds. Left out when none remains
fn write_additions(
    out: &mut Vec<u8>,
    element: &Child,
    removed: &HashSet<u64>,
) -> Result<(), Error> {
    let mut written = Vec::new();
    let mut kept = false;
    rebuild(&mut written, element.header, element.data, |out, more| {
        if more.header.id == id::BLOCK_MORE {
            let fields = children(more.data)?;
            // a BlockMore without a BlockAddID has 1
            if removed.contains(&uint_child(&fields, id::BLOCK_ADD_ID)?.unwrap_or(1)) {
                return Ok(());
            }
            kept = true;
        }
        out.extend_from_slice(more.bytes);
        Ok(())
    })?;
    if kept {
        out.extend(written);
    }

    Ok(())
}

/// `block`, a Block or a SimpleBlock, as a block of `track`, with
/// `timecode` and `frame` in place of its own where given. A new track
/// number takes as few bytes as it can
pub(super) fn write_frame(
    out: &mut Vec<u8>,
    block: &Child,
    track: u64,
    timecode: Option<i16>,
    frame: Option<Frame>,
) -> Result<(), Error> {
    let head = block_head(block.data)?;
    let mut new_head = Vec::with_capacity(head.length + 1);
    if track == head.track && timecode.is_none() {
        new_head.extend_from_slice(&block.data[..head.length]);
    } else {
        write_vint(&mut new_head, track, vint_length(track));
        new_head.extend(timecode.unwrap_or(head.timecode).to_be_bytes());
        // the flags are the head's last byte
        new_head.push(block.data[head.length - 1]);
    }
    let frame = frame.unwrap_or(&block.data[head.length..]);

    block
        .header
        .resized((new_head.len() + frame.len()) as u64)
        .write(out);
    out.extend_from_slice(&new_head);
    out.extend_from_slice(frame);
    Ok(())
}

/// What the copy reads of a Block or SimpleBlock ahead of its frame
pub(super) struct BlockHead {
    pub(super) track: u64,
    pub(super) timecode: i16,
    flags: u8,
    /// The bytes the head takes
    pub(super) length: usize,
}

impl BlockHead {
    /// Whether the block's flags give it a lacing
    pub(super) fn laced(&self) -> bool {
        self.flags & LACED != 0
    }

    /// The lacing bits of the block's flags
    pub(super) fn lacing(&self) -> u8 {
        self.flags & LACED
    }

    /// The keyframe flag of a SimpleBlock. A Block has none
    pub(super) fn keyframe(&self) -> bool {
        self.flags & 0x80 != 0
    }
}

pub(super) fn block_head(data: &[u8]) -> Result<BlockHead, Error> {
    let cut = || Error::Format("a block is cut short".to_owned());
    let (track, n) = read_vint(data).ok_or_else(cut)?;
    let n = usize::from(n);
    let rest = data.get(n..n + 3).ok_or_else(cut)?;

    Ok(BlockHead {
        track,
        timecode: i16::from_be_bytes([rest[0], rest[1]]),
        flags: rest[2],
        length: n + 3,
    })
}

/// Fails for a laced block. The frames of a laced block are not one
/// access unit
fn refuse_laced(head: &BlockHead) -> Result<(), Error> {
    if head.laced() {
        return Err(Error::Format(format!(
            "a block of track {} is laced",
            head.track
        )));
    }

    Ok(())
}

/// How many frames a block holds. A laced block says so in the byte after
/// its head
fn laced_frames(data: &[u8], head: &BlockHead) -> u32 {
    match head.laced() {
        false => 1,
        true => (data.get(head.length)).map_or(1, |count| u32::from(*count) + 1),
    }
}

/// The time in ticks and the frame of each of `blocks`, the blocks of one
/// track in a cluster at `timestamp`. A laced block fails
fn carried_frames(timestamp: u64, blocks: &[Child]) -> Result<Vec<(u64, FrameBuf)>, Error> {
    let mut frames = Vec::with_capacity(blocks.len());
    for block in blocks {
        let data = block_data(block)?;
        let head = block_head(data)?;
        refuse_laced(&head)?;
        let time = timestamp.saturating_add_signed(head.timecode.into());
        frames.push((time, data[head.length..].to_vec()));
    }

    Ok(frames)
}

/// The block of `element`, a SimpleBlock or a BlockGroup
pub(super) fn block_data<'a>(element: &Child<'a>) -> Result<&'a [u8], Error> {
    if element.header.id == id::SIMPLE_BLOCK {
        return Ok(element.data);
    }

    children(element.data)?
        .into_iter()
        .find(|c| c.header.id == id::BLOCK)
        .map(|c| c.data)
        .ok_or_else(|| Error::Format("a BlockGroup has no Block".to_owned()))
}

/// Whether `element`, a SimpleBlock or a BlockGroup, holds a keyframe. A
/// SimpleBlock says so in its flags. A BlockGroup holds a keyframe when
/// it has no ReferenceBlock
fn is_keyframe(element: &Child) -> Result<bool, Error> {
    if element.header.id == id::SIMPLE_BLOCK {
        return Ok(block_head(element.data)?.keyframe());
    }

    let fields = children(element.data)?;

    Ok(fields.iter().all(|f| f.header.id != id::REFERENCE_BLOCK))
}

/// The BlockDuration of `element`, a SimpleBlock or a BlockGroup, in ticks
fn block_duration(element: &Child) -> Result<Option<u64>, Error> {
    if element.header.id == id::SIMPLE_BLOCK {
        return Ok(None);
    }

    uint_child(&children(element.data)?, id::BLOCK_DURATION)
}

/// Reads past the element of `header`
pub(super) fn skip(input: &mut BufReader<impl Read + Seek>, header: Header) -> Result<(), Error> {
    let size = header.size.ok_or_else(|| unknown_size(header.id))?;
    let size = i64::try_from(size)
        .map_err(|_| Error::Format(format!("element {:#x} is too large", header.id)))?;
    input.seek_relative(size)?;

    Ok(())
}

/// The data of `header`'s element, read whole
pub(super) fn read_data(input: &mut impl Read, header: Header) -> Result<Vec<u8>, Error> {
    read_data_into(input, header, Vec::new())
}

/// `read_data` into `data`, in place of what it held
fn read_data_into(
    input: &mut impl Read,
    header: Header,
    mut data: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let size = header.size.ok_or_else(|| unknown_size(header.id))?;
    if size > MAX_READ {
        return Err(too_large(header.id, MAX_READ));
    }

    data.clear();
    data.reserve_exact(size as usize);
    input.take(size).read_to_end(&mut data)?;
    if (data.len() as u64) < size {
        return Err(cut_short(header.id));
    }
    Ok(data)
}

/// A Segment's children, and what starts a file or a Segment. Any of them
/// ends a cluster of unknown size
pub(super) fn ends_cluster(id: Id) -> bool {
    matches!(
        id,
        id::SEEK_HEAD
            | id::INFO
            | id::TRACKS
            | id::CHAPTERS
            | id::CLUSTER
            | id::CUES
            | id::ATTACHMENTS
            | id::TAGS
            | id::EBML
            | id::SEGMENT
    )
}

/// Whether an element `id` may be a child of a Segment
pub(super) fn segment_child(id: Id) -> bool {
    matches!(
        id,
        id::SEEK_HEAD
            | id::INFO
            | id::TRACKS
            | id::CHAPTERS
            | id::CLUSTER
            | id::CUES
            | id::ATTACHMENTS
            | id::TAGS
            | id::VOID
            | id::CRC_32
    )
}

/// Where an element of unknown size ends. Its data starts at `at`. It ends
/// at the first child that cannot be its own, or at `end`
pub(super) fn end_of_unknown_size<R: Read + Seek>(
    input: &mut BufReader<R>,
    mut at: u64,
    end: u64,
) -> Result<u64, Error> {
    while at < end {
        input.seek(SeekFrom::Start(at))?;
        let Some(header) = Header::read(input)? else {
            return Ok(end);
        };
        if ends_cluster(header.id) {
            return Ok(at);
        }

        let size = header.size.ok_or_else(|| {
            Error::Format(format!(
                "element {:#x} of unknown size lies in another",
                header.id
            ))
        })?;
        at += header.len() as u64 + size;
    }

    Ok(end)
}

pub(super) fn unknown_size(id: Id) -> Error {
    Error::Format(format!("element {id:#x} has an unknown size"))
}

pub(super) fn cut_short(id: Id) -> Error {
    Error::Format(format!("the file ends inside element {id:#x}"))
}

/// Why an element `id` is not read: it is larger than `most` bytes
pub(super) fn too_large(id: Id, most: u64) -> Error {
    Error::Format(format!(
        "element {id:#x} is larger than {most} bytes, likely a damaged size"
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::matroska::check::{Checked, check};
    use crate::matroska::ebml::write_master;
    use crate::matroska::info::{APP, date_utc};
    use crate::matroska::splice::{Encoded, EncodedStream};
    use crate::matroska::tracks::{CodecPrivateEdit, KeptTrack, MappingEdits, SplicedTrack};
    use crate::testing::{
        self, Element, block, block_group, cluster, cue_point, dev_tool, ebml_header, matroska,
        mpeg4_ac3_file, run_mkvmerge, run_tool, seek_head, simple_block, tag, track_entry,
    };

    /// The tracks the builder files have. Most of the files have no Tracks,
    /// so the UIDs go unchecked
    pub(super) const ALL: [u64; 3] = [1, 2, 3];

    /// Gives `copier` the SegmentUUID and the date of `info_fields`
    fn fix_info_fields(copier: &mut Copier) {
        let fields = info_fields();
        copier.info.segment_uuid = fields.segment_uuid;
        copier.info.date = fields.date;
    }

    /// What the copies in these tests write into Info
    fn info_fields() -> InfoFields {
        InfoFields {
            segment_uuid: [7; 16],
            date: std::time::UNIX_EPOCH + Duration::from_secs(2_000_000_000),
            title: Edit::Keep,
        }
    }

    /// A copy made in a test, and what the checker confirmed of it
    pub(super) struct Copied {
        pub(super) bytes: Vec<u8>,
        pub(super) warnings: Vec<String>,
        pub(super) checked: Checked,
    }

    /// `input` copied, each block of `rewritten` replaced by what `rewrite`
    /// makes of it. The copy warns of nothing
    fn copy(
        input: &[u8],
        rewritten: &[u64],
        rewrite: impl FnMut(Block) -> FrameBuf,
    ) -> Result<Vec<u8>, Error> {
        copy_late(input, rewritten, |_| 0, rewrite)
    }

    /// `copy` with each frame given back `late(track)` blocks of its track
    /// after its own, the last ones at the end, as one pass per track would
    fn copy_late(
        input: &[u8],
        rewritten: &[u64],
        late: impl Fn(u64) -> usize,
        rewrite: impl FnMut(Block) -> FrameBuf,
    ) -> Result<Vec<u8>, Error> {
        let copied = copied(input, kept(&ALL, rewritten), late, rewrite)?;
        assert_eq!(copied.warnings, Vec::<String>::new());
        Ok(copied.bytes)
    }

    /// `input` copied with `edits`, each frame given back as `copy_late`
    /// does, with its warnings. Every copy passes the checker
    pub(super) fn copied(
        input: &[u8],
        edits: CopyEdits,
        late: impl Fn(u64) -> usize,
        mut rewrite: impl FnMut(Block) -> FrameBuf,
    ) -> Result<Copied, Error> {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&from, input).unwrap();

        let mut copier = Copier::open(&from, &to, edits)?;
        fix_info_fields(&mut copier);
        let mut waiting: HashMap<u64, VecDeque<(u64, FrameBuf)>> = HashMap::new();
        while let Some(block) = copier.next()? {
            let track = block.track;
            let queue = waiting.entry(track).or_default();
            queue.push_back((block.decoded, rewrite(block)));
            if queue.len() > late(track) {
                let (decoded, frame) = queue.pop_front().expect("one is queued");
                copier.replace(track, decoded, frame)?;
            }
        }
        for (track, queue) in waiting {
            for (decoded, frame) in queue {
                copier.replace(track, decoded, frame)?;
            }
        }
        let warnings = copier.finish()?;

        Ok(Copied {
            bytes: fs::read(&to).unwrap(),
            warnings,
            checked: check(&to).expect("the copy passes the checker"),
        })
    }

    /// What the checker confirms of `file`
    fn checked(file: &[u8]) -> Checked {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        fs::write(&path, file).unwrap();
        check(&path).unwrap()
    }

    /// A copier of `input`, beside the directory that holds its files
    fn open(input: &[u8], rewritten: &[u64]) -> (tempfile::TempDir, Copier) {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&from, input).unwrap();

        let copier = Copier::open(&from, &to, kept(&ALL, rewritten)).unwrap();
        (dir, copier)
    }

    /// Tracks `order` kept in that order, `rewritten` among them
    pub(super) fn kept(order: &[u64], rewritten: &[u64]) -> CopyEdits {
        let tracks = order.iter().map(|&number| {
            OutputTrack::Kept(KeptTrack {
                number,
                uid: uid(number),
                rewritten: rewritten.contains(&number),
                mappings: MappingEdits::default(),
                codec_private: CodecPrivateEdit::Keep,
                ..Default::default()
            })
        });
        CopyEdits {
            tracks: tracks.collect(),
            fed: Vec::new(),
            names: BTreeMap::new(),
            carried: Vec::new(),
            drop_chapters: false,
            ..Default::default()
        }
    }

    pub(super) fn uid(number: u64) -> u64 {
        100 + number
    }

    fn refused(result: Result<(), Error>, reason: &str) -> bool {
        matches!(result, Err(Error::Format(r)) if r.contains(reason))
    }

    fn file(elements: &[Element]) -> Vec<u8> {
        elements.iter().flat_map(Element::bytes).collect()
    }

    /// The Segment's data of `file`
    pub(super) fn segment(file: &[u8]) -> &[u8] {
        let ebml = Header::parse(file).unwrap();
        let at = ebml.len() + ebml.size.unwrap() as usize;
        let segment = Header::parse(&file[at..]).unwrap();
        &file[at + segment.len()..]
    }

    /// `output` without the span its SeekHead takes, as the builder writes
    /// files
    fn unindexed(output: &[u8]) -> Vec<u8> {
        let data = segment(output);
        let mut out = output[..output.len() - data.len() - 12].to_vec();
        write_master(
            &mut out,
            Header::sized_later(id::SEGMENT),
            false,
            &data[SEEK_HEAD_SPAN..],
        );
        out
    }

    /// The IDs of `file`'s top-level elements
    pub(super) fn top_level(file: &[u8]) -> Vec<Id> {
        let elements = children(segment(file)).unwrap();
        elements.iter().map(|e| e.header.id).collect()
    }

    /// Each cue's track, cluster position and relative position
    fn cue_positions(file: &[u8]) -> Vec<(u64, u64, u64)> {
        let elements = children(segment(file)).unwrap();
        let cues = elements.iter().find(|e| e.header.id == id::CUES).unwrap();
        let value = |fields: &[Child], id| {
            let field = fields.iter().find(|f| f.header.id == id).unwrap();
            read_uint(field.data).unwrap()
        };

        let mut out = Vec::new();
        for point in children(cues.data).unwrap() {
            for positions in children(point.data).unwrap() {
                if positions.header.id != id::CUE_TRACK_POSITIONS {
                    continue;
                }
                let fields = children(positions.data).unwrap();
                out.push((
                    value(&fields, id::CUE_TRACK),
                    value(&fields, id::CUE_CLUSTER_POSITION),
                    value(&fields, id::CUE_RELATIVE_POSITION),
                ));
            }
        }
        out
    }

    /// Each block's track and frame, in file order
    fn blocks(file: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let mut out = Vec::new();
        for cluster in children(segment(file)).unwrap() {
            if cluster.header.id != id::CLUSTER {
                continue;
            }
            for child in children(cluster.data).unwrap() {
                if matches!(child.header.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP) {
                    let data = block_data(&child).unwrap();
                    let head = block_head(data).unwrap();
                    out.push((head.track, data[head.length..].to_vec()));
                }
            }
        }
        out
    }

    /// The number and UID of each entry in Tracks' data
    fn entries(tracks: &[u8]) -> Vec<(u64, u64)> {
        let elements = children(tracks).unwrap().into_iter();
        let entries = elements.filter(|c| c.header.id == id::TRACK_ENTRY);
        let entry = |entry: Child| {
            let fields = children(entry.data).unwrap();
            let value = |id| uint_child(&fields, id).unwrap().unwrap();
            (value(id::TRACK_NUMBER), value(id::TRACK_UID))
        };
        entries.map(entry).collect()
    }

    /// The data of `file`'s top-level `id`
    pub(super) fn element(file: &[u8], id: Id) -> Vec<u8> {
        let elements = children(segment(file)).unwrap();
        let found = elements.iter().find(|e| e.header.id == id).unwrap();
        found.data.to_vec()
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CuesAt {
        Before,
        After,
    }

    /// A file of `before`, `clusters` and `after`, with Cues naming every
    /// block `cues_at` the clusters, with relative positions when `relative`
    /// says. With `with_seek_head`, a SeekHead first lists `before` and the
    /// Cues
    fn indexed(
        before: &[Element],
        clusters: &[Element],
        after: &[Element],
        cues_at: CuesAt,
        with_seek_head: bool,
        relative: bool,
    ) -> Vec<u8> {
        // each block's cluster, time, track and place in the cluster's data
        let mut blocks = Vec::new();
        for (n, cluster) in clusters.iter().enumerate() {
            let bytes = cluster.bytes();
            let fields = children(&bytes[Header::parse(&bytes).unwrap().len()..]).unwrap();
            let timestamp = fields
                .iter()
                .find(|f| f.header.id == id::TIMESTAMP)
                .unwrap();
            let timestamp = read_uint(timestamp.data).unwrap();
            for field in &fields {
                if matches!(field.header.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP) {
                    let head = block_head(block_data(field).unwrap()).unwrap();
                    let time = timestamp.saturating_add_signed(head.timecode.into());
                    blocks.push((n, time, head.track, field.at as u64));
                }
            }
        }

        // positions take eight bytes, so a second layout is the first's size
        let layout = |clusters_at: &[u64], entries: &[(Id, u64)]| {
            let points = blocks.iter().map(|&(n, time, track, at)| {
                cue_point(time, track, clusters_at[n], relative.then_some(at))
            });
            let cues = Element::Master(id::CUES, points.collect());
            let mut elements = Vec::new();
            if with_seek_head {
                elements.push(seek_head(entries));
            }
            elements.extend_from_slice(before);
            if cues_at == CuesAt::Before {
                elements.push(cues.clone());
            }
            elements.extend_from_slice(clusters);
            if cues_at == CuesAt::After {
                elements.push(cues);
            }
            elements.extend_from_slice(after);
            elements
        };
        let ids: Vec<Id> = (before.iter().map(Element::id))
            .filter(|id| listed(*id))
            .chain([id::CUES])
            .collect();
        let placeholders: Vec<_> = ids.iter().map(|id| (*id, 0)).collect();
        let first = layout(&vec![0; clusters.len()], &placeholders);

        let mut at = 0;
        let mut positions = Vec::new();
        for element in &first {
            positions.push((element.id(), at));
            at += element.bytes().len() as u64;
        }
        let clusters_at: Vec<u64> = (positions.iter())
            .filter(|(id, _)| *id == id::CLUSTER)
            .map(|(_, at)| *at)
            .collect();
        let entries: Vec<_> = (ids.iter())
            .map(|id| *positions.iter().find(|(found, _)| found == id).unwrap())
            .collect();
        matroska(layout(&clusters_at, &entries))
    }

    /// Track 1 in SimpleBlocks and a BlockGroup, track 2 between them, over
    /// two clusters, with elements the copy passes through, Tags last
    fn film(one: &[u8], two: &[u8]) -> Vec<u8> {
        matroska(vec![
            info(),
            room(),
            cluster(
                0,
                vec![
                    simple_block(1, 0, one),
                    simple_block(2, 0, b"audio"),
                    block_group(1, 40, two, vec![Element::uint(id::BLOCK_DURATION, 40)]),
                    Element::Data(id::VOID, vec![0; 2]),
                    Element::Data(0x6666, b"unknown".to_vec()),
                ],
            ),
            cluster(
                80,
                vec![simple_block(2, -5, b"audio"), simple_block(1, 0, b"three")],
            ),
            tags(),
        ])
    }

    /// Info as the copy writes it, at 1 ms a tick
    pub(super) fn info() -> Element {
        info_at(1_000_000)
    }

    /// Info as the copy writes it, at `scale` nanoseconds a tick
    pub(super) fn info_at(scale: u64) -> Element {
        let app = |id| Element::Data(id, APP.as_bytes().to_vec());
        let fields = info_fields();
        let date = date_utc(fields.date).to_be_bytes();
        Element::Master(
            id::INFO,
            vec![
                Element::uint(id::TIMESTAMP_SCALE, scale),
                Element::Data(id::SEGMENT_UUID, fields.segment_uuid.to_vec()),
                Element::Data(id::DATE_UTC, date.to_vec()),
                app(id::MUXING_APP),
                app(id::WRITING_APP),
            ],
        )
    }

    /// The Void the copy leaves after Info and Tracks
    pub(super) fn room() -> Element {
        Element::Data(id::VOID, vec![0; ROOM as usize - 3])
    }

    /// Tags with a title for the whole file
    fn tags() -> Element {
        Element::Master(id::TAGS, vec![tag(Vec::new(), &[("TITLE", "tag")])])
    }

    /// Tracks 1 to 3, as `clusters` has them
    pub(super) fn three_tracks() -> Element {
        let entries = ALL.iter().map(|&n| track_entry(n, uid(n), Vec::new()));
        Element::Master(id::TRACKS, entries.collect())
    }

    /// An edition with one chapter for the tracks `numbers` name
    fn edition(numbers: &[u64]) -> Element {
        let uids = numbers
            .iter()
            .map(|n| Element::uint(id::CHAPTER_TRACK_UID, uid(*n)));
        let track = Element::Master(id::CHAPTER_TRACK, uids.collect());
        let atom = Element::Master(id::CHAPTER_ATOM, vec![track]);
        Element::Master(id::EDITION_ENTRY, vec![atom])
    }

    /// Video on track 1, a BlockGroup among it, audio on track 2, and two
    /// subtitles of track 3 at one time
    pub(super) fn clusters() -> Vec<Element> {
        vec![
            cluster(
                0,
                vec![
                    simple_block(1, 0, b"one"),
                    simple_block(2, 0, b"audio"),
                    simple_block(3, 0, b"first"),
                    simple_block(3, 0, b"second"),
                ],
            ),
            cluster(
                80,
                vec![
                    block_group(1, 0, b"two", Vec::new()),
                    simple_block(2, 5, b"audio"),
                ],
            ),
            cluster(160, vec![simple_block(1, 0, b"three")]),
        ]
    }

    #[test]
    fn a_copy_that_rewrites_nothing_is_the_input() {
        let input = film(b"one", b"two");
        let output = copy(&input, &[], |_| unreachable!("nothing is rewritten"));
        assert_eq!(unindexed(&output.unwrap()), input);

        // every frame handed out and given back as it was
        let mut blocks = Vec::new();
        let output = copy(&input, &[1, 2], |block| {
            blocks.push((block.track, block.decoded, block.timestamp));
            block.frame.to_vec()
        });
        assert_eq!(unindexed(&output.unwrap()), input);
        assert_eq!(
            blocks,
            [(1, 0, 0), (2, 0, 0), (1, 1, 40), (2, 1, 75), (1, 2, 80)]
        );
    }

    #[test]
    fn a_frame_that_grows_and_one_that_shrinks_resize_their_elements() {
        // 300 bytes take a longer size for the block and its cluster
        let grown = vec![7; 300];
        let output = copy(&film(b"one", b"two"), &[1], |block| match block.decoded {
            0 => grown.clone(),
            1 => b"2".to_vec(),
            _ => block.frame.to_vec(),
        });

        assert_eq!(unindexed(&output.unwrap()), film(&grown, b"2"));
    }

    #[test]
    fn a_cluster_keeps_its_crc_32_position_and_prev_size_true() {
        let first = |frame: &[u8], position| {
            Element::Checked(
                id::CLUSTER,
                vec![
                    Element::uint(id::TIMESTAMP, 0),
                    Element::uint(id::POSITION, position),
                    simple_block(1, 0, frame),
                ],
            )
        };
        let second = |frame: &[u8], position, prev_size| {
            let group = Element::Data(id::BLOCK, block(1, 0, 0, frame));
            Element::Checked(
                id::CLUSTER,
                vec![
                    Element::uint(id::TIMESTAMP, 40),
                    Element::uint(id::POSITION, position),
                    Element::uint(id::PREV_SIZE, prev_size),
                    Element::Checked(id::BLOCK_GROUP, vec![group]),
                ],
            )
        };
        let input = matroska(vec![first(b"one", 0), second(b"two", 1, 1)]);

        let output = copy(&input, &[1], |block| vec![block.decoded as u8; 100]);
        // the SeekHead's span comes first
        let at = SEEK_HEAD_SPAN as u64;
        let size = first(&[0; 100], at).bytes().len() as u64;
        let expected = matroska(vec![
            first(&[0; 100], at),
            second(&[1; 100], at + size, size),
        ]);
        assert_eq!(unindexed(&output.unwrap()), expected);
    }

    #[test]
    fn a_segment_or_cluster_of_unknown_size_gets_its_size() {
        let blocks =
            |frame: &[u8]| vec![Element::uint(id::TIMESTAMP, 0), simple_block(1, 0, frame)];
        // one cluster ends at the Tags, the other at the end of the file
        let input = file(&[
            ebml_header("matroska", 4, 8),
            Element::Unsized(
                id::SEGMENT,
                vec![
                    Element::Unsized(id::CLUSTER, blocks(b"one")),
                    tags(),
                    Element::Unsized(id::CLUSTER, blocks(b"two")),
                ],
            ),
        ]);

        // the Tags go last
        let output = copy(&input, &[1], |block| block.frame.repeat(2));
        let expected = matroska(vec![
            Element::Master(id::CLUSTER, blocks(b"oneone")),
            Element::Master(id::CLUSTER, blocks(b"twotwo")),
            tags(),
        ]);
        assert_eq!(unindexed(&output.unwrap()), expected);
    }

    #[test]
    fn every_block_handed_out_is_replaced_exactly_once() {
        let input = film(b"one", b"two");
        let (_dir, mut copier) = open(&input, &[1]);
        copier.next().unwrap();
        copier.next().unwrap();
        assert!(refused(copier.replace(1, 2, Vec::new()), "not handed out"));
        copier.replace(1, 0, Vec::new()).unwrap();
        assert!(refused(
            copier.replace(1, 0, Vec::new()),
            "replaced already"
        ));
        assert!(refused(
            copier.finish().map(|_| ()),
            "block 1 of track 1 was never replaced"
        ));

        let (_dir, copier) = open(&input, &[1]);
        assert!(refused(copier.finish().map(|_| ()), "never handed out"));
    }

    #[test]
    fn a_frame_replaced_three_blocks_late_holds_what_follows_it() {
        let grown = vec![7; 300];
        // track 1 has three blocks: three late, all come back at the end,
        // and the Tags after the clusters wait for them
        for late in 0..=3 {
            let output = copy_late(
                &film(b"one", b"two"),
                &[1],
                |_| late,
                |block| match block.decoded {
                    0 => grown.clone(),
                    1 => b"2".to_vec(),
                    _ => block.frame.to_vec(),
                },
            );
            assert_eq!(
                unindexed(&output.unwrap()),
                film(&grown, b"2"),
                "{late} late"
            );
        }
    }

    #[test]
    fn two_rewritten_tracks_one_ending_before_the_other() {
        let input = |marked: &[u8]| {
            let frame = |name: &[u8]| [name, marked].concat();
            matroska(vec![
                cluster(
                    0,
                    vec![
                        simple_block(1, 0, &frame(b"a0")),
                        simple_block(2, 0, &frame(b"b0")),
                        simple_block(1, 40, &frame(b"a1")),
                        simple_block(2, 40, &frame(b"b1")),
                    ],
                ),
                cluster(80, vec![simple_block(1, 0, &frame(b"a2"))]),
                cluster(
                    120,
                    vec![simple_block(1, 0, &frame(b"a3")), simple_block(3, 0, b"c0")],
                ),
            ])
        };

        // track 2's frames come back at the end, track 1's a block late
        let late = |track| if track == 2 { 9 } else { 1 };
        let output = copy_late(&input(b""), &[1, 2], late, |block| {
            [block.frame, b"!"].concat()
        });
        assert_eq!(unindexed(&output.unwrap()), input(b"!"));
    }

    #[test]
    fn holding_past_the_bound_fails_naming_the_seconds() {
        let second = |at| cluster(at, vec![simple_block(1, 0, &[0; 100])]);
        let input = matroska(vec![info(), second(0), second(1000), second(2000)]);
        let (_dir, mut copier) = open(&input, &[1]);
        copier.max_held = 250;

        // the first frame never comes back
        copier.next().unwrap();
        copier.next().unwrap();
        let third = copier.next().map(|_| ());
        assert!(refused(third, "frames 2.0 s back are still to come"));
    }

    #[test]
    fn every_position_is_true_after_the_frames_grow() {
        for (cues_at, seek_head, relative) in [
            (CuesAt::After, true, true),
            (CuesAt::After, true, false),
            (CuesAt::Before, true, true),
            (CuesAt::Before, false, true),
        ] {
            let input = indexed(
                &[info()],
                &clusters(),
                &[tags()],
                cues_at,
                seek_head,
                relative,
            );
            let seeks = if seek_head { 2 } else { 0 };
            assert_eq!(checked(&input), Checked { seeks, cues: 7 });

            let copied = copied(
                &input,
                kept(&ALL, &[1]),
                |_| 0,
                |block| block.frame.repeat(100),
            );
            // Info, Tags and the Cues are listed, and every cue is kept
            let copied = copied.unwrap();
            assert_eq!(copied.checked, Checked { seeks: 3, cues: 7 });
            assert_eq!(copied.warnings, Vec::<String>::new());
            let order = top_level(&copied.bytes);
            assert_eq!(order.first(), Some(&id::SEEK_HEAD));
            assert!(order.ends_with(&[id::CUES, id::TAGS]), "{cues_at:?}");
        }
    }

    #[test]
    fn two_cues_at_one_track_and_time_name_two_blocks() {
        // without relative positions, their order tells the subtitles apart
        let input = indexed(&[info()], &clusters(), &[], CuesAt::After, true, false);
        let output = copy(&input, &[1], |block| block.frame.repeat(100)).unwrap();

        let subtitles: Vec<_> = cue_positions(&output)
            .into_iter()
            .filter(|(track, ..)| *track == 3)
            .collect();
        assert_eq!(subtitles.len(), 2);
        assert_ne!(subtitles[0], subtitles[1]);
    }

    #[test]
    fn a_file_without_cues_or_a_seek_head_gets_a_seek_head() {
        let copied = copied(
            &film(b"one", b"two"),
            kept(&ALL, &[1]),
            |_| 0,
            |block| block.frame.to_vec(),
        );

        let copied = copied.unwrap();
        assert_eq!(copied.checked, Checked { seeks: 2, cues: 0 });
        assert_eq!(
            top_level(&copied.bytes),
            [
                id::SEEK_HEAD,
                id::VOID,
                id::INFO,
                id::VOID,
                id::CLUSTER,
                id::CLUSTER,
                id::TAGS
            ]
        );
    }

    #[test]
    fn what_only_comes_after_the_clusters_is_listed_but_unlisted_cues() {
        let attachments =
            Element::Master(id::ATTACHMENTS, vec![Element::Data(id::VOID, vec![0; 4])]);
        let input = indexed(
            &[info()],
            &clusters(),
            &[attachments],
            CuesAt::After,
            false,
            true,
        );

        let copied = copied(
            &input,
            kept(&ALL, &[1]),
            |_| 0,
            |block| block.frame.to_vec(),
        );
        let copied = copied.unwrap();
        // Info and the Attachments are listed. The Cues name blocks written
        // before the walk met them, so they are left out
        assert_eq!(copied.checked, Checked { seeks: 2, cues: 0 });
        assert!(!top_level(&copied.bytes).contains(&id::CUES));
        assert_eq!(copied.warnings.len(), 1);
        assert!(copied.warnings[0].contains("no SeekHead lists"));
    }

    #[test]
    fn the_kept_tracks_go_out_in_their_new_order() {
        let input = indexed(
            &[info(), three_tracks()],
            &clusters(),
            &[],
            CuesAt::After,
            true,
            true,
        );
        let copied = copied(
            &input,
            kept(&[3, 2, 1], &[1]),
            |_| 0,
            |block| block.frame.repeat(100),
        );

        // Info, Tracks and the Cues are listed, and every cue is kept
        let copied = copied.unwrap();
        assert_eq!(copied.checked, Checked { seeks: 3, cues: 7 });
        assert_eq!(copied.warnings, Vec::<String>::new());
        assert_eq!(
            entries(&element(&copied.bytes, id::TRACKS)),
            [(1, uid(3)), (2, uid(2)), (3, uid(1))]
        );

        let renumbered = |track| 4 - track;
        let expected: Vec<_> = (blocks(&input).into_iter())
            .map(|(track, frame)| match track {
                1 => (renumbered(track), frame.repeat(100)),
                _ => (renumbered(track), frame),
            })
            .collect();
        assert_eq!(blocks(&copied.bytes), expected);
        let cue_tracks = |file| -> Vec<u64> {
            let positions = cue_positions(file).into_iter();
            positions.map(|(track, ..)| track).collect()
        };
        let expected: Vec<_> = cue_tracks(&input).into_iter().map(renumbered).collect();
        assert_eq!(cue_tracks(&copied.bytes), expected);
    }

    #[test]
    fn a_dropped_track_leaves_no_block_cue_or_chapter_behind() {
        // the last cluster holds audio alone
        let mut clusters = clusters();
        clusters.push(cluster(240, vec![simple_block(2, 0, b"audio")]));
        let chapters = Element::Master(id::CHAPTERS, vec![edition(&[2, 3]), edition(&[2])]);
        let input = indexed(
            &[info(), three_tracks(), chapters],
            &clusters,
            &[],
            CuesAt::After,
            true,
            true,
        );
        let copied = copied(
            &input,
            kept(&[1, 3], &[1]),
            |_| 0,
            |block| block.frame.to_vec(),
        );

        // the audio's three cues are left out, and so is its cluster
        let copied = copied.unwrap();
        assert_eq!(copied.checked, Checked { seeks: 4, cues: 5 });
        let clusters = top_level(&copied.bytes).into_iter();
        assert_eq!(clusters.filter(|id| *id == id::CLUSTER).count(), 3);
        assert_eq!(
            entries(&element(&copied.bytes, id::TRACKS)),
            [(1, uid(1)), (2, uid(3))]
        );
        // the second chapter still names track 2 alone, so it applies to
        // no kept track
        let editions = [edition(&[3]), edition(&[2])];
        assert_eq!(
            element(&copied.bytes, id::CHAPTERS),
            editions.iter().flat_map(Element::bytes).collect::<Vec<_>>()
        );

        let expected: Vec<_> = (blocks(&input).into_iter())
            .filter_map(|(track, frame)| match track {
                2 => None,
                3 => Some((2, frame)),
                _ => Some((track, frame)),
            })
            .collect();
        assert_eq!(blocks(&copied.bytes), expected);
    }

    #[test]
    fn more_than_127_tracks_change_the_length_of_their_numbers() {
        // track n's frame is n, and the tracks go out in reverse
        let sources = 1..=130;
        let order: Vec<u64> = sources.clone().rev().collect();
        let input = matroska(vec![
            Element::Master(
                id::TRACKS,
                (sources.clone())
                    .map(|n| track_entry(n, uid(n), Vec::new()))
                    .collect(),
            ),
            cluster(
                0,
                (sources.clone())
                    .map(|n| simple_block(n, 0, &n.to_be_bytes()))
                    .collect(),
            ),
        ]);
        let copied = copied(
            &input,
            kept(&order, &[]),
            |_| 0,
            |_| unreachable!("nothing is rewritten"),
        );

        // numbers past 127 take two bytes: those of tracks 1 to 3 grow,
        // those of tracks 128 to 130 shrink
        let expected = matroska(vec![
            Element::Master(
                id::TRACKS,
                (order.iter().zip(1..))
                    .map(|(n, place)| track_entry(place, uid(*n), Vec::new()))
                    .collect(),
            ),
            room(),
            cluster(
                0,
                sources
                    .map(|n| simple_block(131 - n, 0, &n.to_be_bytes()))
                    .collect(),
            ),
        ]);
        assert_eq!(unindexed(&copied.unwrap().bytes), expected);
    }

    #[test]
    fn later_copies_of_info_tracks_and_chapters_are_left_out() {
        let tracks = Element::Master(id::TRACKS, vec![track_entry(1, uid(1), Vec::new())]);
        let chapters = Element::Master(id::CHAPTERS, vec![edition(&[1])]);
        let twice = [info(), tracks, chapters];
        let one = cluster(0, vec![simple_block(1, 0, b"one")]);
        let input = matroska([&twice[..], &[one], &twice[..]].concat());
        let copied = |edits| {
            let copied = copied(
                &input,
                edits,
                |_| 0,
                |_| unreachable!("nothing is rewritten"),
            );
            top_level(&copied.unwrap().bytes)
        };

        let once = [
            id::SEEK_HEAD,
            id::VOID,
            id::INFO,
            id::VOID,
            id::TRACKS,
            id::VOID,
        ];
        assert_eq!(
            copied(kept(&[1], &[])),
            [&once[..], &[id::CHAPTERS, id::CLUSTER]].concat()
        );
        let dropped = CopyEdits {
            drop_chapters: true,
            ..kept(&[1], &[])
        };
        assert_eq!(copied(dropped), [&once[..], &[id::CLUSTER]].concat());
    }

    #[test]
    fn info_and_tracks_are_followed_by_room() {
        let scale = Element::uint(id::TIMESTAMP_SCALE, 1_000_000);
        let source_info = Element::Master(id::INFO, vec![scale]);
        let tracks = three_tracks();
        let one = cluster(0, vec![simple_block(1, 0, b"one")]);
        // a Void of 100 bytes and one of 2000
        let small = Element::Data(id::VOID, vec![0; 98]);
        let large = Element::Data(id::VOID, vec![0; 1997]);

        let cases = [
            (
                vec![source_info.clone(), small, tracks.clone(), one.clone()],
                vec![info(), room(), tracks.clone(), room(), one.clone()],
            ),
            (
                vec![source_info, tracks.clone(), large.clone(), one.clone()],
                vec![info(), room(), tracks, large, one],
            ),
        ];
        for (input, expected) in cases {
            let copied = copy(&matroska(input), &[], |_| {
                unreachable!("nothing is rewritten")
            });
            assert_eq!(unindexed(&copied.unwrap()), matroska(expected));
        }
    }

    #[test]
    fn a_removed_mapping_takes_its_block_additions() {
        // BlockAddID 4 is the T.35 mapping's. A BlockMore without one has 1
        let more = |add_id: Option<u64>, data: &[u8]| {
            let add_id = add_id.map(|id| Element::uint(id::BLOCK_ADD_ID, id));
            let additional = Element::Data(id::BLOCK_ADDITIONAL, data.to_vec());
            Element::Master(
                id::BLOCK_MORE,
                add_id.into_iter().chain([additional]).collect(),
            )
        };
        let additions = |mores| Element::Master(id::BLOCK_ADDITIONS, mores);
        let duration = Element::uint(id::BLOCK_DURATION, 40);
        let t35 = Element::Master(
            id::BLOCK_ADDITION_MAPPING,
            vec![
                Element::uint(id::BLOCK_ADD_ID_VALUE, 4),
                Element::uint(id::BLOCK_ADD_ID_TYPE, 4),
            ],
        );
        let file = |mapping: Vec<Element>, first: Vec<Element>, second: Vec<Element>| {
            let entries = vec![
                track_entry(1, uid(1), mapping),
                track_entry(2, uid(2), Vec::new()),
            ];
            matroska(vec![
                Element::Master(id::TRACKS, entries),
                room(),
                cluster(
                    0,
                    vec![
                        block_group(1, 0, b"one", first),
                        block_group(1, 40, b"two", second),
                        simple_block(2, 0, b"audio"),
                    ],
                ),
            ])
        };
        let input = file(
            vec![t35],
            vec![additions(vec![more(Some(4), b"t35"), more(None, b"codec")])],
            vec![additions(vec![more(Some(4), b"t35")]), duration.clone()],
        );

        let mut edits = kept(&[1, 2], &[]);
        let OutputTrack::Kept(first) = &mut edits.tracks[0] else {
            unreachable!("both are kept");
        };
        first.mappings.remove = vec![4];
        let copied = copied(
            &input,
            edits,
            |_| 0,
            |_| unreachable!("nothing is rewritten"),
        );
        let expected = file(
            Vec::new(),
            vec![additions(vec![more(None, b"codec")])],
            vec![duration],
        );
        assert_eq!(unindexed(&copied.unwrap().bytes), expected);
    }

    #[test]
    fn the_tags_go_last_with_the_rewritten_track_s_statistics() {
        let statistics = |uid, values: [&str; 4]| {
            let names = ["NUMBER_OF_FRAMES", "NUMBER_OF_BYTES", "DURATION", "BPS"];
            let target = Element::uint(id::TAG_TRACK_UID, uid);
            tag(
                vec![target],
                &names.into_iter().zip(values).collect::<Vec<_>>(),
            )
        };
        let stale = ["1", "2", "3", "4"];
        let one = || {
            track_entry(
                1,
                uid(1),
                vec![Element::uint(id::DEFAULT_DURATION, 40_000_000)],
            )
        };
        let duration = || vec![Element::uint(id::BLOCK_DURATION, 100)];
        // as ffmpeg lays them out, the Tags come before the clusters
        let input = matroska(vec![
            Element::Master(
                id::TRACKS,
                vec![
                    one(),
                    track_entry(2, uid(2), Vec::new()),
                    track_entry(3, uid(3), Vec::new()),
                ],
            ),
            room(),
            Element::Master(
                id::TAGS,
                vec![
                    statistics(uid(1), stale),
                    statistics(uid(2), stale),
                    statistics(uid(3), stale),
                ],
            ),
            cluster(
                0,
                vec![
                    simple_block(1, 0, b"one"),
                    simple_block(2, 0, b"audio"),
                    block_group(1, 40, b"two", duration()),
                ],
            ),
            cluster(
                80,
                vec![simple_block(3, 0, b"sub"), simple_block(1, 0, b"three")],
            ),
        ]);
        let copied = copied(
            &input,
            kept(&[1, 3], &[1]),
            |_| 0,
            |block| block.frame.repeat(10),
        );

        // track 1's 110 bytes last from 0 to 140 ms. Track 2 is dropped
        let expected = matroska(vec![
            Element::Master(id::TRACKS, vec![one(), track_entry(2, uid(3), Vec::new())]),
            room(),
            cluster(
                0,
                vec![
                    simple_block(1, 0, &b"one".repeat(10)),
                    block_group(1, 40, &b"two".repeat(10), duration()),
                ],
            ),
            cluster(
                80,
                vec![
                    simple_block(2, 0, b"sub"),
                    simple_block(1, 0, &b"three".repeat(10)),
                ],
            ),
            Element::Master(
                id::TAGS,
                vec![
                    statistics(uid(1), ["3", "110", "00:00:00.140000000", "6285"]),
                    statistics(uid(3), stale),
                ],
            ),
        ]);
        assert_eq!(unindexed(&copied.unwrap().bytes), expected);
    }

    /// Tracks 1 to 3. Track 1 is video. Track 2 is the German commentary
    /// "Main", flagged default
    pub(super) fn described_tracks() -> Element {
        let described = vec![
            Element::Data(id::NAME, b"Main".to_vec()),
            Element::Data(id::LANGUAGE, b"ger".to_vec()),
            Element::uint(id::FLAG_DEFAULT, 1),
            Element::uint(id::FLAG_COMMENTARY, 1),
        ];
        Element::Master(
            id::TRACKS,
            vec![
                track_entry(1, uid(1), vec![Element::uint(id::TRACK_TYPE, 1)]),
                track_entry(2, uid(2), described),
                track_entry(3, uid(3), Vec::new()),
            ],
        )
    }

    /// An encoded stream at 1 ms a tick: one AC-3 track, then `clusters`
    pub(super) fn encoded(clusters: Vec<Element>) -> Vec<u8> {
        let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
        let fields = vec![
            Element::Data(id::LANGUAGE, b"und".to_vec()),
            Element::uint(id::FLAG_DEFAULT, 0),
            Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
            Element::uint(id::TRACK_TYPE, 2),
        ];
        let tracks = vec![track_entry(1, 999, fields)];
        let mut elements = vec![
            Element::Master(id::INFO, info),
            Element::Master(id::TRACKS, tracks),
        ];
        elements.extend(clusters);
        matroska(elements)
    }

    /// An encoded stream of two blocks: 5 bytes at 0 ms, and 7 bytes at
    /// 32 ms that last 32 ms
    pub(super) fn two_blocks() -> Vec<u8> {
        let duration = vec![Element::uint(id::BLOCK_DURATION, 32)];
        encoded(vec![cluster(
            0,
            vec![
                simple_block(1, 0, b"first"),
                block_group(1, 32, b"second!", duration),
            ],
        )])
    }

    /// `input` copied with `edits`, with `stream` spliced in as the
    /// encoded stream of track 2. The copy reads every cluster of the input
    /// before the stream's first block comes
    pub(super) fn copied_with_an_encode(
        input: &[u8],
        edits: CopyEdits,
        stream: &[u8],
    ) -> Result<Copied, Error> {
        copied_with_an_encode_of(input, edits, 2, stream)
    }

    /// `input` copied with `edits`, with `stream` spliced in as the
    /// encoded stream of track `from`. The copy reads every cluster of the
    /// input before the stream's first block comes
    pub(super) fn copied_with_an_encode_of(
        input: &[u8],
        edits: CopyEdits,
        from: u64,
        stream: &[u8],
    ) -> Result<Copied, Error> {
        let dir = tempfile::tempdir().unwrap();
        let (source, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&source, input).unwrap();

        let mut copier = Copier::open(&source, &to, edits)?;
        fix_info_fields(&mut copier);
        assert_eq!(copier.next()?, None, "no track is rewritten");
        splice_stream(&mut copier, from, stream)?;
        let warnings = copier.finish()?;

        Ok(Copied {
            bytes: fs::read(&to).unwrap(),
            warnings,
            checked: check(&to).expect("the copy passes the checker"),
        })
    }

    /// Gives `copier` every entry and every block of `stream`, the encoded
    /// stream of source track `from`
    pub(super) fn splice_stream(
        copier: &mut Copier,
        from: u64,
        stream: impl Read,
    ) -> Result<(), Error> {
        let mut stream = EncodedStream::open(stream)?;
        while let Some(found) = stream.next()? {
            match found {
                Encoded::Entry { number, data } => {
                    copier.take_encoded_entry(from, number, &data)?;
                }
                Encoded::Block(block) => copier.splice(from, block)?,
            }
        }

        Ok(())
    }

    /// The edits that keep `order`, with track 1 of the encode of track 2
    /// at place `at`. It replaces track 2, or is derived from it
    pub(super) fn kept_with_spliced(order: &[u64], at: usize, derived: bool) -> CopyEdits {
        let spliced = SplicedTrack {
            from: 2,
            number: 1,
            uid: (!derived).then(|| uid(2)),
            derived,
            mappings: Vec::new(),
            ..Default::default()
        };
        let mut edits = kept(order, &[]);
        edits.tracks.insert(at, OutputTrack::Spliced(spliced));
        edits
    }

    /// The fields of entry `number` of `tracks`, the data of Tracks
    pub(super) fn entry_fields(tracks: &[u8], number: usize) -> Vec<(Id, Vec<u8>)> {
        let entries = children(tracks).unwrap();
        fields_of(entries[number - 1].data)
    }

    /// The ID and the data of each field of `entry`, the data of a
    /// TrackEntry
    pub(super) fn fields_of(entry: &[u8]) -> Vec<(Id, Vec<u8>)> {
        let fields = children(entry).unwrap();
        fields
            .iter()
            .map(|f| (f.header.id, f.data.to_vec()))
            .collect()
    }

    /// The Timestamp of each cluster of `file`
    fn cluster_times(file: &[u8]) -> Vec<u64> {
        let elements = children(segment(file)).unwrap();
        let clusters = elements.iter().filter(|e| e.header.id == id::CLUSTER);
        let time = |cluster: &Child| {
            let fields = children(cluster.data).unwrap();
            uint_child(&fields, id::TIMESTAMP).unwrap().unwrap()
        };
        clusters.map(time).collect()
    }

    /// The track, the time and the frame of each block of `file`, in file
    /// order
    fn timed_blocks(file: &[u8]) -> Vec<(u64, u64, String)> {
        let mut out = Vec::new();
        for cluster in children(segment(file)).unwrap() {
            if cluster.header.id != id::CLUSTER {
                continue;
            }
            let fields = children(cluster.data).unwrap();
            let timestamp = uint_child(&fields, id::TIMESTAMP).unwrap().unwrap();
            for field in fields {
                if matches!(field.header.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP) {
                    let data = block_data(&field).unwrap();
                    let head = block_head(data).unwrap();
                    let time = timestamp.saturating_add_signed(head.timecode.into());
                    let frame = String::from_utf8_lossy(&data[head.length..]).into_owned();
                    out.push((head.track, time, frame));
                }
            }
        }
        out
    }

    /// The statistics a Tag holds for 12 bytes in two blocks over 64 ms
    fn counted() -> [(&'static str, &'static str); 7] {
        [
            ("BPS", "1500"),
            ("DURATION", "00:00:00.064000000"),
            ("NUMBER_OF_FRAMES", "2"),
            ("NUMBER_OF_BYTES", "12"),
            ("_STATISTICS_WRITING_APP", APP),
            ("_STATISTICS_WRITING_DATE_UTC", "2033-05-18 03:33:20"),
            (
                "_STATISTICS_TAGS",
                "BPS DURATION NUMBER_OF_FRAMES NUMBER_OF_BYTES",
            ),
        ]
    }

    #[test]
    fn a_derived_track_gets_an_entry_a_uid_and_a_tag_of_its_own() {
        let mut elements = vec![info(), room(), described_tracks()];
        elements.extend(clusters());
        let input = matroska(elements);
        let edits = kept_with_spliced(&ALL, 2, true);

        let copied = copied_with_an_encode(&input, edits, &two_blocks()).unwrap();
        assert_eq!(copied.warnings, Vec::<String>::new());
        let output = copied.bytes;
        let tracks = element(&output, id::TRACKS);
        let written = entries(&tracks);
        let drawn = written[2].1;
        assert_eq!(
            written,
            [(1, uid(1)), (2, uid(2)), (3, drawn), (4, uid(3))],
            "after the track it is made of"
        );
        assert!(drawn != 0 && !ALL.map(uid).contains(&drawn));
        assert_eq!(
            entry_fields(&tracks, 3)[2..],
            [
                (id::LANGUAGE, b"ger".to_vec()),
                (id::FLAG_COMMENTARY, vec![1]),
                (id::FLAG_DEFAULT, vec![0]),
                (id::CODEC_ID, b"A_AC3".to_vec()),
                (id::TRACK_TYPE, vec![2]),
            ]
        );

        // Tracks and its Void take the bytes they took when Tracks went
        // out without the entry: the room for an edit in place, and 1 KB for
        // the spliced track
        let elements = children(segment(&output)).unwrap();
        let at = elements.iter().position(|e| e.header.id == id::TRACKS);
        let (tracks, void) = (&elements[at.unwrap()], &elements[at.unwrap() + 1]);
        assert_eq!(void.header.id, id::VOID);
        assert_eq!(
            (tracks.bytes.len() + void.bytes.len()) as u64,
            described_tracks().bytes().len() as u64 + ROOM + SPLICED_AUDIO_ROOM
        );
        assert!(void.bytes.len() as u64 >= ROOM);

        // the source has no Tags: the output gets them for the statistics
        let uid = Element::uint(id::TAG_TRACK_UID, drawn);
        let expected = Element::Master(id::TAGS, vec![tag(vec![uid], &counted())]);
        let tags = elements.iter().find(|e| e.header.id == id::TAGS).unwrap();
        assert_eq!(tags.bytes, expected.bytes());
        assert!(
            copied.checked.seeks >= 3,
            "Info, Tracks and Tags are listed"
        );
    }

    #[test]
    fn a_replaced_track_keeps_its_uid_its_name_its_tag_and_its_chapters() {
        let statistics = tag(
            vec![Element::uint(id::TAG_TRACK_UID, uid(2))],
            &[("TITLE", "t"), ("NUMBER_OF_FRAMES", "9")],
        );
        let chapters = Element::Master(id::CHAPTERS, vec![edition(&[2])]);
        let mut elements = vec![info(), room(), described_tracks(), chapters.clone()];
        elements.extend(clusters());
        elements.push(Element::Master(id::TAGS, vec![statistics]));
        let input = matroska(elements);
        let edits = kept_with_spliced(&[1, 3], 1, false);

        let copied = copied_with_an_encode(&input, edits, &two_blocks()).unwrap();
        let output = copied.bytes;
        let tracks = element(&output, id::TRACKS);
        assert_eq!(entries(&tracks), [(1, uid(1)), (2, uid(2)), (3, uid(3))]);
        assert_eq!(
            entry_fields(&tracks, 2)[2..],
            [
                (id::NAME, b"Main".to_vec()),
                (id::LANGUAGE, b"ger".to_vec()),
                (id::FLAG_DEFAULT, vec![1]),
                (id::FLAG_COMMENTARY, vec![1]),
                (id::CODEC_ID, b"A_AC3".to_vec()),
                (id::TRACK_TYPE, vec![2]),
            ]
        );

        // the blocks of the encode take the place of the track's own
        let of_track_2: Vec<String> = timed_blocks(&output)
            .into_iter()
            .filter(|(track, ..)| *track == 2)
            .map(|(.., frame)| frame)
            .collect();
        assert_eq!(of_track_2, ["first", "second!"]);

        // what names the UID stays, and the Tag has the encode's statistics
        let expected = tag(
            vec![Element::uint(id::TAG_TRACK_UID, uid(2))],
            &[("TITLE", "t"), ("NUMBER_OF_FRAMES", "2")],
        );
        let tags = Element::Master(id::TAGS, vec![expected]);
        assert_eq!(element(&output, id::TAGS), tags.data());
        assert_eq!(element(&output, id::CHAPTERS), chapters.data());
    }

    #[test]
    fn a_spliced_track_without_its_entry_its_blocks_or_tracks_fails_the_copy() {
        let failed = |input: &[u8], stream: &[u8], reason: &str| {
            let edits = kept_with_spliced(&ALL, 3, true);
            let copied = copied_with_an_encode(input, edits, stream).map(|_| ());
            refused(copied, reason)
        };
        let mut elements = vec![info(), room(), described_tracks()];
        elements.extend(clusters());
        let input = matroska(elements);
        let block = || cluster(0, vec![simple_block(1, 0, b"first")]);

        let without_entry = matroska(vec![block()]);
        assert!(failed(
            &input,
            &without_entry,
            "the encode of track 2 wrote no track 1"
        ));
        assert!(failed(
            &input,
            &encoded(Vec::new()),
            "the encode of track 2 wrote no block of its track 1"
        ));
        let of_another_track = encoded(vec![cluster(0, vec![simple_block(4, 0, b"first")])]);
        assert!(failed(
            &input,
            &of_another_track,
            "the encode of track 2 wrote a block of track 4, which the output does not take"
        ));

        let private = Element::Data(id::CODEC_PRIVATE, vec![0; 3000]);
        let large = matroska(vec![
            Element::Master(id::TRACKS, vec![track_entry(1, 999, vec![private])]),
            block(),
        ]);
        assert!(failed(
            &input,
            &large,
            "Tracks with the encoded tracks takes"
        ));

        let without_tracks = matroska([vec![info(), room()], clusters()].concat());
        assert!(failed(
            &without_tracks,
            &two_blocks(),
            "the source has no Tracks before its first cluster"
        ));
    }

    #[test]
    fn a_spliced_block_goes_before_the_first_block_of_its_cluster_that_starts_later() {
        // the video in decode order, and the audio the encode replaces
        let input = matroska(vec![
            info(),
            room(),
            described_tracks(),
            cluster(
                0,
                vec![
                    simple_block(1, 0, b"v0"),
                    simple_block(2, 0, b"a0"),
                    simple_block(1, 120, b"v120"),
                    simple_block(1, 40, b"v40"),
                    simple_block(1, 80, b"v80"),
                ],
            ),
            cluster(
                160,
                vec![simple_block(1, 0, b"v160"), simple_block(2, 5, b"a165")],
            ),
        ]);
        let times = [0, 30, 100, 130, 160, 190];
        let blocks = times.map(|time| simple_block(1, time, format!("e{time}").as_bytes()));
        let stream = encoded(vec![cluster(0, blocks.to_vec())]);
        let edits = kept_with_spliced(&[1, 3], 1, false);

        let copied = copied_with_an_encode(&input, edits, &stream).unwrap();
        let output = copied.bytes;
        let expected = [
            (1, 0, "v0"),
            (2, 0, "e0"),
            (2, 30, "e30"),
            (2, 100, "e100"),
            (1, 120, "v120"),
            (1, 40, "v40"),
            (1, 80, "v80"),
            (2, 130, "e130"),
            (1, 160, "v160"),
            (2, 160, "e160"),
            (2, 190, "e190"),
        ];
        assert_eq!(
            timed_blocks(&output),
            expected.map(|(track, time, frame)| (track, time, frame.to_owned()))
        );
        assert_eq!(cluster_times(&output), [0, 160]);
        // the video's cue points are the ones a player seeks by
        assert!(!top_level(&output).contains(&id::CUES));
    }

    #[test]
    fn short_ticks_put_a_block_in_the_next_cluster_or_in_one_of_its_own() {
        // audio alone, at the ticks mkvmerge gives 48 kHz. The clusters are
        // further apart than the 16 bits of a block's time reach
        let audio = |frame: &[u8]| vec![simple_block(2, 0, frame)];
        let input = matroska(vec![
            info_at(20_832),
            room(),
            three_tracks(),
            cluster(0, audio(b"a")),
            cluster(48_000, audio(b"b")),
            cluster(150_000, audio(b"c")),
        ]);
        let last = vec![
            Element::uint(id::BLOCK_DURATION, 32),
            Element::Data(id::DISCARD_PADDING, vec![0x00, 0xD3, 0x65, 0x17]),
        ];
        let stream = encoded(vec![cluster(
            0,
            vec![
                simple_block(1, 0, b"e0"),
                simple_block(1, 500, b"e500"),
                simple_block(1, 800, b"e800"),
                simple_block(1, 2000, b"e2000"),
                block_group(1, 2032, b"e2032", last),
            ],
        )]);
        let edits = kept_with_spliced(&[1, 3], 1, false);

        let copied = copied_with_an_encode(&input, edits, &stream).unwrap();
        let output = copied.bytes;
        // 500 ms is in reach of the first cluster, and 800 ms only of the
        // second, 9598 ticks before it. 2000 ms is in reach of neither
        let expected = [
            (2, 0, "e0"),
            (2, 24_002, "e500"),
            (2, 38_402, "e800"),
            (2, 96_006, "e2000"),
            (2, 97_542, "e2032"),
        ];
        assert_eq!(
            timed_blocks(&output),
            expected.map(|(track, time, frame)| (track, time, frame.to_owned()))
        );
        assert_eq!(
            cluster_times(&output),
            [0, 48_000, 96_006],
            "a cluster left without a block is left out"
        );

        // the duration is in the output's ticks, and the padding as it was
        let clusters = children(segment(&output)).unwrap();
        let last_cluster = clusters.iter().rfind(|e| e.header.id == id::CLUSTER);
        let fields = children(last_cluster.unwrap().data).unwrap();
        let group = children(fields.last().unwrap().data).unwrap();
        assert_eq!(uint_child(&group, id::BLOCK_DURATION).unwrap(), Some(1536));
        let padding = group.iter().find(|f| f.header.id == id::DISCARD_PADDING);
        assert_eq!(padding.unwrap().data, [0x00, 0xD3, 0x65, 0x17]);

        // without video, each cluster gets a cue point for the spliced track
        assert_eq!(copied.checked.cues, 3);
        let cued: Vec<u64> = cue_positions(&output).iter().map(|c| c.0).collect();
        assert_eq!(cued, [2, 2, 2]);
    }

    #[test]
    fn blocks_before_the_first_cluster_and_past_the_last_are_placed() {
        let input = matroska(vec![
            info(),
            room(),
            described_tracks(),
            cluster(
                1000,
                vec![simple_block(1, 0, b"v"), simple_block(2, 0, b"a")],
            ),
            cluster(2000, vec![simple_block(1, 0, b"w")]),
        ]);
        let stream = encoded(vec![
            cluster(
                990,
                vec![simple_block(1, 0, b"e990"), simple_block(1, 10, b"e1000")],
            ),
            cluster(
                42_000,
                vec![
                    simple_block(1, 0, b"e42000"),
                    simple_block(1, 32, b"e42032"),
                ],
            ),
            cluster(75_000, vec![simple_block(1, 0, b"e75000")]),
        ]);
        let edits = kept_with_spliced(&ALL, 2, true);

        let copied = copied_with_an_encode(&input, edits, &stream).unwrap();
        let output = copied.bytes;
        // the derived track is track 3, beside the track 2 it is made of
        let expected = [
            (3, 990, "e990"),
            (1, 1000, "v"),
            (2, 1000, "a"),
            (3, 1000, "e1000"),
            (1, 2000, "w"),
            (3, 42_000, "e42000"),
            (3, 42_032, "e42032"),
            (3, 75_000, "e75000"),
        ];
        assert_eq!(
            timed_blocks(&output),
            expected.map(|(track, time, frame)| (track, time, frame.to_owned()))
        );
        assert_eq!(
            cluster_times(&output),
            [1000, 2000, 42_000, 75_000],
            "as many new clusters as the blocks need"
        );
    }

    /// A copier of `input` that feeds the tracks `fed` to encodes, beside
    /// the directory that holds its files
    fn open_feeding(input: &[u8], fed: &[u64]) -> (tempfile::TempDir, Copier) {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&from, input).unwrap();
        let edits = CopyEdits {
            fed: fed.to_vec(),
            ..kept(&ALL, &[])
        };

        let copier = Copier::open(&from, &to, edits).unwrap();
        (dir, copier)
    }

    /// Everything the reader of encoded streams finds in `stream`
    fn read_stream(stream: &[u8]) -> Vec<Encoded> {
        let mut stream = EncodedStream::open(stream).unwrap();
        let mut found = Vec::new();
        while let Some(next) = stream.next().unwrap() {
            found.push(next);
        }

        found
    }

    /// The block `element` as the reader of encoded streams finds it in a
    /// feed, `ticks` into a stream of `timestamp_scale` nanoseconds a tick
    fn fed_block(ticks: u64, timestamp_scale: u64, element: Element) -> Encoded {
        Encoded::Block(EncodedBlock {
            track: 1,
            ticks,
            timestamp_scale,
            exact_time: None,
            element: element.bytes(),
        })
    }

    #[test]
    fn the_feed_of_a_track_is_a_stream_of_its_entry_and_its_blocks() {
        let mut elements = vec![info(), room(), described_tracks()];
        elements.extend(clusters());
        let input = matroska(elements);
        let (_dir, mut copier) = open_feeding(&input, &[2]);

        // the track has a block in two of the three clusters
        assert_eq!(copier.next().unwrap(), None);
        let parts = copier.take_feed_parts();
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|part| part.from == 2));
        assert_eq!(copier.take_feed_parts(), Vec::new(), "each is given once");
        let stream: Vec<u8> = parts.into_iter().flat_map(|part| part.bytes).collect();
        let found = read_stream(&stream);

        // the entry as the source has it, as track 1
        let Encoded::Entry { number: 1, data } = &found[0] else {
            panic!("the stream starts with the entry of its track 1");
        };
        let fields = fields_of(data);
        let source = entry_fields(&element(&input, id::TRACKS), 2);
        assert_eq!(fields[0], (id::TRACK_NUMBER, vec![1]));
        assert_eq!(fields[1..], source[1..]);

        assert_eq!(
            found[1..],
            [
                fed_block(0, 1_000_000, simple_block(1, 0, b"audio")),
                fed_block(85, 1_000_000, simple_block(1, 5, b"audio")),
            ]
        );
        copier.finish().unwrap();
    }

    #[test]
    fn a_feed_starts_with_the_first_cluster_and_keeps_each_block_whole() {
        // a laced block, and a BlockGroup with a duration
        let laced = Element::Data(id::SIMPLE_BLOCK, block(2, 3, 0x86, b"laced frames"));
        let duration = vec![Element::uint(id::BLOCK_DURATION, 32)];
        let input = matroska(vec![
            info_at(20_832),
            room(),
            described_tracks(),
            cluster(0, vec![simple_block(1, 0, b"video")]),
            cluster(
                900,
                vec![laced, block_group(2, 40, b"group", duration.clone())],
            ),
        ]);
        let (_dir, mut copier) = open_feeding(&input, &[2]);
        assert_eq!(copier.next().unwrap(), None);

        // the stream's start comes with the first cluster, where the track
        // has no block yet
        let parts = copier.take_feed_parts();
        let [start, blocks] = &parts[..] else {
            panic!("two parts of the feed of track 2, got {}", parts.len());
        };
        assert!(matches!(
            read_stream(&start.bytes)[..],
            [Encoded::Entry { number: 1, .. }]
        ));

        let stream = [&start.bytes[..], &blocks.bytes].concat();
        let laced = Element::Data(id::SIMPLE_BLOCK, block(1, 3, 0x86, b"laced frames"));
        assert_eq!(
            read_stream(&stream)[1..],
            [
                fed_block(903, 20_832, laced),
                fed_block(940, 20_832, block_group(1, 40, b"group", duration)),
            ]
        );
    }

    #[test]
    fn a_fed_track_the_source_does_not_have_fails_the_copy() {
        let mut elements = vec![info(), room(), described_tracks()];
        elements.extend(clusters());
        let input = matroska(elements);
        let (_dir, mut copier) = open_feeding(&input, &[7]);

        let read = copier.next().map(|_| ());
        assert!(refused(read, "the source has no track 7 to encode"));
    }

    #[test]
    fn a_feed_ends_once_its_track_has_no_block_for_ten_seconds() {
        // track 2 has a block at 5 ms and none again until 11 s. Track 3
        // has no block
        let video = |timestamp| cluster(timestamp, vec![simple_block(1, 0, b"video")]);
        let input = matroska(vec![
            info(),
            room(),
            described_tracks(),
            cluster(
                0,
                vec![simple_block(1, 0, b"video"), simple_block(2, 5, b"audio")],
            ),
            video(10_005),
            video(10_006),
            cluster(11_000, vec![simple_block(2, 0, b"audio")]),
        ]);
        let (_dir, mut copier) = open_feeding(&input, &[2, 3]);

        // ten seconds after the block the feed goes on, and a tick later
        // it has ended
        assert!(copier.read_next_cluster().unwrap());
        assert!(copier.read_next_cluster().unwrap());
        assert_eq!(copier.take_ended_feeds(), Vec::<u64>::new());
        assert!(copier.read_next_cluster().unwrap());
        assert_eq!(copier.take_ended_feeds(), [2], "track 3 has not started");
        assert_eq!(copier.take_ended_feeds(), Vec::<u64>::new(), "given once");

        let resumed = copier.read_next_cluster().map(|_| ());
        let reason = "track 2 resumes after more than 10 s without a block";
        assert!(refused(resumed, reason));
    }

    #[test]
    fn a_gap_ends_no_video_feed_and_no_feed_whose_track_is_in_the_cluster() {
        // every track jumps by 15 s between the two clusters. Track 1 is
        // the video, track 2 an audio track
        let both = |timestamp| {
            let blocks = vec![simple_block(1, 0, b"video"), simple_block(2, 5, b"audio")];
            cluster(timestamp, blocks)
        };
        let input = matroska(vec![
            info(),
            room(),
            described_tracks(),
            both(0),
            both(15_000),
            // the audio is quiet from here on, and so is the video until
            // the last cluster
            cluster(15_010, vec![simple_block(3, 0, b"other")]),
            cluster(26_000, vec![simple_block(3, 0, b"other")]),
            cluster(40_000, vec![simple_block(1, 0, b"video")]),
        ]);
        let (_dir, mut copier) = open_feeding(&input, &[1, 2]);

        assert!(copier.read_next_cluster().unwrap());
        assert!(copier.read_next_cluster().unwrap(), "the jump ends no feed");
        assert_eq!(copier.take_ended_feeds(), Vec::<u64>::new());
        assert!(copier.read_next_cluster().unwrap());
        assert!(copier.read_next_cluster().unwrap());
        assert_eq!(copier.take_ended_feeds(), [2], "the audio alone");
        assert!(copier.read_next_cluster().unwrap(), "the video resumes");
    }

    #[test]
    fn a_cluster_waits_for_the_blocks_an_encode_still_has_for_it() {
        let mut elements = vec![info(), room(), described_tracks()];
        elements.extend(clusters());
        let input = matroska(elements);
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&from, &input).unwrap();
        let edits = kept_with_spliced(&[1, 3], 1, false);
        let mut copier = Copier::open(&from, &to, edits).unwrap();
        let held = |copier: &mut Copier| {
            copier.flush().unwrap();
            copier.held.len()
        };
        let block = |ticks| EncodedBlock {
            track: 1,
            ticks,
            timestamp_scale: 1_000_000,
            exact_time: None,
            element: simple_block(1, 0, b"e").bytes(),
        };

        // track 2 has a block in the first cluster, so each cluster waits
        assert_eq!(copier.next().unwrap(), None);
        assert_eq!(held(&mut copier), 3);
        copier.splice(2, block(0)).unwrap();
        assert_eq!(held(&mut copier), 3, "more may come before 80 ms");
        copier.splice(2, block(80)).unwrap();
        assert_eq!(held(&mut copier), 2, "the first cluster is whole");
        copier.splice(2, block(200)).unwrap();
        assert_eq!(held(&mut copier), 1, "the last cluster's end is not known");
        copier.note_encode_ended(2).unwrap();
        assert_eq!(held(&mut copier), 0);
    }

    #[test]
    fn holding_past_the_bound_for_an_encode_fails_naming_its_track() {
        let second = |at| cluster(at, vec![simple_block(2, 0, &[0; 100])]);
        let input = matroska(vec![
            info(),
            room(),
            described_tracks(),
            second(0),
            second(1000),
            second(2000),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
        fs::write(&from, &input).unwrap();
        let edits = kept_with_spliced(&[1, 3], 1, false);
        let mut copier = Copier::open(&from, &to, edits).unwrap();
        copier.max_held = 250;

        // the encode returns nothing
        let read = copier.next().map(|_| ());
        assert!(refused(read, "the encode of track 2 is 2.0 s behind"));
    }

    #[test]
    fn a_laced_frame_and_a_second_segment_fail_the_copy() {
        let laced = Element::Data(id::SIMPLE_BLOCK, block(1, 0, 0x82, b"frames"));
        let input = matroska(vec![cluster(0, vec![laced])]);
        let rewritten = copy(&input, &[1], |block| block.frame.to_vec());
        assert!(refused(rewritten.map(|_| ()), "laced"));
        // another track's laced blocks are copied as they are
        let copied = copy(&input, &[2], |_| unreachable!("track 2 has no blocks"));
        assert_eq!(unindexed(&copied.unwrap()), input);

        let segment = Element::Wide(id::SEGMENT, vec![cluster(0, Vec::new())]);
        let twice = file(&[ebml_header("matroska", 4, 8), segment.clone(), segment]);
        let copied = copy(&twice, &[], |_| unreachable!("nothing is rewritten"));
        assert!(refused(copied.map(|_| ()), "second Segment"));
    }

    #[test]
    fn a_webm_input_is_copied_into_matroska() {
        let webm = file(&[
            ebml_header("webm", 4, 8),
            Element::Wide(id::SEGMENT, Vec::new()),
        ]);
        let copied = copy(&webm, &[], |_| unreachable!("nothing is rewritten"));
        let header = ebml_header("matroska", 4, 8).bytes();
        assert!(copied.unwrap().starts_with(&header));
    }

    #[test]
    fn tracks_after_the_clusters_are_read_before_them() {
        let record = Element::Data(id::CODEC_PRIVATE, b"record".to_vec());
        let entries = vec![
            track_entry(1, uid(1), vec![record]),
            track_entry(2, uid(2), Vec::new()),
            track_entry(3, uid(3), Vec::new()),
        ];
        let length =
            |elements: &[Element]| -> u64 { elements.iter().map(|e| e.bytes().len() as u64).sum() };
        let at = length(&[seek_head(&[(id::TRACKS, 0)]), info()]) + length(&clusters());
        let mut segment = vec![seek_head(&[(id::TRACKS, at)]), info()];
        segment.extend(clusters());
        segment.push(Element::Master(id::TRACKS, entries));

        let mut records = Vec::new();
        let rewritten = copy(&matroska(segment), &[1], |block| {
            records.push(block.codec_private.map(<[u8]>::to_vec));
            block.frame.to_vec()
        });
        rewritten.unwrap();
        assert_eq!(records, vec![Some(b"record".to_vec()); 3]);
    }

    #[test]
    fn what_follows_the_segment_is_left_out() {
        let input = film(b"one", b"two");
        let nothing = |_: Block| -> FrameBuf { unreachable!("nothing is rewritten") };
        let left_out = |after: &[u8]| {
            let copied = copied(&[&input, after].concat(), kept(&ALL, &[]), |_| 0, nothing);
            let copied = copied.unwrap();
            assert_eq!(unindexed(&copied.bytes), input);
            copied.warnings
        };

        let warned = |bytes: usize| {
            vec![format!(
                "the source has {bytes} bytes after its Segment, which the copy leaves out"
            )]
        };
        assert_eq!(left_out(&[0; 4096]), warned(4096));
        let tags = tags().bytes();
        assert_eq!(left_out(&tags), warned(tags.len()));
        let void = Element::Data(id::VOID, vec![0; 10]).bytes();
        assert_eq!(left_out(&void), Vec::<String>::new());
    }

    #[test]
    fn damaged_cues_are_left_out() {
        // the first CuePoint names the first block, so Cues read in part
        // would keep it. The second has a CueTime that claims eight bytes
        // and has one
        let damaged = Element::Data(id::CUE_POINT, vec![0xB3, 0x88, 0x00]);
        let cues = |first: u64| {
            let points = vec![cue_point(0, 1, first, None), damaged.clone()];
            Element::Master(id::CUES, points)
        };
        let length =
            |elements: &[Element]| -> u64 { elements.iter().map(|e| e.bytes().len() as u64).sum() };

        // met by the walk before the clusters, and listed after them
        let mut before = vec![info(), cues(length(&[info(), cues(0)]))];
        before.extend(clusters());
        let head = [seek_head(&[(id::CUES, 0)]), info()];
        let listed = length(&head) + length(&clusters());
        let mut after = vec![seek_head(&[(id::CUES, listed)]), info()];
        after.extend(clusters());
        after.push(cues(length(&head)));

        for (segment, at) in [(before, length(&[info()])), (after, listed)] {
            let copied = copied(
                &matroska(segment),
                kept(&ALL, &[1]),
                |_| 0,
                |block| block.frame.to_vec(),
            );
            let copied = copied.unwrap();
            assert!(!top_level(&copied.bytes).contains(&id::CUES));
            assert_eq!(
                copied.warnings,
                [format!(
                    "the source's Cues at {at} is damaged and left out: element 0xb3 runs past its parent"
                )]
            );
        }
    }

    #[test]
    fn the_ebml_header_allows_what_the_copy_writes() {
        let segment = Element::Wide(
            id::SEGMENT,
            vec![cluster(0, vec![simple_block(1, 0, b"one")])],
        );
        let old = file(&[ebml_header("matroska", 2, 4), segment.clone()]);
        let copied = copy(&old, &[], |_| unreachable!("nothing is rewritten"));

        assert_eq!(
            unindexed(&copied.unwrap()),
            file(&[ebml_header("matroska", 4, 8), segment])
        );
    }

    /// A file's top-level elements
    struct Elements {
        input: BufReader<File>,
        end: u64,
    }

    impl Elements {
        fn open(path: &Path) -> Elements {
            let len = fs::metadata(path).unwrap().len();
            let mut input = BufReader::new(File::open(path).unwrap());
            let ebml = Header::read(&mut input).unwrap().unwrap();
            read_data(&mut input, ebml).unwrap();
            let segment = Header::read(&mut input).unwrap().unwrap();
            let start = input.stream_position().unwrap();
            let end = segment.size.map_or(len, |size| start + size);
            Elements { input, end }
        }
    }

    impl Iterator for Elements {
        type Item = (Id, Vec<u8>);

        fn next(&mut self) -> Option<(Id, Vec<u8>)> {
            if self.input.stream_position().unwrap() >= self.end {
                return None;
            }
            let header = Header::read(&mut self.input).unwrap()?;
            Some((header.id, read_data(&mut self.input, header).unwrap()))
        }
    }

    /// `path`'s top-level elements, but for the SeekHeads, Voids, Cues and
    /// Tags a copy writes anew. Info comes without the fields the copy
    /// writes
    fn compared(path: &Path) -> impl Iterator<Item = (Id, Vec<u8>)> {
        let written = [
            id::CRC_32,
            id::SEGMENT_UUID,
            id::DATE_UTC,
            id::MUXING_APP,
            id::WRITING_APP,
        ];
        Elements::open(path).filter_map(move |(id, data)| match id {
            id::SEEK_HEAD | id::VOID | id::CUES | id::TAGS => None,
            id::INFO => {
                let fields = children(&data).unwrap().into_iter();
                let rest = fields.filter(|f| !written.contains(&f.header.id));
                Some((id, rest.flat_map(|f| f.bytes.to_vec()).collect()))
            }
            _ => Some((id, data)),
        })
    }

    /// mkvpropedit in tools/, when it is there
    fn mkvpropedit() -> Option<PathBuf> {
        dev_tool("mkvpropedit")
    }

    #[test]
    fn ffmpeg_decodes_the_feed_of_a_track_to_the_samples_of_the_file() {
        let ffmpeg = testing::ffmpeg();
        let Some(mkvmerge) = dev_tool("mkvmerge") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let (input, feed, output) = (path("in.mkv"), path("feed.mka"), path("out.mkv"));
        // three seconds of video and of AC-3
        mpeg4_ac3_file(&ffmpeg, &mkvmerge, dir.path(), 3, 3);

        // the audio is track 2, fed and kept
        let edits = CopyEdits {
            fed: vec![2],
            ..every_track(Path::new(&input), &[])
        };
        let mut copier = Copier::open(Path::new(&input), Path::new(&output), edits).unwrap();
        assert_eq!(copier.next().unwrap(), None);
        let parts = copier.take_feed_parts().into_iter();
        let stream: Vec<u8> = parts.flat_map(|part| part.bytes).collect();
        fs::write(&feed, stream).unwrap();
        copier.finish().unwrap();

        // the MD5 of the samples ffmpeg decodes
        let samples = |file: &str, stream: &str| {
            let read = ["-v", "error", "-i", file, "-map", stream];
            let (md5, _) = run_tool(&ffmpeg, &[&read[..], &["-f", "md5", "-"]].concat());
            md5
        };
        let of_feed = samples(&feed, "0:0");
        assert!(of_feed.starts_with("MD5="), "{of_feed}");
        assert_eq!(of_feed, samples(&input, "0:1"));
    }

    #[test]
    fn a_flac_that_ffmpeg_made_is_spliced_into_a_file_that_mkvmerge_made() {
        let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
        let Some(mkvmerge) = dev_tool("mkvmerge") else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
        let (input, stream, output) = (path("in.mkv"), path("encoded.mka"), path("out.mkv"));

        // three seconds of video and of AC-3. Then the FLAC ffmpeg makes
        // of the audio, at the input's times
        mpeg4_ac3_file(&ffmpeg, &mkvmerge, dir.path(), 3, 3);
        let read = ["-v", "error", "-copyts", "-i", &input, "-map", "0:1"];
        let write = [
            "-c:a",
            "flac",
            "-map_metadata",
            "-1",
            "-f",
            "matroska",
            &stream,
        ];
        run_tool(&ffmpeg, &[&read[..], &write].concat());

        // the FLAC takes the place of the AC-3, which mkvmerge wrote as
        // track 2
        let mut edits = every_track(Path::new(&input), &[]);
        let audio = edits.tracks[1].kept().expect("every track is kept");
        let replaced = SplicedTrack {
            from: 2,
            number: 1,
            uid: Some(audio.uid),
            derived: false,
            mappings: Vec::new(),
            ..Default::default()
        };
        edits.tracks[1] = OutputTrack::Spliced(replaced);
        let mut copier = Copier::open(Path::new(&input), Path::new(&output), edits).unwrap();
        assert_eq!(copier.next().unwrap(), None);
        let encoded = BufReader::new(File::open(&stream).unwrap());
        splice_stream(&mut copier, 2, encoded).unwrap();
        assert_eq!(copier.finish().unwrap(), Vec::<String>::new());

        // every position is true, and the tools read the file as it is
        let checked = check(Path::new(&output)).expect("the copy passes the checker");
        assert!(checked.cues > 0 && checked.seeks > 0, "{checked:?}");
        run_mkvmerge(&mkvmerge, &["-J", &output]);
        let (_, errors) = run_tool(&ffmpeg, &["-v", "error", "-i", &output, "-f", "null", "-"]);
        assert_eq!(errors, "", "the output decodes without an error");
        let shown = [
            "-show_entries",
            "stream=codec_name,duration:stream_tags=DURATION",
        ];
        let format = ["-of", "default=nw=1:nk=1", &output];
        let (probed, _) = run_tool(&ffprobe, &[&["-v", "error"], &shown[..], &format].concat());
        let lines: Vec<&str> = probed.lines().collect();
        assert_eq!(lines[0], "mpeg4", "{probed}");
        assert!(lines.contains(&"flac"), "{probed}");
        // the statistics of the FLAC say three seconds, as the AC-3's did
        let durations = lines.iter().filter(|line| line.starts_with("00:00:0"));
        assert_eq!(durations.count(), 2, "{probed}");
    }

    /// Runs mkvpropedit on `file` with `args`
    fn run_mkvpropedit(tool: &Path, file: &Path, args: &[&str]) {
        let output = std::process::Command::new(tool)
            .arg(file)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    /// Every track of `clip` kept in its order, `rewritten` among them
    pub(super) fn every_track(clip: &Path, rewritten: &[u64]) -> CopyEdits {
        let (_, tracks) = (Elements::open(clip))
            .find(|(id, _)| *id == id::TRACKS)
            .expect("the clip has Tracks");
        let kept = entries(&tracks).into_iter().map(|(number, uid)| {
            OutputTrack::Kept(KeptTrack {
                number,
                uid,
                rewritten: rewritten.contains(&number),
                mappings: MappingEdits::default(),
                codec_private: CodecPrivateEdit::Keep,
                ..Default::default()
            })
        });
        CopyEdits {
            tracks: kept.collect(),
            fed: Vec::new(),
            names: BTreeMap::new(),
            carried: Vec::new(),
            drop_chapters: false,
            ..Default::default()
        }
    }

    /// Set `REMUXKIT_DV_CLIP` to a Matroska file to copy it with its track 1
    /// handed out and given back as it was, 48 blocks late. The copy has
    /// the source's elements, and every cue of it
    #[test]
    fn a_file_given_its_own_frames_back_is_the_same_file() {
        let Ok(clip) = std::env::var("REMUXKIT_DV_CLIP") else {
            return;
        };
        let clip = PathBuf::from(clip);
        let dir = tempfile::tempdir().unwrap();
        let copied = dir.path().join("copy.mkv");
        let mut copier = Copier::open(&clip, &copied, every_track(&clip, &[1])).unwrap();
        let mut waiting = VecDeque::new();
        let mut blocks = 0;
        while let Some(block) = copier.next().unwrap() {
            waiting.push_back((block.decoded, block.frame.to_vec()));
            if waiting.len() > 48 {
                let (decoded, frame) = waiting.pop_front().unwrap();
                copier.replace(1, decoded, frame).unwrap();
            }
            blocks += 1;
        }
        for (decoded, frame) in waiting {
            copier.replace(1, decoded, frame).unwrap();
        }
        let warnings = copier.finish().unwrap();
        assert!(blocks > 48);
        assert_eq!(warnings, Vec::<String>::new());

        let source = check(&clip).unwrap();
        let output = check(&copied).unwrap();
        assert_eq!(output.cues, source.cues);
        println!("{source:?} and {output:?}");

        let elements = compared(&clip).zip(compared(&copied));
        for (n, ((a, left), (b, right))) in elements.enumerate() {
            assert!(
                a == b && left == right,
                "element {n} differs: {a:#x} and {b:#x}"
            );
        }
        assert_eq!(compared(&clip).count(), compared(&copied).count());
    }

    /// Set `REMUXKIT_DV_CLIP` as above, with mkvpropedit in tools/. A title
    /// and a track name fit in the room the copy leaves, so the file keeps
    /// its length
    #[test]
    fn mkvpropedit_edits_a_copy_in_place() {
        let (Ok(clip), Some(tool)) = (std::env::var("REMUXKIT_DV_CLIP"), mkvpropedit()) else {
            return;
        };
        let clip = PathBuf::from(clip);
        let dir = tempfile::tempdir().unwrap();
        let copied = dir.path().join("copy.mkv");
        let copier = Copier::open(&clip, &copied, every_track(&clip, &[])).unwrap();
        copier.finish().unwrap();
        let length = fs::metadata(&copied).unwrap().len();
        let checked = check(&copied).unwrap();

        let title = format!("title={}", "n".repeat(500));
        let name = format!("name={}", "n".repeat(500));
        let edits = [
            "--edit", "info", "--set", &title, "--edit", "track:1", "--set", &name,
        ];
        run_mkvpropedit(&tool, &copied, &edits);
        assert_eq!(fs::metadata(&copied).unwrap().len(), length);
        assert_eq!(check(&copied).unwrap(), checked);
    }

    /// The statistics in `file`'s Tags for track `uid`, by name
    fn track_statistics(file: &Path, uid: u64) -> Vec<(String, String)> {
        let names = ["BPS", "DURATION", "NUMBER_OF_FRAMES", "NUMBER_OF_BYTES"];
        let (_, tags) = (Elements::open(file))
            .find(|(id, _)| *id == id::TAGS)
            .expect("the file has Tags");

        let mut found = Vec::new();
        let tags = children(&tags).unwrap().into_iter();
        for tag in tags.filter(|c| c.header.id == id::TAG) {
            let fields = children(tag.data).unwrap();
            let targets = fields.iter().find(|f| f.header.id == id::TARGETS);
            let targets = children(targets.unwrap().data).unwrap();
            if uint_child(&targets, id::TAG_TRACK_UID).unwrap() != Some(uid) {
                continue;
            }
            for simple in fields.iter().filter(|f| f.header.id == id::SIMPLE_TAG) {
                let simple = children(simple.data).unwrap();
                let text = |id| {
                    let field = simple.iter().find(|f| f.header.id == id).unwrap();
                    String::from_utf8_lossy(field.data).into_owned()
                };
                if names.contains(&text(id::TAG_NAME).as_str()) {
                    found.push((text(id::TAG_NAME), text(id::TAG_STRING)));
                }
            }
        }
        found.sort();
        found.dedup();
        found
    }

    /// Set `REMUXKIT_DV_CLIP` as above, with mkvpropedit in tools/. The
    /// statistics the copy writes for its rewritten track 1 are the ones
    /// mkvpropedit computes
    #[test]
    fn the_statistics_are_the_ones_mkvpropedit_computes() {
        let (Ok(clip), Some(tool)) = (std::env::var("REMUXKIT_DV_CLIP"), mkvpropedit()) else {
            return;
        };
        let clip = PathBuf::from(clip);
        let dir = tempfile::tempdir().unwrap();
        let copied = dir.path().join("copy.mkv");
        let edits = every_track(&clip, &[1]);
        let mut kept = edits.tracks.iter().filter_map(OutputTrack::kept);
        let uid = kept.find(|track| track.number == 1).unwrap().uid;
        let mut copier = Copier::open(&clip, &copied, edits).unwrap();
        while let Some(block) = copier.next().unwrap() {
            let (track, decoded, frame) = (block.track, block.decoded, block.frame.to_vec());
            copier.replace(track, decoded, frame).unwrap();
        }
        copier.finish().unwrap();

        let ours = track_statistics(&copied, uid);
        assert_eq!(ours.len(), 4, "{ours:?}");
        run_mkvpropedit(&tool, &copied, &["--add-track-statistics-tags"]);
        assert_eq!(ours, track_statistics(&copied, uid));
        println!("{ours:?}");
    }
}
