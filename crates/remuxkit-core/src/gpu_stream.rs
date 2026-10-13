use crate::backends::ffmpeg::{declares_matrix, goes_through_hevc_metadata, h265_siting};
use crate::probe::{Hdr10Info, VideoTrack};
use crate::spec::{VideoCodec, VideoEncode};
use crate::static_hdr10::StaticHdr10;

/// H.273's matrix coefficients 2, unspecified
pub(crate) const UNSPECIFIED_MATRIX: u8 = 2;

/// The colour fields the pass writes into a GPU encode's SPS. Only a
/// stream that `hevc_metadata` cannot read needs them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SpsColour {
    /// The source's chroma siting, as H.265's `chroma_sample_loc_type`.
    /// `None` leaves the encoder's
    pub(crate) siting: Option<u8>,
    /// Whether the pass writes the matrix as unspecified. It does when the
    /// source declares no matrix
    pub(crate) unspecified_matrix: bool,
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
/// `static_values` are the static HDR10 values the stream declares. Only a
/// GPU encode of HEVC takes anything. x265 and SVT-AV1 write it all
/// themselves. `None` when the encode needs nothing written
pub(crate) fn gpu_stream_patch(
    video: &VideoTrack,
    encode: VideoEncode,
    static_values: Option<Hdr10Info>,
) -> Option<GpuStreamPatch> {
    if !encode.encoder.on_gpu() || encode.codec != VideoCodec::Hevc {
        return None;
    }

    let static_hdr10 =
        (static_values.map(StaticHdr10::from)).filter(|values| *values != StaticHdr10::default());
    // hevc_metadata writes the SPS colour of every GPU encode but AMF's
    let sps_colour = (!goes_through_hevc_metadata(encode.encoder))
        .then(|| SpsColour {
            siting: h265_siting(video),
            unspecified_matrix: !declares_matrix(video),
        })
        .filter(|colour| colour.siting.is_some() || colour.unspecified_matrix);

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
    use crate::testing::{amf_encode, hdr10, nvenc_encode, x265_encode};

    /// A patch of `P3_1000_HDR10` alone, as a GPU encode through
    /// `hevc_metadata` gets it
    pub(crate) const P3_1000_PATCH: GpuStreamPatch = GpuStreamPatch {
        static_hdr10: Some(P3_1000_HDR10),
        sps_colour: None,
    };

    /// The topleft siting, with the encoder's matrix kept
    pub(crate) const TOPLEFT: SpsColour = SpsColour {
        siting: Some(2),
        unspecified_matrix: false,
    };

    /// A patch of `TOPLEFT` alone, as an AMF encode of a source without
    /// static values gets it
    pub(crate) const TOPLEFT_PATCH: GpuStreamPatch = GpuStreamPatch {
        static_hdr10: None,
        sps_colour: Some(TOPLEFT),
    };

    /// The center siting, with the matrix written as unspecified
    pub(crate) const CENTER_UNSPECIFIED: SpsColour = SpsColour {
        siting: Some(1),
        unspecified_matrix: true,
    };

    /// The patch of an encode of `video` by `encode`, with the source's
    /// static values
    fn patch_of(video: &VideoTrack, encode: VideoEncode) -> Option<GpuStreamPatch> {
        gpu_stream_patch(video, encode, video.static_values())
    }

    /// A PQ picture with topleft chroma and a declared matrix, with
    /// `hdr10_values` as its static values
    fn sited_picture(hdr10_values: Option<Hdr10Info>) -> VideoTrack {
        let Track::Video(mut video) = hdr10(0) else {
            unreachable!("a video track");
        };
        video.hdr10 = hdr10_values;
        video.chroma_location = Some("topleft".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());

        *video
    }

    #[test]
    fn a_gpu_encode_of_hevc_takes_the_sources_static_values() {
        let video = sited_picture(Some(P3_1000_PROBED));
        let nvenc = nvenc_encode();
        let patch = patch_of(&video, nvenc).unwrap();
        assert_eq!(patch.static_hdr10, Some(P3_1000_HDR10));
        // hevc_metadata writes NVENC's siting
        assert_eq!(patch.sps_colour, None);

        // x265 writes its own
        assert_eq!(patch_of(&video, x265_encode()), None);
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            ..nvenc
        };
        assert_eq!(patch_of(&video, av1), None);

        // a source without static values has none to write
        assert_eq!(patch_of(&sited_picture(None), nvenc), None);
        let empty = Some(Hdr10Info::default());
        assert_eq!(patch_of(&sited_picture(empty), nvenc), None);
    }

    #[test]
    fn an_amf_encode_takes_the_sources_siting_and_an_unspecified_matrix() {
        let amf = amf_encode();
        assert_eq!(patch_of(&sited_picture(None), amf), Some(TOPLEFT_PATCH));

        let undeclared = VideoTrack {
            color: ColorInfo::default(),
            chroma_location: None,
            ..sited_picture(None)
        };
        let unspecified = SpsColour {
            siting: None,
            unspecified_matrix: true,
        };
        let patch = patch_of(&undeclared, amf).unwrap();
        assert_eq!(patch.sps_colour, Some(unspecified));
    }
}
