use std::ops::RangeInclusive;

use super::{EncoderParameters, FelUse, VideoIntents, starting_parameters};
use crate::backends::ffmpeg::Platform;
use crate::encoder_parameters::{table_of, write_line};
use crate::probe::{ContainerInfo, TrackCommon, VideoTrack};

/// The track encoded anew by ffmpeg
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VideoEncode {
    pub codec: VideoCodec,
    /// What encodes the picture
    #[serde(default)]
    pub encoder: VideoEncoder,
    pub settings: EncoderSettings,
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

/// What an encode tells its encoder beside the picture
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderSettings {
    /// A quality, a preset and a level of parallelism. remuxkit sets what
    /// else the encoder is told, by [`starting_parameters`]
    Simple {
        /// The encoder's quality setting. [`VideoEncoder::quality_scale`]
        /// gives its scale
        quality: u8,
        /// How long the encoder spends on a frame. `None` for an encoder
        /// without presets
        #[serde(default)]
        preset: Option<Preset>,
        /// SVT-AV1's level of parallelism, one of [`SVT_AV1_PARALLELISM`].
        /// A higher level encodes faster and takes more memory. The stream
        /// is the same at every level. `None` leaves the level to SVT-AV1,
        /// and is the only value for any other encoder
        #[serde(default)]
        parallelism: Option<u8>,
    },
    /// Every parameter the encoder is given. The list holds the quality
    /// and the preset too. An empty list runs the encoder at its defaults
    Expert {
        parameters: EncoderParameters,
        /// The name of the saved set the parameters are those of. A change
        /// line shows it in the place of the parameters. Nothing reads a
        /// set by it
        #[serde(default, skip_serializing_if = "Option::is_none")]
        saved_set: Option<String>,
    },
}

impl EncoderSettings {
    /// A simple setting at `quality` and `preset`, its level of
    /// parallelism left to the encoder
    pub fn simple(quality: u8, preset: Option<Preset>) -> EncoderSettings {
        EncoderSettings::Simple {
            quality,
            preset,
            parallelism: None,
        }
    }

    /// An expert setting of `parameters`, which are no saved set's
    pub fn expert(parameters: EncoderParameters) -> EncoderSettings {
        EncoderSettings::Expert {
            parameters,
            saved_set: None,
        }
    }

    /// The name of the saved set that an expert setting's parameters are
    /// those of
    pub fn saved_set(&self) -> Option<&str> {
        match self {
            EncoderSettings::Expert { saved_set, .. } => saved_set.as_deref(),
            _ => None,
        }
    }

    /// Names the saved set that an expert setting's parameters are those
    /// of. `None` is for parameters that are no saved set's. A simple
    /// setting stays as it is
    pub fn set_saved_set(&mut self, to: Option<String>) {
        if let EncoderSettings::Expert { saved_set, .. } = self {
            *saved_set = to;
        }
    }

    /// The quality of a simple setting
    pub fn quality(&self) -> Option<u8> {
        match self {
            EncoderSettings::Simple { quality, .. } => Some(*quality),
            _ => None,
        }
    }

    /// The preset of a simple setting. `None` too for an encoder without
    /// presets
    pub fn preset(&self) -> Option<Preset> {
        match self {
            EncoderSettings::Simple { preset, .. } => *preset,
            _ => None,
        }
    }

    /// The level of parallelism of a simple setting. `None` too where the
    /// level is left to the encoder
    pub fn parallelism(&self) -> Option<u8> {
        match self {
            EncoderSettings::Simple { parallelism, .. } => *parallelism,
            _ => None,
        }
    }

    /// Sets the quality of a simple setting. An expert setting stays as it
    /// is
    pub fn set_quality(&mut self, to: u8) {
        if let EncoderSettings::Simple { quality, .. } = self {
            *quality = to;
        }
    }

    /// Sets the preset of a simple setting. An expert setting stays as it
    /// is
    pub fn set_preset(&mut self, to: Option<Preset>) {
        if let EncoderSettings::Simple { preset, .. } = self {
            *preset = to;
        }
    }

    /// Sets the level of parallelism of a simple setting. An expert setting
    /// stays as it is
    pub fn set_parallelism(&mut self, to: Option<u8>) {
        if let EncoderSettings::Simple { parallelism, .. } = self {
            *parallelism = to;
        }
    }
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

    /// The line of an expert setting: its parameters as the encoder's
    /// table writes them. `None` for a simple setting, and for an encoder
    /// that has no table for the codec
    pub fn expert_line(&self) -> Option<String> {
        let EncoderSettings::Expert { parameters, .. } = &self.settings else {
            return None;
        };
        let table = table_of(self.codec, self.encoder)?;

        Some(write_line(table, parameters))
    }

    /// The parameters the encode gives its encoder
    pub fn parameters(&self) -> EncoderParameters {
        match &self.settings {
            EncoderSettings::Simple {
                quality,
                preset,
                parallelism,
            } => starting_parameters(self.codec, self.encoder, *quality, *preset, *parallelism),
            EncoderSettings::Expert { parameters, .. } => parameters.clone(),
        }
    }

    /// The encode's parameters as a line of its encoder, for the tag
    /// `ENCODER_SETTINGS` of the encoded track. `None` for x265, whose
    /// stream holds a record of its settings, and for an encode that
    /// gives its encoder no parameter
    pub(crate) fn settings_tag(&self) -> Option<String> {
        if (self.encoder, self.codec) == (VideoEncoder::Cpu, VideoCodec::Hevc) {
            return None;
        }

        let table = table_of(self.codec, self.encoder)?;
        let line = write_line(table, &self.parameters());

        (!line.is_empty()).then_some(line)
    }

    /// The encoder of the encode, with the codec it encodes into
    pub(crate) fn codec_encoder(&self) -> CodecEncoder {
        CodecEncoder {
            encoder: self.encoder,
            codec: self.codec,
        }
    }
}

/// A video encoder and the codec it encodes into. A CPU encoder is named
/// by its library. The library depends on the codec
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CodecEncoder {
    pub(crate) encoder: VideoEncoder,
    pub(crate) codec: VideoCodec,
}

impl CodecEncoder {
    /// The encoder of the step's `encoders` that the step opens a GPU for.
    /// It is the step's GPU encoder, else its first encoder.
    /// Validate allows one GPU encoder, of one codec, among a job's video
    /// encodes. `None` for a step without an encoder
    pub(crate) fn of_step(
        encoders: impl IntoIterator<Item = CodecEncoder>,
    ) -> Option<CodecEncoder> {
        let encoders: Vec<CodecEncoder> = encoders.into_iter().collect();
        let on_gpu = encoders.iter().find(|encoder| encoder.on_gpu());

        on_gpu.or(encoders.first()).copied()
    }

    pub(crate) fn on_gpu(self) -> bool {
        self.encoder.on_gpu()
    }

    /// ffmpeg's encoder of a GPU encode, such as `hevc_nvenc`. `None` for a
    /// CPU encoder
    pub(crate) fn gpu_ffmpeg_encoder(self) -> Option<&'static str> {
        (self.on_gpu())
            .then(|| self.encoder.ffmpeg_encoder(self.codec))
            .flatten()
    }
}

/// A video codec remuxkit encodes to, and reads dynamic metadata out of
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    Hevc,
    Av1,
}

impl VideoCodec {
    /// In the order the pane lists them
    pub const ALL: [VideoCodec; 2] = [VideoCodec::Hevc, VideoCodec::Av1];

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

    /// The codec of `video`. ffprobe's codec name answers, and so does the
    /// container's codec id. `None` for a codec that is neither HEVC nor
    /// AV1
    pub fn of(video: &VideoTrack) -> Option<VideoCodec> {
        VideoCodec::of_common(&video.common)
    }

    /// `VideoCodec::of` for a track's `common` fields
    pub fn of_common(common: &TrackCommon) -> Option<VideoCodec> {
        VideoCodec::ALL.into_iter().find(|codec| {
            common.codec == codec.probe_name()
                || common.codec_id.as_deref() == Some(codec.codec_id())
        })
    }

    /// Whether a Dolby Vision track of the codec can have an enhancement
    /// layer. Profile 10, AV1's, has none
    pub fn takes_enhancement_layer(self) -> bool {
        match self {
            VideoCodec::Hevc => true,
            VideoCodec::Av1 => false,
        }
    }
}

/// Whether a video track of `container` can be encoded. Only a Matroska or
/// an MP4 file's can
pub(crate) fn encodes_video_of(container: &ContainerInfo) -> bool {
    container.is_matroska() || container.is_mp4()
}

/// Whether `set` asks for an encode of a video track of `container`, whose
/// video takes none (`encodes_video_of`). Validation refuses the encode for
/// that cause alone. Nothing the job would make of the encode is read
pub(crate) fn container_refuses_encode(
    set: Option<&VideoIntents>,
    container: &ContainerInfo,
) -> bool {
    set.is_some_and(|set| set.encode.is_some()) && !encodes_video_of(container)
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

/// SVT-AV1's fastest preset. Its slowest is 0
const SVT_AV1_FASTEST_PRESET: u8 = 13;

/// The preset an encode by SVT-AV1 starts at. SVT-AV1's own default is 8
const SVT_AV1_START_PRESET: u8 = 4;

/// SVT-AV1's levels of parallelism. SVT-AV1 reads 0 as its own pick, which
/// an encode gives as `None`
pub const SVT_AV1_PARALLELISM: RangeInclusive<u8> = 1..=6;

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

/// The pixel formats every GPU encoder takes: limited-range 4:2:0 at 8
/// and 10 bits. NVENC and Vulkan refuse 4:2:2. AMF turns it into 8-bit
/// 4:2:0
const GPU_PIXEL_FORMATS: [&str; 2] = ["yuv420p", "yuv420p10le"];

/// The longest side every GPU encoder takes, in pixels
const GPU_LARGEST_SIDE: u32 = 8192;

/// What encodes a video track. Each but `Cpu` runs on a GPU
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum VideoEncoder {
    /// x265 for HEVC, SVT-AV1 for AV1
    #[default]
    Cpu,
    /// NVIDIA's encoder, on Windows and Linux
    Nvenc,
    /// AMD's AMF, on Windows
    Amf,
    /// Vulkan Video, on Windows and Linux
    Vulkan,
    /// VA-API, on Linux
    Vaapi,
    /// Intel's Quick Sync, on Windows and Linux
    Qsv,
    /// Apple's VideoToolbox, on macOS
    VideoToolbox,
}

impl VideoEncoder {
    /// In the order a GPU's entries are listed. The first a GPU has is its
    /// default
    pub const ALL: [VideoEncoder; 7] = [
        VideoEncoder::Cpu,
        VideoEncoder::Nvenc,
        VideoEncoder::Amf,
        VideoEncoder::Vulkan,
        VideoEncoder::Vaapi,
        VideoEncoder::Qsv,
        VideoEncoder::VideoToolbox,
    ];

    /// ffmpeg's encoder of `codec`, such as `libx265` or `hevc_nvenc`.
    /// `None` where remuxkit has no arguments for such an encode.
    /// [`VideoEncoder::offers`] says whether remuxkit offers it
    pub fn ffmpeg_encoder(self, codec: VideoCodec) -> Option<&'static str> {
        match (self, codec) {
            (VideoEncoder::Cpu, VideoCodec::Hevc) => Some("libx265"),
            (VideoEncoder::Cpu, VideoCodec::Av1) => Some("libsvtav1"),
            (VideoEncoder::Nvenc, VideoCodec::Hevc) => Some("hevc_nvenc"),
            (VideoEncoder::Nvenc, VideoCodec::Av1) => Some("av1_nvenc"),
            (VideoEncoder::Amf, VideoCodec::Hevc) => Some("hevc_amf"),
            (VideoEncoder::Vulkan, VideoCodec::Hevc) => Some("hevc_vulkan"),
            (VideoEncoder::Vaapi, VideoCodec::Hevc) => Some("hevc_vaapi"),
            (VideoEncoder::Vaapi, VideoCodec::Av1) => Some("av1_vaapi"),
            (VideoEncoder::Qsv, VideoCodec::Hevc) => Some("hevc_qsv"),
            (VideoEncoder::Qsv, VideoCodec::Av1) => Some("av1_qsv"),
            (VideoEncoder::VideoToolbox, VideoCodec::Hevc) => Some("hevc_videotoolbox"),
            // TODO: AMF's and Vulkan's AV1, once a GPU here can try them.
            // Apple's GPUs encode no AV1
            (
                VideoEncoder::Amf | VideoEncoder::Vulkan | VideoEncoder::VideoToolbox,
                VideoCodec::Av1,
            ) => None,
        }
    }

    /// Whether remuxkit offers encodes of `codec` by the encoder on this
    /// platform
    pub fn offers(self, codec: VideoCodec) -> bool {
        self.offered_on(codec, Platform::current())
    }

    /// Whether remuxkit offers encodes of `codec` by the encoder on
    /// `platform`. Every encoder of HEVC is offered. A GPU's AV1 is offered
    /// on a platform where it was tried on a GPU. NVENC's AV1 was tried on
    /// Windows alone. On Linux it takes the route of NVENC's HEVC there.
    /// Whether the encoder runs on the platform at all shows when a job
    /// starts
    pub(crate) fn offered_on(self, codec: VideoCodec, platform: Platform) -> bool {
        match (self, codec, platform) {
            (_, VideoCodec::Hevc, _) | (VideoEncoder::Cpu, VideoCodec::Av1, _) => true,
            (VideoEncoder::Qsv, VideoCodec::Av1, Platform::Windows) => true,
            (VideoEncoder::Nvenc, VideoCodec::Av1, Platform::Windows | Platform::Linux) => true,
            // TODO: Every other GPU's AV1 on Linux, once tried there
            (_, VideoCodec::Av1, _) => false,
        }
    }

    /// How an error message names the encoder of `codec`, such as `x265`
    /// or `NVENC`. The CPU's encoder goes by the library that encodes
    /// `codec`. A GPU encoder goes by its label
    pub fn codec_encoder_name(self, codec: VideoCodec) -> &'static str {
        match (self, codec) {
            (VideoEncoder::Cpu, VideoCodec::Hevc) => "x265",
            (VideoEncoder::Cpu, VideoCodec::Av1) => "SVT-AV1",
            (encoder, _) => encoder.label(),
        }
    }

    /// The encoder's name in a spec and on the command line: `nvenc`,
    /// `videotoolbox`
    pub fn name(self) -> &'static str {
        match self {
            VideoEncoder::Cpu => "cpu",
            VideoEncoder::Nvenc => "nvenc",
            VideoEncoder::Amf => "amf",
            VideoEncoder::Vulkan => "vulkan",
            VideoEncoder::Vaapi => "vaapi",
            VideoEncoder::Qsv => "qsv",
            VideoEncoder::VideoToolbox => "videotoolbox",
        }
    }

    /// How the GUI and a job name the encoder
    pub fn label(self) -> &'static str {
        match self {
            VideoEncoder::Cpu => "CPU",
            VideoEncoder::Nvenc => "NVENC",
            VideoEncoder::Amf => "AMF",
            VideoEncoder::Vulkan => "Vulkan",
            VideoEncoder::Vaapi => "VA-API",
            VideoEncoder::Qsv => "Quick Sync",
            VideoEncoder::VideoToolbox => "VideoToolbox",
        }
    }

    /// The scale the encoder's quality setting is on, for `codec`
    pub fn quality_scale(self, codec: VideoCodec) -> QualityScale {
        let lower_keeps_more = |word, range, start| QualityScale {
            word,
            range,
            start,
            higher_keeps_more: false,
        };

        match (self, codec) {
            (VideoEncoder::Cpu, VideoCodec::Hevc) => lower_keeps_more("CRF", 0..=51, 18),
            // SVT-AV1's CRF starts at 1
            (VideoEncoder::Cpu, VideoCodec::Av1) => lower_keeps_more("CRF", 1..=63, 25),
            // a GPU encoder's start keeps as much of the picture as x265
            // `slow` at CRF 18. ffmpeg reads a CQ of 0 as automatic
            (VideoEncoder::Nvenc, VideoCodec::Hevc) => lower_keeps_more("CQ", 1..=51, 22),
            // AV1's CQ runs to 63. By XPSNR, NVENC's AV1 on an RTX 5060
            // matched x265 `slow` at CRF 18 on three clips, 4K PQ, 3840x1920
            // PQ and 1080p SDR, at a CQ of 32.4, 25.7 and 22.8. The start is
            // their mean, rounded toward more quality
            (VideoEncoder::Nvenc, VideoCodec::Av1) => lower_keeps_more("CQ", 1..=63, 26),
            (VideoEncoder::Amf, _) => lower_keeps_more("QP", 0..=51, 17),
            (VideoEncoder::Vulkan, _) => lower_keeps_more("QP", 0..=51, 16),
            // on an Intel GPU, VA-API reads this number as an ICQ.
            // `EncodeDevice::quality_scale` then gives Quick Sync's scale,
            // unmeasured. Elsewhere it is a QP
            // TODO: VA-API's HEVC start, measured on an AMD GPU
            (VideoEncoder::Vaapi, VideoCodec::Hevc) => lower_keeps_more("QP", 1..=51, 17),
            // by XPSNR, Quick Sync's HEVC matched x265 `slow` at CRF 18 on
            // three clips, 4K HLG, 1080p PQ and 1080p SDR, at an ICQ of
            // 16.3, 12.9 and 15.0. The start is their mean, rounded toward
            // more quality
            (VideoEncoder::Qsv, VideoCodec::Hevc) => lower_keeps_more("ICQ", 1..=51, 14),
            // on the same clips, Quick Sync's AV1 matched x265 at an ICQ of
            // 18.5, 17.3 and 17.5. Its start is their mean, rounded toward
            // more quality too. VA-API's AV1 asks for ICQ, which Intel's
            // driver alone has. It takes Quick Sync's start, unmeasured
            (VideoEncoder::Vaapi | VideoEncoder::Qsv, VideoCodec::Av1) => {
                lower_keeps_more("ICQ", 1..=51, 17)
            }
            (VideoEncoder::VideoToolbox, _) => QualityScale {
                word: "quality",
                range: 1..=100,
                start: 70,
                higher_keeps_more: true,
            },
        }
    }

    /// The encoder's presets for `codec`, the fastest first. Empty for an
    /// encoder without presets
    pub fn presets(self, codec: VideoCodec) -> Vec<Preset> {
        match (self, codec) {
            (VideoEncoder::Cpu, VideoCodec::Hevc) => X265Preset::ALL.map(Preset::X265).to_vec(),
            (VideoEncoder::Cpu, VideoCodec::Av1) => {
                let numbers = (0..=SVT_AV1_FASTEST_PRESET).rev();
                numbers.map(Preset::SvtAv1).collect()
            }
            (VideoEncoder::Nvenc, _) => NvencPreset::ALL.map(Preset::Nvenc).to_vec(),
            _ => Vec::new(),
        }
    }

    /// Whether the encoder takes a level of parallelism for `codec`. Only
    /// SVT-AV1 does
    pub fn takes_parallelism(self, codec: VideoCodec) -> bool {
        (self, codec) == (VideoEncoder::Cpu, VideoCodec::Av1)
    }

    /// The preset an encode starts at in the GUI. An encode takes it when
    /// the CLI is given none. x265 starts at `slow`, slower than its own
    /// default. NVENC starts at `p7`, where its quality start was
    /// measured. `None` for an encoder without presets
    pub fn default_preset(self, codec: VideoCodec) -> Option<Preset> {
        match (self, codec) {
            (VideoEncoder::Cpu, VideoCodec::Hevc) => Some(Preset::X265(X265Preset::Slow)),
            (VideoEncoder::Cpu, VideoCodec::Av1) => Some(Preset::SvtAv1(SVT_AV1_START_PRESET)),
            (VideoEncoder::Nvenc, _) => Some(Preset::Nvenc(NvencPreset::P7)),
            _ => None,
        }
    }

    /// Whether the encoder encodes a picture of `pix_fmt` into `codec`
    /// without converting it. The answer is also no for an RGB, grey or
    /// alpha picture, which x265 would keep
    pub fn takes(self, codec: VideoCodec, pix_fmt: &str) -> bool {
        if self.on_gpu() {
            return GPU_PIXEL_FORMATS.contains(&pix_fmt);
        }

        // a full-range 8-bit picture has a name of its own. Both CPU
        // encoders keep the picture and its range
        let pix_fmt = match pix_fmt {
            "yuvj420p" => "yuv420p",
            "yuvj422p" => "yuv422p",
            "yuvj444p" => "yuv444p",
            other => other,
        };

        match codec {
            VideoCodec::Hevc => X265_PIXEL_FORMATS.contains(&pix_fmt),
            VideoCodec::Av1 => SVT_AV1_PIXEL_FORMATS.contains(&pix_fmt),
        }
    }

    /// Whether the encoder takes a `width` by `height` picture of
    /// `pix_fmt` into `codec`. x265 takes no side under 16 pixels. It takes
    /// no odd side that the picture's chroma halves. SVT-AV1 takes every
    /// size. A GPU encoder takes no odd side that the chroma halves either.
    /// It takes no side over 8192 pixels. A GPU's own limits show when its
    /// encoder opens
    pub fn takes_size(self, codec: VideoCodec, width: u32, height: u32, pix_fmt: &str) -> bool {
        let (halved_width, halved_height) = chroma_halved(pix_fmt);
        let odd = |side: u32, halved: bool| halved && side % 2 == 1;
        let whole_chroma = !odd(width, halved_width) && !odd(height, halved_height);
        if self.on_gpu() {
            return whole_chroma && width.max(height) <= GPU_LARGEST_SIDE;
        }

        match codec {
            VideoCodec::Hevc => width.min(height) >= 16 && whole_chroma,
            VideoCodec::Av1 => true,
        }
    }

    pub fn on_gpu(self) -> bool {
        self != VideoEncoder::Cpu
    }
}

/// The scale of an encoder's quality setting
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityScale {
    /// The setting's name: `CRF`, `CQ`, `QP`, `ICQ` or `quality`
    pub word: &'static str,
    pub range: RangeInclusive<u8>,
    /// The value a new encode starts at
    pub start: u8,
    /// Whether a higher value keeps more of the picture. Only
    /// VideoToolbox's does
    pub higher_keeps_more: bool,
}

/// How long the encoder spends on a frame. Each encoder has its own
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum Preset {
    /// `ultrafast` to `placebo`
    X265(X265Preset),
    /// 0, the slowest, to 13
    SvtAv1(u8),
    /// `p1`, the fastest, to `p7`
    Nvenc(NvencPreset),
}

/// The value of the encoder's `preset` parameter: `slow`, `6`, `p7`
impl std::fmt::Display for Preset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Preset::X265(preset) => f.write_str(preset.name()),
            Preset::SvtAv1(number) => write!(f, "{number}"),
            Preset::Nvenc(preset) => f.write_str(preset.name()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NvencPreset {
    P1,
    P2,
    P3,
    P4,
    P5,
    P6,
    P7,
}

impl NvencPreset {
    /// The fastest first
    pub const ALL: [NvencPreset; 7] = [
        NvencPreset::P1,
        NvencPreset::P2,
        NvencPreset::P3,
        NvencPreset::P4,
        NvencPreset::P5,
        NvencPreset::P6,
        NvencPreset::P7,
    ];

    /// NVENC's name for the preset
    pub fn name(self) -> &'static str {
        match self {
            NvencPreset::P1 => "p1",
            NvencPreset::P2 => "p2",
            NvencPreset::P3 => "p3",
            NvencPreset::P4 => "p4",
            NvencPreset::P5 => "p5",
            NvencPreset::P6 => "p6",
            NvencPreset::P7 => "p7",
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
    use crate::spec::Parameter;

    fn encode(crop: Option<PictureCrop>, scale: Option<ScaleToFit>) -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(18, Some(Preset::X265(X265Preset::Slow))),
            crop,
            scale,
            fel: None,
        }
    }

    /// x265 writes a record of its settings into its stream
    #[test]
    fn an_encodes_settings_tag_is_the_line_of_its_parameters_and_x265_has_none() {
        use crate::testing::{expert_encode, nvenc_encode, svt_av1_encode, x265_encode};

        let tag = |encode: &VideoEncode| encode.settings_tag();
        assert_eq!(
            tag(&svt_av1_encode()).as_deref(),
            Some("--preset 4 --crf 25")
        );
        assert_eq!(
            tag(&nvenc_encode()).as_deref(),
            Some("-tune hq -rc vbr -cq 22 -b 0 -preset p7")
        );
        let line = [("cq", "20"), ("spatial-aq", "1"), ("g", "240")];
        assert_eq!(
            tag(&expert_encode(&nvenc_encode(), &line)).as_deref(),
            Some("-cq 20 -spatial-aq 1 -g 240")
        );
        // an encoder at its defaults is given nothing
        assert_eq!(tag(&expert_encode(&svt_av1_encode(), &[])), None);

        assert_eq!(tag(&x265_encode()), None);
        let line = [("preset", "slow"), ("crf", "18")];
        assert_eq!(tag(&expert_encode(&x265_encode(), &line)), None);
    }

    #[test]
    fn an_encode_reads_its_settings_by_their_kind_and_a_preset_in_its_encoders_form() {
        let read = |json| serde_json::from_str::<VideoEncode>(json).unwrap();
        let hevc =
            read(r#"{"codec": "hevc", "settings": {"simple": {"quality": 18, "preset": "slow"}}}"#);
        assert_eq!(hevc, encode(None, None));

        let av1 = read(
            r#"{"codec": "av1", "settings": {"simple": {"quality": 28, "preset": 6}},
                "crop": {"left": 0, "right": 2, "top": 276, "bottom": 278},
                "scale": {"width": 1920, "height": 1080}}"#,
        );
        let expected = VideoEncode {
            codec: VideoCodec::Av1,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(28, Some(Preset::SvtAv1(6))),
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
        assert_eq!(written["settings"]["simple"]["preset"], 6);
        let written = serde_json::to_value(hevc).unwrap();
        assert_eq!(written["settings"]["simple"]["preset"], "slow");
        assert_eq!(written["settings"]["simple"]["quality"], 18);
        assert_eq!(written["encoder"], "cpu");

        let nvenc = read(
            r#"{"codec": "hevc", "encoder": "nvenc",
                "settings": {"simple": {"quality": 22, "preset": "p7"}}}"#,
        );
        assert_eq!(nvenc.encoder, VideoEncoder::Nvenc);
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));
        assert_eq!(nvenc.settings, EncoderSettings::simple(22, p7));
        let vulkan = read(
            r#"{"codec": "hevc", "encoder": "vulkan", "settings": {"simple": {"quality": 16}}}"#,
        );
        assert_eq!(vulkan.settings, EncoderSettings::simple(16, None));
    }

    #[test]
    fn an_expert_setting_reads_and_writes_its_parameters_in_their_order() {
        let read = |json: &str| serde_json::from_str::<VideoEncode>(json).unwrap();
        let expert = read(
            r#"{"codec": "hevc", "settings": {"expert": {"parameters": [
                {"name": "crf", "value": "17"}, {"name": "sao", "value": "0"}]}}}"#,
        );
        let parameters = vec![Parameter::new("crf", "17"), Parameter::new("sao", "0")];
        let parameters = EncoderParameters::new(parameters);
        assert_eq!(expert.settings, EncoderSettings::expert(parameters.clone()));
        // the list is all the encoder is told
        assert_eq!(expert.parameters(), parameters);
        assert_eq!(read(&serde_json::to_string(&expert).unwrap()), expert);

        // the name of a saved set is kept beside the list, and is no part
        // of what the encoder is told
        let mut of_a_set = expert.clone();
        of_a_set.settings.set_saved_set(Some("grain".to_owned()));
        assert_eq!(of_a_set.settings.saved_set(), Some("grain"));
        assert_eq!(of_a_set.parameters(), parameters);
        assert_eq!(of_a_set.settings_tag(), expert.settings_tag());
        assert_eq!(read(&serde_json::to_string(&of_a_set).unwrap()), of_a_set);
        assert_eq!(expert.settings.saved_set(), None);

        // an expert setting has no quality, preset or level of its own, and
        // a set of one changes nothing
        let mut set = expert.settings.clone();
        set.set_quality(20);
        set.set_preset(Some(Preset::X265(X265Preset::Slow)));
        set.set_parallelism(Some(3));
        assert_eq!(set, expert.settings);
        let read_back = (set.quality(), set.preset(), set.parallelism());
        assert_eq!(read_back, (None, None, None));
    }

    #[test]
    fn a_simple_setting_gives_and_takes_its_quality_preset_and_parallelism() {
        let mut settings = EncoderSettings::simple(25, Some(Preset::SvtAv1(4)));
        assert_eq!(settings.quality(), Some(25));
        assert_eq!(settings.preset(), Some(Preset::SvtAv1(4)));
        assert_eq!(settings.parallelism(), None);

        settings.set_quality(30);
        settings.set_preset(Some(Preset::SvtAv1(6)));
        settings.set_parallelism(Some(3));
        let set = EncoderSettings::Simple {
            quality: 30,
            preset: Some(Preset::SvtAv1(6)),
            parallelism: Some(3),
        };
        assert_eq!(settings, set);
    }

    #[test]
    fn an_encoders_name_is_the_one_a_spec_writes() {
        for encoder in VideoEncoder::ALL {
            let written = serde_json::to_value(encoder).unwrap();
            assert_eq!(written, encoder.name());
        }
    }

    #[test]
    fn each_video_codec_has_its_names() {
        let names = VideoCodec::ALL.map(|c| (c.codec_id(), c.probe_name()));
        assert_eq!(names, [("V_MPEGH/ISO/HEVC", "hevc"), ("V_AV1", "av1")]);
        assert_eq!(VideoCodec::ALL.map(|c| c.to_string()), ["HEVC", "AV1"]);
    }

    #[test]
    fn a_tracks_codec_is_named_by_ffprobe_or_by_its_codec_id() {
        let crate::probe::Track::Video(mut video) = crate::testing::video(0) else {
            unreachable!("a video track");
        };
        let mut coded = |codec: &str, codec_id: Option<&str>| {
            video.common.codec = codec.to_owned();
            video.common.codec_id = codec_id.map(str::to_owned);
            VideoCodec::of(&video)
        };

        assert_eq!(coded("hevc", None), Some(VideoCodec::Hevc));
        assert_eq!(coded("av1", None), Some(VideoCodec::Av1));
        assert_eq!(coded("", Some("V_AV1")), Some(VideoCodec::Av1));
        assert_eq!(coded("h264", Some("V_MPEG4/ISO/AVC")), None);
    }

    #[test]
    fn each_encoder_has_its_ffmpeg_encoders_label_and_quality_scales() {
        let hevc = |encoder: VideoEncoder| {
            let scale = encoder.quality_scale(VideoCodec::Hevc);
            (
                encoder.ffmpeg_encoder(VideoCodec::Hevc),
                encoder.label(),
                scale.word,
                scale.range,
                scale.start,
            )
        };
        assert_eq!(
            VideoEncoder::ALL.map(hevc),
            [
                (Some("libx265"), "CPU", "CRF", 0..=51, 18),
                (Some("hevc_nvenc"), "NVENC", "CQ", 1..=51, 22),
                (Some("hevc_amf"), "AMF", "QP", 0..=51, 17),
                (Some("hevc_vulkan"), "Vulkan", "QP", 0..=51, 16),
                (Some("hevc_vaapi"), "VA-API", "QP", 1..=51, 17),
                (Some("hevc_qsv"), "Quick Sync", "ICQ", 1..=51, 14),
                (
                    Some("hevc_videotoolbox"),
                    "VideoToolbox",
                    "quality",
                    1..=100,
                    70
                ),
            ]
        );
        // only VideoToolbox's quality keeps more as it rises
        let higher = VideoEncoder::ALL.map(|e| e.quality_scale(VideoCodec::Hevc).higher_keeps_more);
        assert_eq!(higher, [false, false, false, false, false, false, true]);

        let av1 = |encoder: VideoEncoder| {
            let scale = encoder.quality_scale(VideoCodec::Av1);
            (
                encoder.ffmpeg_encoder(VideoCodec::Av1),
                scale.word,
                scale.range,
                scale.start,
            )
        };
        let [cpu, nvenc, amf, vulkan, vaapi, qsv, videotoolbox] = VideoEncoder::ALL.map(av1);
        assert_eq!(cpu, (Some("libsvtav1"), "CRF", 1..=63, 25));
        assert_eq!(nvenc, (Some("av1_nvenc"), "CQ", 1..=63, 26));
        assert_eq!(vaapi, (Some("av1_vaapi"), "ICQ", 1..=51, 17));
        assert_eq!(qsv, (Some("av1_qsv"), "ICQ", 1..=51, 17));
        for (ffmpeg_encoder, ..) in [amf, vulkan, videotoolbox] {
            assert_eq!(ffmpeg_encoder, None);
        }
    }

    #[test]
    fn a_gpus_av1_is_offered_where_it_was_tried_and_hevc_everywhere() {
        let offered_on = |platform| {
            let offered = |encoder: VideoEncoder| {
                VideoCodec::ALL.map(|codec| encoder.offered_on(codec, platform))
            };
            VideoEncoder::ALL.map(offered)
        };
        let hevc_alone = [true, false];
        let both = [true, true];

        let [cpu, nvenc, amf, vulkan, vaapi, qsv, videotoolbox] = offered_on(Platform::Windows);
        assert_eq!([cpu, nvenc, qsv], [both; 3]);
        assert_eq!([amf, vulkan, vaapi, videotoolbox], [hevc_alone; 4]);

        let [cpu, nvenc, amf, vulkan, vaapi, qsv, videotoolbox] = offered_on(Platform::Linux);
        assert_eq!([cpu, nvenc], [both; 2]);
        assert_eq!([amf, vulkan, vaapi, qsv, videotoolbox], [hevc_alone; 5]);

        let [cpu, rest @ ..] = offered_on(Platform::MacOs);
        assert_eq!(cpu, both);
        assert_eq!(rest, [hevc_alone; 6]);

        // an offered encode has an encoder
        for platform in Platform::ALL {
            for encoder in VideoEncoder::ALL {
                for codec in VideoCodec::ALL {
                    if encoder.offered_on(codec, platform) {
                        let has_encoder = encoder.ffmpeg_encoder(codec).is_some();
                        assert!(has_encoder, "{encoder:?} {codec:?} on {platform:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn each_encoder_lists_its_own_presets_from_the_fastest() {
        let named = |encoder: VideoEncoder, codec: VideoCodec| {
            let presets = encoder.presets(codec);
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
        assert_eq!(named(VideoEncoder::Cpu, VideoCodec::Hevc), x265);
        let svt_av1 = [
            "13", "12", "11", "10", "9", "8", "7", "6", "5", "4", "3", "2", "1", "0",
        ];
        assert_eq!(named(VideoEncoder::Cpu, VideoCodec::Av1), svt_av1);
        let nvenc = ["p1", "p2", "p3", "p4", "p5", "p6", "p7"];
        assert_eq!(named(VideoEncoder::Nvenc, VideoCodec::Hevc), nvenc);
        assert_eq!(named(VideoEncoder::Nvenc, VideoCodec::Av1), nvenc);
        assert!(named(VideoEncoder::Vulkan, VideoCodec::Hevc).is_empty());
        assert!(named(VideoEncoder::Qsv, VideoCodec::Av1).is_empty());

        let defaults = [
            VideoEncoder::Cpu.default_preset(VideoCodec::Hevc),
            VideoEncoder::Cpu.default_preset(VideoCodec::Av1),
            VideoEncoder::Nvenc.default_preset(VideoCodec::Hevc),
            VideoEncoder::Nvenc.default_preset(VideoCodec::Av1),
            VideoEncoder::Amf.default_preset(VideoCodec::Hevc),
        ];
        assert_eq!(
            defaults,
            [
                Some(Preset::X265(X265Preset::Slow)),
                Some(Preset::SvtAv1(4)),
                Some(Preset::Nvenc(NvencPreset::P7)),
                Some(Preset::Nvenc(NvencPreset::P7)),
                None
            ]
        );

        // a preset reads as it is written
        for encoder in VideoEncoder::ALL {
            for codec in VideoCodec::ALL {
                for preset in encoder.presets(codec) {
                    let json = serde_json::to_string(&preset).unwrap();
                    assert_eq!(serde_json::from_str::<Preset>(&json).unwrap(), preset);
                }
            }
        }
    }

    #[test]
    fn each_encoder_takes_the_pictures_it_keeps_as_they_are() {
        fn taken<'a>(codec: VideoCodec, formats: &[&'a str]) -> Vec<&'a str> {
            let taken = formats
                .iter()
                .filter(|format| VideoEncoder::Cpu.takes(codec, format));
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

        // a GPU encoder takes limited-range 4:2:0 at 8 and 10 bits alone
        let on_gpu = |formats: &[&'static str]| -> Vec<&'static str> {
            let nvenc_takes = |format: &&str| VideoEncoder::Nvenc.takes(VideoCodec::Hevc, format);
            formats.iter().copied().filter(nvenc_takes).collect()
        };
        assert_eq!(on_gpu(&layouts), ["yuv420p"]);
        assert_eq!(on_gpu(&deep), ["yuv420p10le"]);
        assert!(on_gpu(&full_range).is_empty());
        assert!(on_gpu(&never).is_empty());
    }

    #[test]
    fn a_gpu_encoder_takes_even_sides_up_to_8192() {
        let takes = |encoder: VideoEncoder, width, height| {
            encoder.takes_size(VideoCodec::Hevc, width, height, "yuv420p10le")
        };
        assert!(takes(VideoEncoder::Vulkan, 8192, 4320));
        assert!(!takes(VideoEncoder::Vulkan, 9000, 480));
        assert!(!takes(VideoEncoder::Vulkan, 1921, 1080));
        // x265 takes no side under 16 pixels. A GPU's own floor shows when
        // its encoder opens
        assert!(!takes(VideoEncoder::Cpu, 3840, 8));
        assert!(takes(VideoEncoder::Nvenc, 3840, 8));
    }

    const X265: CodecEncoder = CodecEncoder {
        encoder: VideoEncoder::Cpu,
        codec: VideoCodec::Hevc,
    };

    const NVENC: CodecEncoder = CodecEncoder {
        encoder: VideoEncoder::Nvenc,
        codec: VideoCodec::Hevc,
    };

    #[test]
    fn a_step_names_its_gpu_encoder_else_its_first() {
        let svt_av1 = CodecEncoder {
            encoder: VideoEncoder::Cpu,
            codec: VideoCodec::Av1,
        };

        assert_eq!(CodecEncoder::of_step([X265, NVENC]), Some(NVENC));
        assert_eq!(CodecEncoder::of_step([svt_av1, X265]), Some(svt_av1));
        assert_eq!(CodecEncoder::of_step([]), None);
    }

    #[test]
    fn only_a_gpu_encode_has_a_gpu_ffmpeg_encoder() {
        assert_eq!(NVENC.gpu_ffmpeg_encoder(), Some("hevc_nvenc"));
        assert_eq!(X265.gpu_ffmpeg_encoder(), None);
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
