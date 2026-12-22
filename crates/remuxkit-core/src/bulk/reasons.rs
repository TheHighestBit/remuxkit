//! Why a goal changes nothing in a file, or cannot be met there

use std::fmt;

use crate::changes;
use crate::probe::{DvProfile, Mp4Refusal};
use crate::spec::SpecError;

/// Why a goal has nothing to do for a track
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhyNothing {
    /// The track is what the goal asks for
    Already(DvProfile),
    NoDolbyVision,
    /// The track's RPUs do not convert to the target, named as in `P8.4`
    CannotBecome {
        from: DvProfile,
        target: &'static str,
    },
    /// An encode of the track leaves its Dolby Vision out as it is
    LeftOutByEncode,
}

/// `already P8.1`
impl fmt::Display for WhyNothing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WhyNothing::Already(profile) => write!(f, "already {}", changes::profile(*profile)),
            WhyNothing::NoDolbyVision => f.write_str("no Dolby Vision"),
            WhyNothing::CannotBecome { from, target } => {
                write!(f, "{} cannot become {target}", changes::profile(*from))
            }
            WhyNothing::LeftOutByEncode => f.write_str("the encode leaves Dolby Vision out"),
        }
    }
}

/// A goal that a track with Dolby Vision does not meet
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhyNot {
    /// The track's profile. `None` when its RPUs were not read and no record
    /// names it
    pub profile: Option<DvProfile>,
    pub refused: Refused,
    pub blocker: Blocker,
}

/// What of a goal is not done
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The RPUs are not converted
    Conversion,
    /// The Dolby Vision is not removed
    Removal,
    /// The track is what the goal asks for, and the output's copy is not
    Keeping,
}

/// `P7 not converted: its RPUs could not be read`
impl fmt::Display for WhyNot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = (self.profile).map_or_else(|| "Dolby Vision".to_owned(), changes::profile);
        let refused = match self.refused {
            Refused::Conversion => "converted",
            Refused::Removal => "removed",
            Refused::Keeping => "kept",
        };

        write!(f, "{name} not {refused}: {}", self.blocker)
    }
}

/// What keeps a track's Dolby Vision from a goal
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocker {
    /// A record names Dolby Vision, and the first frame has no RPU
    NoRpus,
    RpusUnread,
    /// The pass reads no track of such a file, a TS file for one
    FileFormat,
    /// remuxkit's MP4 reader does not serve the track
    Mp4(Mp4Refusal),
    /// An encode does not carry the track's own RPUs
    Encode,
    /// A WebM file holds no Dolby Vision record
    Webm,
    ScalableAv1,
    /// An AV1 stream of OBUs has no frame times
    BareAv1,
    /// The container compresses or encrypts the track's frames
    CompressedFrames,
    /// Anything else that validation refuses
    Other(SpecError),
}

impl Blocker {
    /// The blocker behind a refusal of a track's Dolby Vision. `None` for a
    /// refusal that is not known to be about it
    pub(super) fn of(error: &SpecError) -> Option<Blocker> {
        Some(match error {
            SpecError::DolbyVisionWithoutRpu { .. } => Blocker::NoRpus,
            SpecError::DolbyVisionRpuUnread { .. } => Blocker::RpusUnread,
            SpecError::TransformContainerUnread { .. } => Blocker::FileFormat,
            SpecError::TransformMp4Refused { refusal, .. }
            | SpecError::TransformMp4CarryRefused { refusal, .. } => Blocker::Mp4(*refusal),
            SpecError::DolbyVisionInWebm { .. } => Blocker::Webm,
            SpecError::ScalableAv1 { .. } => Blocker::ScalableAv1,
            SpecError::ObuStreamWithoutTimes { .. } => Blocker::BareAv1,
            SpecError::EncodedFrames { .. } => Blocker::CompressedFrames,
            _ => return None,
        })
    }
}

impl fmt::Display for Blocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Blocker::NoRpus => f.write_str("its record has no RPUs behind it"),
            Blocker::RpusUnread => f.write_str("its RPUs could not be read"),
            Blocker::FileFormat => f.write_str("not supported in this file format"),
            Blocker::Mp4(refusal) => refusal.fmt(f),
            Blocker::Encode => f.write_str("the encode leaves it out"),
            Blocker::Webm => f.write_str("a WebM file holds no Dolby Vision"),
            Blocker::ScalableAv1 => f.write_str("not supported in scalable AV1"),
            Blocker::BareAv1 => f.write_str("only IVF is supported of bare AV1 streams"),
            Blocker::CompressedFrames => f.write_str("its frames are compressed or encrypted"),
            Blocker::Other(error) => error.fmt(f),
        }
    }
}
