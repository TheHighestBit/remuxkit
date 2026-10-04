use iced::widget::{column, pick_list, text_input};
use remuxkit_core::probe::VideoTrack;
use remuxkit_core::spec::{Intents, Preset, TrackRef, VideoCodec, VideoEncode, X265Preset};

use super::VideoEdit;
use crate::theme::{self, Element};
use crate::workbench::Message;
use crate::workbench::labels::codec_label;

/// An encode to `codec` at the CRF and the preset the section starts that
/// codec at. It has no crop and no scale
fn starting_encode_to(codec: VideoCodec) -> VideoEncode {
    let (crf, preset) = match codec {
        VideoCodec::Hevc => (18, Preset::X265(X265Preset::Slow)),
        VideoCodec::Av1 => (25, Preset::SvtAv1(4)),
    };

    VideoEncode {
        codec,
        crf,
        preset,
        crop: None,
        scale: None,
    }
}

/// The encode the switch starts a track at
pub(super) fn starting_encode() -> VideoEncode {
    starting_encode_to(VideoCodec::Hevc)
}

/// `encode` with `codec` picked. The CRF and the preset go back to the
/// codec's starting values. Each encoder has its own CRF range and its own
/// presets. The crop and the size stay
pub(super) fn restart_at_codec(encode: VideoEncode, codec: VideoCodec) -> VideoEncode {
    VideoEncode {
        crop: encode.crop,
        scale: encode.scale,
        ..starting_encode_to(codec)
    }
}

/// The presets the preset picker offers for `codec`, the fastest first.
/// x265 gets `fast` to `veryslow`, and SVT-AV1 gets 10 to 2. The spec
/// takes every preset the encoder has
fn offered_presets(codec: VideoCodec) -> Vec<Preset> {
    match codec {
        VideoCodec::Hevc => {
            let usual = [
                X265Preset::Fast,
                X265Preset::Medium,
                X265Preset::Slow,
                X265Preset::Slower,
                X265Preset::VerySlow,
            ];
            usual.map(Preset::X265).to_vec()
        }
        VideoCodec::Av1 => (2..=10).rev().map(Preset::SvtAv1).collect(),
    }
}

/// What the track is, and what it becomes while the section is on:
/// `HEVC 3840×2160 → AV1 3840×2160`. The first size is the picture as its
/// container shows it. The second is what the crop and the scale leave of
/// it
fn summary(source: &VideoTrack, encode: Option<VideoEncode>) -> String {
    let (width, height) = source.shown_size();
    let was = format!("{} {width}×{height}", codec_label(&source.common.codec));
    let Some(encode) = encode else {
        return was;
    };
    let (width, height) = encode.picture_size(width, height);

    format!("{was} → {} {width}×{height}", encode.codec)
}

/// The CRF field. A typed value the encoder does not take leaves the field
/// as it was. An empty field is the lowest CRF the encoder takes
fn crf_field<'a>(encode: VideoEncode, on_crf: impl Fn(u8) -> Message + 'a) -> Element<'a, Message> {
    let crfs = encode.codec.crfs();
    let typed = move |text: String| {
        let crf = match text.is_empty() {
            true => Some(*crfs.start()),
            false => text.parse().ok().filter(|crf| crfs.contains(crf)),
        };

        on_crf(crf.unwrap_or(encode.crf))
    };

    text_input("", &encode.crf.to_string())
        .on_input(typed)
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .style(theme::text_input::field)
        .into()
}

/// The encode section of a video track: the switch, then the codec, the
/// CRF and the preset
pub(super) fn view<'a>(
    track: TrackRef,
    source: &VideoTrack,
    intents: Option<&Intents>,
) -> Element<'a, Message> {
    let set = intents.and_then(Intents::video_encode);
    let edit = move |edit| Message::VideoEdit(track, edit);
    let header = super::header(
        "Encode",
        set.is_some(),
        move |on| edit(VideoEdit::Encode(on)),
        summary(source, set),
        None,
    );
    let Some(encode) = set else {
        return super::section(header, false);
    };

    let codec = pick_list(VideoCodec::ALL.to_vec(), Some(encode.codec), move |codec| {
        edit(VideoEdit::Codec(codec))
    });
    let crf = crf_field(encode, move |crf| edit(VideoEdit::Crf(crf)));
    // a preset set outside the picker is listed too, so the picker shows it
    let mut presets = offered_presets(encode.codec);
    if !presets.contains(&encode.preset) {
        presets.push(encode.preset);
    }

    let preset = pick_list(presets, Some(encode.preset), move |preset| {
        edit(VideoEdit::Preset(preset))
    });

    let body = column![
        header,
        super::labelled("Codec", super::picker(codec)),
        super::labelled("CRF", crf),
        super::labelled("Preset", super::picker(preset)),
    ]
    .spacing(8);

    super::section(body, true)
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::hdr10;

    use super::*;

    /// A probed 3840 by 2160 HEVC track
    fn source() -> VideoTrack {
        let Track::Video(mut video) = hdr10(0) else {
            unreachable!()
        };
        (video.width, video.height) = (3840, 2160);

        *video
    }

    #[test]
    fn the_switch_starts_at_hevc_and_a_codec_at_its_own_crf_and_preset() {
        let on = starting_encode();
        let slow = Preset::X265(X265Preset::Slow);
        assert_eq!((on.codec, on.crf, on.preset), (VideoCodec::Hevc, 18, slow));

        let av1 = restart_at_codec(on, VideoCodec::Av1);
        assert_eq!(
            (av1.codec, av1.crf, av1.preset),
            (VideoCodec::Av1, 25, Preset::SvtAv1(4))
        );
        assert_eq!(restart_at_codec(av1, VideoCodec::Hevc), on);
    }

    #[test]
    fn the_preset_picker_offers_the_usual_presets_the_fastest_first() {
        let shown = |codec| {
            let presets = offered_presets(codec);
            presets.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        assert_eq!(
            shown(VideoCodec::Hevc),
            ["fast", "medium", "slow", "slower", "veryslow"]
        );
        assert_eq!(
            shown(VideoCodec::Av1),
            ["10", "9", "8", "7", "6", "5", "4", "3", "2"]
        );
    }

    #[test]
    fn the_summary_names_the_picture_the_track_has_and_becomes() {
        assert_eq!(summary(&source(), None), "HEVC 3840×2160");
        let av1 = restart_at_codec(starting_encode(), VideoCodec::Av1);
        assert_eq!(
            summary(&source(), Some(av1)),
            "HEVC 3840×2160 → AV1 3840×2160"
        );
    }
}
