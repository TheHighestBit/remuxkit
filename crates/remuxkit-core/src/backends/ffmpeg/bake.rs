use std::ffi::OsString;
use std::path::Path;

use super::encode_args::{crop_and_scale, crop_filter, declared, known_siting};
use super::{FRAMES_ON_STDOUT, file};
use crate::probe::{Hdr10Info, MasteringPrimaries, VideoTrack};
use crate::spec::{VideoCodec, VideoEncode, VideoEncoder};

/// The pixel format of the composed frames: 12-bit 4:2:0, little-endian
const COMPOSED_PIXEL_FORMAT: &str = "yuv420p12le";

/// The pixel format x265 encodes. From 12-bit frames it would write Main12
const ENCODED_PIXEL_FORMAT: &str = "yuv420p10le";

/// How many of x265's steps make one chromaticity coordinate. A step is
/// 0.00002
const CHROMATICITY_STEPS_PER_UNIT: f64 = 50_000.0;

/// How many of x265's steps make 1 cd/m² of a mastering display's
/// luminance. A step is 0.0001 cd/m²
const LUMINANCE_STEPS_PER_NIT: f64 = 10_000.0;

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

/// HDR10's static metadata of a baked track. Raw frames carry none, so
/// x265 is given it
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct StaticHdr10 {
    pub(crate) mastering_display: Option<MasteringDisplay>,
    pub(crate) light_level: Option<ContentLightLevel>,
}

/// The values of `hdr10` that x265 writes. A mastering display needs its
/// primaries and its peak. A missing floor is 0. A missing MaxCLL or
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

/// The arguments, after the global ones, of the encode of a baked track.
/// ffmpeg reads the composed frames of `source` on stdin. They are raw
/// frames of the track's whole coded picture, so the container's crop is
/// still on them. ffmpeg takes it off, then crops and scales the picture
/// as `encode` asks, and dithers it to 10 bits. x265 encodes the picture
/// at `encode`'s rate factor and preset, with `hdr10`. The bare stream
/// goes to `output`. With `measured`, ffmpeg also writes the dithered
/// picture's frames on stdout in YUV4MPEG2, for the HDR10+ measurement
pub(crate) fn bake_args(
    encode: VideoEncode,
    source: &VideoTrack,
    hdr10: StaticHdr10,
    measured: bool,
    output: &Path,
) -> Vec<OsString> {
    // TODO: a bake on a GPU encoder
    debug_assert_eq!(
        (encode.codec, encode.encoder),
        (VideoCodec::Hevc, VideoEncoder::Cpu)
    );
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
    args.extend(["-i", "pipe:0", "-c:v", "libx265"].map(str::to_owned));
    args.extend(["-crf".to_owned(), encode.quality.to_string()]);
    if let Some(preset) = encode.preset {
        args.extend(["-preset".to_owned(), preset.to_string()]);
    }
    // the encoder writes no RPUs of its own, whatever its default is
    args.extend(["-dolbyvision", "0"].map(str::to_owned));
    let filters = bake_filters(encode, source).join(",");
    if measured {
        // one picture, split between the encode and the measurement
        let graph = format!("[0:v]{filters},split=2[encoded][measured]");
        args.extend(["-filter_complex".to_owned(), graph]);
        args.extend(["-map", "[encoded]"].map(str::to_owned));
    } else {
        args.extend(["-filter:v".to_owned(), filters]);
    }

    args.extend(["-pix_fmt", ENCODED_PIXEL_FORMAT].map(str::to_owned));
    if let Some(params) = x265_params(hdr10) {
        args.extend(["-x265-params".to_owned(), params]);
    }

    let mut args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    args.extend(["-f".into(), "hevc".into(), file(output)]);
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
            declared(source, |colour| &colour.primaries),
        ),
        ("-color_trc", declared(source, |colour| &colour.transfer)),
        ("-colorspace", declared(source, |colour| &colour.matrix)),
        ("-color_range", declared(source, |colour| &colour.range)),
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

/// `value` counted in steps, `steps_per_unit` of them to 1, rounded to the
/// nearest
fn in_steps(value: f64, steps_per_unit: f64) -> u64 {
    (value * steps_per_unit).round() as u64
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::backends::ffmpeg::encode_args::tests::{strs, uhd_picture, x265};
    use crate::probe::{BitstreamInfo, ColorInfo, ContainerCrop, Rational};
    use crate::spec::{PictureCrop, ScaleToFit, X265Preset};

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
        let hdr10 = StaticHdr10 {
            mastering_display: Some(P3_1000),
            light_level: Some(ContentLightLevel {
                max_cll: 1000,
                max_fall: 400,
            }),
        };
        let encode = x265(18, X265Preset::Slow);
        let output = Path::new("baked.hevc");
        let args = bake_args(encode, &disc_picture(), hdr10, false, output);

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

    #[test]
    fn x265_writes_a_mastering_display_with_its_primaries_and_its_peak() {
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
