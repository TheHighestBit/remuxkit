use std::ffi::OsString;

use hevc_parser::hevc::NAL_UNSPEC62;

use super::encode_args::{av1_siting, encode_siting, h265_siting};
use crate::gpu_stream::{UNSPECIFIED_COLOUR, UnspecifiedColour};
use crate::probe::VideoTrack;
use crate::spec::{CodecEncoder, VideoCodec, VideoEncode, VideoEncoder};

/// The name a GPU encode's run gives the device it encodes on
pub(super) const ENCODE_DEVICE: &str = "enc";

/// The keyframe interval, in frames, that AMF and VideoToolbox are given.
/// AMF's own default is 30. VideoToolbox takes ffmpeg's default of 12.
/// At 250, AMF's files came out 2 to 5 % smaller at the same QP
const KEYFRAME_INTERVAL: &str = "250";

/// The keyframe interval, in frames, that Quick Sync's AV1 is given. Left
/// to choose, it takes the driver's, 248 on an Arrow Lake GPU. Pinned, it
/// holds on every driver, and matches ffmpeg's default for Quick Sync's
/// HEVC
const QSV_AV1_KEYFRAME_INTERVAL: &str = "248";

/// A bitstream filter that writes the siting and the undeclared colour
/// values into a GPU encode's stream, with the names it gives them
struct MetadataFilter {
    name: &'static str,
    siting: &'static str,
    /// The names of the primaries, the transfer and the matrix, in the
    /// order of `UnspecifiedColour::in_vui_order`
    colour: [&'static str; 3],
}

/// The filter of HEVC's parameter sets
const HEVC_METADATA: MetadataFilter = MetadataFilter {
    name: "hevc_metadata",
    siting: "chroma_sample_loc_type",
    colour: [
        "colour_primaries",
        "transfer_characteristics",
        "matrix_coefficients",
    ],
};

/// The filter of AV1's sequence headers
const AV1_METADATA: MetadataFilter = MetadataFilter {
    name: "av1_metadata",
    siting: "chroma_sample_position",
    colour: [
        "color_primaries",
        "transfer_characteristics",
        "matrix_coefficients",
    ],
};

/// Each HEVC level's `general_level_idc`, its largest picture in luma
/// samples and its most luma samples a second (H.265 tables A.8 and A.9).
/// The rows run from the lowest level to the highest
const HEVC_LEVELS: [(u8, u64, u64); 13] = [
    (30, 36_864, 552_960),
    (60, 122_880, 3_686_400),
    (63, 245_760, 7_372_800),
    (90, 552_960, 16_588_800),
    (93, 983_040, 33_177_600),
    (120, 2_228_224, 66_846_720),
    (123, 2_228_224, 133_693_440),
    (150, 8_912_896, 267_386_880),
    (153, 8_912_896, 534_773_760),
    (156, 8_912_896, 1_069_547_520),
    (180, 35_651_584, 1_069_547_520),
    (183, 35_651_584, 2_139_095_040),
    (186, 35_651_584, 4_278_190_080),
];

/// The arguments that pick the encoder of `encode` and set its quality, its
/// preset, SVT-AV1's level of parallelism and an HEVC profile. The encode is
/// the output's `n`th video encode.
/// `ten_bit` says whether it encodes 10-bit frames. `level` is the HEVC
/// level of the encoded picture, from [`encode_level`]. Only AMF is given
/// `level`
pub(super) fn encoder_args(
    encode: VideoEncode,
    ten_bit: bool,
    level: Option<u8>,
    n: usize,
) -> Vec<String> {
    let VideoEncode {
        codec,
        encoder,
        quality,
        preset,
        parallelism,
        ..
    } = encode;
    // the plan compiles a spec before validate refuses an encoder without
    // the codec. The CPU's encoder of the codec then goes into arguments
    // that no job runs
    let ffmpeg_encoder = (encoder.ffmpeg_encoder(codec))
        .or_else(|| VideoEncoder::Cpu.ffmpeg_encoder(codec))
        .expect("the CPU encodes every codec");
    let stream_option = |name: &str, value: &str| [format!("-{name}:v:{n}"), value.to_owned()];
    let quality = quality.to_string();
    let quality = quality.as_str();

    let mut args = vec![stream_option("c", ffmpeg_encoder)];
    match (encoder, codec) {
        (VideoEncoder::Cpu, _) => args.push(stream_option("crf", quality)),
        // AQ stays off, as in the calibration against x265. `-s12m_tc 0`
        // stops NVENC writing a time code SEI from the source's time codes.
        // `hevc_metadata` fails to read that SEI
        (VideoEncoder::Nvenc, _) => args.extend([
            stream_option("tune", "hq"),
            stream_option("rc", "vbr"),
            stream_option("cq", quality),
            stream_option("b", "0"),
            stream_option("s12m_tc", "0"),
        ]),
        (VideoEncoder::Amf, _) => {
            args.extend([
                stream_option("rc", "cqp"),
                stream_option("qp_i", quality),
                stream_option("qp_p", quality),
                stream_option("quality", "quality"),
                stream_option("g", KEYFRAME_INTERVAL),
            ]);
            // left to choose, AMF wrote level 5.2 into a 4K stream of 24 frames a
            // second. A television then showed neither the stream's Dolby
            // Vision nor its HDR10+
            if let Some(level) = level {
                args.push(stream_option("level", &level.to_string()));
            }
        }
        // without `-qp`, ffmpeg's Vulkan encode runs at the driver's lowest
        // QP, whatever the log says. RADV before Mesa 26.1 takes its preset
        // from `-tune`
        (VideoEncoder::Vulkan, _) => args.extend([
            stream_option("rc_mode", "cqp"),
            stream_option("qp", quality),
            stream_option("quality", "0"),
            stream_option("tune", "hq"),
        ]),
        // without `-rc_mode` and `-qp`, VA-API reads `-global_quality` as
        // an ICQ where the driver has ICQ, as Intel's does. Other drivers
        // read it as a constant QP
        (VideoEncoder::Vaapi | VideoEncoder::Qsv, VideoCodec::Hevc) => {
            args.push(stream_option("global_quality", quality));
        }
        // a driver without ICQ then fails to open, rather than read the
        // number as AV1's q-index of 0 to 255
        (VideoEncoder::Vaapi, VideoCodec::Av1) => args.extend([
            stream_option("rc_mode", "ICQ"),
            stream_option("global_quality", quality),
        ]),
        (VideoEncoder::Qsv, VideoCodec::Av1) => args.extend([
            stream_option("global_quality", quality),
            stream_option("g", QSV_AV1_KEYFRAME_INTERVAL),
        ]),
        // without `-bf`, VideoToolbox writes I and P frames only.
        // `-allow_sw 0` refuses Apple's software encoder
        (VideoEncoder::VideoToolbox, _) => args.extend([
            stream_option("q", quality),
            stream_option("bf", "2"),
            stream_option("allow_sw", "0"),
            stream_option("g", KEYFRAME_INTERVAL),
        ]),
    }

    if let Some(preset) = preset {
        args.push(stream_option("preset", &preset.to_string()));
    }
    // ffmpeg's libsvtav1 has no option of its own for the level, so it
    // goes in `-svtav1-params`
    if let Some(level) = parallelism.filter(|_| encoder.takes_parallelism(codec)) {
        args.push(stream_option("svtav1-params", &format!("lp={level}")));
    }

    // AMF labels a 10-bit stream Main without `-profile`. The other GPU
    // encoders take the profile from the frames' format. Every GPU encoder
    // picks AV1's Main itself. Quick Sync's and VA-API's AV1 take no
    // `main10`, and NVENC's AV1 takes no `main`
    if encoder.on_gpu() && codec == VideoCodec::Hevc {
        let profile = if ten_bit { "main10" } else { "main" };
        args.push(stream_option("profile", profile));
    }

    args.into_iter().flatten().collect()
}

/// The filters that run last in a GPU encode by `encoder`, after the crop
/// and the scale. They convert the frames to the pixel format the encoder
/// takes, 10-bit when `ten_bit` is set. Left to choose, ffmpeg picks one
/// of the encoder's formats. AMF then wrote a 4:2:2 picture as 8-bit
/// 4:2:0. An encoder that takes its frames in the GPU's memory also gets
/// `hwupload`. Empty for a CPU encode
pub(super) fn gpu_frame_filters(encoder: VideoEncoder, ten_bit: bool) -> Vec<String> {
    if !encoder.on_gpu() {
        return Vec::new();
    }

    let format = if ten_bit { "p010le" } else { "nv12" };
    let mut filters = vec![format!("format={format}")];
    if takes_frames_in_gpu_memory(encoder) {
        filters.push("hwupload".to_owned());
    }

    filters
}

/// The arguments that write the chroma siting of `source` into the stream
/// of `encode`. The encode is the output's `n`th video encode. A GPU
/// encode's arguments also declare the colour values `source` leaves
/// undeclared as unspecified. They take VideoToolbox's own RPUs out of
/// its stream.
///
/// A frame that ffmpeg converts from P010 has lost its siting. A frame a
/// GPU decoded is such a frame. `-chroma_sample_location` sets the siting
/// in the encoder and in the container. x265 and SVT-AV1 write it into the
/// stream. NVENC, AMF, Quick Sync and VideoToolbox write no siting of their
/// own. `hevc_metadata` writes the siting and the unspecified values into
/// a GPU encode's parameter sets. The pass writes AMF's. `av1_metadata`
/// writes them into a GPU encode's AV1 sequence headers
pub(super) fn stream_metadata_args(
    encode: VideoEncode,
    source: &VideoTrack,
    n: usize,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(siting) = encode_siting(encode, source) {
        args.extend([format!("-chroma_sample_location:v:{n}"), siting.to_owned()]);
    }

    let encoder = encode.encoder;
    if !encoder.on_gpu() {
        return args;
    }

    let mut filters = Vec::new();
    // VideoToolbox writes RPUs of its own into an HLG stream. A carried
    // RPU would then be the frame's second
    if encoder == VideoEncoder::VideoToolbox && encode.codec == VideoCodec::Hevc {
        filters.push(format!("filter_units=remove_types={NAL_UNSPEC62}"));
    }

    let (filter, siting) = match encode.codec {
        VideoCodec::Hevc => (HEVC_METADATA, h265_siting(source)),
        VideoCodec::Av1 => (AV1_METADATA, av1_siting(source)),
    };
    let mut fields = Vec::new();
    if let Some(siting) = siting {
        fields.push(format!("{}={siting}", filter.siting));
    }

    let unspecified = UnspecifiedColour::of(source).in_vui_order();
    let unspecified_fields = (filter.colour.into_iter().zip(unspecified))
        .filter(|&(_, unspecified)| unspecified)
        .map(|(field, _)| format!("{field}={UNSPECIFIED_COLOUR}"));
    fields.extend(unspecified_fields);

    // AMF's stream does not go through `hevc_metadata`
    let goes_through_filter = match encode.codec {
        VideoCodec::Hevc => goes_through_hevc_metadata(encode),
        VideoCodec::Av1 => true,
    };
    if !fields.is_empty() && goes_through_filter {
        filters.push(format!("{}={}", filter.name, fields.join(":")));
    }

    if !filters.is_empty() {
        args.extend([format!("-bsf:v:{n}"), filters.join(",")]);
    }

    args
}

/// Whether the stream of `encode` goes through `hevc_metadata`. `true` for
/// a GPU encode of HEVC, but AMF's. AMF's extradata holds its SPS ahead of
/// its VPS. The filter fails to read that extradata
pub(crate) fn goes_through_hevc_metadata(encode: VideoEncode) -> bool {
    let encoder = encode.encoder;

    encode.codec == VideoCodec::Hevc && encoder.on_gpu() && encoder != VideoEncoder::Amf
}

/// The arguments ahead of a run's input that open the GPU the run's
/// `encoder` encodes on. `init` holds the device's `-init_hw_device`
/// arguments. They name the device [`ENCODE_DEVICE`]. An encoder that
/// takes its frames in the GPU's memory also gets `-filter_hw_device`.
/// That option names the device the `hwupload` filter copies the frames
/// to. ffmpeg takes it once a run
pub(super) fn device_args(encoder: VideoEncoder, init: &[String]) -> Vec<OsString> {
    let mut args: Vec<OsString> = init.iter().map(OsString::from).collect();
    if takes_frames_in_gpu_memory(encoder) {
        args.extend(["-filter_hw_device", ENCODE_DEVICE].map(OsString::from));
    }

    args
}

/// The HEVC level an encode of `source` needs, as `general_level_idc`.
/// The level's largest bit rate is not checked. Without a VBV, nothing
/// keeps an encode's bit rate under it. `None` when the frame rate is
/// unknown, and for a picture past level 6.2
pub(super) fn encode_level(encode: VideoEncode, source: &VideoTrack) -> Option<u8> {
    let (width, height) = source.shown_size();
    let (width, height) = encode.picture_size(width, height);
    let frame_rate = source.frame_rate?.to_f64()?;

    hevc_level(width, height, frame_rate)
}

/// The lowest HEVC level that allows a `width` by `height` picture at
/// `frame_rate` frames a second, as `general_level_idc`. Neither side of
/// the picture may be longer than the square root of eight times the
/// level's largest picture (H.265 A.4.1)
fn hevc_level(width: u32, height: u32, frame_rate: f64) -> Option<u8> {
    let samples = u64::from(width) * u64::from(height);
    let samples_a_second = samples as f64 * frame_rate;
    let longest_side = f64::from(width.max(height));

    (HEVC_LEVELS.iter())
        .find(|&&(_, max_samples, max_samples_a_second)| {
            samples <= max_samples
                && longest_side <= (8.0 * max_samples as f64).sqrt()
                && samples_a_second <= max_samples_a_second as f64
        })
        .map(|&(level, _, _)| level)
}

/// Whether `encoder` writes its stream's header only with its first
/// packet. Quick Sync's AV1 has no sequence header when it opens
pub(super) fn writes_header_late(encoder: CodecEncoder) -> bool {
    (encoder.encoder, encoder.codec) == (VideoEncoder::Qsv, VideoCodec::Av1)
}

/// Whether `encoder` takes its frames in the GPU's memory
fn takes_frames_in_gpu_memory(encoder: VideoEncoder) -> bool {
    matches!(encoder, VideoEncoder::Vulkan | VideoEncoder::Vaapi)
}

/// Whether a GPU encode of `source` encodes 10-bit frames. Only an 8-bit
/// 4:2:0 picture is encoded at 8 bits. A picture of an unknown format is
/// encoded at 10 bits. An 8-bit picture loses nothing at 10 bits
pub(super) fn encodes_10_bits(source: &VideoTrack) -> bool {
    source.pix_fmt.as_deref() != Some("yuv420p")
}

#[cfg(test)]
mod tests {
    use super::super::encode_args::tests::uhd_picture;
    use super::*;
    use crate::probe::{BitstreamInfo, ColorInfo, Rational};
    use crate::spec::{NvencPreset, Preset, ScaleToFit, X265Preset};

    fn hevc_encode(encoder: VideoEncoder, quality: u8, preset: Option<Preset>) -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Hevc,
            encoder,
            quality,
            preset,
            crop: None,
            scale: None,
            fel: None,
            parallelism: None,
        }
    }

    fn av1_encode(encoder: VideoEncoder, quality: u8, preset: Option<Preset>) -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Av1,
            ..hevc_encode(encoder, quality, preset)
        }
    }

    /// `uhd_picture` at 10 bits, with declared colour and `siting`
    fn declared_picture(siting: Option<&str>) -> VideoTrack {
        let colour = ColorInfo {
            primaries: Some("bt2020".to_owned()),
            transfer: Some("smpte2084".to_owned()),
            matrix: Some("bt2020nc".to_owned()),
            ..ColorInfo::default()
        };
        VideoTrack {
            pix_fmt: Some("yuv420p10le".to_owned()),
            color: colour,
            chroma_location: siting.map(str::to_owned),
            ..uhd_picture()
        }
    }

    #[test]
    fn each_encoder_takes_its_quality_and_preset_its_own_way() {
        let args = |encoder, quality, preset| {
            encoder_args(hevc_encode(encoder, quality, preset), true, None, 0)
        };
        let slow = Some(Preset::X265(X265Preset::Slow));
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));

        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Cpu, 18, slow),
            ["-c:v:0", "libx265", "-crf:v:0", "18", "-preset:v:0", "slow"]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Nvenc, 22, p7),
            [
                "-c:v:0", "hevc_nvenc",
                "-tune:v:0", "hq",
                "-rc:v:0", "vbr",
                "-cq:v:0", "22",
                "-b:v:0", "0",
                "-s12m_tc:v:0", "0",
                "-preset:v:0", "p7",
                "-profile:v:0", "main10",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Amf, 17, None),
            [
                "-c:v:0", "hevc_amf",
                "-rc:v:0", "cqp",
                "-qp_i:v:0", "17",
                "-qp_p:v:0", "17",
                "-quality:v:0", "quality",
                "-g:v:0", "250",
                "-profile:v:0", "main10",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Vulkan, 16, None),
            [
                "-c:v:0", "hevc_vulkan",
                "-rc_mode:v:0", "cqp",
                "-qp:v:0", "16",
                "-quality:v:0", "0",
                "-tune:v:0", "hq",
                "-profile:v:0", "main10",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Vaapi, 17, None),
            [
                "-c:v:0", "hevc_vaapi",
                "-global_quality:v:0", "17",
                "-profile:v:0", "main10",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Qsv, 20, None),
            [
                "-c:v:0", "hevc_qsv",
                "-global_quality:v:0", "20",
                "-profile:v:0", "main10",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::VideoToolbox, 70, None),
            [
                "-c:v:0", "hevc_videotoolbox",
                "-q:v:0", "70",
                "-bf:v:0", "2",
                "-allow_sw:v:0", "0",
                "-g:v:0", "250",
                "-profile:v:0", "main10",
            ]
        );

        // the encode's place among the output's video encodes tags each
        // argument
        let second = encoder_args(hevc_encode(VideoEncoder::Qsv, 20, None), true, None, 1);
        assert_eq!(second[..2], ["-c:v:1", "hevc_qsv"]);
    }

    #[test]
    fn a_gpu_encode_pins_the_frames_depth_and_uploads_them_where_its_encoder_needs() {
        let deep = declared_picture(None);
        let eight_bit = VideoTrack {
            pix_fmt: Some("yuv420p".to_owned()),
            ..declared_picture(None)
        };
        let unknown = VideoTrack {
            pix_fmt: None,
            ..declared_picture(None)
        };

        assert!(encodes_10_bits(&deep) && encodes_10_bits(&unknown));
        assert!(!encodes_10_bits(&eight_bit));

        assert_eq!(
            gpu_frame_filters(VideoEncoder::Nvenc, true),
            ["format=p010le"]
        );
        assert_eq!(gpu_frame_filters(VideoEncoder::Amf, false), ["format=nv12"]);
        for uploading in [VideoEncoder::Vulkan, VideoEncoder::Vaapi] {
            assert_eq!(
                gpu_frame_filters(uploading, true),
                ["format=p010le", "hwupload"]
            );
        }
        assert!(gpu_frame_filters(VideoEncoder::Cpu, true).is_empty());

        // an 8-bit picture is encoded as Main
        let nvenc = hevc_encode(
            VideoEncoder::Nvenc,
            22,
            Some(Preset::Nvenc(NvencPreset::P7)),
        );
        let profile = |ten_bit| {
            let args = encoder_args(nvenc, ten_bit, None, 0);
            let at = args.iter().position(|arg| arg == "-profile:v:0").unwrap();
            args[at + 1].clone()
        };
        assert_eq!(profile(false), "main");
        assert_eq!(profile(true), "main10");
    }

    #[test]
    fn an_encode_writes_the_sources_siting_and_a_gpu_encode_its_undeclared_colour() {
        let args = |encoder, source: &VideoTrack, n| {
            stream_metadata_args(hevc_encode(encoder, 22, None), source, n)
        };
        let topleft = declared_picture(Some("topleft"));
        assert_eq!(
            args(VideoEncoder::Vulkan, &topleft, 1),
            [
                "-chroma_sample_location:v:1",
                "topleft",
                "-bsf:v:1",
                "hevc_metadata=chroma_sample_loc_type=2",
            ]
        );
        // each siting's chroma_sample_loc_type in H.265
        let h265 = [
            ("left", 0),
            ("center", 1),
            ("topleft", 2),
            ("top", 3),
            ("bottomleft", 4),
            ("bottom", 5),
        ];
        for (siting, number) in h265 {
            let written = args(VideoEncoder::Vulkan, &declared_picture(Some(siting)), 0);
            let filter = format!("hevc_metadata=chroma_sample_loc_type={number}");
            assert_eq!(written[3], filter, "{siting}");
        }

        // colour the stream declares is enough
        let stream_colour = VideoTrack {
            color: ColorInfo::default(),
            bitstream: Some(BitstreamInfo {
                color: declared_picture(None).color,
                ..BitstreamInfo::default()
            }),
            ..declared_picture(None)
        };
        assert!(args(VideoEncoder::Vulkan, &stream_colour, 0).is_empty());

        let undeclared = VideoTrack {
            color: ColorInfo {
                matrix: Some("unknown".to_owned()),
                ..ColorInfo::default()
            },
            chroma_location: Some("left".to_owned()),
            ..uhd_picture()
        };
        assert_eq!(
            args(VideoEncoder::Vulkan, &undeclared, 0),
            [
                "-chroma_sample_location:v:0",
                "left",
                "-bsf:v:0",
                "hevc_metadata=chroma_sample_loc_type=0:colour_primaries=2:\
                 transfer_characteristics=2:matrix_coefficients=2",
            ]
        );
        let unsited = VideoTrack {
            chroma_location: Some("unspecified".to_owned()),
            color: ColorInfo {
                primaries: Some("bt709".to_owned()),
                transfer: Some("bt709".to_owned()),
                ..ColorInfo::default()
            },
            ..undeclared.clone()
        };
        assert_eq!(
            args(VideoEncoder::Vulkan, &unsited, 0),
            ["-bsf:v:0", "hevc_metadata=matrix_coefficients=2"]
        );

        // AMF's extradata stops the filter
        assert_eq!(
            args(VideoEncoder::Amf, &undeclared, 0),
            ["-chroma_sample_location:v:0", "left"]
        );

        // x265 writes the siting itself, and declares no colour of its own
        assert_eq!(
            args(VideoEncoder::Cpu, &undeclared, 0),
            ["-chroma_sample_location:v:0", "left"]
        );
    }

    #[test]
    fn a_gpu_encode_of_av1_writes_its_siting_and_undeclared_colour_through_av1_metadata() {
        let args = |encoder, source: &VideoTrack| {
            stream_metadata_args(av1_encode(encoder, 18, None), source, 0)
        };
        let qsv = VideoEncoder::Qsv;
        assert_eq!(
            args(qsv, &declared_picture(Some("topleft"))),
            [
                "-chroma_sample_location:v:0",
                "topleft",
                "-bsf:v:0",
                "av1_metadata=chroma_sample_position=2",
            ]
        );
        assert_eq!(
            args(qsv, &declared_picture(Some("left")))[3],
            "av1_metadata=chroma_sample_position=1"
        );
        // AV1 has no value for the other sitings. The encoder's 0, unknown,
        // stays
        for siting in ["center", "top", "bottomleft", "bottom", "unspecified"] {
            let written = args(qsv, &declared_picture(Some(siting)));
            assert!(written.is_empty(), "{siting}: {written:?}");
        }

        let undeclared = VideoTrack {
            color: ColorInfo {
                primaries: Some("bt2020".to_owned()),
                ..ColorInfo::default()
            },
            chroma_location: Some("topleft".to_owned()),
            ..uhd_picture()
        };
        for encoder in [VideoEncoder::Qsv, VideoEncoder::Nvenc, VideoEncoder::Vaapi] {
            assert_eq!(
                args(encoder, &undeclared),
                [
                    "-chroma_sample_location:v:0",
                    "topleft",
                    "-bsf:v:0",
                    "av1_metadata=chroma_sample_position=2:\
                     transfer_characteristics=2:matrix_coefficients=2",
                ],
                "{encoder:?}"
            );
        }

        // SVT-AV1 writes the siting itself
        assert_eq!(
            args(VideoEncoder::Cpu, &undeclared),
            ["-chroma_sample_location:v:0", "topleft"]
        );
    }

    #[test]
    fn videotoolboxs_own_rpus_are_taken_out_of_its_stream() {
        let encode = hevc_encode(VideoEncoder::VideoToolbox, 70, None);
        assert_eq!(
            stream_metadata_args(encode, &declared_picture(Some("topleft")), 0),
            [
                "-chroma_sample_location:v:0",
                "topleft",
                "-bsf:v:0",
                "filter_units=remove_types=62,hevc_metadata=chroma_sample_loc_type=2",
            ]
        );
        assert_eq!(
            stream_metadata_args(encode, &declared_picture(None), 0),
            ["-bsf:v:0", "filter_units=remove_types=62"]
        );
    }

    #[test]
    fn a_run_opens_its_device_and_names_it_once_for_the_uploads() {
        let init = ["-init_hw_device", "vulkan=enc:0"].map(str::to_owned);
        assert_eq!(
            device_args(VideoEncoder::Vulkan, &init),
            [
                "-init_hw_device",
                "vulkan=enc:0",
                "-filter_hw_device",
                "enc"
            ]
        );
        let init = ["-init_hw_device", "d3d11va=enc:1"].map(str::to_owned);
        assert_eq!(
            device_args(VideoEncoder::Amf, &init),
            ["-init_hw_device", "d3d11va=enc:1"]
        );
    }

    #[test]
    fn svt_av1_takes_its_level_of_parallelism_among_its_own_options() {
        let preset_4 = Some(Preset::SvtAv1(4));
        let svt_av1 = |parallelism| VideoEncode {
            parallelism,
            ..av1_encode(VideoEncoder::Cpu, 25, preset_4)
        };
        #[rustfmt::skip]
        assert_eq!(
            encoder_args(svt_av1(Some(3)), true, None, 0),
            [
                "-c:v:0", "libsvtav1",
                "-crf:v:0", "25",
                "-preset:v:0", "4",
                "-svtav1-params:v:0", "lp=3",
            ]
        );
        // without a level, SVT-AV1 picks its own
        let own = encoder_args(svt_av1(None), true, None, 0);
        assert!(
            !own.iter().any(|arg| arg.starts_with("-svtav1-params")),
            "{own:?}"
        );
    }

    #[test]
    fn an_encoder_without_the_codec_gets_arguments_no_job_runs() {
        // validate refuses it after the plan compiles it
        let av1_on_amf = av1_encode(VideoEncoder::Amf, 17, None);
        let args = encoder_args(av1_on_amf, true, None, 0);
        assert_eq!(args[..2], ["-c:v:0", "libsvtav1"]);
    }

    #[test]
    fn each_gpu_encoder_of_av1_takes_its_own_arguments_and_no_profile() {
        let args = |encoder, quality, preset, ten_bit| {
            encoder_args(av1_encode(encoder, quality, preset), ten_bit, None, 0)
        };
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));

        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Qsv, 18, None, true),
            [
                "-c:v:0", "av1_qsv",
                "-global_quality:v:0", "18",
                "-g:v:0", "248",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Nvenc, 27, p7, false),
            [
                "-c:v:0", "av1_nvenc",
                "-tune:v:0", "hq",
                "-rc:v:0", "vbr",
                "-cq:v:0", "27",
                "-b:v:0", "0",
                "-s12m_tc:v:0", "0",
                "-preset:v:0", "p7",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Vaapi, 18, None, true),
            [
                "-c:v:0", "av1_vaapi",
                "-rc_mode:v:0", "ICQ",
                "-global_quality:v:0", "18",
            ]
        );

        // VA-API's HEVC keeps the mode the driver picks
        let hevc = encoder_args(hevc_encode(VideoEncoder::Vaapi, 17, None), true, None, 0);
        assert!(!hevc.iter().any(|arg| arg.starts_with("-rc_mode")));
    }

    #[test]
    fn a_picture_takes_the_lowest_level_whose_size_and_rate_hold_it() {
        let film = 24000.0 / 1001.0;
        assert_eq!(hevc_level(3840, 2160, film), Some(150));
        assert_eq!(hevc_level(3840, 2160, 60.0), Some(153));
        assert_eq!(hevc_level(1920, 1080, film), Some(120));
        assert_eq!(hevc_level(1920, 1080, 60.0), Some(123));
        assert_eq!(hevc_level(7680, 4320, film), Some(180));
        // a side of 8448 is past level 5's longest side of 8444
        assert_eq!(hevc_level(8448, 64, film), Some(180));
        assert_eq!(hevc_level(17000, 17000, film), None);
    }

    #[test]
    fn amf_is_given_the_level_of_the_encoded_picture() {
        let source = VideoTrack {
            frame_rate: Some(Rational {
                num: 24000,
                den: 1001,
            }),
            ..uhd_picture()
        };
        let amf = hevc_encode(VideoEncoder::Amf, 17, None);
        assert_eq!(encode_level(amf, &source), Some(150));
        let full_hd = VideoEncode {
            scale: Some(ScaleToFit {
                width: 1920,
                height: 1080,
            }),
            ..amf
        };
        assert_eq!(encode_level(full_hd, &source), Some(120));
        let unknown_rate = VideoTrack {
            frame_rate: None,
            ..source
        };
        assert_eq!(encode_level(amf, &unknown_rate), None);

        let args = encoder_args(amf, true, Some(150), 0);
        assert!(args.windows(2).any(|pair| pair == ["-level:v:0", "150"]));
        // the other encoders choose a level that fits
        let nvenc = hevc_encode(VideoEncoder::Nvenc, 22, None);
        let args = encoder_args(nvenc, true, Some(150), 0);
        assert!(!args.iter().any(|arg| arg.starts_with("-level")));
    }
}
