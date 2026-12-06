mod clusters;
mod file;
mod head;
pub(crate) mod resync;
mod stream;

use std::fmt;
use std::ops::Range;
use std::time::Duration;

use self::clusters::{Block, Found, Held, Take};
use crate::ebml::{read_float, read_uint};
use crate::encoding::{ContentEncoding, Decoder};
use crate::id::{self, Id};
use crate::{Additions, Error, Frames, Packet, TrackEntry};

pub use self::file::MatroskaFile;
pub use self::head::{AttachedFile, Chapters, DocType, SegmentInfo, Tags};
pub use self::stream::MatroskaStream;

/// The most bytes the frames of one block decode to. Past it the block is
/// taken as damaged
const MOST_DECODED_BYTES: u64 = 1 << 28;

/// The largest buffer of decoded frames that is kept for the next block
const MOST_KEPT_BYTES: usize = 16 << 20;

/// What a reader met and went on from
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Warning {
    /// The file ends inside the element at byte `at`. Its tracks end there
    CutShort { at: u64 },
    /// The file is damaged at byte `at`, for `reason`. The read passed over
    /// the bytes from there, and blocks may be lost. It went on at byte
    /// `resumed_at`, where a cluster or another element of the Segment
    /// starts. Where it did not go on, the tracks end there
    Damaged {
        at: u64,
        reason: String,
        resumed_at: Option<u64>,
    },
    /// The file states a size that is damaged, for `reason`. The read went
    /// on at byte `at`, and no block is left out
    DamagedSize { at: u64, reason: String },
    /// The element `id` at byte `at`, which the file holds beside its
    /// clusters, does not read whole, for `reason`. The reader gives what
    /// reads of it, and leaves the rest out
    LeftOut { id: Id, at: u64, reason: String },
    /// A block of track `track` lies `by` before the Segment's start, and
    /// the look for such a block did not reach it. It is given at 0
    BeforeStart { track: u64, by: Duration },
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Warning::CutShort { at } => write!(
                f,
                "the source ends inside an element at byte {at}. Its tracks end there"
            ),
            Warning::Damaged {
                at,
                reason,
                resumed_at: Some(next),
            } => write!(
                f,
                "the source is damaged at byte {at}: {reason}. The read goes on at byte {next}"
            ),
            Warning::Damaged {
                at,
                reason,
                resumed_at: None,
            } => write!(
                f,
                "the source is damaged at byte {at}: {reason}. Nothing behind it is read, and \
                 the tracks end there"
            ),
            Warning::DamagedSize { at, reason } => write!(
                f,
                "the source states a size that is damaged: {reason}. The read goes on at byte \
                 {at}, and nothing is left out"
            ),
            Warning::LeftOut { id, at, reason } => write!(
                f,
                "the source's element {id:#x} at byte {at} does not read whole: {reason}. What \
                 does not read of it is left out"
            ),
            Warning::BeforeStart { track, by } => write!(
                f,
                "a block of track {track} lies {by:?} before the source's start, and is read \
                 at 0"
            ),
        }
    }
}

/// How the blocks of one track are read
#[derive(Debug)]
struct Track {
    number: u64,
    /// Its entry as the source stores it
    stored: TrackEntry,
    /// Its entry as its packets are once its encodings are undone: without
    /// ContentEncodings, and with its CodecPrivate decoded. `None` for a
    /// track that has no encoding, or one that cannot be undone
    plain: Option<TrackEntry>,
    /// Undoes the encodings `plain` no longer names
    decoder: Decoder,
    /// What the track is when its encodings cannot be undone, as `is
    /// compressed with bzlib`
    refused: Option<String>,
    /// Its frames, BlockAdditionals and CodecPrivate stay as the source
    /// stores them
    kept: bool,
    /// Its packets are given
    read: bool,
    /// DefaultDuration, in nanoseconds
    default_duration: Option<u64>,
    /// TrackTimestampScale, where the entry has one that is not 1: what a
    /// block's own time, its BlockDuration and its ReferenceBlocks are
    /// multiplied by (RFC 9559, 11.2). The entries the reader gives do not
    /// have the element, as its packets' times need no scale
    own_scale: Option<f64>,
}

/// `ticks` of a track with `own_scale`, in nanoseconds, where a tick of
/// the Segment lasts `scale`. A track's scale may put a time between two
/// of the Segment's ticks, so it is rounded to the nanosecond, as RFC
/// 9559, 11.3, asks of a reader
fn scaled_nanos(ticks: i64, own_scale: Option<f64>, scale: u64) -> i128 {
    match own_scale {
        Some(own) => (ticks as f64 * own * scale as f64).round() as i128,
        None => i128::from(ticks) * i128::from(scale),
    }
}

/// When a block lies, in the Segment's ticks: its cluster's Timestamp,
/// and its own time by its track's scale, down to the tick below it.
/// `ticks` is the two as the file adds them. For the look for a block
/// before 0, which then moves the file by enough
pub(super) fn block_tick(cluster: u64, ticks: i64, own_scale: Option<f64>) -> i64 {
    let cluster = i64::try_from(cluster).unwrap_or(i64::MAX);
    let own = ticks.saturating_sub(cluster);
    let own = match own_scale {
        Some(scale) => (own as f64 * scale).floor() as i64,
        None => own,
    };

    cluster.saturating_add(own)
}

impl Track {
    /// The track of `entry`. `None` for an entry without a TrackNumber,
    /// which no block can name
    fn of(mut entry: TrackEntry) -> Option<Track> {
        let default_duration = entry.child(id::DEFAULT_DURATION);
        let default_duration = default_duration.and_then(|data| read_uint(data).ok());
        // a scale that is not more than 0 is none (RFC 9559, 5.1.4.1.15),
        // and counts as the 1 it is by default. The entry loses the
        // element either way: the packets' times need no scale
        let stated = entry.child(id::TRACK_TIMESTAMP_SCALE);
        let own_scale = stated.and_then(|data| read_float(data).ok());
        let own_scale =
            own_scale.filter(|scale| scale.is_finite() && *scale > 0.0 && *scale != 1.0);
        if stated.is_some() {
            entry.set_child(id::TRACK_TIMESTAMP_SCALE, None);
        }
        let mut track = Track {
            own_scale,
            number: entry.number()?,
            plain: None,
            decoder: Decoder::default(),
            refused: None,
            kept: false,
            read: true,
            default_duration,
            stored: entry,
        };

        let encodings = match track.stored.child(id::CONTENT_ENCODINGS) {
            Some(data) => ContentEncoding::read_all(data),
            None => Ok(Vec::new()),
        };
        let encodings = match encodings {
            Ok(encodings) if encodings.is_empty() => return Some(track),
            Ok(encodings) => encodings,
            Err(_) => {
                track.refused = Some("has ContentEncodings that cannot be read".to_owned());
                return Some(track);
            }
        };

        match track.undone(&encodings) {
            Ok((decoder, plain)) => (track.decoder, track.plain) = (decoder, Some(plain)),
            Err(reason) => track.refused = Some(reason),
        }

        Some(track)
    }

    /// The decoder of `encodings`, and the track's entry as its packets are
    /// once that decoder has undone them
    fn undone(&self, encodings: &[ContentEncoding]) -> Result<(Decoder, TrackEntry), String> {
        let decoder = Decoder::new(encodings)?;
        let mut plain = self.stored.clone();
        plain.set_child(id::CONTENT_ENCODINGS, None);
        if let Some(codec_private) = self.stored.codec_private() {
            plain.set_codec_private(Some(&decoder.codec_private(codec_private)?));
        }

        Ok((decoder, plain))
    }

    /// The entry that fits the track's packets
    fn entry(&self) -> &TrackEntry {
        match (&self.plain, self.kept) {
            (Some(plain), false) => plain,
            _ => &self.stored,
        }
    }

    /// Whether the reader undoes the track's encodings
    fn decodes(&self) -> bool {
        self.plain.is_some() && !self.kept
    }
}

/// What a block of the walk became, ready to be given as a packet. Its
/// data lies in the walk's `Held`, or in `Decoded` where an encoding was
/// undone
#[derive(Debug, Clone, Copy)]
struct Current {
    track: u64,
    time: Duration,
    duration: Option<Duration>,
    keep_duration: bool,
    keyframe: bool,
    discardable: bool,
    invisible: bool,
    laced: bool,
    discard_padding: Option<i64>,
    /// Whether the block's group has a CodecState
    codec_state: bool,
    /// Whether the frames and the BlockAdditionals lie in `Decoded`
    decoded_frames: bool,
    /// Whether the CodecState lies in `Decoded`
    decoded_state: bool,
}

/// The data of the packet read last, where it differs from what the file
/// stores. Each buffer is used again for the next packet
#[derive(Debug, Default)]
struct Decoded {
    /// The frames, one after another
    frames: Vec<u8>,
    frame_ranges: Vec<Range<usize>>,
    /// Each BlockAdditional, one after another
    additions: Vec<u8>,
    listed: Vec<(u64, Range<usize>)>,
    codec_state: Vec<u8>,
    /// Each ReferenceBlock, in nanoseconds
    references: Vec<i64>,
}

/// What the two readers share: the tracks, and the making of a packet out
/// of a block
#[derive(Debug)]
struct Reading {
    /// The nanoseconds one tick lasts
    scale: u64,
    tracks: Vec<Track>,
    /// Each track's entry as its packets are, in the file's order
    entries: Vec<TrackEntry>,
    /// Ticks added to each block's time, so that none lies before 0
    moved: u64,
    current: Option<Current>,
    decoded: Decoded,
    /// What the read met and went on from, for its reader's warnings
    warnings: Vec<Warning>,
}

impl Reading {
    /// The reading of a source whose ticks last `scale` nanoseconds, and
    /// whose Tracks hold `entries`
    fn new(scale: u64, entries: Vec<TrackEntry>) -> Reading {
        let mut reading = Reading {
            scale,
            tracks: entries.into_iter().filter_map(Track::of).collect(),
            entries: Vec::new(),
            moved: 0,
            current: None,
            decoded: Decoded::default(),
            warnings: Vec::new(),
        };
        reading.list_entries();
        reading
    }

    fn list_entries(&mut self) {
        self.entries = (self.tracks.iter())
            .map(|track| track.entry().clone())
            .collect();
    }

    fn read_tracks(&mut self, numbers: &[u64]) {
        for track in &mut self.tracks {
            track.read = numbers.contains(&track.number);
        }
    }

    fn keep_encodings(&mut self, numbers: &[u64]) {
        for track in &mut self.tracks {
            track.kept = numbers.contains(&track.number);
        }
        self.list_entries();
    }

    /// Each track whose encodings the reader cannot undo, with why
    fn refused(&self) -> Vec<(u64, &str)> {
        let refused = self.tracks.iter().filter_map(|track| {
            let reason = track.refused.as_deref()?;
            Some((track.number, reason))
        });

        refused.collect()
    }

    /// Each track that has an entry, with its TrackTimestampScale where
    /// that is not 1
    fn own_scales(&self) -> Vec<(u64, Option<f64>)> {
        let of = |track: &Track| (track.number, track.own_scale);

        self.tracks.iter().map(of).collect()
    }

    /// The most ticks a block lies before its cluster: 32,768 of its
    /// track's, by the largest scale a track has
    fn most_before_its_cluster(&self) -> u64 {
        let scales = self.tracks.iter().filter_map(|track| track.own_scale);
        let largest = scales.fold(1.0, f64::max);

        (32_768.0 * largest).ceil() as u64
    }

    /// Whether the block the walk `found` lies before 0, as the look for
    /// such a block counts it. A block of a track that has no entry does
    /// not
    fn lies_before_0(&self, found: Found) -> bool {
        // a block at or after its cluster's Timestamp does not
        if found.ticks >= i64::try_from(found.cluster).unwrap_or(i64::MAX) {
            return false;
        }

        let track = self.tracks.iter().find(|t| t.number == found.track);
        track.is_some_and(|track| block_tick(found.cluster, found.ticks, track.own_scale) < 0)
    }

    /// What the walk does with the block it `found`. A block of a track
    /// that has no entry is passed over
    fn take(&self, found: Found) -> Take {
        let track = self.tracks.iter().find(|t| t.number == found.track);
        match track.is_some_and(|track| track.read) {
            true => Take::Read,
            false => Take::PassOver,
        }
    }

    /// Makes `block`, whose data `held` holds, the packet to give next
    fn hold(&mut self, block: Block, held: &Held) -> Result<(), Error> {
        let number = block.track;
        let in_track = |reason: String| Error::Track { number, reason };
        let track = (self.tracks.iter()).find(|track| track.number == number);
        let track = track.ok_or_else(|| in_track("has no entry".to_owned()))?;
        if let (Some(reason), false) = (&track.refused, track.kept) {
            let kept = "and its frames can only be kept as they are stored";
            return Err(in_track(format!("{reason}, {kept}")));
        }

        let scale = self.scale;
        let own_scale = track.own_scale;
        let lasting = |nanos: i128| Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
        // the cluster's Timestamp counts in the Segment's ticks, and the
        // block's own time in the track's (RFC 9559, 11.2)
        let cluster = i64::try_from(block.cluster).unwrap_or(i64::MAX);
        let own = block.ticks.saturating_sub(cluster);
        let start = (i128::from(block.cluster) + i128::from(self.moved)) * i128::from(scale);
        let time = start + scaled_nanos(own, own_scale, scale);
        // a block the look for one before 0 did not reach is read at 0.
        // Clusters do not have to come in the order of their times
        let time = match time < 0 {
            true => {
                let by = lasting(-time);
                self.warnings
                    .push(Warning::BeforeStart { track: number, by });
                Duration::ZERO
            }
            false => lasting(time),
        };
        // a BlockDuration counts in the track's ticks
        let duration = block.duration.map(|ticks| {
            let ticks = i64::try_from(ticks).unwrap_or(i64::MAX);
            lasting(scaled_nanos(ticks, own_scale, scale))
        });
        let default = track.default_duration.map(|nanos| {
            let frames = u64::try_from(held.frames.len()).unwrap_or(u64::MAX);
            Duration::from_nanos(nanos.saturating_mul(frames))
        });

        let decoded = &mut self.decoded;
        // one block of an unusual size does not leave its room held for good
        if decoded.frames.capacity() > MOST_KEPT_BYTES {
            decoded.frames = Vec::new();
        }
        decoded.frames.clear();
        decoded.frame_ranges.clear();
        decoded.additions.clear();
        decoded.listed.clear();
        decoded.codec_state.clear();
        decoded.references.clear();
        let references = held.references.iter().map(|ticks| {
            let nanos = scaled_nanos(*ticks, own_scale, scale);
            i64::try_from(nanos).unwrap_or(if nanos < 0 { i64::MIN } else { i64::MAX })
        });
        decoded.references.extend(references);

        let decoder = &track.decoder;
        let decoded_frames = track.decodes() && decoder.changes_frames();
        if decoded_frames {
            // each is undone straight into the buffer the packet borrows
            for frame in &held.frames {
                let start = decoded.frames.len();
                let frame = &held.block()[frame.clone()];
                (decoder.frame_onto(frame, &mut decoded.frames)).map_err(in_track)?;
                decoded.frame_ranges.push(start..decoded.frames.len());
                // the frames of a lace are held together
                if decoded.frames.len() as u64 > MOST_DECODED_BYTES {
                    let most = format!("has a block that decodes past {MOST_DECODED_BYTES} bytes");
                    decoded.frames = Vec::new();
                    return Err(in_track(most));
                }
            }
            for (id, additional) in &held.listed {
                let start = decoded.additions.len();
                let additional = &held.additions[additional.clone()];
                (decoder.frame_onto(additional, &mut decoded.additions)).map_err(in_track)?;
                decoded.listed.push((*id, start..decoded.additions.len()));
            }
        }
        let decoded_state = block.codec_state && track.decodes() && decoder.changes_codec_private();
        if decoded_state {
            (decoder.codec_private_onto(&held.codec_state, &mut decoded.codec_state))
                .map_err(in_track)?;
        }

        self.current = Some(Current {
            track: number,
            time,
            duration: duration.or(default),
            keep_duration: block.duration.is_some(),
            // a group's block is a keyframe when no ReferenceBlock names
            // another, and one of 0 names one all the same
            keyframe: match block.simple {
                true => block.keyframe,
                false => held.references.is_empty(),
            },
            discardable: block.discardable,
            invisible: block.invisible,
            laced: block.laced,
            discard_padding: block.discard_padding,
            codec_state: block.codec_state,
            decoded_frames,
            decoded_state,
        });

        Ok(())
    }

    /// The time of the packet `give` gives next
    fn time(&self) -> Option<Duration> {
        self.current.map(|current| current.time)
    }

    /// The TrackNumber of the packet `give` gives next
    fn track(&self) -> Option<u64> {
        self.current.map(|current| current.track)
    }

    /// The frames of the packet held, which stays held. `held` is the
    /// walk's data of its block
    fn frames<'a>(&'a self, held: &'a Held) -> Option<Frames<'a>> {
        let current = self.current?;

        Some(self.frames_of(current, held))
    }

    /// The frames of `current`, whose data `held` or `decoded` holds
    fn frames_of<'a>(&'a self, current: Current, held: &'a Held) -> Frames<'a> {
        let decoded = &self.decoded;
        let (data, ranges) = match current.decoded_frames {
            true => (&decoded.frames[..], &decoded.frame_ranges[..]),
            false => (held.block(), &held.frames[..]),
        };

        match (current.laced, ranges) {
            (false, [only]) => Frames::one(&data[only.clone()]),
            _ => Frames::laced(data, ranges),
        }
    }

    /// The packet held, with its TrackNumber. `held` is the walk's data of
    /// its block
    fn give<'a>(&'a mut self, held: &'a Held) -> Option<(u64, Packet<'a>)> {
        let current = self.current.take()?;
        let frames = self.frames_of(current, held);
        let decoded = &self.decoded;
        let additions = match current.decoded_frames {
            true => Additions::listed(&decoded.additions, &decoded.listed),
            false => Additions::listed(&held.additions, &held.listed),
        };
        let codec_state = match (current.codec_state, current.decoded_state) {
            (false, _) => None,
            (true, true) => Some(&decoded.codec_state[..]),
            (true, false) => Some(&held.codec_state[..]),
        };

        let packet = Packet {
            time: current.time,
            duration: current.duration,
            keep_duration: current.keep_duration,
            keyframe: current.keyframe,
            discardable: current.discardable,
            invisible: current.invisible,
            frames,
            additions,
            discard_padding: current.discard_padding,
            codec_state,
            references: &decoded.references,
            unnamed_children: &held.unnamed,
        };

        Some((current.track, packet))
    }
}
