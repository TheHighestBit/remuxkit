use crate::probe::{ContainerInfo, Enhancement, VideoTrack};

use super::transform::{has_hdr10plus, is_hevc};
use super::{VideoEncode, validate};

/// What the encode of a track with an enhancement layer starts from
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FelUse {
    /// The picture the base layer and the enhancement layer compose. The
    /// encode bakes it into one layer
    Composed,
    /// The base layer. The enhancement layer is dropped
    BaseLayer,
}

/// Whether `video` holds both layers a bake composes. It does when its
/// first RPU is profile 7 and the access unit of that RPU holds NAL units
/// of the enhancement layer. The layers are read only out of an HEVC
/// track of a Matroska file. `container` is the file the track is in
pub(crate) fn has_bakeable_layers(video: &VideoTrack, container: &ContainerInfo) -> bool {
    let layered = video
        .rpu
        .is_some_and(|rpu| rpu.profile == 7 && rpu.el_units);

    // TODO: step 11 (the bake) asks an MP4 track's `Mp4Feature::Bake` answer
    layered && container.is_matroska() && is_hevc(video)
}

/// Whether the FEL of `video` makes the picture brighter than its base
/// layer. The first RPU's L6 says so when its mastering peak, its MaxCLL
/// or its MaxFALL is above the track's HDR10 metadata. A value that
/// either side leaves out says nothing
pub(crate) fn fel_expands_brightness(video: &VideoTrack) -> bool {
    let fel = video
        .rpu
        .filter(|rpu| rpu.enhancement == Some(Enhancement::Fel));
    let Some(composed) = fel.and_then(|rpu| rpu.level6) else {
        return false;
    };
    let base = video.partial_level6();
    let fel_and_base = [
        (
            composed.max_display_mastering_luminance,
            base.max_display_mastering_luminance,
        ),
        (
            composed.max_content_light_level,
            base.max_content_light_level,
        ),
        (
            composed.max_frame_average_light_level,
            base.max_frame_average_light_level,
        ),
    ];

    // 0 is the value for unknown
    fel_and_base
        .iter()
        .any(|&(fel_value, base_value)| base_value > 0 && fel_value > base_value)
}

/// What the encode of `video` starts from when the spec does not say.
/// `container` is the file the track is in. `None` for a track without
/// both layers. A FEL that expands brightness is baked. Otherwise the base
/// layer is encoded alone. The precision a FEL adds is lost in the encode.
/// A MEL adds nothing
pub(crate) fn default_fel_use(video: &VideoTrack, container: &ContainerInfo) -> Option<FelUse> {
    if !has_bakeable_layers(video, container) {
        return None;
    }

    Some(if fel_expands_brightness(video) {
        FelUse::Composed
    } else {
        FelUse::BaseLayer
    })
}

/// Whether `encode` of `video` bakes its layers into one. `container` is
/// the file the track is in. The encode's own choice holds, else the
/// track's default
pub(crate) fn bakes_fel(
    encode: VideoEncode,
    video: &VideoTrack,
    container: &ContainerInfo,
) -> bool {
    match encode.fel {
        Some(fel) => fel == FelUse::Composed,
        None => default_fel_use(video, container) == Some(FelUse::Composed),
    }
}

/// Whether a bake of `video` by `encode` should measure HDR10+ from the
/// composed picture. The frontends set `Hdr10Plus::Measured` from it when
/// no HDR10+ is chosen. It does when the encode bakes the FEL, the track
/// holds both layers a bake composes, and its frames carry HDR10+. That
/// HDR10+ describes the base layer alone. The FEL can make the picture
/// brighter than the base layer. A bake of a track without both layers is
/// refused, so it measures nothing. A picture that cannot be measured for
/// HDR10+ keeps the track's own. `container` is the file the track is in
pub fn bake_measures_hdr10plus(
    encode: VideoEncode,
    video: &VideoTrack,
    container: &ContainerInfo,
) -> bool {
    bakes_fel(encode, video, container)
        && has_bakeable_layers(video, container)
        && has_hdr10plus(video)
        && validate::measure_blocker(video).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{BitstreamInfo, Hdr10Info, Track};
    use crate::spec::{VideoCodec, VideoEncoder};
    use crate::testing::{brighter_fel, matroska_info, x265_encode};

    /// `testing::brighter_fel` in a Matroska file. `edit` changes the track
    fn fel_in_matroska(edit: impl FnOnce(&mut VideoTrack)) -> (VideoTrack, ContainerInfo) {
        let probe = matroska_info(vec![brighter_fel(0)]);
        let Some(Track::Video(mut video)) = probe.tracks.into_iter().next() else {
            unreachable!("track 0 is the video");
        };
        edit(&mut video);

        (*video, probe.container)
    }

    /// `container` as the information of an MP4 file
    fn as_mp4(container: ContainerInfo) -> ContainerInfo {
        ContainerInfo {
            format: Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned()),
            ..container
        }
    }

    /// HDR10 metadata with the given mastering peak and light levels
    fn static_hdr10(peak: f64, max_cll: u32, max_fall: u32) -> Option<Hdr10Info> {
        Some(Hdr10Info {
            max_cll: Some(max_cll),
            max_fall: Some(max_fall),
            min_luminance: Some(0.005),
            max_luminance: Some(peak),
            mastering_primaries: None,
        })
    }

    #[test]
    fn only_a_profile_7_hevc_track_in_a_matroska_file_with_both_layers_can_be_baked() {
        let (video, matroska) = fel_in_matroska(|_| {});
        assert!(has_bakeable_layers(&video, &matroska));

        let no_el = |video: &mut VideoTrack| video.rpu.as_mut().unwrap().el_units = false;
        let (rpu_alone, _) = fel_in_matroska(no_el);
        assert!(!has_bakeable_layers(&rpu_alone, &matroska));
        let (profile_8, _) = fel_in_matroska(|video| video.rpu.as_mut().unwrap().profile = 8);
        assert!(!has_bakeable_layers(&profile_8, &matroska));
        let av1 = |video: &mut VideoTrack| video.common.codec_id = Some("V_AV1".to_owned());
        assert!(!has_bakeable_layers(&fel_in_matroska(av1).0, &matroska));
        let (unread, _) = fel_in_matroska(|video| video.rpu = None);
        assert!(!has_bakeable_layers(&unread, &matroska));

        assert!(!has_bakeable_layers(&video, &as_mp4(matroska)));
    }

    #[test]
    fn a_fel_expands_brightness_when_its_l6_is_above_the_hdr10_metadata() {
        let expands = |edit: fn(&mut VideoTrack)| fel_expands_brightness(&fel_in_matroska(edit).0);

        // a 1000-nit base layer
        assert!(expands(|_| {}));
        // a 4000-nit master on both sides, and brighter content in the FEL
        assert!(expands(
            |video| video.hdr10 = static_hdr10(4000.0, 1000, 400)
        ));
        // the frames' SEI counts when the container has no record
        assert!(expands(|video| {
            video.bitstream = Some(BitstreamInfo {
                hdr10: video.hdr10.take(),
                ..BitstreamInfo::default()
            });
        }));
        // the frames' SEI gives the light levels that the container's
        // record leaves out
        assert!(expands(|video| {
            video.hdr10 = Some(Hdr10Info {
                max_cll: None,
                max_fall: None,
                ..static_hdr10(4000.0, 0, 0).unwrap()
            });
            video.bitstream = Some(BitstreamInfo {
                hdr10: static_hdr10(4000.0, 1000, 400),
                ..BitstreamInfo::default()
            });
        }));

        // a FEL that only adds precision: its L6 and the HDR10 metadata
        // give the same values
        assert!(!expands(
            |video| video.hdr10 = static_hdr10(4000.0, 5183, 1180)
        ));
        // nothing to compare with
        assert!(!expands(|video| video.hdr10 = None));
        assert!(!expands(|video| video.hdr10 = static_hdr10(0.0, 0, 0)));
        assert!(!expands(|video| video.rpu.as_mut().unwrap().level6 = None));
        // a MEL adds no brightness
        assert!(!expands(|video| {
            video.rpu.as_mut().unwrap().enhancement = Some(Enhancement::Mel);
        }));
    }

    #[test]
    fn only_a_fel_that_expands_brightness_is_baked_by_default() {
        let (fel, matroska) = fel_in_matroska(|_| {});
        let (precise, _) = fel_in_matroska(|video| video.hdr10 = static_hdr10(4000.0, 5183, 1180));
        let no_el = |video: &mut VideoTrack| video.rpu.as_mut().unwrap().el_units = false;
        let (rpu_alone, _) = fel_in_matroska(no_el);
        assert_eq!(default_fel_use(&fel, &matroska), Some(FelUse::Composed));
        let precise_default = default_fel_use(&precise, &matroska);
        assert_eq!(precise_default, Some(FelUse::BaseLayer));
        assert_eq!(default_fel_use(&rpu_alone, &matroska), None);

        let x265 = x265_encode();
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            ..x265
        };
        let choosing = |fel| VideoEncode {
            fel: Some(fel),
            ..x265
        };
        assert!(bakes_fel(x265, &fel, &matroska));
        assert!(!bakes_fel(x265, &precise, &matroska));
        // an AV1 encode follows the same rule, on the CPU and on a GPU
        assert!(bakes_fel(av1, &fel, &matroska));
        assert!(!bakes_fel(av1, &precise, &matroska));
        let qsv_av1 = VideoEncode {
            encoder: VideoEncoder::Qsv,
            ..av1
        };
        assert!(bakes_fel(qsv_av1, &fel, &matroska));

        // the encode's own choice holds, and validate refuses one that
        // cannot be baked
        assert!(bakes_fel(choosing(FelUse::Composed), &precise, &matroska));
        assert!(bakes_fel(choosing(FelUse::Composed), &rpu_alone, &matroska));
        assert!(!bakes_fel(choosing(FelUse::BaseLayer), &fel, &matroska));
    }

    #[test]
    fn a_bake_measures_the_hdr10plus_a_track_has_of_its_own() {
        // a picture that can be measured, with HDR10+ in its frames
        let measurable_with_hdr10plus = |video: &mut VideoTrack| {
            video.pix_fmt = Some("yuv420p10le".to_owned());
            video.color.matrix = Some("bt2020nc".to_owned());
            video.bitstream = Some(BitstreamInfo {
                hdr10plus: true,
                ..BitstreamInfo::default()
            });
        };
        let (fel, matroska) = fel_in_matroska(measurable_with_hdr10plus);
        let x265 = x265_encode();
        assert!(bake_measures_hdr10plus(x265, &fel, &matroska));
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            ..x265
        };
        assert!(bake_measures_hdr10plus(av1, &fel, &matroska));

        let base_layer = VideoEncode {
            fel: Some(FelUse::BaseLayer),
            ..x265
        };
        assert!(!bake_measures_hdr10plus(base_layer, &fel, &matroska));
        let (no_hdr10plus, _) = fel_in_matroska(|video| {
            measurable_with_hdr10plus(video);
            video.bitstream = None;
        });
        assert!(!bake_measures_hdr10plus(x265, &no_hdr10plus, &matroska));
        // a picture that cannot be measured keeps its own HDR10+
        let (eight_bit, _) = fel_in_matroska(|video| {
            measurable_with_hdr10plus(video);
            video.pix_fmt = Some("yuv420p".to_owned());
        });
        assert!(!bake_measures_hdr10plus(x265, &eight_bit, &matroska));

        // the encode's own bake of a track without both layers is refused,
        // and measures nothing
        let composed = VideoEncode {
            fel: Some(FelUse::Composed),
            ..x265
        };
        assert!(bake_measures_hdr10plus(composed, &fel, &matroska));
        let (rpu_alone, _) = fel_in_matroska(|video| {
            measurable_with_hdr10plus(video);
            video.rpu.as_mut().unwrap().el_units = false;
        });
        assert!(!bake_measures_hdr10plus(composed, &rpu_alone, &matroska));
        assert!(!bake_measures_hdr10plus(composed, &fel, &as_mp4(matroska)));
    }

    #[test]
    fn a_fel_use_reads_by_its_name() {
        let read = |json| serde_json::from_str::<FelUse>(json).unwrap();
        assert_eq!(read(r#""composed""#), FelUse::Composed);
        assert_eq!(read(r#""base_layer""#), FelUse::BaseLayer);
    }
}
