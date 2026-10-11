use std::ops::RangeInclusive;

use super::FelUse;

/// The track encoded anew by ffmpeg
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VideoEncode {
    pub codec: VideoCodec,
    /// The constant rate factor. A lower one keeps more of the picture
    pub crf: u8,
    pub preset: Preset,
    /// The rows and columns cut off the source picture
    #[serde(default)]
    pub crop: Option<PictureCrop>,
    /// The size the cropped picture is scaled down to fit in
    #[serde(default)]
    pub scale: Option<ScaleToFit>,
    /// What a track with an enhancement layer is encoded from. `None`
    /// takes the track's default
    #[serde(default)]
    pub fel: Option<FelUse>,
}

impl VideoEncode {
    /// The width and height an encode of a `width` by `height` picture
    /// has. The crop is taken off first, and the scale fits what is left
    pub fn picture_size(&self, width: u32, height: u32) -> (u32, u32) {
        let (width, height) = match self.crop {
            Some(crop) => crop.cropped_size(width, height),
            None => (width, height),
        };

        match self.scale {
            Some(scale) => scale.scaled_size(width, height),
            None => (width, height),
        }
    }
}

/// What a video track can be encoded to
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    Hevc,
    Av1,
}

/// SVT-AV1's fastest preset. Its slowest is 0
const SVT_AV1_FASTEST_PRESET: u8 = 13;

/// The preset SVT-AV1 encodes with when it is given none
const SVT_AV1_DEFAULT_PRESET: u8 = 8;

/// The pixel formats x265 encodes without converting: 4:2:0, 4:2:2 and
/// 4:4:4, each at 8, 10 and 12 bits. x265 also lists RGB, grey and alpha
/// formats. They are left out on purpose
const X265_PIXEL_FORMATS: [&str; 9] = [
    "yuv420p",
    "yuv422p",
    "yuv444p",
    "yuv420p10le",
    "yuv422p10le",
    "yuv444p10le",
    "yuv420p12le",
    "yuv422p12le",
    "yuv444p12le",
];

/// The pixel formats SVT-AV1 encodes without converting: 4:2:0 at 8 and
/// 10 bits
const SVT_AV1_PIXEL_FORMATS: [&str; 2] = ["yuv420p", "yuv420p10le"];

impl VideoCodec {
    /// In the order the pane lists them
    pub const ALL: [VideoCodec; 2] = [VideoCodec::Hevc, VideoCodec::Av1];

    /// ffmpeg's encoder for the codec
    pub fn encoder(self) -> &'static str {
        match self {
            VideoCodec::Hevc => "libx265",
            VideoCodec::Av1 => "libsvtav1",
        }
    }

    /// The Matroska codec id of a track of the codec
    pub fn codec_id(self) -> &'static str {
        match self {
            VideoCodec::Hevc => "V_MPEGH/ISO/HEVC",
            VideoCodec::Av1 => "V_AV1",
        }
    }

    /// The name ffprobe reports a track of the codec by
    pub fn probe_name(self) -> &'static str {
        match self {
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
        }
    }

    /// The CRFs the encoder takes
    pub fn crfs(self) -> RangeInclusive<u8> {
        match self {
            VideoCodec::Hevc => 0..=51,
            // ffmpeg reads a CRF of 0 as no CRF. SVT-AV1 then encodes at
            // its default CRF
            VideoCodec::Av1 => 1..=63,
        }
    }

    /// The encoder's presets, the fastest first
    pub fn presets(self) -> Vec<Preset> {
        match self {
            VideoCodec::Hevc => X265Preset::ALL.map(Preset::X265).to_vec(),
            VideoCodec::Av1 => {
                let numbers = (0..=SVT_AV1_FASTEST_PRESET).rev();
                numbers.map(Preset::SvtAv1).collect()
            }
        }
    }

    /// The preset the encoder encodes with when it is given none
    pub fn default_preset(self) -> Preset {
        match self {
            VideoCodec::Hevc => Preset::X265(X265Preset::Medium),
            VideoCodec::Av1 => Preset::SvtAv1(SVT_AV1_DEFAULT_PRESET),
        }
    }

    /// Whether the encoder encodes a picture of `pix_fmt` without
    /// converting it. The answer is also no for an RGB, grey or alpha
    /// picture, which x265 would keep
    pub fn takes(self, pix_fmt: &str) -> bool {
        // a full-range 8-bit picture has a name of its own. Both encoders
        // keep the picture and its range
        let pix_fmt = match pix_fmt {
            "yuvj420p" => "yuv420p",
            "yuvj422p" => "yuv422p",
            "yuvj444p" => "yuv444p",
            other => other,
        };

        match self {
            VideoCodec::Hevc => X265_PIXEL_FORMATS.contains(&pix_fmt),
            VideoCodec::Av1 => SVT_AV1_PIXEL_FORMATS.contains(&pix_fmt),
        }
    }

    /// Whether the encoder takes a picture of `width` by `height` pixels
    /// in `pix_fmt`. x265 takes no side under 16 pixels. It takes no odd
    /// side that the picture's chroma halves. SVT-AV1 takes every size
    pub fn takes_size(self, width: u32, height: u32, pix_fmt: &str) -> bool {
        let (halved_width, halved_height) = chroma_halved(pix_fmt);
        let odd = |side: u32, halved: bool| halved && side % 2 == 1;

        match self {
            VideoCodec::Hevc => {
                width.min(height) >= 16 && !odd(width, halved_width) && !odd(height, halved_height)
            }
            VideoCodec::Av1 => true,
        }
    }

    /// Whether the pass can write RPUs and HDR10+ metadata into the
    /// codec's frames
    pub fn carries_dynamic_metadata(self) -> bool {
        self == VideoCodec::Hevc
    }
}

/// Whether a `pix_fmt` picture stores its chroma at half the width, and
/// at half the height
pub(crate) fn chroma_halved(pix_fmt: &str) -> (bool, bool) {
    let (half_both, half_width) = (pix_fmt.contains("420"), pix_fmt.contains("422"));

    (half_both || half_width, half_both)
}

impl std::fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Av1 => "AV1",
        })
    }
}

/// How long the encoder spends on a frame. Each encoder has its own
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Preset {
    /// `ultrafast` to `placebo`
    X265(X265Preset),
    /// 0, the slowest, to 13
    SvtAv1(u8),
}

/// The value of ffmpeg's `-preset`: `slow`, `6`
impl std::fmt::Display for Preset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Preset::X265(preset) => f.write_str(preset.name()),
            Preset::SvtAv1(number) => write!(f, "{number}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum X265Preset {
    UltraFast,
    SuperFast,
    VeryFast,
    Faster,
    Fast,
    Medium,
    Slow,
    Slower,
    VerySlow,
    Placebo,
}

impl X265Preset {
    /// The fastest first
    pub const ALL: [X265Preset; 10] = [
        X265Preset::UltraFast,
        X265Preset::SuperFast,
        X265Preset::VeryFast,
        X265Preset::Faster,
        X265Preset::Fast,
        X265Preset::Medium,
        X265Preset::Slow,
        X265Preset::Slower,
        X265Preset::VerySlow,
        X265Preset::Placebo,
    ];

    /// x265's name for the preset
    pub fn name(self) -> &'static str {
        match self {
            X265Preset::UltraFast => "ultrafast",
            X265Preset::SuperFast => "superfast",
            X265Preset::VeryFast => "veryfast",
            X265Preset::Faster => "faster",
            X265Preset::Fast => "fast",
            X265Preset::Medium => "medium",
            X265Preset::Slow => "slow",
            X265Preset::Slower => "slower",
            X265Preset::VerySlow => "veryslow",
            X265Preset::Placebo => "placebo",
        }
    }
}

/// Pixels cut off each side of the picture as its container shows it. A
/// container's own crop is taken off first
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PictureCrop {
    pub left: u16,
    pub right: u16,
    pub top: u16,
    pub bottom: u16,
}

impl PictureCrop {
    /// Left, right, top, bottom
    pub fn offsets(self) -> [u16; 4] {
        [self.left, self.right, self.top, self.bottom]
    }

    /// The width and height the crop leaves of a `width` by `height`
    /// picture. A side the offsets use up is 0
    pub fn cropped_size(self, width: u32, height: u32) -> (u32, u32) {
        let columns = u32::from(self.left) + u32::from(self.right);
        let rows = u32::from(self.top) + u32::from(self.bottom);

        (width.saturating_sub(columns), height.saturating_sub(rows))
    }
}

/// The cropped picture is scaled down until its pixels fit in `width`
/// by `height`. Its shape stays
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScaleToFit {
    pub width: u32,
    pub height: u32,
}

impl ScaleToFit {
    /// The sizes that have a name, the larger first
    pub const NAMED: [(&'static str, ScaleToFit); 2] = [
        (
            "1080p",
            ScaleToFit {
                width: 1920,
                height: 1080,
            },
        ),
        (
            "720p",
            ScaleToFit {
                width: 1280,
                height: 720,
            },
        ),
    ];

    /// Whether a `width` by `height` picture fits without scaling
    pub fn fits(self, width: u32, height: u32) -> bool {
        width <= self.width && height <= self.height
    }

    /// The width and height a `width` by `height` picture is scaled down
    /// to, both even. A picture that fits keeps its size
    pub fn scaled_size(self, width: u32, height: u32) -> (u32, u32) {
        if width == 0 || height == 0 || self.fits(width, height) {
            return (width, height);
        }

        // `side`, at most the even number at or below `limit`. A side is
        // never under 2 pixels
        let clamp_to_even_limit = |side: u32, limit: u32| side.min(limit & !1).max(2);
        // `side` scaled by `to / from`, as the nearest even number
        let scaled = |side: u32, to: u32, from: u32| {
            let (side, to, from) = (u64::from(side), u64::from(to), u64::from(from));
            let nearest = 2 * ((side * to + from) / (2 * from));
            u32::try_from(nearest).unwrap_or(u32::MAX)
        };
        // the side that reaches its limit first is scaled to that limit.
        // The other side is scaled by the same ratio
        let width_fills =
            u64::from(self.width) * u64::from(height) <= u64::from(self.height) * u64::from(width);
        if width_fills {
            let scaled_width = clamp_to_even_limit(self.width, self.width);
            let scaled_height = scaled(height, scaled_width, width);
            (
                scaled_width,
                clamp_to_even_limit(scaled_height, self.height),
            )
        } else {
            let scaled_height = clamp_to_even_limit(self.height, self.height);
            let scaled_width = scaled(width, scaled_height, height);
            (clamp_to_even_limit(scaled_width, self.width), scaled_height)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(crop: Option<PictureCrop>, scale: Option<ScaleToFit>) -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Hevc,
            crf: 18,
            preset: Preset::X265(X265Preset::Slow),
            crop,
            scale,
            fel: None,
        }
    }

    #[test]
    fn a_codec_reads_by_its_name_and_a_preset_in_its_encoders_form() {
        let read = |json| serde_json::from_str::<VideoEncode>(json).unwrap();
        let hevc = read(r#"{"codec": "hevc", "crf": 18, "preset": "slow"}"#);
        assert_eq!(hevc, encode(None, None));

        let av1 = read(
            r#"{"codec": "av1", "crf": 28, "preset": 6,
                "crop": {"left": 0, "right": 2, "top": 276, "bottom": 278},
                "scale": {"width": 1920, "height": 1080}}"#,
        );
        let expected = VideoEncode {
            codec: VideoCodec::Av1,
            crf: 28,
            preset: Preset::SvtAv1(6),
            crop: Some(PictureCrop {
                left: 0,
                right: 2,
                top: 276,
                bottom: 278,
            }),
            scale: Some(ScaleToFit {
                width: 1920,
                height: 1080,
            }),
            fel: None,
        };
        assert_eq!(av1, expected);

        let written = serde_json::to_value(av1).unwrap();
        assert_eq!(written["codec"], "av1");
        assert_eq!(written["preset"], 6);
        let written = serde_json::to_value(hevc).unwrap();
        assert_eq!(written["preset"], "slow");
    }

    #[test]
    fn each_video_codec_has_its_encoder_its_names_and_its_crfs() {
        let rules = VideoCodec::ALL.map(|c| (c.encoder(), c.codec_id(), c.probe_name(), c.crfs()));
        assert_eq!(
            rules,
            [
                ("libx265", "V_MPEGH/ISO/HEVC", "hevc", 0..=51),
                ("libsvtav1", "V_AV1", "av1", 1..=63),
            ]
        );
        assert_eq!(VideoCodec::ALL.map(|c| c.to_string()), ["HEVC", "AV1"]);
        let carries = VideoCodec::ALL.map(VideoCodec::carries_dynamic_metadata);
        assert_eq!(carries, [true, false], "the pass writes into HEVC only");
    }

    #[test]
    fn each_encoder_lists_its_own_presets_from_the_fastest() {
        let named = |codec: VideoCodec| {
            let presets = codec.presets();
            presets.iter().map(Preset::to_string).collect::<Vec<_>>()
        };
        let x265 = [
            "ultrafast",
            "superfast",
            "veryfast",
            "faster",
            "fast",
            "medium",
            "slow",
            "slower",
            "veryslow",
            "placebo",
        ];
        assert_eq!(named(VideoCodec::Hevc), x265);
        let svt_av1 = [
            "13", "12", "11", "10", "9", "8", "7", "6", "5", "4", "3", "2", "1", "0",
        ];
        assert_eq!(named(VideoCodec::Av1), svt_av1);

        // a preset reads as it is written
        for preset in VideoCodec::ALL.into_iter().flat_map(VideoCodec::presets) {
            let json = serde_json::to_string(&preset).unwrap();
            assert_eq!(serde_json::from_str::<Preset>(&json).unwrap(), preset);
        }
    }

    #[test]
    fn each_encoder_takes_the_pictures_it_keeps_as_they_are() {
        fn taken<'a>(codec: VideoCodec, formats: &[&'a str]) -> Vec<&'a str> {
            let taken = formats.iter().filter(|format| codec.takes(format));
            taken.copied().collect()
        }

        let layouts = ["yuv420p", "yuv422p", "yuv444p"];
        let deep = ["yuv420p10le", "yuv444p10le", "yuv420p12le", "yuv422p12le"];
        let full_range = ["yuvj420p", "yuvj422p", "yuvj444p"];
        let never = ["gbrp", "gbrp10le", "gray", "gray10le", "yuva420p", "nv12"];

        assert_eq!(taken(VideoCodec::Hevc, &layouts), layouts);
        assert_eq!(taken(VideoCodec::Hevc, &deep), deep);
        assert_eq!(taken(VideoCodec::Hevc, &full_range), full_range);
        assert_eq!(taken(VideoCodec::Av1, &layouts), ["yuv420p"]);
        assert_eq!(taken(VideoCodec::Av1, &deep), ["yuv420p10le"]);
        assert_eq!(taken(VideoCodec::Av1, &full_range), ["yuvj420p"]);
        for codec in VideoCodec::ALL {
            assert!(taken(codec, &never).is_empty(), "{codec}");
        }
    }

    #[test]
    fn an_encode_has_the_cropped_picture_scaled_to_fit() {
        let crop = |left, right, top, bottom| PictureCrop {
            left,
            right,
            top,
            bottom,
        };
        let fit = |width, height| ScaleToFit { width, height };
        let (scope, full_hd) = (crop(0, 0, 276, 276), fit(1920, 1080));

        assert_eq!(encode(None, None).picture_size(3840, 2160), (3840, 2160));
        let crop_scope = encode(Some(scope), None);
        assert_eq!(crop_scope.picture_size(3840, 2160), (3840, 1608));
        let crop_sides = encode(Some(crop(240, 242, 0, 0)), None);
        assert_eq!(crop_sides.picture_size(1920, 1080), (1438, 1080));

        // the width reaches its limit first
        let crop_scope_to_full_hd = encode(Some(scope), Some(full_hd));
        assert_eq!(crop_scope_to_full_hd.picture_size(3840, 2160), (1920, 804));
        // the height reaches its limit first
        let to_full_hd = encode(None, Some(full_hd));
        assert_eq!(to_full_hd.picture_size(2880, 2160), (1440, 1080));

        // a picture that fits keeps its size
        assert_eq!(crop_scope_to_full_hd.picture_size(1920, 1080), (1920, 528));
        assert_eq!(to_full_hd.picture_size(1280, 720), (1280, 720));

        // offsets that leave nothing give a side of 0
        let crop_everything = encode(Some(crop(0, 0, 1080, 1080)), Some(full_hd));
        assert_eq!(crop_everything.picture_size(1920, 1080), (1920, 0));
    }

    #[test]
    fn a_scaled_side_is_the_nearest_even_number() {
        let scaled = |limit: (u32, u32), picture: (u32, u32)| {
            let scale = ScaleToFit {
                width: limit.0,
                height: limit.1,
            };
            encode(None, Some(scale)).picture_size(picture.0, picture.1)
        };

        // 533.3 rows
        assert_eq!(scaled((1280, 720), (3840, 1600)), (1280, 534));
        // 535.8 rows
        assert_eq!(scaled((1280, 720), (3840, 1608)), (1280, 536));
        // 1706.7 columns
        assert_eq!(scaled((3840, 720), (2560, 1080)), (1706, 720));
        // an odd limit is not reached
        assert_eq!(scaled((1281, 721), (3840, 2160)), (1280, 720));
        assert_eq!(scaled((1920, 541), (1920, 1080)), (960, 540));
        // a side is never scaled away
        assert_eq!(scaled((1280, 720), (3840, 2)), (1280, 2));
        assert_eq!(scaled((1, 1), (3840, 2160)), (2, 2));
    }
}
