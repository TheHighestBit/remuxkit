use crate::backends::ffmpeg::{goes_through_hevc_metadata, h265_siting, whole_mastering_display};
use crate::probe::{Hdr10Info, VideoTrack};
use crate::spec::{VideoCodec, VideoEncode, VideoEncoder};
use crate::static_hdr10::StaticHdr10;

/// H.273's code 2. It marks colour primaries, a transfer or matrix
/// coefficients as unspecified
pub(crate) const UNSPECIFIED_COLOUR: u8 = 2;

/// The colour fields the pass writes into a GPU encode's SPS. Only a
/// stream that `hevc_metadata` cannot read needs them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SpsColour {
    /// The source's chroma siting, as H.265's `chroma_sample_loc_type`.
    /// `None` leaves the encoder's
    pub(crate) siting: Option<u8>,
    pub(crate) unspecified: UnspecifiedColour,
}

/// The colour values a GPU encode's stream declares as unspecified. Each
/// is a value the source declares nowhere. Left alone, AMF wrote PQ and
/// BT.2020 into the stream of a 10-bit picture with undeclared colour
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UnspecifiedColour {
    pub(crate) primaries: bool,
    pub(crate) transfer: bool,
    pub(crate) matrix: bool,
}

impl UnspecifiedColour {
    /// The colour values that neither the stream nor the container of
    /// `source` declares
    pub(crate) fn of(source: &VideoTrack) -> UnspecifiedColour {
        UnspecifiedColour {
            primaries: source.declared_colour(|colour| &colour.primaries).is_none(),
            transfer: source.declared_colour(|colour| &colour.transfer).is_none(),
            matrix: source.declared_colour(|colour| &colour.matrix).is_none(),
        }
    }

    /// Whether the primaries, the transfer and the matrix are unspecified,
    /// in the order a VUI holds them
    pub(crate) fn in_vui_order(self) -> [bool; 3] {
        [self.primaries, self.transfer, self.matrix]
    }

    /// Whether any value is declared as unspecified
    pub(crate) fn any(self) -> bool {
        self.in_vui_order().contains(&true)
    }
}

/// What the pass writes into the stream of a GPU encode. The encoder left
/// it out, or wrote it wrong
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GpuStreamPatch {
    /// The static HDR10 values the stream declares
    pub(crate) static_hdr10: Option<StaticHdr10>,
    pub(crate) sps_colour: Option<SpsColour>,
}

/// What the pass writes into the stream that `encode` makes of `video`.
/// `written_values` are static HDR10 values that the frames the encoder
/// reads do not carry: a bake's, or those an encode takes from L6. Only a
/// GPU encode takes anything. x265 and SVT-AV1 write it all themselves. A
/// GPU's HEVC takes `written_values`, else the source's own values. So does
/// NVENC's AV1. Handed the frames' own values, it wrote none into its stream
/// on an RTX 5060 (driver 617.14). Any other GPU's AV1 takes `written_values`
/// alone. Its encoder writes the frames' own values from their side data.
/// `av1_metadata` writes the siting and colour of a GPU's AV1. The display
/// written into AV1 is one that ffmpeg would hand an encoder whole, as verify
/// expects. `None` when the encode needs nothing written
pub(crate) fn gpu_stream_patch(
    video: &VideoTrack,
    encode: &VideoEncode,
    written_values: Option<Hdr10Info>,
) -> Option<GpuStreamPatch> {
    if !encode.encoder.on_gpu() {
        return None;
    }

    let static_hdr10 = match encode.codec {
        VideoCodec::Hevc => {
            (written_values.or_else(|| video.static_values())).map(StaticHdr10::from)
        }
        VideoCodec::Av1 => {
            let own_values =
                || (video.static_values()).filter(|_| encode.encoder == VideoEncoder::Nvenc);

            written_values
                .or_else(own_values)
                .map(|values| StaticHdr10 {
                    mastering_display: whole_mastering_display(values),
                    ..StaticHdr10::from(values)
                })
        }
    };
    let static_hdr10 = static_hdr10.filter(|values| *values != StaticHdr10::default());
    // hevc_metadata writes the SPS colour of every GPU encode of HEVC but
    // AMF's
    let sps_colour = (encode.codec == VideoCodec::Hevc && !goes_through_hevc_metadata(encode))
        .then(|| SpsColour {
            siting: h265_siting(video),
            unspecified: UnspecifiedColour::of(video),
        })
        .filter(|colour| colour.siting.is_some() || colour.unspecified.any());

    (static_hdr10.is_some() || sps_colour.is_some()).then_some(GpuStreamPatch {
        static_hdr10,
        sps_colour,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::probe::{ColorInfo, Track};
    use crate::static_hdr10::tests::{P3_1000_HDR10, P3_1000_PROBED};
    use crate::testing::{
        amf_encode, hdr10, nvenc_encode, qsv_av1_encode, svt_av1_encode, x265_encode,
    };

    /// A patch of `P3_1000_HDR10` alone, with no SPS colour. A GPU's HEVC
    /// through `hevc_metadata` gets one, and a GPU's AV1 too
    pub(crate) const P3_1000_PATCH: GpuStreamPatch = GpuStreamPatch {
        static_hdr10: Some(P3_1000_HDR10),
        sps_colour: None,
    };

    /// The topleft siting, with the encoder's colour kept
    pub(crate) const TOPLEFT: SpsColour = SpsColour {
        siting: Some(2),
        unspecified: UnspecifiedColour {
            primaries: false,
            transfer: false,
            matrix: false,
        },
    };

    /// A patch of `TOPLEFT` alone, as an AMF encode of a source without
    /// static values gets it
    pub(crate) const TOPLEFT_PATCH: GpuStreamPatch = GpuStreamPatch {
        static_hdr10: None,
        sps_colour: Some(TOPLEFT),
    };

    /// The center siting, with every colour value written as unspecified
    pub(crate) const CENTER_UNSPECIFIED: SpsColour = SpsColour {
        siting: Some(1),
        unspecified: UnspecifiedColour {
            primaries: true,
            transfer: true,
            matrix: true,
        },
    };

    /// The patch of an encode of `video` by `encode`, whose frames carry
    /// the source's own static values
    fn patch_of(video: &VideoTrack, encode: &VideoEncode) -> Option<GpuStreamPatch> {
        gpu_stream_patch(video, encode, None)
    }

    /// A PQ picture in BT.2020 with topleft chroma, with `hdr10_values` as
    /// its static values
    fn sited_picture(hdr10_values: Option<Hdr10Info>) -> VideoTrack {
        let Track::Video(mut video) = hdr10(0) else {
            unreachable!("a video track");
        };
        video.hdr10 = hdr10_values;
        video.chroma_location = Some("topleft".to_owned());
        video.color.primaries = Some("bt2020".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());

        *video
    }

    #[test]
    fn a_gpu_encode_of_hevc_takes_the_sources_static_values() {
        let video = sited_picture(Some(P3_1000_PROBED));
        let nvenc = nvenc_encode();
        let patch = patch_of(&video, &nvenc).unwrap();
        assert_eq!(patch.static_hdr10, Some(P3_1000_HDR10));
        // hevc_metadata writes NVENC's siting
        assert_eq!(patch.sps_colour, None);

        // x265 writes its own
        assert_eq!(patch_of(&video, &x265_encode()), None);

        // a source without static values has none to write
        assert_eq!(patch_of(&sited_picture(None), &nvenc), None);
        let empty = Some(Hdr10Info::default());
        assert_eq!(patch_of(&sited_picture(empty), &nvenc), None);

        // a bake's values, or L6's, take the place of the source's
        let written = Hdr10Info {
            max_cll: Some(800),
            ..P3_1000_PROBED
        };
        let patch = gpu_stream_patch(&video, &nvenc, Some(written)).unwrap();
        assert_eq!(patch.static_hdr10, Some(StaticHdr10::from(written)));
    }

    #[test]
    fn an_nvenc_encode_of_av1_takes_the_sources_static_values() {
        let nvenc_av1 = VideoEncode {
            codec: VideoCodec::Av1,
            ..nvenc_encode()
        };
        let video = sited_picture(Some(P3_1000_PROBED));
        assert_eq!(patch_of(&video, &nvenc_av1), Some(P3_1000_PATCH));

        // a display ffmpeg would not hand an encoder whole is left out
        let floorless = Hdr10Info {
            min_luminance: None,
            ..P3_1000_PROBED
        };
        let patch = patch_of(&sited_picture(Some(floorless)), &nvenc_av1).unwrap();
        let light_alone = StaticHdr10 {
            mastering_display: None,
            ..P3_1000_HDR10
        };
        assert_eq!(patch.static_hdr10, Some(light_alone));

        // a source without static values has none to write
        assert_eq!(patch_of(&sited_picture(None), &nvenc_av1), None);

        // a bake's values, or L6's, take the place of the source's
        let written = Hdr10Info {
            max_cll: Some(800),
            ..P3_1000_PROBED
        };
        let patch = gpu_stream_patch(&video, &nvenc_av1, Some(written)).unwrap();
        assert_eq!(patch.static_hdr10, Some(StaticHdr10::from(written)));
    }

    #[test]
    fn a_gpu_encode_of_av1_takes_the_values_its_frames_do_not_carry() {
        let video = sited_picture(Some(P3_1000_PROBED));
        let qsv_av1 = qsv_av1_encode();
        // the encoder writes the frames' own values
        assert_eq!(patch_of(&video, &qsv_av1), None);

        // a bake's values, or L6's, go into the stream. av1_metadata writes
        // the siting
        let patch = gpu_stream_patch(&video, &qsv_av1, Some(P3_1000_PROBED));
        assert_eq!(patch, Some(P3_1000_PATCH));

        // a display ffmpeg would not hand an encoder whole is left out
        let floorless = Hdr10Info {
            min_luminance: None,
            ..P3_1000_PROBED
        };
        let patch = gpu_stream_patch(&video, &qsv_av1, Some(floorless)).unwrap();
        let light_alone = StaticHdr10 {
            mastering_display: None,
            ..P3_1000_HDR10
        };
        assert_eq!(patch.static_hdr10, Some(light_alone));
        let unlit = Hdr10Info {
            max_cll: None,
            max_fall: None,
            ..floorless
        };
        assert_eq!(gpu_stream_patch(&video, &qsv_av1, Some(unlit)), None);

        // SVT-AV1 writes the values itself
        let svt_av1 = svt_av1_encode();
        assert_eq!(
            gpu_stream_patch(&video, &svt_av1, Some(P3_1000_PROBED)),
            None
        );
    }

    #[test]
    fn an_amf_encode_takes_the_sources_siting_and_its_undeclared_colour_as_unspecified() {
        let amf = amf_encode();
        assert_eq!(patch_of(&sited_picture(None), &amf), Some(TOPLEFT_PATCH));

        let undeclared = VideoTrack {
            color: ColorInfo::default(),
            chroma_location: None,
            ..sited_picture(None)
        };
        let unspecified = SpsColour {
            siting: None,
            ..CENTER_UNSPECIFIED
        };
        let patch = patch_of(&undeclared, &amf).unwrap();
        assert_eq!(patch.sps_colour, Some(unspecified));

        // a declared transfer stays the encoder's
        let transfer_alone = VideoTrack {
            color: ColorInfo {
                transfer: Some("smpte2084".to_owned()),
                ..ColorInfo::default()
            },
            ..undeclared
        };
        let patch = patch_of(&transfer_alone, &amf).unwrap();
        let unspecified = UnspecifiedColour {
            transfer: false,
            ..unspecified.unspecified
        };
        assert_eq!(patch.sps_colour.unwrap().unspecified, unspecified);
    }
}
