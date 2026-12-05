use std::fmt;

use super::{ContainerInfo, TrackCommon};
use crate::mp4::{CarryEditRefusal, EntryRefusal, FourCc, Refusal, SampleCountMismatch};

/// What remuxkit's own reader of an MP4 file says of one of its tracks
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Mp4Facts {
    /// The earliest time of the blocks the track's edit list keeps, in
    /// nanoseconds. It is before the move that brings a job's earliest
    /// track to 0. `None` when the reader keeps no block of the track, or
    /// does not time it
    pub start_nanos: Option<i64>,
    /// The time of the first block, in decode order, that the track's edit
    /// list keeps, in nanoseconds. It is before the move. A cut's open GOP
    /// keeps leading frames after it that show before it. `None` when
    /// `start_nanos` is `None`
    pub first_block_nanos: Option<i64>,
    /// The latest end of the blocks the track's edit list keeps, in
    /// nanoseconds: a block's time plus its duration. It is before the move.
    /// One media edit keeps the blocks past its end, as mkvmerge does. `None`
    /// when `start_nanos` is `None`
    pub end_nanos: Option<i64>,
    /// Whether the reader times the track's blocks by the clock of its edit
    /// list. A track whose sample entry the reader refuses is timed. A
    /// track the reader refuses itself is not
    pub timed: bool,
    /// The answer of the extraction of the track into a file of its own
    pub extraction: Mp4Answer,
    /// The answer of the Dolby Vision and HDR10+ pass. The HDR10+ measure
    /// reads the track as the pass does
    pub pass: Mp4Answer,
    /// The answer of the carry of RPUs and HDR10+ across an encode
    pub carry: Mp4Answer,
    /// The answer of the bake of a profile 7 track's enhancement layer
    pub bake: Mp4Answer,
    /// The sample counts of the track's tables, when they disagree. The
    /// reader takes the least of them
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table_mismatch: Option<SampleCountMismatch>,
    /// What the track is, where it is of a kind that remuxkit does not
    /// carry into a Matroska file. `None` for a track of sound or video,
    /// and for a track whose extraction the reader serves
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncarried: Option<Uncarried>,
    /// Whether the track's `tkhd` marks it enabled. mkvmerge writes the
    /// mark as the track's enabled flag (`r_qtmp4.cpp:1674`, `2173`)
    pub enabled: bool,
    /// Whether the reader's entry of the track states a language: an ISO
    /// 639-2 code in `mdhd`. A Macintosh language code states none that
    /// Matroska reads
    #[serde(skip)]
    pub language_stated: bool,
}

/// What an MP4 track is, where remuxkit does not carry it into a Matroska
/// file. Such a track is neither sound nor video, and the reader has no
/// row for its sample entry
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Uncarried {
    WebVtt,
    Ttml,
    /// Subtitles of a sample entry of this type, under a handler of
    /// subtitles
    SubtitleEntry(FourCc),
    /// A track of a handler of this type
    Handler(FourCc),
}

impl fmt::Display for Uncarried {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Uncarried::WebVtt => write!(f, "WebVTT"),
            Uncarried::Ttml => write!(f, "TTML"),
            Uncarried::SubtitleEntry(entry) => write!(f, "subtitles of a {entry} sample entry"),
            Uncarried::Handler(handler) => write!(f, "a track of a {handler} handler"),
        }
    }
}

/// The kind of track is written as its text
impl serde::Serialize for Uncarried {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Why a remux into a new Matroska file leaves out an MP4 track that it
/// keeps as the file has it. The job warns of such a track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftOut {
    Uncarried(Uncarried),
    /// The reader gives no block of the track: the track has no samples,
    /// or its edit list keeps none of them
    NoSamples,
}

impl fmt::Display for LeftOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LeftOut::Uncarried(uncarried) => {
                write!(
                    f,
                    "is {uncarried}, which remuxkit does not carry into Matroska"
                )
            }
            LeftOut::NoSamples => write!(f, "has no samples to write"),
        }
    }
}

/// The reason is written as its words
impl serde::Serialize for LeftOut {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// A feature that reads an MP4 track itself
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4Feature {
    /// The extraction of a track into a file of its own
    Extraction,
    /// The Dolby Vision and HDR10+ pass, and the HDR10+ measure
    Pass,
    /// The carry of RPUs and HDR10+ across an encode
    Carry,
    /// The bake of a profile 7 track's enhancement layer
    Bake,
}

/// Whether remuxkit's MP4 reader serves a feature for a track
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mp4Answer {
    Served,
    Refused(Mp4Refusal),
}

impl Mp4Answer {
    /// Why the reader does not serve the feature. `None` when it does
    pub fn refusal(self) -> Option<Mp4Refusal> {
        match self {
            Mp4Answer::Served => None,
            Mp4Answer::Refused(refusal) => Some(refusal),
        }
    }
}

impl From<Result<(), Mp4Refusal>> for Mp4Answer {
    fn from(served: Result<(), Mp4Refusal>) -> Mp4Answer {
        match served {
            Ok(()) => Mp4Answer::Served,
            Err(refusal) => Mp4Answer::Refused(refusal),
        }
    }
}

/// Why remuxkit's MP4 reader does not serve a feature for a track
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Mp4Refusal {
    /// The reader reads none of the file's tracks. The file's own reason
    /// is `ContainerInfo::mp4_reader_failure`
    #[error("remuxkit's MP4 reader does not read the file")]
    FileUnread,
    /// The file is fragmented. The reader gives its tracks to the muxer,
    /// and to no other feature
    #[error("remuxkit's MP4 reader reads a fragmented file for a remux alone")]
    Fragmented,
    /// No track the reader reads has ffprobe's stream id as its `tkhd`
    /// track_ID
    #[error("the file has no track of the stream's id")]
    NoTrack,
    /// The reader takes none of the track's samples
    #[error(transparent)]
    Track(Refusal),
    /// The reader has no Matroska entry of the track's sample entry
    #[error(transparent)]
    Entry(EntryRefusal),
    /// The pass, the measure, the carry and the bake read HEVC and AV1
    /// video alone
    #[error("the track is not HEVC or AV1 video")]
    NotHevcOrAv1,
    /// ffmpeg's encode of the track would not keep the times the reader
    /// gives it
    #[error(transparent)]
    CarryEdit(CarryEditRefusal),
    /// The track's `stts` gives fewer samples a duration than it holds.
    /// ffmpeg's encode keeps the samples the reader leaves out
    #[error("the track's sample tables time fewer samples than they hold: {0}")]
    FewerDurations(SampleCountMismatch),
    /// The bake reads a profile 7 track whose first access unit holds NAL
    /// units of the enhancement layer
    #[error("the track's first access unit holds no enhancement layer of profile 7")]
    NoEnhancementLayer,
    /// A remux writes no track whose tables disagree on its sample count
    #[error("the track's sample tables disagree: {0}")]
    TablesDisagree(SampleCountMismatch),
    /// The reader gives no block of a track that the job encodes
    #[error("the track has no samples to encode")]
    NoSamples,
}

/// A refusal is written as its text
impl serde::Serialize for Mp4Refusal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl Mp4Facts {
    /// The facts of a track the reader serves nothing of, for `refusal`
    pub(crate) fn refused(refusal: Mp4Refusal) -> Mp4Facts {
        let refused = Mp4Answer::Refused(refusal);

        Mp4Facts {
            start_nanos: None,
            first_block_nanos: None,
            end_nanos: None,
            timed: false,
            extraction: refused,
            pass: refused,
            carry: refused,
            bake: refused,
            table_mismatch: None,
            uncarried: None,
            enabled: true,
            language_stated: false,
        }
    }

    /// The reader's answer for `feature`
    pub fn answer(&self, feature: Mp4Feature) -> Mp4Answer {
        match feature {
            Mp4Feature::Extraction => self.extraction,
            Mp4Feature::Pass => self.pass,
            Mp4Feature::Carry => self.carry,
            Mp4Feature::Bake => self.bake,
        }
    }

    /// Why a remux into a new Matroska file leaves out the track, where the
    /// job keeps the track as its file has it. `None` for a track the remux
    /// writes, and for one whose remux is refused (`remux_refusal`)
    pub fn left_out_of_a_remux(&self) -> Option<LeftOut> {
        match self.extraction {
            Mp4Answer::Refused(_) => self.uncarried.map(LeftOut::Uncarried),
            Mp4Answer::Served => self
                .first_block_nanos
                .is_none()
                .then_some(LeftOut::NoSamples),
        }
    }

    /// Why a remux into a new Matroska file refuses the track, where the job
    /// keeps the track as its file has it. The muxer writes a track from the
    /// entry and the blocks of the reader, so it refuses a track whose
    /// extraction the reader refuses. It refuses a track whose tables
    /// disagree too. `None` for a track the remux writes, and for one it
    /// leaves out (`left_out_of_a_remux`)
    pub fn remux_refusal(&self) -> Option<Mp4Refusal> {
        if self.left_out_of_a_remux().is_some() {
            return None;
        }

        match (self.extraction, self.table_mismatch) {
            (Mp4Answer::Refused(refusal), _) => Some(refusal),
            (Mp4Answer::Served, Some(counts)) => Some(Mp4Refusal::TablesDisagree(counts)),
            (Mp4Answer::Served, None) => None,
        }
    }

    /// Why a remux into a new Matroska file refuses the track, where the job
    /// encodes it. The mux feeds the encode the reader's blocks, so no track
    /// is left out. `None` for a track whose encode the mux feeds
    pub fn encode_refusal(&self) -> Option<Mp4Refusal> {
        match (self.extraction, self.table_mismatch) {
            (Mp4Answer::Refused(refusal), _) => Some(refusal),
            (Mp4Answer::Served, _) if self.first_block_nanos.is_none() => {
                Some(Mp4Refusal::NoSamples)
            }
            (Mp4Answer::Served, Some(counts)) => Some(Mp4Refusal::TablesDisagree(counts)),
            (Mp4Answer::Served, None) => None,
        }
    }
}

impl TrackCommon {
    /// Whether remuxkit's MP4 reader serves `feature` for the track, a
    /// track of a file in `container`. `None` for a track of a file that
    /// is no MP4. `None` too for a track the reader has no facts of in a
    /// file it reads: a derived track, which no file holds yet. A track of
    /// an MP4 file the reader does not read is refused for the file, and
    /// so is a track of a fragmented file
    pub fn mp4_answer(&self, container: &ContainerInfo, feature: Mp4Feature) -> Option<Mp4Answer> {
        if !container.is_mp4() {
            return None;
        }

        match self.mp4 {
            Some(facts) => Some(facts.answer(feature)),
            None if container.mp4_fragmented => Some(Mp4Answer::Refused(Mp4Refusal::Fragmented)),
            None => (container.mp4_reader_failure.is_some())
                .then_some(Mp4Answer::Refused(Mp4Refusal::FileUnread)),
        }
    }
}
