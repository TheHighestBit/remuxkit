//! What makes two tracks of two files one row

use std::collections::BTreeSet;
use std::fmt;

use crate::languages;
use crate::probe::display::{
    audio_format, channels_label, codec_label, hdr_label, resolution_class,
};
use crate::probe::{MediaInfo, Track, TrackCommon, TrackKind, VideoTrack};
use crate::spec::{AudioCodec, TrackFlag, TrackRef};

/// What a track is known by in every file. It is made from the track as it
/// was probed, so an edit moves no track to another row. A copy's encode is
/// the one edit in it
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RowKey {
    pub format: RowFormat,
    /// The roles the flags give
    pub roles: BTreeSet<TrackFlag>,
    /// The roles the name gives and the flags do not. They split rows and
    /// never count as flags. A full subtitle named `Full + Signs & Songs`
    /// would join the forced ones otherwise
    pub hinted: BTreeSet<TrackFlag>,
    /// Whether the track was added to its file from another one
    pub added: bool,
    pub twin: Twin,
    /// What an encoded copy is encoded to. The rest of its key is that of
    /// the track it is made from
    pub copy: Option<CopyFormat>,
}

/// What the table names a track by
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RowFormat {
    Video {
        /// `HEVC`
        codec: String,
        /// `4K`
        size: String,
        /// `DV P7 FEL`. `None` for SDR
        hdr: Option<String>,
    },
    Audio {
        /// The canonical tag, `und` for none
        language: String,
        /// `DTS-HD MA`
        codec: String,
        channels: Option<u32>,
    },
    Subtitle {
        /// The canonical tag, `und` for none
        language: String,
        /// `PGS`
        codec: String,
    },
}

/// How a track is told from the others of its file that are alike
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Twin {
    /// The track's name, where the names of such tracks differ. `None` for
    /// a track without one, and where no name is needed
    pub name: Option<String>,
    /// The track's place among those with the same name, from 1
    pub nth: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CopyFormat {
    /// `None` for a copy whose encode is not set
    pub codec: Option<AudioCodec>,
    pub channels: Option<u32>,
    /// The copy's place among those of its track with the same format, from
    /// 1. `None` for the only one
    pub nth: Option<u16>,
}

/// The flags that say what a track is for. The default flag and the
/// original flag do not
pub(super) const ROLES: [TrackFlag; 5] = [
    TrackFlag::Forced,
    TrackFlag::HearingImpaired,
    TrackFlag::VisualImpaired,
    TrackFlag::Commentary,
    TrackFlag::TextDescriptions,
];

impl RowKey {
    /// The key of `track`, a track of the file `probe`, before it is told
    /// from others alike. A copy has the key of the track it is made from.
    /// `None` when the file has no such track
    pub(super) fn of(track: TrackRef, probe: &MediaInfo) -> Option<RowKey> {
        let of_id = |t: &&Track| t.common().is_some_and(|c| u64::from(c.index) == track.id);
        let probed = probe.tracks.iter().find(of_id)?;
        let common = probed.common()?;
        let format = match probed {
            Track::Video(video) => RowFormat::of_video(video),
            Track::Audio(audio) => RowFormat::Audio {
                language: language(common),
                codec: audio_format(audio).to_owned(),
                channels: audio.channels,
            },
            Track::Subtitle(_) => RowFormat::Subtitle {
                language: language(common),
                codec: codec_label(&common.codec).to_owned(),
            },
            Track::Other { .. } => return None,
        };

        let name = common.title.as_deref().unwrap_or_default();

        Some(RowKey {
            format,
            roles: (ROLES.into_iter().filter(|role| role.of(common))).collect(),
            hinted: (roles_by_name(name, probed.kind()?).into_iter())
                .filter(|role| !role.of(common))
                .collect(),
            added: track.source != 0,
            twin: Twin::default(),
            copy: None,
        })
    }

    /// The track's place among those that only their order tells it from,
    /// from 1. A copy's is that of the track it is made from, or else its
    /// own among the copies of that track
    pub fn place(&self) -> Option<u16> {
        self.twin.nth.or(self.copy.and_then(|copy| copy.nth))
    }

    /// The key that all the tracks share that only their order tells apart
    pub fn without_place(&self) -> RowKey {
        let mut key = self.clone();
        key.twin.nth = None;
        if let Some(copy) = &mut key.copy {
            copy.nth = None;
        }

        key
    }

    /// The key of all the tracks that one order is about. A copy goes by the
    /// order of the tracks that the copies are made from
    pub fn of_order(&self) -> RowKey {
        let ordered = match self.twin.nth {
            Some(_) => self.without_copy(),
            None => self.clone(),
        };

        ordered.without_place()
    }

    /// The key of the track a copy is made from
    pub fn without_copy(&self) -> RowKey {
        RowKey {
            copy: None,
            ..self.clone()
        }
    }

    /// Whether a copy with this key is made from a track of `own`. A copy
    /// of a track that is unclear has no place among those alike
    pub(super) fn is_made_from(&self, own: &RowKey) -> bool {
        let source = self.without_copy();
        let mut of_all = own.clone();
        of_all.twin.nth = None;

        source == *own || source == of_all
    }

    pub fn kind(&self) -> TrackKind {
        match self.format {
            RowFormat::Video { .. } => TrackKind::Video,
            RowFormat::Audio { .. } => TrackKind::Audio,
            RowFormat::Subtitle { .. } => TrackKind::Subtitle,
        }
    }

    /// The canonical tag, `und` for none. `None` for video
    pub fn language(&self) -> Option<&str> {
        self.format.language()
    }

    /// `HEVC 4K · DV P7 FEL`, `AC-3 5.1`, `PGS`, or `AC-3 5.1 from TrueHD
    /// 7.1` for a copy
    pub fn title(&self) -> String {
        let title = self.format.title();

        match self.copy {
            Some(CopyFormat {
                codec, channels, ..
            }) => {
                let codec = codec.map_or_else(|| "Copy".to_owned(), |codec| codec.to_string());
                format!("{} from {title}", with_channels(&codec, channels))
            }
            None => title,
        }
    }

    /// What tells the row from others with its title, language and flags:
    /// `commentary by name`, `2nd`, or the name of its tracks
    pub fn told_by(&self) -> Vec<String> {
        let hints = self.hinted.iter().map(|role| format!("{role} by name"));
        let added = self.added.then(|| "added".to_owned());
        let name = (self.twin.name.as_ref()).map(|name| format!("`{name}`"));
        let nth = self.twin.nth.map(ordinal);
        let nth_copy = self.copy.and_then(|copy| copy.nth).map(ordinal);

        hints
            .chain(added)
            .chain(name)
            .chain(nth)
            .chain(nth_copy)
            .collect()
    }
}

impl RowFormat {
    /// The format of a video track
    pub(crate) fn of_video(video: &VideoTrack) -> RowFormat {
        RowFormat::Video {
            codec: codec_label(&video.common.codec).to_owned(),
            size: resolution_class(video),
            hdr: hdr_label(video),
        }
    }

    /// `HEVC 4K · DV P7 FEL`, `AC-3 5.1`, `PGS`
    pub fn title(&self) -> String {
        match self {
            RowFormat::Video { codec, size, hdr } => match hdr {
                Some(hdr) => format!("{codec} {size} · {hdr}"),
                None => format!("{codec} {size}"),
            },
            RowFormat::Audio {
                codec, channels, ..
            } => with_channels(codec, *channels),
            RowFormat::Subtitle { codec, .. } => codec.clone(),
        }
    }

    /// The canonical tag, `und` for none. `None` for video
    pub fn language(&self) -> Option<&str> {
        match self {
            RowFormat::Video { .. } => None,
            RowFormat::Audio { language, .. } | RowFormat::Subtitle { language, .. } => {
                Some(language)
            }
        }
    }
}

fn with_channels(codec: &str, channels: Option<u32>) -> String {
    match channels {
        Some(channels) => format!("{codec} {}", channels_label(channels)),
        None => codec.to_owned(),
    }
}

/// `AC-3 2.0 commentary en`, `PGS en · 2nd`
impl fmt::Display for RowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.title())?;
        for role in &self.roles {
            write!(f, " {role}")?;
        }
        if let Some(language) = self.language() {
            write!(f, " {language}")?;
        }
        for fact in self.told_by() {
            write!(f, " · {fact}")?;
        }

        Ok(())
    }
}

/// The track's language as its canonical tag. No tag and `und` are the same
pub(super) fn language(common: &TrackCommon) -> String {
    let tag = (common.language_ietf.as_deref())
        .or(common.language.as_deref().map(languages::tag_for))
        .filter(|tag| !tag.is_empty());

    languages::canonical(tag.unwrap_or("und"))
}

/// The roles that `name`, the name of a track of `kind`, has a word for
pub(super) fn roles_by_name(name: &str, kind: TrackKind) -> BTreeSet<TrackFlag> {
    let described = match kind {
        TrackKind::Subtitle => TrackFlag::TextDescriptions,
        TrackKind::Video | TrackKind::Audio => TrackFlag::VisualImpaired,
    };
    let role = |word: &str| match word {
        "commentary" | "commentaries" => Some(TrackFlag::Commentary),
        "sdh" | "cc" | "hearing" => Some(TrackFlag::HearingImpaired),
        "forced" | "signs" => Some(TrackFlag::Forced),
        "descriptive" | "described" | "description" | "descriptions" => Some(described),
        _ => None,
    };

    (name.to_lowercase().split(|c: char| !c.is_alphanumeric()))
        .filter_map(role)
        .collect()
}

/// `1st`, `2nd`, `11th`
pub fn ordinal(n: u16) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };

    format!("{n}{suffix}")
}
