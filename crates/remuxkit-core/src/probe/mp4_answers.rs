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
    /// What the track holds that mkvmerge does not read. mkvmerge leaves
    /// such a track out of its output. `None` for a track mkvmerge reads
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread_by_mkvmerge: Option<UnreadByMkvmerge>,
    /// How mkvmerge would write the track under a wrong CodecID or byte
    /// order. A remux takes such a track from a scratch file the reader
    /// writes. A track whose sizes are in `stz2` has the mislabel of its
    /// sample entry. `None` for a track mkvmerge writes right
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mkvmerge_mislabel: Option<MkvmergeMislabel>,
    /// Whether the track's `tkhd` marks it enabled. mkvmerge writes the
    /// mark as the track's enabled flag (`r_qtmp4.cpp:1674`, `2173`)
    pub enabled: bool,
}

/// How mkvmerge writes an MP4 track under a CodecID or a byte order its
/// samples do not have
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MkvmergeMislabel {
    /// mkvmerge passes the samples through as `A_QUICKTIME`, a CodecID
    /// players do not decode
    QuickTimeAudio,
    /// mkvmerge passes the frames through as `V_QUICKTIME`, a CodecID
    /// players do not decode
    QuickTimeVideo,
    /// mkvmerge writes big-endian samples as little-endian PCM, without
    /// swapping them
    UnswappedBigEndian,
    /// mkvmerge writes signed 8-bit samples as they are, as 8-bit PCM.
    /// Matroska's 8-bit PCM is unsigned
    SignedAsUnsigned,
}

impl MkvmergeMislabel {
    /// The CodecID of mkvmerge's passthrough of the track. `None` for
    /// samples mkvmerge writes as PCM
    pub fn passthrough_codec_id(self) -> Option<&'static str> {
        match self {
            MkvmergeMislabel::QuickTimeAudio => Some("A_QUICKTIME"),
            MkvmergeMislabel::QuickTimeVideo => Some("V_QUICKTIME"),
            MkvmergeMislabel::UnswappedBigEndian | MkvmergeMislabel::SignedAsUnsigned => None,
        }
    }
}

impl fmt::Display for MkvmergeMislabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.passthrough_codec_id(), self) {
            (Some(codec_id), _) => write!(f, "{codec_id}"),
            (None, MkvmergeMislabel::SignedAsUnsigned) => {
                write!(f, "unsigned PCM of signed 8-bit samples")
            }
            (None, _) => write!(f, "little-endian PCM of big-endian samples"),
        }
    }
}

/// A mislabel is written as its text
impl serde::Serialize for MkvmergeMislabel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// What an MP4 track holds that mkvmerge does not read. mkvmerge reads
/// tracks of sound and of video. Under a `text`, `subp` or `sbtl` handler
/// it reads `tx3g` and VobSub subtitles alone (`r_qtmp4.cpp:637-645`,
/// `3862-3870`). It reads no track of another handler
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnreadByMkvmerge {
    QuickTimeText,
    WebVtt,
    Ttml,
    /// Subtitles of a sample entry of this type
    SubtitleEntry(FourCc),
    /// A track of a handler of this type
    Handler(FourCc),
    /// A track whose sample sizes are in `stz2`. mkvmerge reads the sizes
    /// of `stsz` alone, and no sample of such a track
    /// (`r_qtmp4.cpp:1280-1305`)
    CompactSampleSizes,
}

impl fmt::Display for UnreadByMkvmerge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UnreadByMkvmerge::QuickTimeText => write!(f, "QuickTime text"),
            UnreadByMkvmerge::WebVtt => write!(f, "WebVTT"),
            UnreadByMkvmerge::Ttml => write!(f, "TTML"),
            UnreadByMkvmerge::SubtitleEntry(entry) => {
                write!(f, "subtitles of a {entry} sample entry")
            }
            UnreadByMkvmerge::Handler(handler) => write!(f, "a track of a {handler} handler"),
            UnreadByMkvmerge::CompactSampleSizes => {
                write!(f, "a track of compact sample sizes (stz2)")
            }
        }
    }
}

/// What the track holds is written as its text
impl serde::Serialize for UnreadByMkvmerge {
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
            unread_by_mkvmerge: None,
            mkvmerge_mislabel: None,
            enabled: true,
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
