use super::{ContainerInfo, TrackCommon};
use crate::mp4::{CarryEditRefusal, EntryRefusal, Refusal, SampleCountMismatch};

/// What remuxkit's own reader of an MP4 file says of one of its tracks
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Mp4Facts {
    /// The earliest time of the blocks the track's edit list keeps, in
    /// nanoseconds. It is before the move that brings a job's earliest
    /// track to 0. `None` when the reader keeps no block of the track
    pub start_nanos: Option<i64>,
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
    /// Whether the track's sample entry is QuickTime text. mkvmerge reads
    /// no such track, and leaves it out of its output (`codec.cpp:184`)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub quicktime_text: bool,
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
            extraction: refused,
            pass: refused,
            carry: refused,
            bake: refused,
            table_mismatch: None,
            quicktime_text: false,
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
    /// an MP4 file the reader does not read is refused for the file
    pub fn mp4_answer(&self, container: &ContainerInfo, feature: Mp4Feature) -> Option<Mp4Answer> {
        if !container.is_mp4() {
            return None;
        }

        match self.mp4 {
            Some(facts) => Some(facts.answer(feature)),
            None => (container.mp4_reader_failure.is_some())
                .then_some(Mp4Answer::Refused(Mp4Refusal::FileUnread)),
        }
    }
}
