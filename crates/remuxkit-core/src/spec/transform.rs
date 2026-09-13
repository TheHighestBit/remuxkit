use super::{TrackRef, validate};
use crate::probe::{DvProfile, HdrFormat, MediaInfo, TrackKind};

/// What transformation operations to apply to a track
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackTransform {
    pub track: TrackRef,
    pub intents: Intents,
}

/// Separated by track kind because the operations are very different
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Intents {
    Video(VideoIntents),
    // TODO: Audio(AudioIntents), Subtitle(SubtitleIntents)
}

impl Intents {
    pub fn kind(&self) -> TrackKind {
        match self {
            Intents::Video(_) => TrackKind::Video,
        }
    }

    /// Whether no field asks for anything
    pub fn is_empty(&self) -> bool {
        match self {
            Intents::Video(video) => video.dolby_vision.is_none(),
        }
    }
}

/// A set: each field is one intent, at most once, in no order
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VideoIntents {
    #[serde(default)]
    pub dolby_vision: Option<DolbyVision>,
    // TODO: hdr10plus, encode, crop, scale
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DolbyVision {
    // TODO: profile 5 to 8.1, dovi_tool mode 3
    Profile81,
}

impl DolbyVision {
    /// The profile the conversion produces
    pub fn profile(self) -> DvProfile {
        match self {
            DolbyVision::Profile81 => DvProfile::P8 { compat_id: 1 },
        }
    }
}

/// A transform the probe allows for a track, with what it can produce
#[derive(Debug, Clone, PartialEq)]
pub enum Offer {
    /// The track is Dolby Vision `from` and can become any of `targets`
    DolbyVision {
        from: DvProfile,
        targets: Vec<DolbyVision>,
    },
    // TODO: hdr10plus, encode, crop, scale; audio and subtitle offers
}

/// The transforms the probe allows for `track`, one per intent, in the
/// order the pane lists them
pub fn offers(track: TrackRef, probe: &MediaInfo) -> Vec<Offer> {
    let mut out = Vec::new();
    let container = &probe.container;
    if !container.is_matroska() && !container.is_hevc_stream() {
        return out;
    }

    if let Some(video) = probe.video(track.id)
        && let HdrFormat::DolbyVision(from) = video.hdr
        && validate::dolby_vision_blocker(track, probe).is_none()
    {
        out.push(Offer::DolbyVision {
            from,
            targets: vec![DolbyVision::Profile81],
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kind_is_the_tag_and_an_omitted_field_is_no_intent() {
        let transform: TrackTransform = serde_json::from_str(
            r#"{"track": {"source": 0, "id": 0}, "intents": {"video": {"dolby_vision": "profile81"}}}"#,
        )
        .unwrap();

        assert_eq!(
            transform.intents,
            Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision::Profile81),
            })
        );
        assert_eq!(transform.intents.kind(), TrackKind::Video);
        assert!(!transform.intents.is_empty());

        let transform: TrackTransform =
            serde_json::from_str(r#"{"track": {"source": 0, "id": 0}, "intents": {"video": {}}}"#)
                .unwrap();
        assert!(transform.intents.is_empty());
    }
}
