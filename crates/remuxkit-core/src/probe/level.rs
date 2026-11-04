/// The level a video stream declares, with its tier where its codec has
/// tiers
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VideoLevel {
    /// The level as the codec's standard names it, such as `5.1`. H.264
    /// has a level named `1b`, and AV1 one of no limits, named `max`
    pub name: String,
    /// The number the stream codes the level as. HEVC codes level 5.1 as
    /// 153. H.264 codes it as 51, and AV1 as 13
    pub code: u8,
    /// `None` for H.264, which has no tiers. `None` too when the probe did
    /// not read the stream's tier
    pub tier: Option<Tier>,
}

/// The tier of an HEVC or an AV1 stream. A level's high tier allows a
/// higher bit rate than its main tier
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Tier {
    Main,
    High,
}

impl std::fmt::Display for Tier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Tier::Main => "main",
            Tier::High => "high",
        })
    }
}

/// AV1's `seq_level_idx` of a stream that keeps to no level's limits
const AV1_NO_LIMITS: u8 = 31;

/// A level and a tier as a stream codes them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodedLevel {
    /// HEVC's `general_level_idc`, or AV1's `seq_level_idx` of the first
    /// operating point
    pub(crate) code: u8,
    pub(crate) tier: Tier,
}

impl VideoLevel {
    /// The level `code` of a stream of `codec`, by ffprobe's codec name.
    /// Each code in a codec's steps gets a name, whether its standard
    /// defines that level or not. `None` for a codec other than HEVC,
    /// H.264 and AV1. `None` too for a code outside the steps, such as
    /// ffprobe's -99 for an unknown level.
    ///
    /// ffprobe gives H.264's level 1b of the Baseline, Main and Extended
    /// profiles as 11, the code of level 1.1. Only the SPS tells them apart
    pub(crate) fn of_code(codec: &str, code: i64, tier: Option<Tier>) -> Option<VideoLevel> {
        let code = u8::try_from(code).ok()?;
        let name = match codec {
            // HEVC codes a level as 30 times its number
            "hevc" if code > 0 && code % 3 == 0 => format!("{}.{}", code / 30, code % 30 / 3),
            "h264" if code == 9 => "1b".to_owned(),
            // H.264 codes a level as 10 times its number
            "h264" if (10..=62).contains(&code) => format!("{}.{}", code / 10, code % 10),
            // AV1 codes level X.Y as 4 × (X − 2) + Y. Its levels end at 7.3
            "av1" if code <= 23 => format!("{}.{}", 2 + code / 4, code % 4),
            "av1" if code == AV1_NO_LIMITS => "max".to_owned(),
            _ => return None,
        };
        let tier = tier.filter(|_| codec != "h264");

        Some(VideoLevel { name, code, tier })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_code_is_named_as_its_codec_names_it() {
        let name = |codec, code| VideoLevel::of_code(codec, code, None).map(|level| level.name);
        assert_eq!(name("hevc", 150).as_deref(), Some("5.0"));
        assert_eq!(name("hevc", 153).as_deref(), Some("5.1"));
        assert_eq!(name("hevc", 186).as_deref(), Some("6.2"));
        assert_eq!(name("hevc", 255).as_deref(), Some("8.5"), "no limits");
        assert_eq!(name("hevc", 151), None, "not a whole step");
        assert_eq!(name("hevc", 0), None);
        assert_eq!(name("h264", 41).as_deref(), Some("4.1"));
        assert_eq!(name("h264", 9).as_deref(), Some("1b"));
        assert_eq!(name("av1", 0).as_deref(), Some("2.0"));
        assert_eq!(name("av1", 13).as_deref(), Some("5.1"));
        assert_eq!(name("av1", 23).as_deref(), Some("7.3"));
        assert_eq!(name("av1", 31).as_deref(), Some("max"), "no limits");
        assert_eq!(name("av1", 24), None);
        assert_eq!(name("mjpeg", -99), None);
        assert_eq!(name("hevc", -99), None);
        assert_eq!(name("vp9", 30), None);
    }

    #[test]
    fn h264_has_no_tier() {
        let level = |codec, code| VideoLevel::of_code(codec, code, Some(Tier::High)).unwrap();
        assert_eq!(level("h264", 51).tier, None);
        assert_eq!(level("av1", 13).tier, Some(Tier::High));
        assert_eq!(level("hevc", 153).tier, Some(Tier::High));
    }
}
