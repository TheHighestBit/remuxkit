//! The files of a season for the tests of the bulk edit

use super::BulkFile;
use crate::plan::PlanContext;
use crate::probe::{Track, TrackCommon};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Intents, RemuxSpec, TrackRef, TrackSelection,
    TrackTransform,
};
use crate::testing::{audio, matroska_info, plan_context, subtitle, video};

/// A file of a season, as its session holds it
pub(super) struct Episode {
    pub(super) context: PlanContext,
    pub(super) spec: RemuxSpec,
    pub(super) order: Vec<TrackRef>,
}

/// An episode of `tracks`, each at the place it is given
pub(super) fn episode(tracks: Vec<Track>) -> Episode {
    let tracks = (tracks.into_iter().zip(0..))
        .map(|(mut track, index)| {
            track.common_mut().expect("a selectable track").index = index;
            track
        })
        .collect();
    let probe = matroska_info(tracks);
    let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");

    Episode {
        order: spec.tracks.iter().map(TrackSelection::track_ref).collect(),
        spec,
        context: plan_context(&probe),
    }
}

impl Episode {
    /// The episode with a copy of its track `id` encoded to `codec`
    pub(super) fn with_copy(mut self, id: u64, codec: AudioCodec) -> Episode {
        let base = TrackRef::input(id);
        let made = self
            .order
            .iter()
            .filter(|track| track.base() == base)
            .count();
        let track = base.nth_derived(made as u16);
        self.order.push(track);
        self.spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec,
                    bitrate_kbps: Some(640),
                    downmix: None,
                }),
                ..AudioIntents::default()
            }),
        });

        self
    }

    /// The episode with the tracks of `other` added to it
    pub(super) fn with_borrowed(mut self, other: &Episode) -> Episode {
        let probe = other.context.sources[0].clone();
        let source = (self.spec)
            .add_extra("other.mkv".into(), &probe)
            .expect("tracks to borrow");
        let borrowed = self.spec.tracks.iter().map(TrackSelection::track_ref);
        self.order
            .extend(borrowed.filter(|track| track.source == source));
        self.context.sources.push(probe);

        self
    }
}

/// The files of `season`, as a selection holds them
pub(super) fn files(season: &[Episode]) -> Vec<BulkFile<'_>> {
    (season.iter())
        .map(|episode| BulkFile {
            context: &episode.context,
            spec: &episode.spec,
            order: &episode.order,
        })
        .collect()
}

pub(super) fn with(mut track: Track, edit: impl FnOnce(&mut TrackCommon)) -> Track {
    edit(track.common_mut().expect("a selectable track"));

    track
}

/// An audio track of `codec` with the channels, the language and the name
/// given. An empty name is none
pub(super) fn sound(codec: &str, channels: u32, language: &str, name: &str) -> Track {
    let mut track = named(audio(0), codec, language, name);
    if let Track::Audio(audio) = &mut track {
        audio.channels = Some(channels);
    }

    track
}

pub(super) fn pgs(language: &str, name: &str) -> Track {
    named(subtitle(0), "hdmv_pgs_subtitle", language, name)
}

pub(super) fn named(track: Track, codec: &str, language: &str, name: &str) -> Track {
    with(track, |common| {
        common.codec = codec.to_owned();
        common.language = (!language.is_empty()).then(|| language.to_owned());
        common.title = (!name.is_empty()).then(|| name.to_owned());
    })
}

pub(super) fn commentary(track: Track) -> Track {
    with(track, |common| common.commentary = true)
}

pub(super) fn forced(track: Track) -> Track {
    with(track, |common| common.forced = true)
}

pub(super) fn hevc() -> Track {
    named(video(0), "hevc", "", "")
}
