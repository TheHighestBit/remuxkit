use crate::probe::{Hdr10Info, MasteringPrimaries, VideoTrack};
use crate::spec::{VideoCodec, VideoEncode};

/// How many steps make a chromaticity coordinate of 1. A step is 0.00002.
/// x265's options and an SEI message count in these steps
pub(crate) const CHROMATICITY_STEPS_PER_UNIT: f64 = 50_000.0;

/// How many steps make a mastering display's luminance of 1 cd/m². A step
/// is 0.0001 cd/m². x265's options and an SEI message count in these steps
pub(crate) const LUMINANCE_STEPS_PER_NIT: f64 = 10_000.0;

/// A mastering display, as SMPTE ST 2086 describes it. Each luminance is
/// in cd/m²
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MasteringDisplay {
    pub(crate) primaries: MasteringPrimaries,
    pub(crate) max_luminance: f64,
    pub(crate) min_luminance: f64,
}

/// A stream's light levels, in cd/m²
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ContentLightLevel {
    pub(crate) max_cll: u32,
    pub(crate) max_fall: u32,
}

/// HDR10's static metadata that an encode writes into its stream
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct StaticHdr10 {
    pub(crate) mastering_display: Option<MasteringDisplay>,
    pub(crate) light_level: Option<ContentLightLevel>,
}

/// The values of `hdr10` that an encode writes. A mastering display needs
/// its primaries and its peak. A missing floor is 0. A missing MaxCLL or
/// MaxFALL is 0, the value for unknown
impl From<Hdr10Info> for StaticHdr10 {
    fn from(hdr10: Hdr10Info) -> StaticHdr10 {
        let display = hdr10.mastering_primaries.zip(hdr10.max_luminance);
        let mastering_display = display.map(|(primaries, max_luminance)| MasteringDisplay {
            primaries,
            max_luminance,
            min_luminance: hdr10.min_luminance.unwrap_or(0.0),
        });
        let lit = hdr10.max_cll.is_some() || hdr10.max_fall.is_some();
        let light_level = lit.then(|| ContentLightLevel {
            max_cll: hdr10.max_cll.unwrap_or(0),
            max_fall: hdr10.max_fall.unwrap_or(0),
        });

        StaticHdr10 {
            mastering_display,
            light_level,
        }
    }
}

/// The static HDR10 values the pass writes into the stream that `encode`
/// makes of `video`. They are the source's. Only a GPU encode of HEVC takes them.
/// x265 and SVT-AV1 write their own. `None` when the source has no value
/// to write
pub(crate) fn gpu_encode_static_hdr10(
    video: &VideoTrack,
    encode: VideoEncode,
) -> Option<StaticHdr10> {
    if !encode.encoder.on_gpu() || encode.codec != VideoCodec::Hevc {
        return None;
    }

    let written = StaticHdr10::from(video.static_values()?);

    (written != StaticHdr10::default()).then_some(written)
}

/// `value` in steps of `1 / steps_per_unit`, rounded to the nearest
pub(crate) fn in_steps(value: f64, steps_per_unit: f64) -> u64 {
    (value * steps_per_unit).round() as u64
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::probe::Track;
    use crate::testing::{hdr10, nvenc_encode, x265_encode};

    /// P3's primaries and D65's white
    pub(crate) const P3_D65: MasteringPrimaries = MasteringPrimaries {
        red: (0.68, 0.32),
        green: (0.265, 0.69),
        blue: (0.15, 0.06),
        white_point: (0.3127, 0.329),
    };

    /// A display with P3's primaries and D65's white, of 1000 cd/m²
    pub(crate) const P3_1000: MasteringDisplay = MasteringDisplay {
        primaries: P3_D65,
        max_luminance: 1000.0,
        min_luminance: 0.005,
    };

    /// `P3_1000_HDR10` as a probe reads it
    pub(crate) const P3_1000_PROBED: Hdr10Info = Hdr10Info {
        max_cll: Some(1000),
        max_fall: Some(400),
        min_luminance: Some(0.005),
        max_luminance: Some(1000.0),
        mastering_primaries: Some(P3_D65),
    };

    /// HDR10's static values of `P3_1000`, with a MaxCLL of 1000 cd/m² and a
    /// MaxFALL of 400 cd/m²
    pub(crate) const P3_1000_HDR10: StaticHdr10 = StaticHdr10 {
        mastering_display: Some(P3_1000),
        light_level: Some(ContentLightLevel {
            max_cll: 1000,
            max_fall: 400,
        }),
    };

    #[test]
    fn a_gpu_encode_of_hevc_takes_the_sources_static_values() {
        let Track::Video(mut video) = hdr10(0) else {
            unreachable!("a video track");
        };
        video.hdr10 = Some(P3_1000_PROBED);
        let nvenc = nvenc_encode();
        assert_eq!(gpu_encode_static_hdr10(&video, nvenc), Some(P3_1000_HDR10));

        // x265 writes its own
        assert_eq!(gpu_encode_static_hdr10(&video, x265_encode()), None);
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            ..nvenc
        };
        assert_eq!(gpu_encode_static_hdr10(&video, av1), None);

        // a source without static values has none to write
        video.hdr10 = Some(Hdr10Info::default());
        assert_eq!(gpu_encode_static_hdr10(&video, nvenc), None);
        video.hdr10 = None;
        assert_eq!(gpu_encode_static_hdr10(&video, nvenc), None);
    }

    #[test]
    fn a_mastering_display_needs_its_primaries_and_its_peak() {
        let hdr10 = Hdr10Info {
            max_cll: Some(1000),
            max_fall: None,
            min_luminance: None,
            max_luminance: Some(1000.0),
            mastering_primaries: Some(P3_D65),
        };
        let written = StaticHdr10::from(hdr10);
        let display = MasteringDisplay {
            min_luminance: 0.0,
            ..P3_1000
        };
        assert_eq!(written.mastering_display, Some(display));
        let light = ContentLightLevel {
            max_cll: 1000,
            max_fall: 0,
        };
        assert_eq!(written.light_level, Some(light), "0 is unknown");

        let no_primaries = Hdr10Info {
            mastering_primaries: None,
            ..hdr10
        };
        assert_eq!(StaticHdr10::from(no_primaries).mastering_display, None);
        assert_eq!(
            StaticHdr10::from(Hdr10Info::default()),
            StaticHdr10::default()
        );
    }
}
