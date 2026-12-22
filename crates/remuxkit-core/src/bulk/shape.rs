//! What the files of a selection come out as. The outputs of a season should
//! be alike, whatever each file came with

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::key::{ROLES, RowFormat, language, roles_by_name};
use crate::changes::{self, TransformChange, dolby_vision_change};
use crate::languages;
use crate::ops::as_the_mux_feeds;
use crate::plan::PlanContext;
use crate::probe::display::{audio_format, codec_label, hdr_label, size_class};
use crate::probe::{AudioTrack, HdrFormat, MediaInfo, Track, VideoTrack};
use crate::spec::{
    Edit, Intents, RemuxSpec, TrackFlag, TrackSelection, VideoIntents, carries_hdr10plus, is_pq,
    kept_values,
};

/// A track as the job writes it
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OutputTrack {
    pub format: RowFormat,
    /// The roles its flags give
    pub roles: BTreeSet<TrackFlag>,
    /// The roles its name gives and its flags do not
    pub hinted: BTreeSet<TrackFlag>,
}

/// The tracks that a job writes, in their order. Two shapes are the same
/// when they hold the same tracks in any order
#[derive(Debug, Clone, Default)]
pub struct Shape {
    pub tracks: Vec<OutputTrack>,
}

/// Files that come out alike
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeGroup {
    /// By their place in the selection
    pub files: Vec<usize>,
    /// That of the first of the files
    pub shape: Shape,
    /// What most files have and these do not, each with how many
    pub lacks: Vec<(OutputTrack, usize)>,
    /// What these have and most files do not
    pub adds: Vec<(OutputTrack, usize)>,
}

/// What the job of `spec` writes into its container. Empty for a job that
/// only extracts
pub fn output_shape(spec: &RemuxSpec, context: &PlanContext) -> Shape {
    if !spec.destination.writes_container() {
        return Shape::default();
    }
    let context = &*as_the_mux_feeds(spec, context);
    let tracks = spec.tracks.iter();

    Shape {
        tracks: tracks
            .filter_map(|track| OutputTrack::of(track, spec, context))
            .collect(),
    }
}

/// `shapes` by what is the same, the most common first. Each group says how
/// it differs from the first. Of two that are as common, the one that comes
/// first in the selection does
pub fn compare_shapes(shapes: &[Shape]) -> Vec<ShapeGroup> {
    let mut groups: Vec<ShapeGroup> = Vec::new();
    for (file, shape) in shapes.iter().enumerate() {
        match groups.iter_mut().find(|group| group.shape == *shape) {
            Some(group) => group.files.push(file),
            None => groups.push(ShapeGroup {
                files: vec![file],
                shape: shape.clone(),
                lacks: Vec::new(),
                adds: Vec::new(),
            }),
        }
    }
    groups.sort_by_key(|group| std::cmp::Reverse(group.files.len()));

    if let Some((most, others)) = groups.split_first_mut() {
        for group in others {
            group.lacks = most.shape.beyond(&group.shape);
            group.adds = group.shape.beyond(&most.shape);
        }
    }

    groups
}

impl Shape {
    /// The tracks that `other` has fewer of, each with how many it lacks
    fn beyond(&self, other: &Shape) -> Vec<(OutputTrack, usize)> {
        let others = other.counts();
        let beyond = self.in_order().into_iter().map(|(track, count)| {
            let there = others.get(track).copied().unwrap_or_default();
            (track.clone(), count.saturating_sub(there))
        });

        beyond.filter(|(_, count)| *count > 0).collect()
    }

    fn counts(&self) -> BTreeMap<&OutputTrack, usize> {
        let mut counts = BTreeMap::new();
        for track in &self.tracks {
            *counts.entry(track).or_default() += 1;
        }

        counts
    }

    /// Each track that is unlike the ones before it, with how many there are
    fn in_order(&self) -> Vec<(&OutputTrack, usize)> {
        let mut counts = self.counts();
        let first = |track| Some((track, counts.remove(track)?));

        self.tracks.iter().filter_map(first).collect()
    }
}

impl PartialEq for Shape {
    fn eq(&self, other: &Shape) -> bool {
        self.counts() == other.counts()
    }
}

impl Eq for Shape {}

/// `HEVC 4K DV P8.1 · AC-3 5.1 en · 2 PGS en`
impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&counted(&self.in_order(), " · "))
    }
}

impl ShapeGroup {
    /// How these files differ from most: `without TrueHD 7.1 en, with
    /// DTS-HD MA 5.1 en`. `None` for the most common shape
    pub fn differs(&self) -> Option<String> {
        let list = |word: &str, tracks: &[(OutputTrack, usize)]| {
            let tracks: Vec<_> = tracks
                .iter()
                .map(|(track, count)| (track, *count))
                .collect();
            (!tracks.is_empty()).then(|| format!("{word} {}", counted(&tracks, " and ")))
        };
        let parts = [list("without", &self.lacks), list("with", &self.adds)];
        let parts: Vec<String> = parts.into_iter().flatten().collect();

        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// `AC-3 5.1 en`, or `2 PGS en` for two
fn counted(tracks: &[(&OutputTrack, usize)], between: &str) -> String {
    let named = tracks.iter().map(|(track, count)| match count {
        1 => track.to_string(),
        count => format!("{count} {track}"),
    });

    named.collect::<Vec<_>>().join(between)
}

/// `HEVC 4K DV P8.1`, `AC-3 2.0 commentary en`
impl fmt::Display for OutputTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.format {
            RowFormat::Video { codec, size, hdr } => {
                write!(f, "{codec} {size}")?;
                if let Some(hdr) = hdr {
                    write!(f, " {hdr}")?;
                }
            }
            sound_or_subtitle => f.write_str(&sound_or_subtitle.title())?,
        }
        for role in &self.roles {
            write!(f, " {role}")?;
        }
        if let Some(language) = self.format.language() {
            write!(f, " {language}")?;
        }
        for role in &self.hinted {
            write!(f, " ({role} by name)")?;
        }

        Ok(())
    }
}

impl OutputTrack {
    fn of(track: &TrackSelection, spec: &RemuxSpec, context: &PlanContext) -> Option<OutputTrack> {
        let probe = context.sources.get(track.source)?;
        let of_id = |t: &&Track| t.common().is_some_and(|c| u64::from(c.index) == track.id);
        let probed = probe.tracks.iter().find(of_id)?;
        let r = track.track_ref();
        let kept = kept_values(r, probed.common()?);
        let intents = spec.transform(r);

        let language =
            (track.language.as_deref()).map_or_else(|| language(&kept), languages::canonical);
        let format = match probed {
            Track::Video(video) => {
                let set = intents
                    .and_then(Intents::video)
                    .cloned()
                    .unwrap_or_default();
                video_format(video, &set, track, spec, probe, context)
            }
            Track::Audio(audio) => audio_format_of(audio, intents, language),
            Track::Subtitle(_) => RowFormat::Subtitle {
                language,
                // Matroska holds the timed text of an MP4 as SubRip
                codec: match kept.codec.as_str() {
                    "mov_text" => codec_label("subrip").to_owned(),
                    codec => codec_label(codec).to_owned(),
                },
            },
            Track::Other { .. } => return None,
        };

        let flagged = |flag: &TrackFlag| track.flag(*flag).unwrap_or_else(|| flag.of(&kept));
        let roles: BTreeSet<TrackFlag> = ROLES.into_iter().filter(flagged).collect();
        let name = match &track.name {
            Edit::Keep => kept.title.as_deref().unwrap_or_default(),
            Edit::Set(name) => name,
            Edit::Clear => "",
        };
        let mut hinted = roles_by_name(name, probed.kind()?);
        hinted.retain(|role| !roles.contains(role));

        Some(OutputTrack {
            format,
            roles,
            hinted,
        })
    }
}

/// The sound as its encode writes it, or as it came
fn audio_format_of(audio: &AudioTrack, intents: Option<&Intents>, language: String) -> RowFormat {
    match intents.and_then(Intents::audio_encode) {
        Some(encode) => RowFormat::Audio {
            language,
            codec: encode.codec.to_string(),
            channels: encode.encoded_channels(audio.channels),
        },
        None => RowFormat::Audio {
            language,
            codec: audio_format(audio).to_owned(),
            channels: audio.channels,
        },
    }
}

/// The picture as `set`, the intents of `track`, makes it
fn video_format(
    video: &VideoTrack,
    set: &VideoIntents,
    track: &TrackSelection,
    spec: &RemuxSpec,
    probe: &MediaInfo,
    context: &PlanContext,
) -> RowFormat {
    let container = &probe.container;
    let written_into = spec.written_into(track.track_ref());
    let changed = dolby_vision_change(set, video, container, &context.files, written_into);
    let dolby_vision = match changed {
        Some(TransformChange::DolbyVision { to, to_layer, .. }) => {
            to.map(|to| format!("DV {}", changes::profile_and_layer(to, to_layer)))
        }
        _ => hdr_label(video).filter(|_| matches!(video.hdr, HdrFormat::DolbyVision(_))),
    };
    let hdr10plus = carries_hdr10plus(video, Some(set), container).then(|| "HDR10+".to_owned());
    let hdr = match (dolby_vision, hdr10plus) {
        (Some(dolby_vision), Some(hdr10plus)) => Some(format!("{dolby_vision} {hdr10plus}")),
        (None, None) => is_pq(video).then(|| "HDR10".to_owned()),
        (one, other) => one.or(other),
    };

    let (codec, (width, height)) = match &set.encode {
        Some(encode) => {
            let (width, height) = video.shown_size();
            (encode.codec.to_string(), encode.picture_size(width, height))
        }
        None => (
            codec_label(&video.common.codec).to_owned(),
            (video.width, video.height),
        ),
    };

    RowFormat::Video {
        codec,
        size: size_class(width, height),
        hdr,
    }
}
