use super::TrackRef;
use crate::probe::TrackKind;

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
    // Only from profile 7 for now
    Profile81,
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
