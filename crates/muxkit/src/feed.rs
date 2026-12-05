use std::fs::File;
use std::io::{self, BufReader, Write};
use std::num::NonZeroU64;
use std::path::Path;

use super::block::write_block;
use super::ebml::{Child, Header, rebuild, write_element, write_uint, write_uint_like, write_vint};
use super::id;
use super::layout::{Layout, read_placed};
use super::muxer::{Block, signed_ticks, ticks};
use super::track_start::{MOST_TRACKS_BYTES, track_entry};
use super::{Error, Frame, FrameBuf, Packet, TrackEntry};

/// The number a fed track has in its feed
const FED_TRACK_NUMBER: u64 = 1;

/// The flag of a SimpleBlock that holds a keyframe
const KEYFRAME: u8 = 0x80;

/// The bytes a feed's buffer keeps ahead of a packet's block, for the
/// Cluster's header and its Timestamp: an ID of four bytes and a size of
/// up to eight, then an ID, a size and up to eight bytes of value
const CLUSTER_HEAD_ROOM: usize = 4 + 8 + 1 + 1 + 8;

/// The next bytes of the feed of one encode
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedPart {
    /// The source track the encode reads
    pub from: u64,
    pub bytes: Vec<u8>,
    /// How many blocks of the track `bytes` holds
    pub block_count: u64,
    /// The time and the frame of each of those blocks, for a track whose
    /// frames the copy hands out. The time is in the source's ticks. Empty
    /// for any other track
    pub frames: Vec<(u64, FrameBuf)>,
}

/// Writes the start of a feed. A feed is a Matroska stream of one source
/// track, written to ffmpeg's stdin. The start is the EBML header, a
/// Segment of unknown size, Info and Tracks. Info has the source's
/// `timestamp_scale`, and `app` as its MuxingApp and its WritingApp.
///
/// `entry` is the data of the track's entry in the source. The feed keeps
/// it whole, ContentEncodings included, so ffmpeg reads the track's blocks
/// as it would read them in the source. Only its TrackNumber changes, to
/// `FED_TRACK_NUMBER`
pub fn write_feed_start(
    out: &mut Vec<u8>,
    timestamp_scale: u64,
    entry: &[u8],
    app: &str,
) -> Result<(), Error> {
    write_start(out, &info_data(timestamp_scale, app), entry)
}

/// The data of an Info of `timestamp_scale`, with `app` as its MuxingApp
/// and its WritingApp. An Info has to hold both (RFC 9559, 5.1.2.13 and
/// 5.1.2.14)
fn info_data(timestamp_scale: u64, app: &str) -> Vec<u8> {
    let mut info = Vec::new();
    write_uint(&mut info, id::TIMESTAMP_SCALE, timestamp_scale);
    write_element(&mut info, id::MUXING_APP, app.as_bytes());
    write_element(&mut info, id::WRITING_APP, app.as_bytes());
    info
}

/// Writes the EBML header, a Segment of unknown size, Info of the data
/// `info`, and Tracks of one entry. `entry` is the entry's data, which
/// keeps all but its TrackNumber. That becomes `FED_TRACK_NUMBER`
fn write_start(out: &mut Vec<u8>, info: &[u8], entry: &[u8]) -> Result<(), Error> {
    let mut ebml = Vec::new();
    write_uint(&mut ebml, id::EBML_VERSION, 1);
    write_uint(&mut ebml, id::EBML_READ_VERSION, 1);
    write_uint(&mut ebml, id::EBML_MAX_ID_LENGTH, 4);
    write_uint(&mut ebml, id::EBML_MAX_SIZE_LENGTH, 8);
    write_element(&mut ebml, id::DOC_TYPE, b"matroska");
    write_uint(&mut ebml, id::DOC_TYPE_VERSION, 4);
    write_uint(&mut ebml, id::DOC_TYPE_READ_VERSION, 2);
    write_element(out, id::EBML, &ebml);

    let segment = Header {
        id: id::SEGMENT,
        size: None,
        size_length: 8,
    };
    segment.write(out);
    write_element(out, id::INFO, info);

    let mut tracks = Vec::new();
    let header = Header::new(id::TRACK_ENTRY, 0);
    rebuild(&mut tracks, header, entry, |out, field| {
        match field.header.id {
            id::TRACK_NUMBER => write_uint_like(out, &field, FED_TRACK_NUMBER),
            _ => out.extend_from_slice(field.bytes),
        }
        Ok(())
    })?;
    write_element(out, id::TRACKS, &tracks);

    Ok(())
}

/// Writes a feed cluster with Timestamp `timestamp`. Each of `blocks` is a
/// source SimpleBlock or BlockGroup. Each keeps its time, its lacing and
/// its other fields. Only its track number changes
pub(super) fn write_feed_cluster(
    out: &mut Vec<u8>,
    timestamp: u64,
    blocks: &[Child],
) -> Result<(), Error> {
    let mut cluster = Vec::new();
    write_uint(&mut cluster, id::TIMESTAMP, timestamp);
    for block in blocks {
        write_block(&mut cluster, block, FED_TRACK_NUMBER, None, None)?;
    }
    write_element(out, id::CLUSTER, &cluster);

    Ok(())
}

/// Writes a feed cluster of one frame. The cluster's Timestamp is
/// `timestamp`, and the frame's SimpleBlock is at relative time 0.
/// `keyframe` sets the block's keyframe flag
pub fn write_feed_frame(out: &mut Vec<u8>, timestamp: u64, frame: Frame, keyframe: bool) {
    write_feed_frame_head(out, timestamp, frame.len(), keyframe);
    out.extend_from_slice(frame);
}

/// Writes what `write_feed_frame` writes ahead of a frame of `frame_len`
/// bytes: the cluster's header, its Timestamp, and the SimpleBlock's header
/// and head
fn write_feed_frame_head(out: &mut Vec<u8>, timestamp: u64, frame_len: usize, keyframe: bool) {
    // the Timestamp's ID and its size take a byte each, and its value as
    // few bytes as it takes
    let timestamp_len = 2 + 8 - (timestamp.leading_zeros() / 8).min(7) as usize;
    // the track number in one byte, the relative time in two, the flags in one
    let block_len = 4 + frame_len;
    let block = Header::new(id::SIMPLE_BLOCK, block_len as u64);
    let cluster_len = timestamp_len + block.len() + block_len;

    Header::new(id::CLUSTER, cluster_len as u64).write(out);
    write_uint(out, id::TIMESTAMP, timestamp);
    block.write(out);
    write_vint(out, FED_TRACK_NUMBER, 1);
    out.extend_from_slice(&0_i16.to_be_bytes());
    out.push(if keyframe { KEYFRAME } else { 0 });
}

/// A Matroska file of one track, written as a feed is. Its timestamp scale
/// is 1, so each frame keeps its time to the nanosecond. Its Info names
/// the caller's app as its MuxingApp and its WritingApp. mkvmerge reads it
/// as any Matroska file
pub struct OneTrackMatroska<W: Write> {
    out: W,
    /// The bytes ahead of the frame written last
    head: Vec<u8>,
}

impl<W: Write> OneTrackMatroska<W> {
    /// The file of the track whose entry's data is `entry`, written to
    /// `out`, with `app` as its MuxingApp and WritingApp. Its start is
    /// written at once
    pub fn new(mut out: W, entry: &[u8], app: &str) -> Result<OneTrackMatroska<W>, Error> {
        let mut start = Vec::new();
        write_start(&mut start, &info_data(1, app), entry)?;
        out.write_all(&start)?;

        Ok(OneTrackMatroska {
            out,
            head: Vec::new(),
        })
    }

    /// Writes `frame`, shown at `time` nanoseconds, in a cluster of its own.
    /// `keyframe` sets the block's keyframe flag
    pub fn frame(&mut self, time: u64, frame: Frame, keyframe: bool) -> io::Result<()> {
        // the frame goes out as it is, without a copy beside the head
        self.head.clear();
        write_feed_frame_head(&mut self.head, time, frame.len(), keyframe);
        self.out.write_all(&self.head)?;

        self.out.write_all(frame)
    }

    /// The file, flushed
    pub fn finish(mut self) -> io::Result<W> {
        self.out.flush()?;

        Ok(self.out)
    }
}

/// A Matroska stream of one track, written packet by packet, as an encode
/// reads it on its stdin. Each packet goes in a cluster of its own
pub struct PacketFeed<W: Write> {
    out: W,
    /// The nanoseconds one tick of the stream lasts
    timestamp_scale: u64,
    /// The track's DefaultDuration, in nanoseconds
    default_duration: Option<u64>,
    /// The time of the packet written before, in ticks
    before: Option<u64>,
    /// Room for the cluster's header and its Timestamp, then the block
    bytes: Vec<u8>,
    /// The cluster's Timestamp, then its header, while they are written
    head: Vec<u8>,
    /// The ReferenceBlocks of the block, in ticks
    references: Vec<i64>,
}

impl<W: Write> PacketFeed<W> {
    /// The feed of the track of `entry`, written to `out`, with `app` as
    /// its MuxingApp and its WritingApp. Its start is written at once. Its
    /// ticks last `timestamp_scale` nanoseconds. ffmpeg times the frames of
    /// sound by the ticks of its input, so a feed at its source's ticks
    /// gives the times ffmpeg gives that source.
    ///
    /// The entry is kept whole, ContentEncodings included. Its TrackNumber
    /// becomes 1. A TrackTimestampScale goes, since a packet's time counts
    /// in the Segment's ticks
    pub fn new(
        mut out: W,
        entry: &TrackEntry,
        app: &str,
        timestamp_scale: NonZeroU64,
    ) -> Result<PacketFeed<W>, Error> {
        let mut entry = entry.clone();
        // an entry without a TrackNumber gets the one its blocks name
        entry.set_child(id::TRACK_NUMBER, Some(&FED_TRACK_NUMBER.to_be_bytes()[7..]));
        entry.set_child(id::TRACK_TIMESTAMP_SCALE, None);
        let mut start = Vec::new();
        write_start(
            &mut start,
            &info_data(timestamp_scale.get(), app),
            entry.data(),
        )?;
        out.write_all(&start)?;
        let default_duration = entry.default_duration();

        Ok(PacketFeed {
            out,
            timestamp_scale: timestamp_scale.get(),
            default_duration: default_duration.and_then(|lasts| lasts.as_nanos().try_into().ok()),
            before: None,
            bytes: Vec::new(),
            head: Vec::new(),
            references: Vec::new(),
        })
    }

    /// Writes `packet` in a cluster of its own. The cluster's Timestamp is
    /// the packet's time, and the block lies at 0 from it. Each time and
    /// each duration is rounded to the nearest tick.
    ///
    /// A BlockDuration is written where the packet keeps its duration, and
    /// where the duration is not what the entry's DefaultDuration says of
    /// the packet's frames. A block that is no keyframe and needs a
    /// BlockGroup gets a ReferenceBlock to the packet written before it,
    /// when the packet names none. A ReferenceBlock that rounds to 0 ticks
    /// becomes 1 or -1, by its sign, and -1 where it is 0.
    ///
    /// Fails for a time of 2^63 ticks or more. A reader counts a time in a
    /// signed 64 bits. Fails for a lace of more frames than one holds
    pub fn packet(&mut self, packet: &Packet<'_>) -> io::Result<()> {
        let scale = self.timestamp_scale;
        let past_the_ticks = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "a time past what a feed's ticks hold",
            )
        };
        let time = ticks(packet.time.as_nanos(), scale);
        let time = time.filter(|time| i64::try_from(*time).is_ok());
        let time = time.ok_or_else(past_the_ticks)?;
        let frames = packet.frames.count() as u64;
        let by_default = (self.default_duration).and_then(|default| default.checked_mul(frames));
        let stated = (packet.duration).map(|lasts| lasts.as_nanos().try_into().unwrap_or(u64::MAX));
        let differs = by_default.is_some_and(|by_default| stated != Some(by_default));
        let duration = stated.filter(|_| packet.keep_duration || differs);
        let duration = duration.and_then(|nanos| ticks(u128::from(nanos), scale));

        // one of 0 reads as no reference to some readers
        self.references.clear();
        for &nanos in packet.references {
            let reference = signed_ticks(nanos, scale).ok_or_else(past_the_ticks)?;
            self.references.push(match reference {
                0 if nanos > 0 => 1,
                0 => -1,
                reference => reference,
            });
        }
        let mut block = Block {
            track: FED_TRACK_NUMBER,
            timecode: 0,
            packet,
            duration,
            references: &[],
            left_out: &[],
        };
        // a group that names no reference reads as a keyframe
        if self.references.is_empty() && block.grouped() && !packet.keyframe {
            let before = (self.before)
                .and_then(|before| i64::try_from(i128::from(before) - i128::from(time)).ok());
            self.references
                .push(before.filter(|by| *by != 0).unwrap_or(-1));
        }
        block.references = &self.references;

        self.bytes.clear();
        self.bytes.resize(CLUSTER_HEAD_ROOM, 0);
        block.write(&mut self.bytes)?;

        // the Timestamp, then the header, whose size counts it
        self.head.clear();
        write_uint(&mut self.head, id::TIMESTAMP, time);
        let timestamp_length = self.head.len();
        let data_length = timestamp_length + self.bytes.len() - CLUSTER_HEAD_ROOM;
        Header::new(id::CLUSTER, data_length as u64).write(&mut self.head);
        let (timestamp, header) = self.head.split_at(timestamp_length);
        let start = CLUSTER_HEAD_ROOM - self.head.len();
        self.bytes[start..start + header.len()].copy_from_slice(header);
        self.bytes[start + header.len()..CLUSTER_HEAD_ROOM].copy_from_slice(timestamp);
        self.out.write_all(&self.bytes[start..])?;
        self.before = Some(time);

        Ok(())
    }

    /// Passes the packets written so far on to the output's reader, where
    /// the output holds them in a buffer
    pub fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }

    /// The stream's output, flushed
    pub fn finish(mut self) -> io::Result<W> {
        self.out.flush()?;

        Ok(self.out)
    }
}

/// The data of the entry of track `number` in the Matroska file `path`.
/// The entry is read from the file's first Tracks. A Tracks past the first
/// Cluster, where an edit can move it, is read through the SeekHeads. Fails
/// when the file has no Tracks, or one larger than `MOST_TRACKS_BYTES`
pub fn read_track_entry(path: &Path, number: u64) -> Result<Vec<u8>, Error> {
    let mut input = BufReader::new(File::open(path)?);
    let layout = Layout::read(&mut input)?;
    let tracks = match layout.first(id::TRACKS) {
        Some(element) => read_placed(&mut input, element, MOST_TRACKS_BYTES)?,
        None => None,
    };
    let tracks = tracks.ok_or_else(|| Error::Format("the file has no Tracks".to_owned()))?;

    track_entry(&tracks, number)?
        .ok_or_else(|| Error::Format(format!("the file has no track {number}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ebml::{children, uint_child};
    use crate::testing::{Element, block, cluster, matroska, seek_head, simple_block, track_entry};

    #[test]
    fn a_feed_starts_a_segment_of_unknown_size_for_one_track() {
        let encodings = Element::Data(id::CONTENT_ENCODINGS, vec![1, 2, 3]);
        let entry = track_entry(7, 107, vec![encodings.clone()]).data();
        let mut start = Vec::new();
        write_feed_start(&mut start, 20_832, &entry, crate::TEST_APP).unwrap();

        let ebml = Header::parse(&start).unwrap();
        let segment_at = ebml.len() + ebml.size.unwrap() as usize;
        let segment = Header::parse(&start[segment_at..]).unwrap();
        assert_eq!((segment.id, segment.size), (id::SEGMENT, None));

        // Info with the scale, then Tracks with the entry kept whole as
        // track 1
        let elements = children(&start[segment_at + segment.len()..]).unwrap();
        let [info, tracks] = &elements[..] else {
            panic!("{} elements follow the Segment's header", elements.len());
        };
        assert_eq!(info.header.id, id::INFO);
        let scale = uint_child(&children(info.data).unwrap(), id::TIMESTAMP_SCALE);
        assert_eq!(scale.unwrap(), Some(20_832));
        let expected = Element::Master(id::TRACKS, vec![track_entry(1, 107, vec![encodings])]);
        assert_eq!(tracks.bytes, expected.bytes());
    }

    #[test]
    fn a_frame_goes_in_a_cluster_of_its_own_at_relative_time_0() {
        let mut fed = Vec::new();
        write_feed_frame(&mut fed, 1_234, &[7, 8, 9], true);
        write_feed_frame(&mut fed, 1_276, &[10], false);

        let (keyframe, other) = (0x80, 0);
        let simple_block =
            |flags, frame| Element::Data(id::SIMPLE_BLOCK, block(1, 0, flags, frame));
        let first = cluster(1_234, vec![simple_block(keyframe, &[7, 8, 9])]);
        let second = cluster(1_276, vec![simple_block(other, &[10])]);
        assert_eq!(fed, [first.bytes(), second.bytes()].concat());
    }

    #[test]
    fn a_tracks_entry_is_read_from_the_file_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        let info = Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        );
        let fields = vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, vec![1; 23]),
        ];
        let tracks = Element::Master(id::TRACKS, vec![track_entry(1, 1, fields)]);
        let clusters = cluster(0, vec![simple_block(1, 0, &[0x26, 0x01])]);
        std::fs::write(&path, matroska(vec![info, tracks, clusters])).unwrap();

        let entry = read_track_entry(&path, 1).unwrap();
        let fields = children(&entry).unwrap();
        assert_eq!(uint_child(&fields, id::TRACK_NUMBER).unwrap(), Some(1));
        let codec = fields.iter().find(|field| field.header.id == id::CODEC_ID);
        assert_eq!(
            codec.map(|field| field.data),
            Some(&b"V_MPEGH/ISO/HEVC"[..])
        );

        let missing = read_track_entry(&path, 2).unwrap_err().to_string();
        assert!(missing.contains("no track 2"), "{missing}");
    }

    #[test]
    fn a_tracks_moved_past_the_clusters_is_read_through_the_seek_head() {
        let entry = track_entry(1, 101, Vec::new());
        let tracks = Element::Master(id::TRACKS, vec![entry.clone()]);
        let clusters = cluster(0, vec![simple_block(1, 0, &[1])]);
        // `seek_head` writes each position in eight bytes, so its length
        // does not hang on them
        let seek_head_len = seek_head(&[(id::TRACKS, 0)]).bytes().len();
        let tracks_at = (seek_head_len + clusters.bytes().len()) as u64;
        let segment = vec![seek_head(&[(id::TRACKS, tracks_at)]), clusters, tracks];

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska(segment)).unwrap();

        assert_eq!(read_track_entry(&path, 1).unwrap(), entry.data());
    }
}
