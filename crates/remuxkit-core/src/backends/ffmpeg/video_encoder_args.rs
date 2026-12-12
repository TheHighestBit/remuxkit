use std::ffi::OsString;

use hevc_parser::hevc::NAL_UNSPEC62;

use super::encode_args::{av1_siting, encode_siting, h265_siting};
use crate::encoder_parameters::{Reach, table_of};
use crate::gpu_stream::{UNSPECIFIED_COLOUR, UnspecifiedColour};
use crate::probe::{Rational, VideoTrack};
use crate::spec::{CodecEncoder, VideoCodec, VideoEncode, VideoEncoder};
use crate::static_hdr10::{
    CHROMATICITY_STEPS_PER_UNIT, LUMINANCE_STEPS_PER_NIT, MasteringDisplay, StaticHdr10, in_steps,
};

/// The name a GPU encode's run gives the device it encodes on
pub(super) const ENCODE_DEVICE: &str = "enc";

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

/// The arguments that pick the encoder of `encode` and give it the
/// encode's parameters that are ffmpeg options. The encode is the output's
/// `n`th video encode. [`cpu_encoder_params`] gives the CPU's encoder the
/// parameters of its library.
/// `ten_bit` says whether it encodes 10-bit frames. `level` is the HEVC
/// level of the encoded picture, from [`encode_level`]. Only AMF is given
/// `level`, and only when the encode's parameters hold none
pub(super) fn encoder_args(
    encode: &VideoEncode,
    ten_bit: bool,
    level: Option<u8>,
    n: usize,
) -> Vec<String> {
    let (codec, encoder) = (encode.codec, encode.encoder);
    // the plan compiles a spec before validate refuses an encoder without
    // the codec. The CPU's encoder of the codec then goes into arguments
    // that no job runs
    let ffmpeg_encoder = (encoder.ffmpeg_encoder(codec))
        .or_else(|| VideoEncoder::Cpu.ffmpeg_encoder(codec))
        .expect("the CPU encodes every codec");
    let stream_option = |name: &str, value: &str| [format!("-{name}:v:{n}"), value.to_owned()];
    let parameters = encode.parameters();

    let mut args = vec![stream_option("c", ffmpeg_encoder)];
    // `-s12m_tc 0` stops NVENC writing a time code SEI from the source's
    // time codes. `hevc_metadata` fails to read that SEI
    if encoder == VideoEncoder::Nvenc {
        args.push(stream_option("s12m_tc", "0"));
    }

    // `-allow_sw 0` refuses Apple's software encoder
    if encoder == VideoEncoder::VideoToolbox {
        args.push(stream_option("allow_sw", "0"));
    }

    // AMF labels a 10-bit stream Main without `-profile`. The other GPU
    // encoders take the profile from the frames' format. Every GPU encoder
    // picks AV1's Main itself. Quick Sync's and VA-API's AV1 take no
    // `main10`, and NVENC's AV1 takes no `main`
    if encoder.on_gpu() && codec == VideoCodec::Hevc {
        let profile = if ten_bit { "main10" } else { "main" };
        args.push(stream_option("profile", profile));
    }

    // left to choose, AMF wrote level 5.2 into a 4K stream of 24 frames a
    // second. A television then showed neither the stream's Dolby Vision
    // nor its HDR10+
    if encoder == VideoEncoder::Amf
        && parameters.value_of("level").is_none()
        && let Some(level) = level
    {
        args.push(stream_option("level", &level.to_string()));
    }

    let ffmpeg_options = (parameters.iter())
        .filter(|parameter| reach_of(codec, encoder, &parameter.name) == Reach::Ffmpeg);
    args.extend(ffmpeg_options.map(|parameter| stream_option(&parameter.name, &parameter.value)));

    args.into_iter().flatten().collect()
}

/// How the parameter `name` reaches the encoder of `codec`. A name the
/// encoder's table does not list reaches a CPU's encoder among its
/// library's parameters, and a GPU's encoder as an ffmpeg option
fn reach_of(codec: VideoCodec, encoder: VideoEncoder, name: &str) -> Reach {
    let listed = table_of(codec, encoder).and_then(|table| table.entry(name));

    match listed {
        Some(entry) => entry.reaches,
        None if encoder.on_gpu() => Reach::Ffmpeg,
        None => Reach::Library,
    }
}

/// The arguments that keep `encoder` from writing RPUs of its own into the
/// output's `n`th video encode. x265 and SVT-AV1 take them, whatever their
/// default is. A GPU encoder writes none and has no such option
pub(super) fn encoder_rpus_off(encoder: VideoEncoder, n: usize) -> Vec<String> {
    match encoder.on_gpu() {
        true => Vec::new(),
        false => vec![format!("-dolbyvision:v:{n}"), "0".to_owned()],
    }
}

/// The option that hands the CPU's encoder of `encode` its library's
/// parameters, and its value. The encode is the output's `n`th video
/// encode. The parameters are the encode's own, in their order, and then
/// the static HDR10 values `hdr10` that the encoder writes. x265 writes the
/// values as SEI. SVT-AV1 writes them as metadata OBUs in each key unit.
/// ffmpeg keeps a stream's last such option alone, so every parameter goes
/// in one. A GPU's encoder takes no such option. `None` when there is no
/// parameter to hand
pub(super) fn cpu_encoder_params(
    encode: &VideoEncode,
    hdr10: Option<StaticHdr10>,
    n: usize,
) -> Option<[String; 2]> {
    let (codec, encoder) = (encode.codec, encode.encoder);
    if encoder.on_gpu() {
        return None;
    }

    let hdr10 = hdr10.unwrap_or_default();
    let display = hdr10.mastering_display;
    let (option, display_key, display, light_key) = match codec {
        VideoCodec::Hevc => (
            "-x265-params",
            "master-display",
            display.map(master_display),
            "max-cll",
        ),
        VideoCodec::Av1 => (
            "-svtav1-params",
            "mastering-display",
            display.map(svt_av1_mastering_display),
            "content-light",
        ),
    };
    let parameters = encode.parameters();
    let own = (parameters.iter())
        .filter(|parameter| reach_of(codec, encoder, &parameter.name) == Reach::Library)
        .map(|parameter| {
            let value = escaped_library_value(&parameter.value);
            format!("{}={value}", parameter.name)
        });
    let display = display.map(|display| format!("{display_key}={display}"));
    let light_level = (hdr10.light_level)
        .map(|light| format!("{light_key}={},{}", light.max_cll, light.max_fall));
    let params: Vec<String> = own.chain(display).chain(light_level).collect();

    (!params.is_empty()).then(|| [format!("{option}:v:{n}"), params.join(":")])
}

/// `value` as one parameter's value inside `-x265-params` or
/// `-svtav1-params`. ffmpeg reads a `:` there as the end of a parameter, a
/// `\` as an escape and a `'` as a quote. Each gets a `\` before it
fn escaped_library_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, ':' | '\\' | '\'') {
            escaped.push('\\');
        }
        escaped.push(character);
    }

    escaped
}

/// `display` in x265's form:
/// `G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50)`
fn master_display(display: MasteringDisplay) -> String {
    let chromaticity = |(x, y): (f64, f64)| {
        let x = in_steps(x, CHROMATICITY_STEPS_PER_UNIT);
        let y = in_steps(y, CHROMATICITY_STEPS_PER_UNIT);
        format!("({x},{y})")
    };
    let primaries = display.primaries;
    let (green, blue) = (chromaticity(primaries.green), chromaticity(primaries.blue));
    let (red, white) = (
        chromaticity(primaries.red),
        chromaticity(primaries.white_point),
    );
    let max = in_steps(display.max_luminance, LUMINANCE_STEPS_PER_NIT);
    let min = in_steps(display.min_luminance, LUMINANCE_STEPS_PER_NIT);

    format!("G{green}B{blue}R{red}WP{white}L({max},{min})")
}

/// `display` in SVT-AV1's form:
/// `G(0.265,0.69)B(0.15,0.06)R(0.68,0.32)WP(0.3127,0.329)L(1000,0.005)`.
/// Each chromaticity is a decimal from 0 to 1. Each luminance is in cd/m².
/// A character between the parts hangs SVT-AV1's parser
fn svt_av1_mastering_display(display: MasteringDisplay) -> String {
    let chromaticity = |(x, y): (f64, f64)| format!("({x},{y})");
    let primaries = display.primaries;
    let (green, blue) = (chromaticity(primaries.green), chromaticity(primaries.blue));
    let (red, white) = (
        chromaticity(primaries.red),
        chromaticity(primaries.white_point),
    );
    let (max, min) = (display.max_luminance, display.min_luminance);

    format!("G{green}B{blue}R{red}WP{white}L({max},{min})")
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
/// writes them into a GPU encode's AV1 sequence headers.
///
/// `given_frame_rate` is the frame rate the run gives the frames it
/// encodes. A bake gives its raw frames one. VideoToolbox's HEVC stream
/// states no frame rate. `hevc_metadata` writes the given rate into its
/// parameter sets. An encode that reads a file gives none. Its Matroska
/// file states the track's frame rate
pub(super) fn stream_metadata_args(
    encode: &VideoEncode,
    source: &VideoTrack,
    given_frame_rate: Option<Rational>,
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

    // VideoToolbox writes no timing into its VPS or its SPS [measured: M3].
    // A reader of the bare stream would take it for 25 frames a second
    // TODO: Quick Sync's and VAAPI's HEVC, once a bake is tried on them
    if encoder == VideoEncoder::VideoToolbox
        && encode.codec == VideoCodec::Hevc
        && let Some(rate) = given_frame_rate
    {
        fields.push(format!("tick_rate={rate}"));
    }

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
pub(crate) fn goes_through_hevc_metadata(encode: &VideoEncode) -> bool {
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
pub(super) fn encode_level(encode: &VideoEncode, source: &VideoTrack) -> Option<u8> {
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
    use crate::probe::{BitstreamInfo, ColorInfo, MasteringPrimaries};
    use crate::spec::{
        EncoderParameters, EncoderSettings, NvencPreset, Parameter, Preset, ScaleToFit, X265Preset,
    };
    use crate::static_hdr10::tests::P3_1000_HDR10;

    fn hevc_encode(encoder: VideoEncoder, quality: u8, preset: Option<Preset>) -> VideoEncode {
        VideoEncode {
            codec: VideoCodec::Hevc,
            encoder,
            settings: EncoderSettings::simple(quality, preset),
            crop: None,
            scale: None,
            fel: None,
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
            encoder_args(&hevc_encode(encoder, quality, preset), true, None, 0)
        };
        let slow = Some(Preset::X265(X265Preset::Slow));
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));

        // x265's preset is an ffmpeg option, and its CRF one of its
        // library's parameters
        assert_eq!(
            args(VideoEncoder::Cpu, 18, slow),
            ["-c:v:0", "libx265", "-preset:v:0", "slow"]
        );
        let x265 = hevc_encode(VideoEncoder::Cpu, 18, slow);
        let crf = ["-x265-params:v:0", "crf=18"].map(str::to_owned);
        assert_eq!(cpu_encoder_params(&x265, None, 0), Some(crf));

        // what remuxkit sets for itself comes ahead of the encode's
        // parameters
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Nvenc, 22, p7),
            [
                "-c:v:0", "hevc_nvenc",
                "-s12m_tc:v:0", "0",
                "-profile:v:0", "main10",
                "-tune:v:0", "hq",
                "-rc:v:0", "vbr",
                "-cq:v:0", "22",
                "-b:v:0", "0",
                "-preset:v:0", "p7",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Amf, 17, None),
            [
                "-c:v:0", "hevc_amf",
                "-profile:v:0", "main10",
                "-rc:v:0", "cqp",
                "-qp_i:v:0", "17",
                "-qp_p:v:0", "17",
                "-quality:v:0", "quality",
                "-g:v:0", "250",
            ]
        );
        // the step gives a RADV GPU its `-quality`
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Vulkan, 16, None),
            [
                "-c:v:0", "hevc_vulkan",
                "-profile:v:0", "main10",
                "-rc_mode:v:0", "cqp",
                "-qp:v:0", "16",
                "-tune:v:0", "hq",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Vaapi, 17, None),
            [
                "-c:v:0", "hevc_vaapi",
                "-profile:v:0", "main10",
                "-global_quality:v:0", "17",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::Qsv, 20, None),
            [
                "-c:v:0", "hevc_qsv",
                "-profile:v:0", "main10",
                "-global_quality:v:0", "20",
            ]
        );
        #[rustfmt::skip]
        assert_eq!(
            args(VideoEncoder::VideoToolbox, 70, None),
            [
                "-c:v:0", "hevc_videotoolbox",
                "-allow_sw:v:0", "0",
                "-profile:v:0", "main10",
                "-q:v:0", "70",
                "-bf:v:0", "2",
                "-g:v:0", "250",
            ]
        );

        // the encode's place among the output's video encodes tags each
        // argument
        let second = encoder_args(&hevc_encode(VideoEncoder::Qsv, 20, None), true, None, 1);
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
            let args = encoder_args(&nvenc, ten_bit, None, 0);
            let at = args.iter().position(|arg| arg == "-profile:v:0").unwrap();
            args[at + 1].clone()
        };
        assert_eq!(profile(false), "main");
        assert_eq!(profile(true), "main10");
    }

    #[test]
    fn an_encode_writes_the_sources_siting_and_a_gpu_encode_its_undeclared_colour() {
        let args = |encoder, source: &VideoTrack, n| {
            stream_metadata_args(&hevc_encode(encoder, 22, None), source, None, n)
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
            stream_metadata_args(&av1_encode(encoder, 18, None), source, None, 0)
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
            stream_metadata_args(&encode, &declared_picture(Some("topleft")), None, 0),
            [
                "-chroma_sample_location:v:0",
                "topleft",
                "-bsf:v:0",
                "filter_units=remove_types=62,hevc_metadata=chroma_sample_loc_type=2",
            ]
        );
        assert_eq!(
            stream_metadata_args(&encode, &declared_picture(None), None, 0),
            ["-bsf:v:0", "filter_units=remove_types=62"]
        );
    }

    #[test]
    fn a_given_frame_rate_is_written_into_videotoolboxs_hevc_stream() {
        let film_rate = Some(Rational {
            num: 24000,
            den: 1001,
        });
        let args = |encoder, source: &VideoTrack| {
            stream_metadata_args(&hevc_encode(encoder, 22, None), source, film_rate, 0)
        };
        let videotoolbox = VideoEncoder::VideoToolbox;
        assert_eq!(
            args(videotoolbox, &declared_picture(Some("topleft")))[3],
            "filter_units=remove_types=62,\
             hevc_metadata=chroma_sample_loc_type=2:tick_rate=24000/1001"
        );
        assert_eq!(
            args(videotoolbox, &declared_picture(None)),
            [
                "-bsf:v:0",
                "filter_units=remove_types=62,hevc_metadata=tick_rate=24000/1001"
            ]
        );

        // NVENC's and Vulkan's streams state the rate their frames are
        // given
        for encoder in [VideoEncoder::Nvenc, VideoEncoder::Vulkan] {
            let written = args(encoder, &declared_picture(None));
            assert!(written.is_empty(), "{encoder:?}: {written:?}");
        }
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
    fn svt_av1_takes_every_parameter_in_the_one_option_of_its_library() {
        let preset_4 = Some(Preset::SvtAv1(4));
        let svt_av1 = |parallelism| VideoEncode {
            settings: EncoderSettings::Simple {
                quality: 25,
                preset: preset_4,
                parallelism,
            },
            ..av1_encode(VideoEncoder::Cpu, 25, preset_4)
        };
        let params = |encode: &VideoEncode, hdr10| cpu_encoder_params(encode, hdr10, 0);
        let option = |value: &str| Some(["-svtav1-params:v:0".to_owned(), value.to_owned()]);
        assert_eq!(
            params(&svt_av1(Some(3)), None),
            option("preset=4:crf=25:lp=3")
        );
        // the static values go in the same option, since ffmpeg keeps the
        // last one alone
        let light_alone = StaticHdr10 {
            mastering_display: None,
            ..P3_1000_HDR10
        };
        assert_eq!(
            params(&svt_av1(Some(3)), Some(light_alone)),
            option("preset=4:crf=25:lp=3:content-light=1000,400")
        );
        // without a level, SVT-AV1 picks its own. The option names the
        // encode's stream
        assert_eq!(params(&svt_av1(None), None), option("preset=4:crf=25"));
        let light_level = [
            "-svtav1-params:v:1",
            "preset=4:crf=25:content-light=1000,400",
        ];
        assert_eq!(
            cpu_encoder_params(&svt_av1(None), Some(light_alone), 1),
            Some(light_level.map(str::to_owned))
        );
        // `encoder_args` leaves SVT-AV1's parameters to `cpu_encoder_params`
        let picking = encoder_args(&svt_av1(Some(3)), true, None, 0);
        assert_eq!(picking, ["-c:v:0", "libsvtav1"]);

        // a GPU's encoder takes no such option
        let qsv = av1_encode(VideoEncoder::Qsv, 17, None);
        assert_eq!(params(&qsv, Some(P3_1000_HDR10)), None);
    }

    #[test]
    fn an_encoder_without_the_codec_gets_arguments_no_job_runs() {
        // validate refuses it after the plan compiles it
        let av1_on_amf = av1_encode(VideoEncoder::Amf, 17, None);
        let args = encoder_args(&av1_on_amf, true, None, 0);
        assert_eq!(args[..2], ["-c:v:0", "libsvtav1"]);
    }

    #[test]
    fn each_gpu_encoder_of_av1_takes_its_own_arguments_and_no_profile() {
        let args = |encoder, quality, preset, ten_bit| {
            encoder_args(&av1_encode(encoder, quality, preset), ten_bit, None, 0)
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
                "-s12m_tc:v:0", "0",
                "-tune:v:0", "hq",
                "-rc:v:0", "vbr",
                "-cq:v:0", "27",
                "-b:v:0", "0",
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
        let hevc = encoder_args(&hevc_encode(VideoEncoder::Vaapi, 17, None), true, None, 0);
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

    /// `encode` with an expert setting of `parameters`, each a name and its
    /// value
    fn expert(encode: &VideoEncode, parameters: &[(&str, &str)]) -> VideoEncode {
        let parameters = (parameters.iter()).map(|(name, value)| Parameter::new(*name, *value));

        VideoEncode {
            settings: EncoderSettings::Expert(EncoderParameters::new(parameters.collect())),
            ..encode.clone()
        }
    }

    #[test]
    fn a_simple_setting_and_its_starting_parameters_give_the_same_arguments() {
        for codec in VideoCodec::ALL {
            for encoder in VideoEncoder::ALL {
                let simple = VideoEncode {
                    codec,
                    encoder,
                    settings: EncoderSettings::Simple {
                        quality: encoder.quality_scale(codec).start,
                        preset: encoder.default_preset(codec),
                        parallelism: encoder.takes_parallelism(codec).then_some(3),
                    },
                    crop: None,
                    scale: None,
                    fel: None,
                };
                let expert = VideoEncode {
                    settings: EncoderSettings::Expert(simple.parameters()),
                    ..simple.clone()
                };
                for ten_bit in [true, false] {
                    assert_eq!(
                        encoder_args(&simple, ten_bit, Some(150), 1),
                        encoder_args(&expert, ten_bit, Some(150), 1),
                        "{codec:?} {encoder:?}"
                    );
                }
                assert_eq!(
                    cpu_encoder_params(&simple, Some(P3_1000_HDR10), 1),
                    cpu_encoder_params(&expert, Some(P3_1000_HDR10), 1),
                    "{codec:?} {encoder:?}"
                );
            }
        }
    }

    #[test]
    fn an_expert_settings_parameters_are_all_its_encoder_is_told_beside_remuxkits_own() {
        // x265's preset is an ffmpeg option. Every other name goes into
        // its library's option, in the list's order
        let x265 = hevc_encode(VideoEncoder::Cpu, 18, None);
        let line = [
            ("crf", "17"),
            ("preset", "slower"),
            ("sao", "0"),
            ("qp", "20"),
        ];
        let x265_line = expert(&x265, &line);
        assert_eq!(
            encoder_args(&x265_line, true, None, 0),
            ["-c:v:0", "libx265", "-preset:v:0", "slower"]
        );
        let light_alone = StaticHdr10 {
            mastering_display: None,
            ..P3_1000_HDR10
        };
        let params = ["-x265-params:v:0", "crf=17:sao=0:qp=20:max-cll=1000,400"];
        assert_eq!(
            cpu_encoder_params(&x265_line, Some(light_alone), 0),
            Some(params.map(str::to_owned))
        );

        // an empty list runs the encoder at its defaults
        let bare = expert(&x265, &[]);
        assert_eq!(encoder_args(&bare, true, None, 0), ["-c:v:0", "libx265"]);
        assert_eq!(cpu_encoder_params(&bare, None, 0), None);

        // each parameter of a GPU's encoder is an ffmpeg option, after
        // what remuxkit sets for itself
        let nvenc = hevc_encode(VideoEncoder::Nvenc, 22, None);
        let line = [("rc", "constqp"), ("qp", "20"), ("spatial-aq", "1")];
        let nvenc_line = expert(&nvenc, &line);
        #[rustfmt::skip]
        assert_eq!(
            encoder_args(&nvenc_line, true, None, 0),
            [
                "-c:v:0", "hevc_nvenc",
                "-s12m_tc:v:0", "0",
                "-profile:v:0", "main10",
                "-rc:v:0", "constqp",
                "-qp:v:0", "20",
                "-spatial-aq:v:0", "1",
            ]
        );
        assert_eq!(
            cpu_encoder_params(&nvenc_line, Some(P3_1000_HDR10), 0),
            None
        );
    }

    #[test]
    fn a_value_keeps_its_colons_quotes_and_backslashes_inside_the_librarys_option() {
        let x265 = hevc_encode(VideoEncoder::Cpu, 18, None);
        let line = expert(&x265, &[("crf", "17"), ("note", r"a:b\c'd"), ("sao", "0")]);
        let params = ["-x265-params:v:0", r"crf=17:note=a\:b\\c\'d:sao=0"];
        assert_eq!(
            cpu_encoder_params(&line, None, 0),
            Some(params.map(str::to_owned))
        );
    }

    #[test]
    fn amf_keeps_the_level_its_parameters_give() {
        let amf = hevc_encode(VideoEncoder::Amf, 17, None);
        let own_level = expert(&amf, &[("level", "5.1"), ("qp_i", "17")]);
        #[rustfmt::skip]
        assert_eq!(
            encoder_args(&own_level, true, Some(150), 0),
            [
                "-c:v:0", "hevc_amf",
                "-profile:v:0", "main10",
                "-level:v:0", "5.1",
                "-qp_i:v:0", "17",
            ]
        );
        // a list without one gets the level of the encoded picture
        let no_level = expert(&amf, &[("qp_i", "17")]);
        #[rustfmt::skip]
        assert_eq!(
            encoder_args(&no_level, true, Some(150), 0),
            [
                "-c:v:0", "hevc_amf",
                "-profile:v:0", "main10",
                "-level:v:0", "150",
                "-qp_i:v:0", "17",
            ]
        );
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
        assert_eq!(encode_level(&amf, &source), Some(150));
        let full_hd = VideoEncode {
            scale: Some(ScaleToFit {
                width: 1920,
                height: 1080,
            }),
            ..amf.clone()
        };
        assert_eq!(encode_level(&full_hd, &source), Some(120));
        let unknown_rate = VideoTrack {
            frame_rate: None,
            ..source
        };
        assert_eq!(encode_level(&amf, &unknown_rate), None);

        let args = encoder_args(&amf, true, Some(150), 0);
        assert!(args.windows(2).any(|pair| pair == ["-level:v:0", "150"]));
        // the other encoders choose a level that fits
        let nvenc = hevc_encode(VideoEncoder::Nvenc, 22, None);
        let args = encoder_args(&nvenc, true, Some(150), 0);
        assert!(!args.iter().any(|arg| arg.starts_with("-level")));
    }

    #[test]
    fn svt_av1_takes_decimal_chromaticities_and_luminances_in_nits() {
        // a floor of 0.0001 nits is written as it is, and so is a peak of
        // 4000
        let bt2020_4000 = MasteringDisplay {
            primaries: MasteringPrimaries {
                red: (0.708, 0.292),
                green: (0.17, 0.797),
                blue: (0.131, 0.046),
                white_point: (0.3127, 0.329),
            },
            max_luminance: 4000.0,
            min_luminance: 0.0001,
        };
        assert_eq!(
            svt_av1_mastering_display(bt2020_4000),
            "G(0.17,0.797)B(0.131,0.046)R(0.708,0.292)WP(0.3127,0.329)L(4000,0.0001)"
        );
    }
}
