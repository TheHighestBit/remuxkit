mod clusters;
mod file;
mod head;
mod stream;

use std::fmt;
use std::ops::Range;
use std::time::Duration;

use self::clusters::{Block, Found, Held, Take};
use crate::ebml::read_uint;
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
    /// The file is damaged at byte `at`, for `reason`. The read went on at
    /// the cluster at byte `resumed_at`. Where no cluster follows, the
    /// tracks end there
    Damaged {
        at: u64,
        reason: String,
        resumed_at: Option<u64>,
    },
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
                "the source is damaged at byte {at}: {reason}. The tracks go on at the cluster \
                 at byte {next}"
            ),
            Warning::Damaged {
                at,
                reason,
                resumed_at: None,
            } => write!(
                f,
                "the source is damaged at byte {at}: {reason}. No cluster follows, and the \
                 tracks end there"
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
}

impl Track {
    /// The track of `entry`. `None` for an entry without a TrackNumber,
    /// which no block can name
    fn of(entry: TrackEntry) -> Option<Track> {
        let default_duration = entry.child(id::DEFAULT_DURATION);
        let mut track = Track {
            number: entry.number()?,
            plain: None,
            decoder: Decoder::default(),
            refused: None,
            kept: false,
            read: true,
            default_duration: default_duration.and_then(|data| read_uint(data).ok()),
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

    /// The TrackNumber of each track that has an entry
    fn numbers(&self) -> Vec<u64> {
        self.tracks.iter().map(|track| track.number).collect()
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
        let nanos = |ticks: u64| Duration::from_nanos(ticks.saturating_mul(scale));
        // a block the look for one before 0 did not reach is read at 0.
        // Clusters do not have to come in the order of their times
        let ticks = i128::from(block.ticks) + i128::from(self.moved);
        let ticks = u64::try_from(ticks).unwrap_or_else(|_| {
            let by = nanos(u64::try_from(-ticks).unwrap_or(u64::MAX));
            self.warnings
                .push(Warning::BeforeStart { track: number, by });
            0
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
        let scale = i64::try_from(scale).unwrap_or(i64::MAX);
        let references = held.references.iter();
        decoded
            .references
            .extend(references.map(|ticks| ticks.saturating_mul(scale)));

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
            time: nanos(ticks),
            duration: block.duration.map(nanos).or(default),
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

    /// The packet held, with its TrackNumber. `held` is the walk's data of
    /// its block
    fn give<'a>(&'a mut self, held: &'a Held) -> Option<(u64, Packet<'a>)> {
        let current = self.current.take()?;
        let decoded = &self.decoded;
        let (data, ranges) = match current.decoded_frames {
            true => (&decoded.frames[..], &decoded.frame_ranges[..]),
            false => (held.block(), &held.frames[..]),
        };
        let frames = match (current.laced, ranges) {
            (false, [only]) => Frames::one(&data[only.clone()]),
            _ => Frames::laced(data, ranges),
        };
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
