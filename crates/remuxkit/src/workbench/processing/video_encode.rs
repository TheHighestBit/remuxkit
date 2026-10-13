use iced::Center;
use iced::widget::{Id, column, row, text, text_input};
use remuxkit_core::error::Error;
use remuxkit_core::probe::VideoTrack;
use remuxkit_core::spec::{
    FelUse, Intents, PictureCrop, Preset, ScaleToFit, TrackRef, VideoCodec, VideoEncode,
    VideoEncoder, X265Preset,
};

use super::{Side, VideoEdit, fact, number, number_input};
use crate::files::{CropDetection, describe};
use crate::focus::{Area as FocusArea, Focus};
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::Message;
use crate::workbench::labels::codec_label;

/// An encode to `codec` by `encoder`, at the quality and the preset the
/// section starts them at. It has no crop and no scale
fn starting_encode_to(codec: VideoCodec, encoder: VideoEncoder) -> VideoEncode {
    // x265 and SVT-AV1 start slower than their own defaults
    let preset = match (encoder, codec) {
        (VideoEncoder::Cpu, VideoCodec::Hevc) => Some(Preset::X265(X265Preset::Slow)),
        (VideoEncoder::Cpu, VideoCodec::Av1) => Some(Preset::SvtAv1(4)),
        _ => encoder.default_preset(codec),
    };

    VideoEncode {
        codec,
        encoder,
        quality: encoder.quality_scale(codec).start,
        preset,
        crop: None,
        scale: None,
        fel: None,
    }
}

/// The encode the switch starts a track at, on `encoder`
pub(super) fn starting_encode(encoder: VideoEncoder) -> VideoEncode {
    starting_encode_to(VideoCodec::Hevc, encoder)
}

/// `encode` with `encoder` picked. The quality and the preset go back to
/// the encoder's starting values. An encoder that lacks the codec restarts
/// the encode at HEVC first. The crop, the size and the FEL use stay
pub(super) fn restart_at_encoder(encode: VideoEncode, encoder: VideoEncoder) -> VideoEncode {
    let encode = if encoder.ffmpeg_encoder(encode.codec).is_some() {
        encode
    } else {
        restart_at_codec(encode, VideoCodec::Hevc)
    };

    VideoEncode {
        crop: encode.crop,
        scale: encode.scale,
        fel: encode.fel,
        ..starting_encode_to(encode.codec, encoder)
    }
}

/// `encode` with `codec` picked. The quality and the preset go back to the
/// starting values of `codec` on the encode's encoder. The encoder, the
/// crop and the size stay. A choice of the base layer alone stays. A
/// choice to bake goes back to the track's default. Only an HEVC encode
/// bakes
pub(super) fn restart_at_codec(encode: VideoEncode, codec: VideoCodec) -> VideoEncode {
    VideoEncode {
        crop: encode.crop,
        scale: encode.scale,
        fel: encode.fel.filter(|&fel| fel == FelUse::BaseLayer),
        ..starting_encode_to(codec, encode.encoder)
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

/// `crop` with `side` set to `pixels`. A crop that cuts nothing off is
/// `None`
pub(super) fn with_crop_side(
    crop: Option<PictureCrop>,
    side: Side,
    pixels: u16,
) -> Option<PictureCrop> {
    let mut offsets = crop.map_or([0; 4], PictureCrop::offsets);
    offsets[side as usize] = pixels;
    let [left, right, top, bottom] = offsets;

    (offsets != [0; 4]).then_some(PictureCrop {
        left,
        right,
        top,
        bottom,
    })
}

/// Sets the crop of an encode of `source`. A scale the cropped picture
/// fits in is taken back, since the size picker no longer offers it
pub(super) fn set_crop(encode: &mut VideoEncode, crop: Option<PictureCrop>, source: &VideoTrack) {
    encode.crop = crop;
    let (width, height) = cropped_size(source, crop);
    encode.scale = encode.scale.filter(|scale| !scale.fits(width, height));
}

/// The box the two size fields show. It is the scale's, and the cropped
/// picture's own size while nothing is scaled
pub(super) fn size_fields(encode: &VideoEncode, source: &VideoTrack) -> ScaleToFit {
    let (width, height) = cropped_size(source, encode.crop);

    encode.scale.unwrap_or(ScaleToFit { width, height })
}

/// Sets the box that the cropped picture of `source` is scaled down to fit
/// in. A box the picture already fits in scales nothing, so it is no scale
pub(super) fn set_scale(encode: &mut VideoEncode, fit: ScaleToFit, source: &VideoTrack) {
    let (width, height) = cropped_size(source, encode.crop);
    encode.scale = Some(fit).filter(|fit| !fit.fits(width, height));
}

/// The size of `source`'s picture once `crop` is cut off
fn cropped_size(source: &VideoTrack, crop: Option<PictureCrop>) -> (u32, u32) {
    let (width, height) = source.shown_size();

    crop.map_or((width, height), |crop| crop.cropped_size(width, height))
}

/// A size the size picker offers
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeChoice {
    /// The cropped picture's own size
    Own {
        width: u32,
        height: u32,
    },
    ScaledDown(ScaleToFit),
}

impl SizeChoice {
    /// The choice that stands for `scale`, for a cropped picture of
    /// `width` by `height`
    fn of(scale: Option<ScaleToFit>, width: u32, height: u32) -> SizeChoice {
        scale.map_or(SizeChoice::Own { width, height }, SizeChoice::ScaledDown)
    }

    fn scale(self) -> Option<ScaleToFit> {
        match self {
            SizeChoice::Own { .. } => None,
            SizeChoice::ScaledDown(scale) => Some(scale),
        }
    }
}

impl std::fmt::Display for SizeChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            SizeChoice::Own { width, height } => write!(f, "{width}×{height}"),
            SizeChoice::ScaledDown(scale) => {
                let mut named = ScaleToFit::NAMED.iter();
                match named.find(|(_, named)| *named == scale) {
                    Some((name, _)) => f.write_str(name),
                    // the two fields beside the picker show the box
                    None => f.write_str("custom"),
                }
            }
        }
    }
}

/// The sizes the size picker offers for a cropped picture of `width` by
/// `height`: its own size, then each named size it does not fit in
fn offered_sizes(width: u32, height: u32) -> Vec<SizeChoice> {
    let smaller = (ScaleToFit::NAMED.iter())
        .map(|(_, scale)| *scale)
        .filter(|scale| !scale.fits(width, height))
        .map(SizeChoice::ScaledDown);

    std::iter::once(SizeChoice::Own { width, height })
        .chain(smaller)
        .collect()
}

const SWITCH: Id = Id::new("processing.video_encode");
const CODEC: Id = Id::new("processing.video_encode.codec");
const CRF: Id = Id::new("processing.video_encode.crf");
const PRESET: Id = Id::new("processing.video_encode.preset");
const DETECT: Id = Id::new("processing.video_encode.detect");
const LEFT: Id = Id::new("processing.video_encode.left");
const RIGHT: Id = Id::new("processing.video_encode.right");
const TOP: Id = Id::new("processing.video_encode.top");
const BOTTOM: Id = Id::new("processing.video_encode.bottom");
const SIZE: Id = Id::new("processing.video_encode.size");
const WIDTH: Id = Id::new("processing.video_encode.width");
const HEIGHT: Id = Id::new("processing.video_encode.height");
const BAKE_FEL: Id = Id::new("processing.video_encode.bake_fel");

/// The button that detects the track's black bars, and the state of its
/// detection beside it. A spinner shows while the detection runs. `none`
/// shows for a picture without bars. A failed detection comes with a strip
/// that gives the reason
fn crop_detection<'a>(
    focus: &Focus,
    track: TrackRef,
    detection: Option<&CropDetection>,
) -> (Element<'a, Message>, Option<Element<'a, Message>>) {
    let running = matches!(detection, Some(CropDetection::Running));
    let detect = widgets::small_button("detect")
        .on_press_maybe((!running).then_some(Message::DetectCrop(track)))
        .style(theme::button::secondary);
    let detect = widgets::hinted(detect, "find the black bars");
    let detect = focus.control_if(!running, FocusArea::Right, DETECT, detect);
    let (state, failure) = match detection {
        Some(CropDetection::Running) => (Some(widgets::spinner(10.0, true)), None),
        Some(CropDetection::NoBars) => (Some(fact("none".to_owned())), None),
        Some(CropDetection::Failed(error)) => {
            let failure = widgets::strip(failure_reason(error), |t| t.danger);
            (None, Some(failure))
        }
        None => (None, None),
    };
    let line = row![detect].extend(state).spacing(6).align_y(Center);

    (line.into(), failure)
}

/// Why a crop detection failed. The pane names the track, so the reason
/// goes without the file's path
fn failure_reason(error: &Error) -> String {
    match error {
        Error::CropDetection { reason, .. } => reason.clone(),
        other => describe(other),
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

/// Wide enough for a side of four digits
const SIZE_FIELD_WIDTH: f32 = 50.0;

/// The CRF field. A typed value the encoder does not take leaves the field
/// as it was. An empty field is the lowest CRF the encoder takes, and that
/// CRF shows as an empty field over its dim number. A cleared field then
/// stays empty, and the next digit typed is the CRF's first
fn crf_field<'a>(
    focus: &Focus,
    encode: VideoEncode,
    on_crf: impl Fn(u8) -> Message + 'a,
) -> Element<'a, Message> {
    // TODO: the field follows the encoder's own scale
    let crfs = encode.encoder.quality_scale(encode.codec).range;
    let lowest = *crfs.start();
    let typed = move |text: String| {
        let crf = match text.is_empty() {
            true => Some(lowest),
            false => text.parse().ok().filter(|crf| crfs.contains(crf)),
        };

        on_crf(crf.unwrap_or(encode.quality))
    };
    let shown = match encode.quality == lowest {
        true => String::new(),
        false => encode.quality.to_string(),
    };

    let field = text_input(&lowest.to_string(), &shown)
        .on_input(typed)
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .style(theme::text_input::field);

    focus.field(FocusArea::Right, CRF, field)
}

/// The encode section of a video track: its switch, then the codec, the
/// CRF, the preset, the crop, the size and the Bake FEL switch.
/// `detection` is the track's crop detection that is running, or that
/// ended without a crop. `fel_default` is the FEL use of an encode whose
/// `fel` is `None`. A track without both layers has no `fel_default`, and
/// no Bake FEL switch
pub(super) fn view<'a>(
    track: TrackRef,
    source: &VideoTrack,
    intents: Option<&Intents>,
    detection: Option<&CropDetection>,
    fel_default: Option<FelUse>,
    focus: &Focus,
) -> Element<'a, Message> {
    let set = intents.and_then(Intents::video_encode);
    let edit = move |edit| Message::VideoEdit(track, edit);
    let header = super::header(
        focus,
        SWITCH,
        "Encode",
        set.is_some(),
        move |on| edit(VideoEdit::Encode(on)),
        summary(source, set),
        None,
    );
    let Some(encode) = set else {
        return super::section(header, false);
    };

    // TODO: the codec picker lists the codecs of the encoder's entry
    let codec = super::picker(
        focus,
        CODEC,
        VideoCodec::ALL.to_vec(),
        Some(encode.codec),
        move |codec| edit(VideoEdit::Codec(codec)),
    );
    let crf = crf_field(focus, encode, move |crf| edit(VideoEdit::Crf(crf)));
    // TODO: the preset picker lists the encoder's presets, and hides for an
    // encoder without them
    // a preset set outside the picker is listed too, so the picker shows it
    let mut presets = offered_presets(encode.codec);
    if let Some(preset) = encode.preset
        && !presets.contains(&preset)
    {
        presets.push(preset);
    }

    let preset = super::picker(focus, PRESET, presets, encode.preset, move |preset| {
        edit(VideoEdit::Preset(preset))
    });

    let [left, right, top, bottom] = encode.crop.map_or([0; 4], PictureCrop::offsets);
    let side = move |side| move |pixels| edit(VideoEdit::CropSide(side, pixels));
    let crop_sides = row![
        number(focus, LEFT, "L", left, side(Side::Left)),
        number(focus, RIGHT, "R", right, side(Side::Right)),
        number(focus, TOP, "T", top, side(Side::Top)),
        number(focus, BOTTOM, "B", bottom, side(Side::Bottom)),
    ]
    .spacing(8);

    let (detection_line, failure) = crop_detection(focus, track, detection);

    let (width, height) = cropped_size(source, encode.crop);
    let size = super::picker(
        focus,
        SIZE,
        offered_sizes(width, height),
        Some(SizeChoice::of(encode.scale, width, height)),
        move |size: SizeChoice| edit(VideoEdit::Scale(size.scale())),
    );
    let fit = size_fields(&encode, source);
    let shown = |pixels: u32| u16::try_from(pixels).unwrap_or(u16::MAX);
    let fit_width = number_input(shown(fit.width), move |width| {
        edit(VideoEdit::ScaleWidth(width))
    });
    let fit_height = number_input(shown(fit.height), move |height| {
        edit(VideoEdit::ScaleHeight(height))
    });
    let fit_width = fit_width.width(SIZE_FIELD_WIDTH);
    let fit_height = fit_height.width(SIZE_FIELD_WIDTH);
    let size_line = row![
        size,
        focus.field(FocusArea::Right, WIDTH, fit_width),
        text("×").size(theme::text::SMALL).style(theme::text::dim),
        focus.field(FocusArea::Right, HEIGHT, fit_height),
    ]
    .spacing(6)
    .align_y(Center);

    // the switch is for an encode that carries Dolby Vision
    let fel_default = fel_default.filter(|_| encode.codec.carries_dynamic_metadata());
    let bake_fel = fel_default.map(|default| {
        let baked = encode.fel.unwrap_or(default) == FelUse::Composed;
        let switch = super::switch(focus, BAKE_FEL, baked, move |bake| {
            edit(VideoEdit::BakeFel(bake))
        });
        let tip = "encode with the FEL composed in · composing every frame takes a while";
        let switch = widgets::hinted(switch, tip);

        super::labelled("Bake FEL", switch)
    });

    let body = column![
        header,
        super::labelled("Codec", codec),
        super::labelled("CRF", crf),
        super::labelled("Preset", preset),
        super::labelled("Crop", detection_line),
        crop_sides,
    ]
    .extend(failure)
    .push(super::labelled("Size", size_line))
    .extend(bake_fel)
    .spacing(8);

    super::section(body, true)
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::spec::NvencPreset;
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

    fn full_hd() -> ScaleToFit {
        ScaleToFit {
            width: 1920,
            height: 1080,
        }
    }

    /// The crop that cuts `rows` off the top and off the bottom
    fn letterbox(rows: u16) -> Option<PictureCrop> {
        Some(PictureCrop {
            left: 0,
            right: 0,
            top: rows,
            bottom: rows,
        })
    }

    #[test]
    fn the_switch_starts_at_hevc_and_a_codec_at_its_own_crf_and_preset() {
        let on = starting_encode(VideoEncoder::Cpu);
        let slow = Preset::X265(X265Preset::Slow);
        let hevc = (VideoCodec::Hevc, 18, Some(slow));
        assert_eq!((on.codec, on.quality, on.preset), hevc);

        let av1 = restart_at_codec(on, VideoCodec::Av1);
        assert_eq!(
            (av1.codec, av1.quality, av1.preset),
            (VideoCodec::Av1, 25, Some(Preset::SvtAv1(4)))
        );
        assert_eq!(restart_at_codec(av1, VideoCodec::Hevc), on);
        assert_eq!(starting_encode(VideoEncoder::Amf).quality, 17);
    }

    #[test]
    fn a_picked_encoder_starts_at_its_own_quality_and_preset_and_keeps_the_picture() {
        let cropped = VideoEncode {
            crop: letterbox(276),
            fel: Some(FelUse::Composed),
            ..starting_encode(VideoEncoder::Cpu)
        };
        let nvenc = restart_at_encoder(cropped, VideoEncoder::Nvenc);
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));
        assert_eq!(
            (nvenc.encoder, nvenc.quality, nvenc.preset),
            (VideoEncoder::Nvenc, 22, p7)
        );
        assert_eq!((nvenc.crop, nvenc.fel), (cropped.crop, cropped.fel));

        // a GPU encodes HEVC alone, so an AV1 encode goes back to HEVC
        let av1 = restart_at_codec(cropped, VideoCodec::Av1);
        let vulkan = restart_at_encoder(av1, VideoEncoder::Vulkan);
        assert_eq!(
            (vulkan.codec, vulkan.quality, vulkan.preset),
            (VideoCodec::Hevc, 16, None)
        );
        assert_eq!(vulkan.crop, cropped.crop);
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
        let av1 = restart_at_codec(starting_encode(VideoEncoder::Cpu), VideoCodec::Av1);
        assert_eq!(
            summary(&source(), Some(av1)),
            "HEVC 3840×2160 → AV1 3840×2160"
        );

        let cropped_and_scaled = VideoEncode {
            crop: letterbox(276),
            scale: Some(full_hd()),
            ..starting_encode(VideoEncoder::Cpu)
        };
        assert_eq!(
            summary(&source(), Some(cropped_and_scaled)),
            "HEVC 3840×2160 → HEVC 1920×804"
        );
    }

    #[test]
    fn a_typed_side_sets_the_crop_and_a_crop_of_nothing_is_none() {
        let top = with_crop_side(None, Side::Top, 276);
        let both = with_crop_side(top, Side::Bottom, 276);
        assert_eq!(both, letterbox(276));

        let bottom = with_crop_side(both, Side::Top, 0);
        assert_eq!(bottom.map(PictureCrop::offsets), Some([0, 0, 0, 276]));
        assert_eq!(with_crop_side(bottom, Side::Bottom, 0), None);
    }

    #[test]
    fn the_size_picker_offers_the_pictures_own_size_then_each_smaller_named_size() {
        let shown = |width, height| {
            let sizes = offered_sizes(width, height);
            sizes.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        assert_eq!(shown(3840, 1608), ["3840×1608", "1080p", "720p"]);
        assert_eq!(shown(1920, 1080), ["1920×1080", "720p"]);
        assert_eq!(shown(1280, 536), ["1280×536"]);
        // an upright picture is taller than both sizes
        assert_eq!(shown(1080, 1920), ["1080×1920", "1080p", "720p"]);
    }

    #[test]
    fn the_size_picker_shows_the_scale_that_is_set() {
        let own = SizeChoice::of(None, 3840, 1608);
        assert_eq!((own.to_string().as_str(), own.scale()), ("3840×1608", None));

        let scaled = SizeChoice::of(Some(full_hd()), 3840, 1608);
        assert_eq!(
            (scaled.to_string().as_str(), scaled.scale()),
            ("1080p", Some(full_hd()))
        );

        let unnamed = ScaleToFit {
            width: 2560,
            height: 1440,
        };
        assert_eq!(SizeChoice::ScaledDown(unnamed).to_string(), "custom");
    }

    #[test]
    fn the_size_fields_show_the_box_and_a_box_the_picture_fits_in_scales_nothing() {
        let mut encode = starting_encode(VideoEncoder::Cpu);
        let own = ScaleToFit {
            width: 3840,
            height: 2160,
        };
        assert_eq!(size_fields(&encode, &source()), own);

        let narrower = ScaleToFit { width: 2560, ..own };
        set_scale(&mut encode, narrower, &source());
        assert_eq!(size_fields(&encode, &source()), narrower);
        assert_eq!(encode.picture_size(3840, 2160), (2560, 1440));

        set_scale(&mut encode, own, &source());
        assert_eq!(encode.scale, None);
    }

    #[test]
    fn a_crop_takes_back_a_scale_the_cropped_picture_fits_in() {
        let mut encode = VideoEncode {
            scale: Some(full_hd()),
            ..starting_encode(VideoEncoder::Cpu)
        };
        set_crop(&mut encode, letterbox(276), &source());
        assert_eq!(
            (encode.crop, encode.scale),
            (letterbox(276), Some(full_hd()))
        );

        // 1920 by 1080 is left of the picture
        let quarter = PictureCrop {
            left: 960,
            right: 960,
            top: 540,
            bottom: 540,
        };
        set_crop(&mut encode, Some(quarter), &source());
        assert_eq!((encode.crop, encode.scale), (Some(quarter), None));
    }
}
