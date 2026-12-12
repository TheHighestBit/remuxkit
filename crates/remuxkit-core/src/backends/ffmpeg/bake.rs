use std::ffi::OsString;
use std::path::Path;

use super::encode_args::{crop_and_scale, crop_filter, known_siting, video_muxer};
use super::video_encoder_args::{
    cpu_encoder_params, encode_level, encoder_args, encoder_rpus_off, gpu_frame_filters,
    stream_metadata_args,
};
use super::{FRAMES_ON_STDOUT, file};
use crate::probe::VideoTrack;
use crate::spec::VideoEncode;
use crate::static_hdr10::StaticHdr10;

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
/// encodes the picture with the encode's parameters. x265 and SVT-AV1 write
/// `hdr10` into their streams. A GPU encoder takes the picture as P010. A
/// later pass writes `hdr10` into a GPU encoder's stream, HEVC or AV1. The
/// raw frames are given the frame rate of `source`. The mux reads the frame
/// rate of an HEVC track out of its stream. VideoToolbox's stream states
/// none, so `stream_metadata_args` writes the frames' rate into it. The
/// bare stream goes to `output`: HEVC in Annex B, or AV1 in IVF.
/// With `measured`, ffmpeg also writes the dithered picture's frames on
/// stdout in YUV4MPEG2, for the HDR10+ measurement
pub(crate) fn bake_args(
    encode: &VideoEncode,
    source: &VideoTrack,
    hdr10: StaticHdr10,
    measured: bool,
    output: &Path,
) -> Vec<OsString> {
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
    args.extend(encoder_args(encode, ten_bit, level, stream));
    args.extend(encoder_rpus_off(encode.encoder, stream));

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
        args.extend(stream_metadata_args(
            encode,
            source,
            source.frame_rate,
            stream,
        ));
    } else {
        args.extend(["-pix_fmt", ENCODED_PIXEL_FORMAT].map(str::to_owned));
        // the composed frames reach ffmpeg without side data. The encoder
        // is given the static values
        args.extend(
            cpu_encoder_params(encode, Some(hdr10), stream)
                .into_iter()
                .flatten(),
        );
    }

    let mut args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    args.extend(["-f".into(), video_muxer(encode.codec).into(), file(output)]);
    if measured {
        args.extend(["-map", "[measured]"].map(OsString::from));
        args.extend(FRAMES_ON_STDOUT.map(OsString::from));
    }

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
fn bake_filters(encode: &VideoEncode, source: &VideoTrack) -> Vec<String> {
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::backends::ffmpeg::encode_args::tests::{strs, uhd_picture, x265};
    use crate::probe::{BitstreamInfo, ColorInfo, ContainerCrop, Rational};
    use crate::spec::{EncoderSettings, PictureCrop, ScaleToFit, VideoEncoder, X265Preset};
    use crate::static_hdr10::tests::P3_1000_HDR10;
    use crate::testing::{amf_encode, nvenc_encode, svt_av1_encode};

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
        let args = bake_args(&encode, &disc_picture(), P3_1000_HDR10, false, output);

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
                "-c:v:0", "libx265", "-preset:v:0", "slow",
                "-dolbyvision:v:0", "0",
                "-filter:v", "zscale=dither=error_diffusion",
                "-pix_fmt", "yuv420p10le",
                "-x265-params:v:0",
                "crf=18:master-display=G(13250,34500)B(7500,3000)R(34000,16000)\
                 WP(15635,16450)L(10000000,50):max-cll=1000,400",
                "-f", "hevc", "file:baked.hevc",
            ]
        );
    }

    #[test]
    fn an_av1_bake_encodes_with_svt_av1_into_ivf_with_its_hdr10() {
        let encode = svt_av1_encode();
        let output = Path::new("baked.ivf");
        let args = bake_args(&encode, &disc_picture(), P3_1000_HDR10, false, output);
        let args = strs(&args);
        let input_end = args.iter().position(|arg| *arg == "pipe:0").unwrap() + 1;

        #[rustfmt::skip]
        assert_eq!(
            args[input_end..],
            [
                "-c:v:0", "libsvtav1",
                "-dolbyvision:v:0", "0",
                "-filter:v", "zscale=dither=error_diffusion",
                "-pix_fmt", "yuv420p10le",
                "-svtav1-params:v:0",
                "preset=4:crf=25:mastering-display=G(0.265,0.69)B(0.15,0.06)R(0.68,0.32)\
                 WP(0.3127,0.329)L(1000,0.005):content-light=1000,400",
                "-f", "ivf", "file:baked.ivf",
            ]
        );

        let no_hdr10 = StaticHdr10::default();
        let args = bake_args(&encode, &disc_picture(), no_hdr10, false, output);
        let args = strs(&args);
        let own = ["-svtav1-params:v:0", "preset=4:crf=25"];
        assert!(args.windows(2).any(|pair| pair == own));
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
        let args = bake_args(&encode, &tagged_stream, no_hdr10, false, Path::new("b"));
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
        // without static values, x265 is given the encode's parameters alone
        let own = ["-x265-params:v:0", "crf=18"];
        assert!(args.windows(2).any(|pair| pair == own));
    }

    #[test]
    fn a_measured_bake_splits_its_picture_to_the_encode_and_to_stdout() {
        let encode = x265(18, X265Preset::Slow);
        let no_hdr10 = StaticHdr10::default();
        let args = bake_args(&encode, &disc_picture(), no_hdr10, true, Path::new("b"));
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
            &nvenc_encode(),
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
                "-c:v:0", "hevc_nvenc", "-s12m_tc:v:0", "0", "-profile:v:0", "main10",
                "-tune:v:0", "hq", "-rc:v:0", "vbr", "-cq:v:0", "22", "-b:v:0", "0",
                "-preset:v:0", "p7",
                "-filter:v", "zscale=dither=error_diffusion,format=yuv420p10le,format=p010le",
                "-chroma_sample_location:v:0", "topleft",
                "-bsf:v:0", "hevc_metadata=chroma_sample_loc_type=2",
                "-f", "hevc", "file:baked.hevc",
            ]
        );
    }

    #[test]
    fn a_videotoolbox_bake_writes_the_frame_rate_of_its_frames_into_its_stream() {
        let videotoolbox = VideoEncode {
            encoder: VideoEncoder::VideoToolbox,
            settings: EncoderSettings::simple(70, None),
            ..nvenc_encode()
        };
        let filters_of = |source: &VideoTrack| {
            let args = bake_args(&videotoolbox, source, P3_1000_HDR10, false, Path::new("b"));
            let args = strs(&args);
            let at = args.iter().position(|arg| *arg == "-bsf:v:0").unwrap() + 1;
            args[at].to_owned()
        };
        assert_eq!(
            filters_of(&disc_picture()),
            "filter_units=remove_types=62,\
             hevc_metadata=chroma_sample_loc_type=2:tick_rate=24000/1001"
        );

        // frames given no rate are encoded at ffmpeg's 25 a second, which
        // the mux takes a stream without a rate for
        let unrated = VideoTrack {
            frame_rate: None,
            ..disc_picture()
        };
        assert_eq!(
            filters_of(&unrated),
            "filter_units=remove_types=62,hevc_metadata=chroma_sample_loc_type=2"
        );
    }

    #[test]
    fn a_measured_gpu_bake_uploads_the_encodes_frames_alone() {
        let vulkan = VideoEncode {
            encoder: VideoEncoder::Vulkan,
            settings: EncoderSettings::simple(16, None),
            ..nvenc_encode()
        };
        let args = bake_args(
            &vulkan,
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
        assert_eq!(
            args[graph_at],
            "[0:v]zscale=dither=error_diffusion,split=2[dithered][measured];\
             [dithered]format=p010le,hwupload[encoded]"
        );
        let output_end = args.iter().position(|arg| *arg == "file:b").unwrap() + 1;
        assert_eq!(args[output_end..output_end + 2], ["-map", "[measured]"]);

        // AMF takes its frames in system memory
        let args = bake_args(
            &amf_encode(),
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
            &amf_encode(),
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
        assert!(!args.contains(&"-x265-params:v:0"));
        // a GPU encoder writes no RPUs of its own and has no such option
        assert!(!args.contains(&"-dolbyvision:v:0"));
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
            bake_filters(&encode, &letterboxed),
            [
                "crop=3840:1600:0:280",
                "crop=3360:1600:240:0",
                "zscale=1920:914:filter=spline36:dither=error_diffusion",
            ]
        );
    }
}
