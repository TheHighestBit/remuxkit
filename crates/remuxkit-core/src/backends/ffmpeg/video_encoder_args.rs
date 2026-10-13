use std::ffi::OsString;

use super::encode_args::{KNOWN_SITINGS, declared, known_siting};
use crate::probe::VideoTrack;
use crate::spec::{VideoEncode, VideoEncoder};

/// The name a GPU encode's run gives the device it encodes on
pub(super) const ENCODE_DEVICE: &str = "enc";

/// H.273's matrix coefficients 2, unspecified
const UNSPECIFIED_MATRIX: u8 = 2;

/// AMF's keyframe interval, in frames. AMF's own default is 30. At 250,
/// AMF's files came out 2 to 5 % smaller at the same QP
const AMF_KEYFRAME_INTERVAL: &str = "250";

/// The arguments that pick the encoder of `encode` and set its quality, its
/// preset and its profile. The encode is the output's `n`th video encode.
/// `ten_bit` says whether it encodes 10-bit frames
pub(super) fn encoder_args(encode: VideoEncode, ten_bit: bool, n: usize) -> Vec<String> {
    let VideoEncode {
        codec,
        encoder,
        quality,
        preset,
        ..
    } = encode;
    let ffmpeg_encoder = (encoder.ffmpeg_encoder(codec))
        .expect("validate refuses an encode by an encoder without the codec");
    let stream_option = |name: &str, value: &str| [format!("-{name}:v:{n}"), value.to_owned()];
    let quality = quality.to_string();
    let quality = quality.as_str();

    let mut args = vec![stream_option("c", ffmpeg_encoder)];
    match encoder {
        VideoEncoder::Cpu => args.push(stream_option("crf", quality)),
        // AQ stays off, as in the calibration against x265. `-s12m_tc 0`
        // stops NVENC writing a time code SEI from the source's time codes.
        // `hevc_metadata` fails to read that SEI
        VideoEncoder::Nvenc => args.extend([
            stream_option("tune", "hq"),
            stream_option("rc", "vbr"),
            stream_option("cq", quality),
            stream_option("b", "0"),
            stream_option("s12m_tc", "0"),
        ]),
        VideoEncoder::Amf => args.extend([
            stream_option("rc", "cqp"),
            stream_option("qp_i", quality),
            stream_option("qp_p", quality),
            stream_option("quality", "quality"),
            stream_option("g", AMF_KEYFRAME_INTERVAL),
        ]),
        // without `-qp`, ffmpeg's Vulkan encode runs at the driver's lowest
        // QP, whatever the log says. RADV before Mesa 26.1 takes its preset
        // from `-tune`
        VideoEncoder::Vulkan => args.extend([
            stream_option("rc_mode", "cqp"),
            stream_option("qp", quality),
            stream_option("quality", "0"),
            stream_option("tune", "hq"),
        ]),
        // TODO: ICQ on an Intel GPU, by the encode device's vendor
        VideoEncoder::Vaapi => args.extend([
            stream_option("rc_mode", "CQP"),
            stream_option("qp", quality),
        ]),
        VideoEncoder::Qsv => args.push(stream_option("global_quality", quality)),
        // without `-bf`, VideoToolbox writes I and P frames only.
        // `-allow_sw 0` refuses Apple's software encoder
        VideoEncoder::VideoToolbox => args.extend([
            stream_option("q", quality),
            stream_option("bf", "2"),
            stream_option("allow_sw", "0"),
        ]),
    }

    if let Some(preset) = preset {
        args.push(stream_option("preset", &preset.to_string()));
    }

    // AMF labels a 10-bit stream Main without `-profile`. The other GPU
    // encoders take the profile from the frames' format
    if encoder.on_gpu() {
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

/// The arguments that write the chroma siting and the matrix of `source`
/// into the stream of a GPU encode by `encoder`. The encode is the
/// output's `n`th video encode. Empty for a CPU encode.
///
/// NVENC, AMF, Quick Sync and VideoToolbox write no siting of their own. A
/// frame that ffmpeg converts to P010 has lost its siting.
/// `-chroma_sample_location` sets the siting in the encoder and in the
/// container. `hevc_metadata` writes the siting into the stream's
/// parameter sets. For a source with no declared matrix, the filter also
/// writes the matrix as unspecified. Every GPU encode is an HEVC encode
pub(super) fn gpu_colour_args(encoder: VideoEncoder, source: &VideoTrack, n: usize) -> Vec<String> {
    if !encoder.on_gpu() {
        return Vec::new();
    }

    let mut args = Vec::new();
    let mut fields = Vec::new();
    if let Some(siting) = known_siting(source) {
        args.extend([format!("-chroma_sample_location:v:{n}"), siting.to_owned()]);
        let siting_type = (KNOWN_SITINGS.iter())
            .position(|known| *known == siting)
            .expect("a known siting is listed");
        fields.push(format!("chroma_sample_loc_type={siting_type}"));
    }

    if declared(source, |colour| &colour.matrix).is_none() {
        fields.push(format!("matrix_coefficients={UNSPECIFIED_MATRIX}"));
    }

    // TODO: the pass writes AMF's siting and matrix into its parameter sets
    if !fields.is_empty() && goes_through_hevc_metadata(encoder) {
        let filter = format!("hevc_metadata={}", fields.join(":"));
        args.extend([format!("-bsf:v:{n}"), filter]);
    }

    args
}

/// Whether the stream of an encode by `encoder` goes through
/// `hevc_metadata`. `false` for a CPU encode and for AMF. AMF's extradata
/// holds its SPS ahead of its VPS. The filter fails to read that extradata
pub(super) fn goes_through_hevc_metadata(encoder: VideoEncoder) -> bool {
    encoder.on_gpu() && encoder != VideoEncoder::Amf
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
    use crate::probe::{BitstreamInfo, ColorInfo};
    use crate::spec::{NvencPreset, Preset, VideoCodec, X265Preset};

    fn hevc_encode(encoder: VideoEncoder, quality: u8, preset: Option<Preset>) -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Hevc,
            encoder,
            quality,
            preset,
            crop: None,
            scale: None,
            fel: None,
        }
    }

    /// `uhd_picture` at 10 bits, with a declared matrix and `siting`
    fn declared_picture(siting: Option<&str>) -> VideoTrack {
        let colour = ColorInfo {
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
        let args =
            |encoder, quality, preset| encoder_args(hevc_encode(encoder, quality, preset), true, 0);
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
                "-rc_mode:v:0", "CQP",
                "-qp:v:0", "17",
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
                "-profile:v:0", "main10",
            ]
        );

        // the encode's place among the output's video encodes tags each
        // argument
        let second = encoder_args(hevc_encode(VideoEncoder::Qsv, 20, None), true, 1);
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
            let args = encoder_args(nvenc, ten_bit, 0);
            let at = args.iter().position(|arg| arg == "-profile:v:0").unwrap();
            args[at + 1].clone()
        };
        assert_eq!(profile(false), "main");
        assert_eq!(profile(true), "main10");
    }

    #[test]
    fn a_gpu_encode_writes_the_sources_siting_and_an_undeclared_matrix_into_its_stream() {
        let topleft = declared_picture(Some("topleft"));
        assert_eq!(
            gpu_colour_args(VideoEncoder::Vulkan, &topleft, 1),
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
            let args = gpu_colour_args(VideoEncoder::Vulkan, &declared_picture(Some(siting)), 0);
            let filter = format!("hevc_metadata=chroma_sample_loc_type={number}");
            assert_eq!(args[3], filter, "{siting}");
        }

        // a matrix the stream declares is enough
        let stream_matrix = VideoTrack {
            color: ColorInfo::default(),
            bitstream: Some(BitstreamInfo {
                color: ColorInfo {
                    matrix: Some("bt2020nc".to_owned()),
                    ..ColorInfo::default()
                },
                ..BitstreamInfo::default()
            }),
            ..declared_picture(None)
        };
        assert!(gpu_colour_args(VideoEncoder::Vulkan, &stream_matrix, 0).is_empty());

        let undeclared = VideoTrack {
            color: ColorInfo {
                matrix: Some("unknown".to_owned()),
                ..ColorInfo::default()
            },
            chroma_location: Some("left".to_owned()),
            ..uhd_picture()
        };
        assert_eq!(
            gpu_colour_args(VideoEncoder::Vulkan, &undeclared, 0),
            [
                "-chroma_sample_location:v:0",
                "left",
                "-bsf:v:0",
                "hevc_metadata=chroma_sample_loc_type=0:matrix_coefficients=2",
            ]
        );
        let unsited = VideoTrack {
            chroma_location: Some("unspecified".to_owned()),
            ..undeclared.clone()
        };
        assert_eq!(
            gpu_colour_args(VideoEncoder::Vulkan, &unsited, 0),
            ["-bsf:v:0", "hevc_metadata=matrix_coefficients=2"]
        );

        // AMF's extradata stops the filter
        assert_eq!(
            gpu_colour_args(VideoEncoder::Amf, &undeclared, 0),
            ["-chroma_sample_location:v:0", "left"]
        );

        // x265 writes both itself
        assert!(gpu_colour_args(VideoEncoder::Cpu, &undeclared, 0).is_empty());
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
}
