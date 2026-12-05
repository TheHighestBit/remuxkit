mod blocks;
mod cues;
mod head;
mod statistics;

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::time::Duration;

pub(crate) use self::blocks::Block;
use self::cues::{Cue, write_cues};
use self::head::{
    Added, InfoFields, Kind, MILLISECOND, attached_file_start, default_duration, doc_type_version,
    number_entry, set_uint, timestamp_scale, write_ebml_header,
};
use self::statistics::{Counted, Writer, with_statistics};
use crate::ebml::{Header, read_uint, write_element, write_uint, write_void};
use crate::id::{self, Id};
use crate::index::{SEEK_HEAD_SPAN, write_seek_head};
use crate::info::BlockSpan;
use crate::{DocType, Error, Packet, TrackEntry, webm};

pub use self::head::{Attachment, AttachmentData, Head, MuxerOptions, TimestampScale, TrackNumber};

/// The bytes a cluster's buffer keeps ahead of its blocks, for the
/// Cluster's header and its Timestamp: an ID of four bytes and a size of
/// up to eight, then an ID, a size and up to eight bytes of value
const CLUSTER_HEAD_ROOM: usize = 4 + 8 + 1 + 1 + 8;

/// A cluster ends once it holds this many blocks, or frames of more than
/// this many bytes. Both are mkvmerge's
const MOST_CLUSTER_BLOCKS: u32 = 65535;
const MOST_CLUSTER_BYTES: u64 = 1_500_000;

/// The largest buffer a cluster leaves for the next one. One frame of an
/// unusual size does not leave its room held to the file's end
const MOST_KEPT_BYTES: usize = 16 << 20;

/// The longest a cluster's blocks lie apart, and the most ticks they do.
/// A block's time from its cluster takes a signed 16 bits (RFC 9559,
/// 10.1). Both are mkvmerge's
const MOST_CLUSTER_NANOS: u64 = 5_000_000_000;
const MOST_CLUSTER_TICKS: u64 = 32700;

/// Without a video track, an audio track gets a cue point at its first
/// block, and at the first block this long after its last one
const AUDIO_CUE_EVERY: Duration = Duration::from_millis(500);

/// The bytes Info grows by when its Duration is written at the end: the
/// element's eleven, and one for a size that then takes a byte more
const INFO_GROWS_BY: u64 = 12;

/// The bytes a MaxBlockAdditionID takes at its largest: its ID, its size
/// and eight bytes of value. `finish` sets it in each entry
const MAX_BLOCK_ADDITION_ID_LENGTH: u64 = 2 + 1 + 8;

/// The bytes an entry that comes late may take over the room asked for
/// it: its MaxBlockAdditionID, and a size that then takes a byte more
const LATE_ENTRY_GROWS_BY: u64 = MAX_BLOCK_ADDITION_ID_LENGTH + 1;

/// The most bytes the header of Tracks takes: a four-byte ID and a size
const TRACKS_HEADER_AT_MOST: u64 = 4 + 8;

/// The most bytes Info or Tracks takes with the room after it. The room
/// is written as a Void when the file starts, so it is held once
const MOST_ROOM: u64 = 1 << 30;

/// The bytes read at a time from an attachment that is streamed, and the
/// most the head's buffer holds before it goes out. `io::copy` moves 8 KiB
/// a call: 51,200 calls for 200 MB, against 400
const ATTACHMENT_CHUNK: usize = 1 << 20;

/// An attachment of fewer bytes goes out with the head's other bytes, in
/// one write. A larger one is written from where its caller holds it
const SMALL_ATTACHMENT: usize = 64 << 10;

/// Where an element lies that is written again in place, with the Void
/// after it
#[derive(Debug, Clone, Copy)]
struct Place {
    /// From where the output stood when the muxer started
    at: u64,
    /// The bytes the element and its Void take together
    span: u64,
}

/// The output, and how much of it is written
struct Sink<W> {
    output: W,
    /// Where the output stood when the muxer started
    base: u64,
    /// The bytes written from there on, less what was written again in
    /// place
    written: u64,
    /// Whether a write or a seek failed. The output then holds a part of
    /// what was written, at a place the muxer does not know
    failed: bool,
}

impl<W: Write + Seek> Sink<W> {
    /// Fails once the output failed: nothing more can be written where it
    /// belongs
    fn alive(&self) -> Result<(), Error> {
        match self.failed {
            true => Err(Error::Format(
                "the output failed earlier, and the file is not whole".to_owned(),
            )),
            false => Ok(()),
        }
    }

    /// Notes a failure of the output
    fn noted<T>(&mut self, done: io::Result<T>) -> Result<T, Error> {
        self.failed |= done.is_err();

        Ok(done?)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let written = self.output.write_all(bytes);
        self.noted(written)?;
        self.written += bytes.len() as u64;

        Ok(())
    }

    /// Writes what `out` holds, and empties it
    fn write_out(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        self.write(out)?;
        out.clear();

        Ok(())
    }

    /// Writes the next `length` bytes of `data`, a chunk at a time. Returns
    /// how many came, which is fewer where `data` ends first
    fn copy(&mut self, data: &mut dyn Read, length: u64) -> Result<u64, Error> {
        let mut chunk = vec![0; length.min(ATTACHMENT_CHUNK as u64) as usize];
        let mut copied = 0;
        while copied < length {
            let most = (length - copied).min(chunk.len() as u64) as usize;
            let read = match data.read(&mut chunk[..most]) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return self.noted(Err(error)),
            };
            self.write(&chunk[..read])?;
            copied += read as u64;
        }

        Ok(copied)
    }

    /// Writes `bytes` over what lies at `at`, and goes back to the end
    fn write_at(&mut self, at: u64, bytes: &[u8]) -> Result<(), Error> {
        let there = self.output.seek(SeekFrom::Start(self.base + at));
        self.noted(there)?;
        let written = self.output.write_all(bytes);
        self.noted(written)?;
        let back = self.output.seek(SeekFrom::Start(self.base + self.written));
        self.noted(back)?;

        Ok(())
    }
}

/// Tracks of `data` and the Void after it, in exactly `span` bytes. A file
/// without an entry has no Tracks, which holds one entry at least (RFC
/// 9559, 5.1.4.1), and a Void in its place
fn fill_tracks(out: &mut Vec<u8>, data: &[u8], span: u64) -> Result<(), Error> {
    if data.is_empty() {
        write_void(out, span as usize);
        return Ok(());
    }

    fill(out, id::TRACKS, data, span)
}

/// Element `id` of `data` and a Void after it, in exactly `span` bytes.
/// Fails when the element takes more
fn fill(out: &mut Vec<u8>, id: Id, data: &[u8], span: u64) -> Result<(), Error> {
    let mut header = Header::new(id, data.len() as u64);
    let whole = header.len() as u64 + data.len() as u64;
    let rest = span.checked_sub(whole).ok_or_else(|| {
        Error::Format(format!(
            "element {id:#x} takes {whole} bytes, more than the {span} kept for it"
        ))
    })?;
    // no element takes one byte, so the size takes it
    if rest == 1 {
        header.size_length += 1;
    }
    header.write(out);
    out.extend_from_slice(data);
    if rest >= 2 {
        write_void(out, rest as usize);
    }

    Ok(())
}

/// The bytes element `id` of `data` takes, its header included
fn element_length(id: Id, data: &[u8]) -> u64 {
    Header::new(id, data.len() as u64).len() as u64 + data.len() as u64
}

/// `nanos` in ticks of `scale` nanoseconds, rounded to the nearest
pub(crate) fn ticks(nanos: u128, scale: u64) -> Option<u64> {
    // 64 bits hold 584 years, and their division is one instruction
    let small = u64::try_from(nanos).ok();
    if let Some(sum) = small.and_then(|nanos| nanos.checked_add(scale / 2)) {
        return Some(sum / scale);
    }

    let scale = u128::from(scale);

    u64::try_from((nanos + scale / 2) / scale).ok()
}

/// A signed count of nanoseconds in ticks of `scale`, rounded to the
/// nearest
pub(crate) fn signed_ticks(nanos: i64, scale: u64) -> Option<i64> {
    let size = ticks(u128::from(nanos.unsigned_abs()), scale)?;
    let size = i64::try_from(size).ok()?;

    Some(if nanos < 0 { -size } else { size })
}

/// A track of the output
#[derive(Debug)]
struct Track {
    /// `None` for a track whose entry has not come yet
    entry: Option<TrackEntry>,
    uid: u64,
    kind: Kind,
    /// Nanoseconds
    default_duration: Option<u64>,
    /// The BlockAddIDs whose BlockMores are left out
    left_out: Vec<u64>,
    /// The time of the track's block before, in ticks
    last_ticks: Option<u64>,
    /// The time of the track's last cue point
    last_cue: Option<Duration>,
    highest_add_id: Option<u64>,
    /// Whether a block of the track was written as a lace
    laced: bool,
    /// Where the track's last CodecState lies
    state: StateAt,
    counted: Counted,
}

/// Where a track's last CodecState lies, for its cue points
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateAt {
    /// The track has none: its state is its entry's
    Entry,
    /// In the cluster being filled, at this place in its buffer
    Buffered(usize),
    /// In the file, at this place in the Segment's data
    Written(u64),
}

impl Track {
    fn of(added: Added) -> Track {
        let entry = added.entry.as_ref();
        Track {
            kind: match entry {
                Some(entry) => Kind::of(entry),
                None if added.picture => Kind::Video,
                None => Kind::Other,
            },
            default_duration: entry.and_then(default_duration),
            entry: added.entry,
            uid: added.uid,
            left_out: added.left_out,
            last_ticks: None,
            last_cue: None,
            highest_add_id: None,
            laced: false,
            state: StateAt::Entry,
            counted: Counted::default(),
        }
    }
}

/// A cue point of a block whose cluster is not written yet
#[derive(Debug, Clone, Copy)]
struct PendingCue {
    time: u64,
    track: u64,
    /// Where the block starts in the cluster's buffer
    block_at: usize,
    duration: Option<u64>,
    /// Where the CodecState lies that holds for the block
    state: StateAt,
}

/// The cluster being filled. Its blocks are written into one buffer, which
/// goes out in one write
#[derive(Debug, Default)]
struct Cluster {
    /// Room for the Cluster's header and its Timestamp, then the blocks
    bytes: Vec<u8>,
    /// The Timestamp and the header, while they are written
    head: Vec<u8>,
    blocks: u32,
    /// The bytes of the blocks' frames
    frame_bytes: u64,
    /// The first block's time in ticks, from which each block's own time
    /// counts until the cluster is written
    first: u64,
    /// The earliest and the latest block's time, in ticks
    earliest: u64,
    latest: u64,
    /// Where each block's two bytes of time lie in `bytes`
    timecodes: Vec<u32>,
    cues: Vec<PendingCue>,
    /// Whether a block of the cluster has a CodecState
    has_state: bool,
}

/// Writes one Matroska or WebM file: its packets in the order they are
/// given, in clusters the muxer starts
pub struct Muxer<W: Write + Seek> {
    sink: Sink<W>,
    info: InfoFields,
    statistics: bool,
    /// Whether the file is a WebM file
    webm: bool,
    /// The time of the block written last, of any track, in ticks. A WebM
    /// file's blocks never go back from it
    last_ticks: Option<u64>,
    /// Where the Segment's header starts, and where its data does
    segment_at: u64,
    segment_data_at: u64,
    info_place: Place,
    tracks_place: Place,
    /// Attachments and Chapters, each with where it starts in the Segment's
    /// data, for the SeekHead
    listed: Vec<(Id, u64)>,
    tracks: Vec<Track>,
    /// The first video track, whose keyframes start clusters
    first_video: Option<usize>,
    /// Whether that track's first keyframe is written
    video_keyframe_seen: bool,
    /// The most ticks the blocks of one cluster lie apart
    cluster_ticks: u64,
    cluster: Cluster,
    references: Vec<i64>,
    cues: Vec<Cue>,
    span: BlockSpan,
    /// Tag elements, one after another
    tags: Vec<u8>,
}

/// When a file has a packet, and for how long, as a reader of the file
/// counts both. A time is written on the tick nearest to it, so both may
/// differ from the packet's own by up to half a tick
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockTimes {
    /// The block's time, on a tick of the file
    pub time: Duration,
    /// The block's BlockDuration, in whole ticks. For a block without one,
    /// what its track's DefaultDuration says of its frames. `None` where
    /// the file states neither
    pub duration: Option<Duration>,
}

/// What a finished file holds
#[derive(Debug)]
pub struct Finished<W> {
    pub output: W,
    /// From the earliest block's time to the latest block's end. `None`
    /// for a file without a block
    pub duration: Option<Duration>,
    /// Each track that has an entry, in output order
    pub tracks: Vec<TrackStatistics>,
}

/// What a track's blocks add up to
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackStatistics {
    pub track: TrackNumber,
    pub uid: u64,
    /// A frame of a lace counts as a frame
    pub frames: u64,
    /// Of the frames and of the BlockAdditionals
    pub bytes: u64,
    /// From its earliest block's time to its latest block's end
    pub duration: Duration,
}

impl<W: Write + Seek> Muxer<W> {
    /// Writes `head` from where `output` stands: the EBML header, the room
    /// for the SeekHead, Info, Tracks, Attachments and Chapters.
    ///
    /// The muxer writes a cluster in one write, and keeps no buffer of its
    /// own over that. A cluster of a film is a megabyte and more. One of
    /// a source with a fine TimestampScale is small, as a cluster holds
    /// 32,700 ticks at the most, so an `output` behind a buffer of a
    /// megabyte spares such a file a write a cluster
    pub fn start(mut output: W, head: Head) -> Result<Muxer<W>, Error> {
        let base = output.stream_position()?;
        let Head {
            options,
            tracks,
            mut chapters,
            mut tags,
            attachments,
        } = head;
        let webm = options.doc_type == DocType::WebM;
        // a SegmentUUID has one bit set at least (RFC 9559, 5.1.2.1). WebM
        // lists the element as unsupported
        let segment_uuid = match options.segment_uuid {
            _ if webm => None,
            Some(uuid) if uuid != [0; 16] => Some(uuid),
            _ => {
                let mut uuid = [0; 16];
                getrandom::fill(&mut uuid).map_err(io::Error::from)?;
                Some(uuid)
            }
        };
        let entries = tracks.iter().filter_map(|track| track.entry.as_ref());
        let late = tracks.iter().any(|track| track.entry.is_none());
        // "The TimecodeScale element SHOULD be set to a default of
        // 1.000.000 nanoseconds", which a muxer treats as a MUST (WebM
        // guidelines, "Muxer Guidelines"). mkvmerge gives a WebM file of
        // audio alone a finer scale (`src/merge/output_control.cpp:468`)
        let scale = match options.timestamp_scale {
            TimestampScale::Nanos(asked) if webm && asked.get() != MILLISECOND => {
                return Err(Error::Format(format!(
                    "a WebM file counts its times in milliseconds, and a TimestampScale of \
                     {asked} ns was asked for"
                )));
            }
            _ if webm => MILLISECOND,
            asked => timestamp_scale(asked, entries, late),
        };
        if webm {
            if let Some(kept) = &mut chapters {
                kept.retain_webm_elements()?;
            }
            chapters = chapters.filter(|chapters| !chapters.is_empty());
            tags = webm::tags(&tags)?;
        }
        let info = InfoFields {
            timestamp_scale: scale,
            writing_app: options.writing_app,
            title: options.title,
            date: options.date,
            segment_uuid,
        };

        let mut out = Vec::new();
        let version = doc_type_version(chapters.as_ref());
        write_ebml_header(&mut out, options.doc_type, version);
        let segment_at = out.len() as u64;
        // of unknown size until the end, so that a file cut short reads
        let unsized_segment = Header {
            id: id::SEGMENT,
            size: None,
            size_length: 8,
        };
        unsized_segment.write(&mut out);
        let segment_data_at = out.len() as u64;
        write_void(&mut out, SEEK_HEAD_SPAN);

        // Info and Tracks are written again at the end, each over itself
        // and the Void after it
        let too_much = || Error::Format("the room asked for is more than a file keeps".to_owned());
        let within =
            |span: Option<u64>| span.filter(|span| *span <= MOST_ROOM).ok_or_else(too_much);
        let info_data = info.data(None);
        let info_span = element_length(id::INFO, &info_data).checked_add(options.room);
        let info_place = Place {
            at: out.len() as u64,
            span: within(info_span.and_then(|span| span.checked_add(INFO_GROWS_BY)))?,
        };
        fill(&mut out, id::INFO, &info_data, info_place.span)?;

        // Tracks is kept the bytes it takes at its largest: each entry
        // with what `finish` may add to it, and each entry that comes
        // late with the room asked for it
        let reserved = (tracks.iter()).try_fold(TRACKS_HEADER_AT_MOST, |sum, track| {
            let room = match track.entry {
                Some(_) => 0,
                None => track.room.checked_add(LATE_ENTRY_GROWS_BY)?,
            };
            sum.checked_add(room)
        });
        let tracks: Vec<Track> = tracks.into_iter().map(Track::of).collect();
        let tracks_span = reserved
            .and_then(|span| span.checked_add(tracks_length_at_most(entries_of(&tracks))))
            .and_then(|span| span.checked_add(options.room));
        let tracks_place = Place {
            at: out.len() as u64,
            span: within(tracks_span)?,
        };
        fill_tracks(&mut out, &tracks_data(&tracks), tracks_place.span)?;

        let mut listed = Vec::new();
        let mut sink = Sink {
            output,
            base,
            written: 0,
            failed: false,
        };
        if !attachments.is_empty() {
            listed.push((id::ATTACHMENTS, out.len() as u64 - segment_data_at));
            let starts: Vec<Vec<u8>> = attachments.iter().map(attached_file_start).collect();
            let files = starts.iter().zip(&attachments);
            let mut sizes =
                files.map(|(start, file)| file.data.length().checked_add(start.len() as u64));
            let size = sizes.try_fold(0u64, |sum, size| sum.checked_add(size?));
            // an element's size counts to 2^56 - 2 (RFC 8794, 6.1)
            let size = size.filter(|size| *size < (1 << 56) - 1).ok_or_else(|| {
                Error::Format("the attachments are larger than an element can be".to_owned())
            })?;
            Header::new(id::ATTACHMENTS, size).write(&mut out);
            for (start, file) in starts.iter().zip(attachments) {
                out.extend_from_slice(start);
                match file.data {
                    AttachmentData::Bytes(bytes) if bytes.len() < SMALL_ATTACHMENT => {
                        out.extend(bytes);
                        if out.len() >= ATTACHMENT_CHUNK {
                            sink.write_out(&mut out)?;
                        }
                    }
                    // written from where it is held, and not held twice
                    AttachmentData::Bytes(bytes) => {
                        sink.write_out(&mut out)?;
                        sink.write(&bytes)?;
                    }
                    // a file is never held whole
                    AttachmentData::Stream { length, mut data } => {
                        sink.write_out(&mut out)?;
                        let copied = sink.copy(data.as_mut(), length)?;
                        if copied < length {
                            return Err(Error::Format(format!(
                                "the attachment {:?} ends after {copied} of its {length} bytes",
                                file.name
                            )));
                        }
                    }
                }
            }
        }
        if let Some(chapters) = &chapters {
            listed.push((
                id::CHAPTERS,
                sink.written + out.len() as u64 - segment_data_at,
            ));
            write_element(&mut out, id::CHAPTERS, chapters.data());
        }
        sink.write(&out)?;

        let first_video = tracks.iter().position(|track| track.kind == Kind::Video);
        let mut cluster = Cluster::default();
        cluster.bytes.resize(CLUSTER_HEAD_ROOM, 0);

        Ok(Muxer {
            sink,
            statistics: options.statistics,
            webm,
            last_ticks: None,
            segment_at,
            segment_data_at,
            info_place,
            tracks_place,
            listed,
            tracks,
            first_video,
            video_keyframe_seen: false,
            cluster_ticks: (MOST_CLUSTER_NANOS / scale).min(MOST_CLUSTER_TICKS),
            cluster,
            references: Vec::new(),
            cues: Vec::new(),
            span: BlockSpan::default(),
            tags,
            info,
        })
    }

    /// Writes `packet` after the packets written so far. The packets of
    /// one track come in the order the track stores them. The muxer starts
    /// the clusters, picks the kind of block, and notes the cue points.
    ///
    /// Fails for a track the head did not add, for one whose entry has not
    /// come, for a time of 2^63 ticks or more, and for a lace of more
    /// frames than one holds. In a WebM file it fails for a packet whose
    /// time lies before the packet written ahead of it, of any track, and
    /// for one with a CodecState, with `Error::Track` of the output's
    /// track. Once the output failed, every call fails: the file is not
    /// whole, and nothing more can be written where it belongs.
    ///
    /// What a packet holds is written as it is given. A BlockAddID of 0,
    /// or one a packet has twice, which RFC 9559, 5.1.3.5.2.3, rules out,
    /// is the source's, and is not mended.
    ///
    /// Returns when the file has the packet, and for how long
    pub fn write(&mut self, track: TrackNumber, packet: &Packet<'_>) -> Result<BlockTimes, Error> {
        self.sink.alive()?;
        let scale = self.info.timestamp_scale;
        let index = track.index();
        let state = self.tracks.get(index).ok_or_else(|| {
            Error::Format(format!("track {} is none of the output's", track.get()))
        })?;
        if state.entry.is_none() {
            return Err(Error::Format(format!(
                "track {} has a packet ahead of its entry",
                track.get()
            )));
        }

        // a time is held to 2^63 ticks, which every reader counts to
        let too_late = || Error::Format("a time past what the output's ticks hold".to_owned());
        let time = ticks(packet.time.as_nanos(), scale).filter(|time| i64::try_from(*time).is_ok());
        let time = time.ok_or_else(too_late)?;
        // the table of the WebM guidelines lists each child of a BlockGroup
        // that WebM has, and a field of a packet names each of them. What
        // else a source's group held goes
        let fitted;
        let packet = match self.webm && !packet.unnamed_children.is_empty() {
            true => {
                fitted = Packet {
                    unnamed_children: &[],
                    ..*packet
                };
                &fitted
            }
            false => packet,
        };
        if self.webm {
            let refused = |reason: String| Error::Track {
                number: track.get(),
                reason,
            };
            // "All absolute (block + cluster) timecodes MUST be
            // monotonically increasing" (WebM guidelines, "Muxer
            // Guidelines")
            if let Some(before) = self.last_ticks.filter(|before| time < *before) {
                return Err(refused(format!(
                    "has a block at {time} ms, after a block at {before} ms. The times of a \
                     WebM file's blocks never go back"
                )));
            }
            if packet.codec_state.is_some() {
                return Err(refused(
                    "has a block with a CodecState, which a WebM file does not hold".to_owned(),
                ));
            }
        }
        let frames = packet.frames.count() as u64;
        // a packet that states no duration lasts its track's DefaultDuration
        let lasts = packet.duration.or_else(|| {
            let of_frames = state.default_duration?.checked_mul(frames)?;
            Some(Duration::from_nanos(of_frames))
        });
        let duration_ticks = match (lasts, state.kind) {
            // a subtitle's end rounds as a time
            (Some(lasts), Kind::Subtitle) => {
                let end = packet.time.saturating_add(lasts).as_nanos();
                Some(ticks(end, scale).ok_or_else(too_late)?.saturating_sub(time))
            }
            (Some(lasts), _) => Some(ticks(lasts.as_nanos(), scale).ok_or_else(too_late)?),
            (None, _) => None,
        };
        // a BlockDuration is written when the packet asks for it, or when
        // it is not what the DefaultDuration says of its frames
        let stated = packet.duration.and(duration_ticks);
        let by_default = state
            .default_duration
            .and_then(|default| ticks(u128::from(default) * u128::from(frames), scale));
        let differs = by_default.is_some_and(|by_default| stated != Some(by_default));
        let duration = stated.filter(|_| packet.keep_duration || differs);

        // a cluster ends ahead of a keyframe of the first video track, but
        // the first, and where this block lies too far from its blocks
        let video_keyframe = self.first_video == Some(index) && packet.keyframe;
        let starts = video_keyframe && self.video_keyframe_seen;
        self.video_keyframe_seen |= video_keyframe;
        let cluster = &self.cluster;
        let apart = cluster.latest.max(time) - cluster.earliest.min(time);
        if cluster.blocks > 0 && (starts || apart > self.cluster_ticks) {
            self.write_cluster()?;
        }

        let state = &self.tracks[index];
        self.references.clear();
        for nanos in packet.references {
            // one of 0 reads as no reference to some readers
            let reference = match signed_ticks(*nanos, scale).ok_or_else(too_late)? {
                0 if *nanos > 0 => 1,
                0 => -1,
                reference => reference,
            };
            self.references.push(reference);
        }

        let cluster = &mut self.cluster;
        if cluster.blocks == 0 {
            (cluster.first, cluster.earliest, cluster.latest) = (time, time, time);
        }
        let mut block = Block {
            track: track.get(),
            // within the cluster's ticks, which 16 bits hold
            timecode: (i128::from(time) - i128::from(cluster.first)) as i16,
            packet,
            duration,
            references: &[],
            left_out: &state.left_out,
        };
        // a block that is no keyframe names what it needs, in a group. A
        // group that names nothing reads as a keyframe
        let grouped = duration.is_some()
            || !self.references.is_empty()
            || block.has_additions()
            || packet.discard_padding.is_some()
            || packet.codec_state.is_some()
            || !packet.unnamed_children.is_empty();
        if self.references.is_empty() && grouped && !packet.keyframe {
            let before = state
                .last_ticks
                .and_then(|before| i64::try_from(i128::from(before) - i128::from(time)).ok());
            self.references
                .push(before.filter(|by| *by != 0).unwrap_or(-1));
        }
        block.references = &self.references;
        // RFC 9559, 5.1.3.5.3, asks for a BlockDuration in every group of
        // a track with a DefaultDuration. None is written where the block
        // lasts what the default says, as mkvmerge writes none: in ticks
        // it would say less than the default does in nanoseconds

        let block_at = cluster.bytes.len();
        let written = block.write(&mut cluster.bytes)?;
        cluster.blocks += 1;
        cluster.earliest = cluster.earliest.min(time);
        cluster.latest = cluster.latest.max(time);
        cluster.timecodes.push(written.timecode_at as u32);
        let frame_bytes: u64 = packet.frames.iter().map(|frame| frame.len() as u64).sum();
        cluster.frame_bytes += frame_bytes;

        // the cue points are mkvmerge's
        let without_video = self.first_video.is_none();
        let state = &mut self.tracks[index];
        let since_cue = state.last_cue.map(|cue| packet.time.saturating_sub(cue));
        let cued = match state.kind {
            Kind::Video | Kind::Subtitle => packet.keyframe,
            Kind::Audio => without_video && since_cue.is_none_or(|since| since >= AUDIO_CUE_EVERY),
            Kind::Other => false,
        };
        if let Some(at) = written.codec_state_at {
            state.state = StateAt::Buffered(at);
            cluster.has_state = true;
        }
        if cued || written.codec_state_at.is_some() {
            let lasts_ticks = duration_ticks.filter(|ticks| *ticks > 0);
            cluster.cues.push(PendingCue {
                time,
                track: track.get(),
                block_at,
                duration: lasts_ticks.filter(|_| state.kind == Kind::Subtitle),
                state: state.state,
            });
            state.last_cue = Some(packet.time);
        }

        state.last_ticks = Some(time);
        self.last_ticks = Some(time);
        state.laced |= written.laced;
        state.highest_add_id = state.highest_add_id.max(written.highest_add_id);
        let bytes = frame_bytes + written.addition_bytes;
        state.counted.add(packet.time, lasts, frames, bytes);
        self.span.add(packet.time, lasts.unwrap_or_default());

        // a block without a BlockDuration lasts what its track's
        // DefaultDuration says of its frames
        let by_entry = state
            .default_duration
            .and_then(|default| default.checked_mul(frames));
        let on_ticks = |ticks: u64| Duration::from_nanos(ticks.saturating_mul(scale));
        let times = BlockTimes {
            time: on_ticks(time),
            duration: duration
                .map(on_ticks)
                .or(by_entry.map(Duration::from_nanos)),
        };

        if cluster.blocks >= MOST_CLUSTER_BLOCKS || cluster.frame_bytes > MOST_CLUSTER_BYTES {
            self.write_cluster()?;
        }

        Ok(times)
    }

    /// Writes the cluster's header ahead of its blocks, and the cluster in
    /// one write. Its Timestamp is its earliest block's time
    fn write_cluster(&mut self) -> Result<(), Error> {
        let cluster = &mut self.cluster;
        if cluster.blocks == 0 {
            return Ok(());
        }

        // each block counted from the first block's time. One that came
        // later and lies earlier moves them all
        let moved = (cluster.first - cluster.earliest) as i16;
        if moved != 0 {
            for at in &cluster.timecodes {
                let at = *at as usize;
                let own = i16::from_be_bytes([cluster.bytes[at], cluster.bytes[at + 1]]);
                cluster.bytes[at..at + 2].copy_from_slice(&(own + moved).to_be_bytes());
            }
        }

        // the Timestamp, then the header, whose size counts it. `head` is
        // kept from cluster to cluster
        let head = &mut cluster.head;
        head.clear();
        write_uint(head, id::TIMESTAMP, cluster.earliest);
        let timestamp_length = head.len();
        let blocks = cluster.bytes.len() - CLUSTER_HEAD_ROOM;
        Header::new(id::CLUSTER, (timestamp_length + blocks) as u64).write(head);
        let (timestamp, header) = head.split_at(timestamp_length);
        let header_length = header.len();
        let start = CLUSTER_HEAD_ROOM - head.len();
        cluster.bytes[start..start + header_length].copy_from_slice(header);
        cluster.bytes[start + header_length..CLUSTER_HEAD_ROOM].copy_from_slice(timestamp);

        // a cue point names its block from the start of the cluster's data,
        // and the CodecState that holds for it from the start of the
        // Segment's. "If a CuePoint element references a Cluster element
        // that includes a CodecState element, then that CuePoint element
        // MUST use a CueCodecState element" (RFC 9559, 22.1): 0 where the
        // state is still the entry's
        let cluster_at = self.sink.written - self.segment_data_at;
        let data_at = start + header_length;
        let written = |at: usize| cluster_at + (at - start) as u64;
        let has_state = cluster.has_state;
        for cue in cluster.cues.drain(..) {
            let codec_state = match cue.state {
                StateAt::Entry => has_state.then_some(0),
                StateAt::Buffered(at) => Some(written(at)),
                StateAt::Written(at) => Some(at),
            };
            self.cues.push(Cue {
                time: cue.time,
                track: cue.track,
                cluster: cluster_at,
                relative: (cue.block_at - data_at) as u64,
                duration: cue.duration,
                codec_state,
            });
        }
        if has_state {
            for track in &mut self.tracks {
                if let StateAt::Buffered(at) = track.state {
                    track.state = StateAt::Written(written(at));
                }
            }
        }

        self.sink.write(&cluster.bytes[start..])?;
        cluster.bytes.truncate(CLUSTER_HEAD_ROOM);
        cluster.bytes.shrink_to(MOST_KEPT_BYTES);
        cluster.timecodes.clear();
        cluster.blocks = 0;
        cluster.frame_bytes = 0;
        cluster.has_state = false;

        Ok(())
    }

    /// Writes Tracks again with `entry` for `track`: the entry of a track
    /// the head kept room for, before the track's first packet, or a new
    /// entry of any track. The track keeps its number and its UID.
    ///
    /// Fails for an entry that does not fit, and leaves the track as it
    /// was. Tracks has the bytes of the entries the file started with,
    /// the room asked for each entry that comes late, and the room the
    /// options ask for. `finish` sets a MaxBlockAdditionID in each entry,
    /// and an entry is held to what it takes with that. In a WebM file it
    /// fails for an entry of a codec that WebM does not hold
    pub fn replace_entry(
        &mut self,
        track: TrackNumber,
        mut entry: TrackEntry,
    ) -> Result<(), Error> {
        self.sink.alive()?;
        let index = track.index();
        let state = self.tracks.get(index).ok_or_else(|| {
            Error::Format(format!("track {} is none of the output's", track.get()))
        })?;
        if self.webm {
            webm::fit_entry(&mut entry)?;
        }
        number_entry(&mut entry, track.get(), state.uid);

        let others = (self.tracks.iter().enumerate())
            .filter(|(other, _)| *other != index)
            .filter_map(|(_, track)| track.entry.as_ref());
        let at_most = tracks_length_at_most(others.chain([&entry]));
        let span = self.tracks_place.span;
        if at_most > span {
            return Err(Error::Format(format!(
                "the track entries would take up to {at_most} bytes, more than the {span} kept \
                 for them"
            )));
        }

        let state = &mut self.tracks[index];
        let reserved_picture = state.entry.is_none() && state.kind == Kind::Video;
        if reserved_picture && Kind::of(&entry) != Kind::Video {
            return Err(Error::Format(format!(
                "track {} was kept for a picture, and its entry is no video track's",
                track.get()
            )));
        }
        state.kind = Kind::of(&entry);
        state.default_duration = default_duration(&entry);
        state.entry = Some(entry);
        if self.first_video.is_none() && self.tracks[index].kind == Kind::Video {
            self.first_video = Some(index);
        }

        self.write_tracks()
    }

    /// Writes Tracks, and the Void after it, over those the file has
    fn write_tracks(&mut self) -> Result<(), Error> {
        let Place { at, span } = self.tracks_place;
        let mut bytes = Vec::with_capacity(span as usize);
        self.fill_tracks(&mut bytes)?;

        self.sink.write_at(at, &bytes)
    }

    /// Tracks, and the Void after it, in the bytes the file keeps for them
    fn fill_tracks(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        let span = self.tracks_place.span;
        let data = tracks_data(&self.tracks);

        fill_tracks(out, &data, span).map_err(|_| {
            let room = span.saturating_sub(Header::new(id::TRACKS, data.len() as u64).len() as u64);
            Error::Format(format!(
                "the track entries take {} bytes, more than the {room} kept for them",
                data.len()
            ))
        })
    }

    /// The bytes written so far. A cluster counts once it is whole
    pub fn bytes_written(&self) -> u64 {
        self.sink.written
    }

    /// Writes the last cluster, the cue points, the tags, the SeekHead,
    /// Info with its Duration, Tracks with what the blocks told of each
    /// entry, and the Segment's size
    pub fn finish(mut self) -> Result<Finished<W>, Error> {
        self.sink.alive()?;
        self.write_cluster()?;
        let data_at = self.segment_data_at;
        // an audio or a video track ends with its last frame, and so does
        // the Segment
        for track in &mut self.tracks {
            if matches!(track.kind, Kind::Video | Kind::Audio) {
                track.counted.close();
            }
            if let Some(end) = track.counted.end() {
                self.span.reach(end);
            }
        }

        // the SeekHead lists what the file has, in the file's order
        let mut listed = vec![(id::INFO, self.info_place.at - data_at)];
        if self.tracks.iter().any(|track| track.entry.is_some()) {
            listed.push((id::TRACKS, self.tracks_place.at - data_at));
        }
        listed.append(&mut self.listed);

        let mut out = Vec::new();
        if write_cues(&mut out, &mut self.cues) {
            listed.push((id::CUES, self.sink.written - data_at));
        }
        let cues_length = out.len() as u64;
        // a track whose entry never came is no track of the file
        let counted: Vec<(u64, Counted)> = (self.tracks.iter())
            .filter(|track| track.entry.is_some())
            .map(|track| (track.uid, track.counted))
            .collect();
        // a WebM file states no statistics, as mkvmerge's states none
        // (`src/merge/output_control.cpp:1607`). Those its tags came with
        // go: nothing says that they still count what the file holds
        let tags = match (self.webm, self.statistics) {
            (true, _) => with_statistics(&self.tags, &counted, None),
            (false, true) => {
                let writer = Writer {
                    app: &self.info.writing_app,
                    date: self.info.date,
                };
                with_statistics(&self.tags, &counted, Some(writer))
            }
            (false, false) => std::mem::take(&mut self.tags),
        };
        if !tags.is_empty() {
            let at = self.sink.written + cues_length - data_at;
            listed.push((id::TAGS, at));
            write_element(&mut out, id::TAGS, &tags);
        }
        self.sink.write(&out)?;

        // the Segment's header, the SeekHead, Info and Tracks lie one
        // after another, and are written again in one write
        let segment = Header {
            id: id::SEGMENT,
            size: Some(self.sink.written - data_at),
            size_length: 8,
        };
        let tracks_end = self.tracks_place.at + self.tracks_place.span;
        let mut start = Vec::with_capacity((tracks_end - self.segment_at) as usize);
        segment.write(&mut start);
        write_seek_head(&mut start, &listed, false)?;

        // a Duration is more than 0 (RFC 9559, 5.1.2.10), so blocks that
        // span no time state none
        let scale = self.info.timestamp_scale;
        let duration = self.span.ticks(scale).filter(|ticks| *ticks > 0.0);
        let data = self.info.data(duration);
        fill(&mut start, id::INFO, &data, self.info_place.span)?;

        // what the blocks told of each entry
        for track in &mut self.tracks {
            let Some(entry) = &mut track.entry else {
                continue;
            };
            match track.highest_add_id {
                Some(highest) => set_uint(entry, id::MAX_BLOCK_ADDITION_ID, highest),
                None => entry.set_child(id::MAX_BLOCK_ADDITION_ID, None),
            }
            // a lace needs FlagLacing 1 (RFC 9559, 10.3), which is its default
            let unlaced = entry
                .child(id::FLAG_LACING)
                .and_then(|flag| read_uint(flag).ok());
            if track.laced && unlaced == Some(0) {
                set_uint(entry, id::FLAG_LACING, 1);
            }
        }
        self.fill_tracks(&mut start)?;
        debug_assert_eq!(start.len() as u64, tracks_end - self.segment_at);
        self.sink.write_at(self.segment_at, &start)?;
        self.sink.output.flush()?;

        let tracks = (self.tracks.iter().zip(1..))
            .filter(|(track, _)| track.entry.is_some())
            .map(|(track, number)| TrackStatistics {
                track: TrackNumber(number),
                uid: track.uid,
                frames: track.counted.frames,
                bytes: track.counted.bytes,
                duration: track.counted.lasts(),
            })
            .collect();

        Ok(Finished {
            output: self.sink.output,
            duration: self.span.lasts(),
            tracks,
        })
    }
}

/// The entry of each track that has one, in the order of their numbers
fn entries_of(tracks: &[Track]) -> impl Iterator<Item = &TrackEntry> {
    tracks.iter().filter_map(|track| track.entry.as_ref())
}

/// The most bytes Tracks takes with `entries`, once `finish` has set each
/// entry's MaxBlockAdditionID at its largest. 0 without an entry
fn tracks_length_at_most<'a>(entries: impl Iterator<Item = &'a TrackEntry>) -> u64 {
    let mut data = 0;
    for entry in entries {
        // the one it has is replaced
        let has = entry.child(id::MAX_BLOCK_ADDITION_ID);
        let has = has.map_or(0, |value| 3 + value.len() as u64);
        let grown = (entry.data().len() as u64).saturating_sub(has) + MAX_BLOCK_ADDITION_ID_LENGTH;
        data += Header::new(id::TRACK_ENTRY, grown).len() as u64 + grown;
    }

    match data {
        0 => 0,
        data => Header::new(id::TRACKS, data).len() as u64 + data,
    }
}

/// The data of Tracks: the entry of each track that has one, in the order
/// of their numbers
fn tracks_data(tracks: &[Track]) -> Vec<u8> {
    let mut data = Vec::new();
    for entry in tracks.iter().filter_map(|track| track.entry.as_ref()) {
        write_element(&mut data, id::TRACK_ENTRY, entry.data());
    }

    data
}
