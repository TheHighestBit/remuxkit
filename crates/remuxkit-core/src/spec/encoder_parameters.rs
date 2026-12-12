use super::{Preset, VideoCodec, VideoEncoder};

/// The keyframe interval, in frames, that AMF and VideoToolbox start at.
/// AMF's own default is 30. VideoToolbox takes ffmpeg's default of 12.
/// At 250, AMF's files came out 2 to 5 % smaller at the same QP
const KEYFRAME_INTERVAL: &str = "250";

/// The keyframe interval, in frames, that Quick Sync's AV1 starts at. Left
/// to choose, it takes the driver's, 248 on an Arrow Lake GPU. Pinned, it
/// holds on every driver, and matches ffmpeg's default for Quick Sync's
/// HEVC
const QSV_AV1_KEYFRAME_INTERVAL: &str = "248";

/// One parameter an encoder is given
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Parameter {
    /// The name the encoder's table lists the parameter by
    pub name: String,
    /// A switch holds `1` or `0`
    pub value: String,
}

impl Parameter {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Parameter {
        Parameter {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// The parameters an encode gives its encoder, in the order given
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct EncoderParameters(Vec<Parameter>);

impl EncoderParameters {
    pub fn new(parameters: Vec<Parameter>) -> EncoderParameters {
        EncoderParameters(parameters)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Parameter> {
        self.0.iter()
    }

    /// The value of the parameter `name`. `None` when the list does not
    /// hold it
    pub fn value_of(&self, name: &str) -> Option<&str> {
        let held = self.0.iter().find(|parameter| parameter.name == name);

        held.map(|parameter| parameter.value.as_str())
    }
}

/// The parameters that the simple controls give the encoder of `codec`:
/// its quality, its preset, its level of parallelism, and what remuxkit
/// sets beside them. `parallelism` goes to SVT-AV1 alone
pub fn starting_parameters(
    codec: VideoCodec,
    encoder: VideoEncoder,
    quality: u8,
    preset: Option<Preset>,
    parallelism: Option<u8>,
) -> EncoderParameters {
    let quality = quality.to_string();
    let quality = quality.as_str();
    let preset = preset.map(|preset| Parameter::new("preset", preset.to_string()));
    let named = |pairs: &[(&str, &str)]| -> Vec<Parameter> {
        let parameters = pairs
            .iter()
            .map(|(name, value)| Parameter::new(*name, *value));

        parameters.collect()
    };

    let own = match (encoder, codec) {
        (VideoEncoder::Cpu, _) => named(&[("crf", quality)]),
        // AQ stays off, as in the calibration against x265
        (VideoEncoder::Nvenc, _) => {
            named(&[("tune", "hq"), ("rc", "vbr"), ("cq", quality), ("b", "0")])
        }
        (VideoEncoder::Amf, _) => named(&[
            ("rc", "cqp"),
            ("qp_i", quality),
            ("qp_p", quality),
            ("quality", "quality"),
            ("g", KEYFRAME_INTERVAL),
        ]),
        // without `-qp`, ffmpeg's Vulkan encode runs at the driver's lowest
        // QP, whatever the log says. RADV before Mesa 26.1 takes its preset
        // from `-tune`
        (VideoEncoder::Vulkan, _) => named(&[("rc_mode", "cqp"), ("qp", quality), ("tune", "hq")]),
        // without `-rc_mode` and `-qp`, VA-API reads `-global_quality` as
        // an ICQ where the driver has ICQ, as Intel's does. Other drivers
        // read it as a constant QP
        (VideoEncoder::Vaapi | VideoEncoder::Qsv, VideoCodec::Hevc) => {
            named(&[("global_quality", quality)])
        }
        // a driver without ICQ then fails to open, rather than read the
        // number as AV1's q-index of 0 to 255
        (VideoEncoder::Vaapi, VideoCodec::Av1) => {
            named(&[("rc_mode", "ICQ"), ("global_quality", quality)])
        }
        (VideoEncoder::Qsv, VideoCodec::Av1) => named(&[
            ("global_quality", quality),
            ("g", QSV_AV1_KEYFRAME_INTERVAL),
        ]),
        // without `-bf`, VideoToolbox writes I and P frames only
        (VideoEncoder::VideoToolbox, _) => {
            named(&[("q", quality), ("bf", "2"), ("g", KEYFRAME_INTERVAL)])
        }
    };
    // ffmpeg's libsvtav1 has no option of its own for the level
    let level = parallelism.filter(|_| encoder.takes_parallelism(codec));
    let level = level.map(|level| Parameter::new("lp", level.to_string()));
    // x265's and SVT-AV1's own programs are given the preset first
    let parameters = match encoder {
        VideoEncoder::Cpu => preset.into_iter().chain(own).chain(level).collect(),
        _ => own.into_iter().chain(preset).chain(level).collect(),
    };

    EncoderParameters(parameters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{NvencPreset, X265Preset};

    fn line(parameters: &EncoderParameters) -> String {
        let pairs = (parameters.iter()).map(|parameter| {
            let Parameter { name, value } = parameter;
            format!("{name}={value}")
        });

        pairs.collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn a_cpu_encode_starts_at_its_preset_its_crf_and_svt_av1s_parallelism() {
        let slow = Some(Preset::X265(X265Preset::Slow));
        let x265 = starting_parameters(VideoCodec::Hevc, VideoEncoder::Cpu, 18, slow, None);
        assert_eq!(line(&x265), "preset=slow crf=18");

        let four = Some(Preset::SvtAv1(4));
        let svt_av1 = |parallelism| {
            starting_parameters(VideoCodec::Av1, VideoEncoder::Cpu, 25, four, parallelism)
        };
        assert_eq!(line(&svt_av1(Some(3))), "preset=4 crf=25 lp=3");
        assert_eq!(line(&svt_av1(None)), "preset=4 crf=25");

        // x265 has no level of parallelism
        let x265 = starting_parameters(VideoCodec::Hevc, VideoEncoder::Cpu, 18, slow, Some(3));
        assert_eq!(line(&x265), "preset=slow crf=18");
    }

    #[test]
    fn a_gpu_encode_starts_at_its_quality_and_what_remuxkit_sets_beside_it() {
        let hevc = |encoder, quality, preset| {
            line(&starting_parameters(
                VideoCodec::Hevc,
                encoder,
                quality,
                preset,
                None,
            ))
        };
        let av1 = |encoder, quality| {
            line(&starting_parameters(
                VideoCodec::Av1,
                encoder,
                quality,
                None,
                None,
            ))
        };
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));

        assert_eq!(
            hevc(VideoEncoder::Nvenc, 22, p7),
            "tune=hq rc=vbr cq=22 b=0 preset=p7"
        );
        assert_eq!(
            hevc(VideoEncoder::Amf, 17, None),
            "rc=cqp qp_i=17 qp_p=17 quality=quality g=250"
        );
        assert_eq!(
            hevc(VideoEncoder::Vulkan, 16, None),
            "rc_mode=cqp qp=16 tune=hq"
        );
        assert_eq!(hevc(VideoEncoder::Vaapi, 17, None), "global_quality=17");
        assert_eq!(hevc(VideoEncoder::Qsv, 20, None), "global_quality=20");
        assert_eq!(
            hevc(VideoEncoder::VideoToolbox, 70, None),
            "q=70 bf=2 g=250"
        );

        assert_eq!(av1(VideoEncoder::Qsv, 18), "global_quality=18 g=248");
        assert_eq!(
            av1(VideoEncoder::Vaapi, 18),
            "rc_mode=ICQ global_quality=18"
        );
    }
}
