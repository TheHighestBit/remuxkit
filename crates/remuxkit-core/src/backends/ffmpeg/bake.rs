use std::ffi::OsString;
use std::path::Path;

use super::encode_args::{crop_and_scale, crop_filter, known_siting};
use super::video_encoder_args::{
    encode_level, encoder_args, gpu_frame_filters, stream_metadata_args,
};
use super::{FRAMES_ON_STDOUT, file};
use crate::probe::VideoTrack;
use crate::spec::{VideoCodec, VideoEncode};
use crate::static_hdr10::{
    CHROMATICITY_STEPS_PER_UNIT, LUMINANCE_STEPS_PER_NIT, MasteringDisplay, StaticHdr10, in_steps,
};

/// The pixel format of the composed frames: 12-bit 4:2:0, little-endian
const COMPOSED_PIXEL_FORMAT: &str = "yuv420p12le";

/// The pixel format of the encoded picture. From 12-bit frames x265 would
/// write Main12
const ENCODED_PIXEL_FORMAT: &str = "yuv420p10le";

/// The arguments, after the global ones, of the encode of a baked track.
/// ffmpeg reads the composed frames of `source` on stdin. They are raw
/// frames of the track's whole coded picture, so the container's crop is
/// still on them. ffmpeg takes it off, then crops and scales the picture
/// as `encode` asks, and dithers it to 10 bits. The encoder of `encode`
/// encodes the picture at its quality and preset. x265 writes `hdr10`
/// into its stream. A GPU encoder takes the picture as P010. A later pass
/// writes `hdr10` into a GPU encoder's stream. The bare stream goes to
/// `output`. With `measured`, ffmpeg also writes the dithered picture's
/// frames on stdout in YUV4MPEG2, for the HDR10+ measurement
pub(crate) fn bake_args(
    encode: VideoEncode,
    source: &VideoTrack,
    hdr10: StaticHdr10,
    measured: bool,
    output: &Path,
) -> Vec<OsString> {
    // validate refuses a bake into any codec but HEVC
    debug_assert_eq!(encode.codec, VideoCodec::Hevc);
    let on_gpu = encode.encoder.on_gpu();
    // the bake dithers to 10 bits
    let ten_bit = true;
    // the bake's output holds its encode alone
    let stream = 0;
    let level = encode_level(encode, source);
    let mut args: Vec<String> = ["-f", "rawvideo", "-pix_fmt", COMPOSED_PIXEL_FORMAT]
        .map(str::to_owned)
        .into();
    args.extend([
        "-video_size".to_owned(),
        format!("{}x{}", source.width, source.height),
    ]);
    if let Some(rate) = source.frame_rate {
        args.extend(["-framerate".to_owned(), rate.to_string()]);
    }

    args.extend(colour_args(source));
    args.extend(["-i", "pipe:0"].map(str::to_owned));
    match on_gpu {
        true => args.extend(encoder_args(encode, ten_bit, level, stream)),
        false => args.extend(x265_args(encode)),
    }

    let filters = bake_filters(encode, source);
    let gpu_filters = gpu_frame_filters(encode.encoder, ten_bit);
    if measured {
        // one picture, split between the encode and the measurement. The
        // GPU's format and upload run on the encode's branch alone
        let filters = filters.join(",");
        let graph = match gpu_filters.is_empty() {
            true => format!("[0:v]{filters},split=2[encoded][measured]"),
            false => format!(
                "[0:v]{filters},split=2[dithered][measured];[dithered]{}[encoded]",
                gpu_filters.join(",")
            ),
        };
        args.extend(["-filter_complex".to_owned(), graph]);
        args.extend(["-map", "[encoded]"].map(str::to_owned));
    } else {
        // zscale dithers only into a format it writes. P010 is not one.
        // swscale would truncate the 12-bit frames to P010
        let ten_bit_format = on_gpu.then(|| format!("format={ENCODED_PIXEL_FORMAT}"));
        let chain: Vec<String> = (filters.into_iter())
            .chain(ten_bit_format)
            .chain(gpu_filters)
            .collect();
        args.extend(["-filter:v".to_owned(), chain.join(",")]);
    }

    if on_gpu {
        args.extend(stream_metadata_args(encode, source, stream));
    } else {
        args.extend(["-pix_fmt", ENCODED_PIXEL_FORMAT].map(str::to_owned));
        if let Some(params) = x265_params(hdr10) {
            args.extend(["-x265-params".to_owned(), params]);
        }
    }

    let mut args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    args.extend(["-f".into(), "hevc".into(), file(output)]);
    if measured {
        args.extend(["-map", "[measured]"].map(OsString::from));
        args.extend(FRAMES_ON_STDOUT.map(OsString::from));
    }

    args
}

/// The arguments that pick x265 and set the rate factor and the preset of
/// `encode`. They also keep x265 from writing RPUs of its own
fn x265_args(encode: VideoEncode) -> Vec<String> {
    let mut args: Vec<String> = ["-c:v", "libx265"].map(str::to_owned).into();
    args.extend(["-crf".to_owned(), encode.quality.to_string()]);
    if let Some(preset) = encode.preset {
        args.extend(["-preset".to_owned(), preset.to_string()]);
    }

    // the encoder writes no RPUs of its own, whatever its default is
    args.extend(["-dolbyvision", "0"].map(str::to_owned));

    args
}

/// The input options that give the raw frames the colour of `source`
fn colour_args(source: &VideoTrack) -> Vec<String> {
    let colours = [
        (
            "-color_primaries",
            source.declared_colour(|colour| &colour.primaries),
        ),
        (
            "-color_trc",
            source.declared_colour(|colour| &colour.transfer),
        ),
        (
            "-colorspace",
            source.declared_colour(|colour| &colour.matrix),
        ),
        (
            "-color_range",
            source.declared_colour(|colour| &colour.range),
        ),
        ("-chroma_sample_location", known_siting(source)),
    ];

    (colours.into_iter())
        .filter_map(|(option, value)| Some([option.to_owned(), value?.to_owned()]))
        .flatten()
        .collect()
}

/// The filters of the encode of a baked track, in the order they run
fn bake_filters(encode: VideoEncode, source: &VideoTrack) -> Vec<String> {
    let mut filters = Vec::new();
    // the encode's crop and scale are in pixels of the picture without the
    // container's crop
    if let Some(crop) = source.cropping {
        filters.push(crop_filter(source.shown_size(), crop.left, crop.top));
    }

    let (crop, scale) = crop_and_scale(encode, source);
    filters.extend(crop);
    // the dither comes last. A scale after it would filter it away
    let dither = "dither=error_diffusion";
    filters.push(match scale {
        Some((width, height)) => format!("zscale={width}:{height}:filter=spline36:{dither}"),
        None => format!("zscale={dither}"),
    });

    filters
}

/// x265's options that write `hdr10`. `None` when it holds nothing
fn x265_params(hdr10: StaticHdr10) -> Option<String> {
    let display = (hdr10.mastering_display)
        .map(|display| format!("master-display={}", master_display(display)));
    let light_level =
        (hdr10.light_level).map(|light| format!("max-cll={},{}", light.max_cll, light.max_fall));
    let params: Vec<String> = display.into_iter().chain(light_level).collect();

    (!params.is_empty()).then(|| params.join(":"))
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::backends::ffmpeg::encode_args::tests::{strs, uhd_picture, x265};
    use crate::probe::{BitstreamInfo, ColorInfo, ContainerCrop, Rational};
    use crate::spec::{PictureCrop, ScaleToFit, VideoEncoder, X265Preset};
    use crate::static_hdr10::tests::P3_1000_HDR10;
    use crate::testing::{amf_encode, nvenc_encode};

    /// A UHD picture tagged as a disc's profile 7 BL
    fn disc_picture() -> VideoTrack {
        let pq = ColorInfo {
            primaries: Some("bt2020".to_owned()),
            transfer: Some("smpte2084".to_owned()),
            matrix: Some("bt2020nc".to_owned()),
            range: Some("tv".to_owned()),
        };

        VideoTrack {
            frame_rate: Some(Rational {
                num: 24000,
                den: 1001,
            }),
            color: pq,
            chroma_location: Some("topleft".to_owned()),
            ..uhd_picture()
        }
    }

    #[test]
    fn the_raw_frames_take_the_sources_colour_and_x265_its_hdr10() {
        let encode = x265(18, X265Preset::Slow);
        let output = Path::new("baked.hevc");
        let args = bake_args(encode, &disc_picture(), P3_1000_HDR10, false, output);

        #[rustfmt::skip]
        assert_eq!(
            strs(&args),
            [
                "-f", "rawvideo", "-pix_fmt", "yuv420p12le", "-video_size", "3840x2160",
                "-framerate", "24000/1001",
                "-color_primaries", "bt2020", "-color_trc", "smpte2084",
                "-colorspace", "bt2020nc", "-color_range", "tv",
                "-chroma_sample_location", "topleft",
                "-i", "pipe:0",
                "-c:v", "libx265", "-crf", "18", "-preset", "slow", "-dolbyvision", "0",
                "-filter:v", "zscale=dither=error_diffusion",
                "-pix_fmt", "yuv420p10le",
                "-x265-params",
                "master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)\
                 L(10000000,50):max-cll=1000,400",
                "-f", "hevc", "file:baked.hevc",
            ]
        );
    }

    #[test]
    fn the_streams_own_colour_wins_and_unknown_values_are_left_out() {
        let tagged_stream = VideoTrack {
            frame_rate: None,
            color: ColorInfo {
                matrix: Some("unknown".to_owned()),
                ..ColorInfo::default()
            },
            bitstream: Some(BitstreamInfo {
                color: ColorInfo {
                    primaries: Some("bt2020".to_owned()),
                    matrix: Some("bt2020nc".to_owned()),
                    ..ColorInfo::default()
                },
                ..BitstreamInfo::default()
            }),
            chroma_location: Some("unspecified".to_owned()),
            ..disc_picture()
        };
        let encode = x265(18, X265Preset::Slow);
        let no_hdr10 = StaticHdr10::default();
        let args = bake_args(encode, &tagged_stream, no_hdr10, false, Path::new("b"));
        let args = strs(&args);
        let input_end = args.iter().position(|arg| *arg == "-i").unwrap();

        #[rustfmt::skip]
        assert_eq!(
            args[..input_end],
            [
                "-f", "rawvideo", "-pix_fmt", "yuv420p12le", "-video_size", "3840x2160",
                "-color_primaries", "bt2020", "-colorspace", "bt2020nc",
            ]
        );
        assert!(!args.contains(&"-x265-params"));
    }

    #[test]
    fn a_measured_bake_splits_its_picture_to_the_encode_and_to_stdout() {
        let encode = x265(18, X265Preset::Slow);
        let no_hdr10 = StaticHdr10::default();
        let args = bake_args(encode, &disc_picture(), no_hdr10, true, Path::new("b"));
        let args = strs(&args);
        let output_end = args.iter().position(|arg| *arg == "file:b").unwrap() + 1;
        let graph_start = (args.iter()).position(|arg| *arg == "-filter_complex");
        let graph_start = graph_start.unwrap();

        assert_eq!(
            args[graph_start..graph_start + 4],
            [
                "-filter_complex",
                "[0:v]zscale=dither=error_diffusion,split=2[encoded][measured]",
                "-map",
                "[encoded]",
            ]
        );
        assert!(!args.contains(&"-filter:v"));
        #[rustfmt::skip]
        assert_eq!(
            args[output_end..],
            [
                "-map", "[measured]",
                "-fps_mode", "passthrough", "-strict", "-1", "-f", "yuv4mpegpipe",
                "-pix_fmt", "yuv420p10le", "pipe:1",
            ]
        );
    }

    #[test]
    fn a_gpu_bake_takes_its_encoders_block_and_p010_frames() {
        let output = Path::new("baked.hevc");
        let args = bake_args(
            nvenc_encode(),
            &disc_picture(),
            P3_1000_HDR10,
            false,
            output,
        );

        #[rustfmt::skip]
        assert_eq!(
            strs(&args),
            [
                "-f", "rawvideo", "-pix_fmt", "yuv420p12le", "-video_size", "3840x2160",
                "-framerate", "24000/1001",
                "-color_primaries", "bt2020", "-color_trc", "smpte2084",
                "-colorspace", "bt2020nc", "-color_range", "tv",
                "-chroma_sample_location", "topleft",
                "-i", "pipe:0",
                "-c:v:0", "hevc_nvenc", "-tune:v:0", "hq", "-rc:v:0", "vbr", "-cq:v:0", "22",
                "-b:v:0", "0", "-s12m_tc:v:0", "0", "-preset:v:0", "p7",
                "-profile:v:0", "main10",
                "-filter:v", "zscale=dither=error_diffusion,format=yuv420p10le,format=p010le",
                "-chroma_sample_location:v:0", "topleft",
                "-bsf:v:0", "hevc_metadata=chroma_sample_loc_type=2",
                "-f", "hevc", "file:baked.hevc",
            ]
        );
    }

    #[test]
    fn a_measured_gpu_bake_uploads_the_encodes_frames_alone() {
        let vulkan = VideoEncode {
            encoder: VideoEncoder::Vulkan,
            quality: 16,
            preset: None,
            ..nvenc_encode()
        };
        let args = bake_args(vulkan, &disc_picture(), P3_1000_HDR10, true, Path::new("b"));
        let args = strs(&args);
        let graph_at = args
            .iter()
            .position(|arg| *arg == "-filter_complex")
            .unwrap()
            + 1;
        assert_eq!(
            args[graph_at],
            "[0:v]zscale=dither=error_diffusion,split=2[dithered][measured];\
             [dithered]format=p010le,hwupload[encoded]"
        );
        let output_end = args.iter().position(|arg| *arg == "file:b").unwrap() + 1;
        assert_eq!(args[output_end..output_end + 2], ["-map", "[measured]"]);

        // AMF takes its frames in system memory
        let args = bake_args(
            amf_encode(),
            &disc_picture(),
            P3_1000_HDR10,
            true,
            Path::new("b"),
        );
        let args = strs(&args);
        let graph_at = args
            .iter()
            .position(|arg| *arg == "-filter_complex")
            .unwrap()
            + 1;
        assert!(args[graph_at].ends_with(";[dithered]format=p010le[encoded]"));
    }

    #[test]
    fn an_amf_bake_leaves_its_stream_to_the_pass() {
        let args = bake_args(
            amf_encode(),
            &disc_picture(),
            P3_1000_HDR10,
            false,
            Path::new("b"),
        );
        let args = strs(&args);
        assert!(args.contains(&"-chroma_sample_location:v:0"));
        assert!(args.windows(2).any(|pair| pair == ["-level:v:0", "150"]));
        // the pass writes AMF's siting and its undeclared colour
        assert!(!args.contains(&"-bsf:v:0"));
        // the pass writes the static values of every GPU bake
        assert!(!args.contains(&"-x265-params"));
        // a GPU encoder writes no RPUs of its own and has no such option
        assert!(!args.contains(&"-dolbyvision"));
    }

    #[test]
    fn the_containers_crop_comes_off_before_the_encodes_and_the_dither_runs_last() {
        let letterboxed = VideoTrack {
            cropping: Some(ContainerCrop {
                left: 0,
                right: 0,
                top: 280,
                bottom: 280,
            }),
            ..disc_picture()
        };
        let encode = VideoEncode {
            crop: Some(PictureCrop {
                left: 240,
                right: 240,
                top: 0,
                bottom: 0,
            }),
            scale: Some(ScaleToFit {
                width: 1920,
                height: 1080,
            }),
            ..x265(18, X265Preset::Slow)
        };

        assert_eq!(
            bake_filters(encode, &letterboxed),
            [
                "crop=3840:1600:0:280",
                "crop=3360:1600:240:0",
                "zscale=1920:914:filter=spline36:dither=error_diffusion",
            ]
        );
    }
}
