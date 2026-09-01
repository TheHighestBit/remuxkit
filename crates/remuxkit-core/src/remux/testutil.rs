//! Minimal probe results for spec-level tests

use crate::probe::{
    Attachment, AudioTrack, ColorInfo, ContainerInfo, HdrFormat, MediaInfo, SpatialAudio,
    SubtitleKind, SubtitleTrack, Track, TrackCommon, VideoTrack,
};

pub(super) fn common(index: u32) -> TrackCommon {
    TrackCommon {
        index,
        codec: "test".to_owned(),
        codec_id: None,
        language: None,
        language_ietf: None,
        title: None,
        default: false,
        forced: false,
        hearing_impaired: false,
        visual_impaired: false,
        commentary: false,
        original: false,
        text_descriptions: false,
        duration_secs: None,
        bit_rate: None,
        size_bytes: None,
        uid: None,
    }
}

pub(super) fn video(index: u32) -> Track {
    Track::Video(Box::new(VideoTrack {
        common: common(index),
        width: 1920,
        height: 1080,
        pix_fmt: None,
        bit_depth: None,
        frame_rate: None,
        color: ColorInfo::default(),
        hdr: HdrFormat::Sdr,
        hdr10: None,
        dovi: None,
        bitstream: None,
    }))
}

pub(super) fn audio(index: u32) -> Track {
    Track::Audio(AudioTrack {
        common: common(index),
        channels: None,
        channel_layout: None,
        sample_rate: None,
        profile: None,
        commercial: None,
        spatial: SpatialAudio::None,
    })
}

pub(super) fn subtitle(index: u32) -> Track {
    Track::Subtitle(SubtitleTrack {
        common: common(index),
        kind: SubtitleKind::Text,
    })
}

pub(super) fn attachment(id: u64) -> Attachment {
    Attachment {
        id,
        filename: None,
        mimetype: None,
        size: None,
        description: None,
        uid: None,
    }
}

pub(super) fn info(tracks: Vec<Track>) -> MediaInfo {
    MediaInfo {
        container: ContainerInfo::default(),
        tracks,
        attachments: Vec::new(),
    }
}
