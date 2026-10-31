use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::decode::{
    Codec, Container, DecodeError, DecodeStats, DecodedFrame, Decoder, DecoderConfig, FrameLayout,
    HardwareApi, HardwareDevice, libraries_match_headers,
};
use super::{LinkedTool, TEST_HELPER};

/// The frames of `test_source`
const FRAMES: usize = 24;

/// ffmpeg's muxer and demuxer of `container`
fn ffmpeg_format(container: Container) -> &'static str {
    match container {
        Container::Matroska => "matroska",
        Container::Hevc => "hevc",
        Container::Ivf => "ivf",
    }
}

/// A second of ffmpeg's test picture as 10-bit `codec` in `container`,
/// written by the bundle's ffmpeg into `dir`. A keyframe every 8 frames
/// makes several key pictures. x265 codes its 382 by 214 as 384 by 216,
/// with a conformance window, and its B-frames are reordered. SVT-AV1's
/// mini-GOPs hide frames and show them later
fn test_source(dir: &Path, container: Container, codec: Codec) -> PathBuf {
    let path = dir.join("source");
    let encoder: &[&str] = match codec {
        Codec::Hevc => &[
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:keyint=8:bframes=3",
        ],
        Codec::Av1 => &["-c:v", "libsvtav1", "-preset", "12", "-g", "8"],
    };
    let output = Command::new(TEST_HELPER)
        .arg(LinkedTool::Ffmpeg.selector())
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi"])
        .args(["-i", "testsrc2=size=382x214:rate=24:duration=1"])
        .args(["-pix_fmt", "yuv420p10le"])
        .args(encoder)
        .args(["-f", ffmpeg_format(container)])
        .arg(&path)
        .output()
        .expect("the bundle has its helper");
    assert!(output.status.success(), "{output:?}");

    path
}

/// The frames the command line decodes from `source`, a track of `codec`,
/// yuv420p10le one after another. `filters` run on the decoded picture.
/// `hwaccel` names the hardware API that decodes, where the CPU does not.
/// An AV1 track's decoder is named, as remuxkit names it. `None` when the
/// command line fails
fn command_line_frames(
    source: &Path,
    container: Container,
    codec: Codec,
    filters: Option<&str>,
    hwaccel: Option<&str>,
) -> Option<Vec<u8>> {
    let mut command = Command::new(TEST_HELPER);
    command
        .arg(LinkedTool::Ffmpeg.selector())
        .args(["-nostdin", "-v", "error"]);
    if let Some(hwaccel) = hwaccel {
        command.args(["-hwaccel", hwaccel]);
    }
    if codec == Codec::Av1 {
        let decoder = if hwaccel.is_some() { "av1" } else { "libdav1d" };
        command.args(["-c:v", decoder]);
    }
    command
        .args(["-f", ffmpeg_format(container), "-i"])
        .arg(source)
        .args(["-map", "0:v:0"]);
    if let Some(filters) = filters {
        command.args(["-vf", filters]);
    }

    let output = command
        .args(["-fps_mode", "passthrough", "-f", "rawvideo"])
        .args(["-pix_fmt", "yuv420p10le", "pipe:1"])
        .output()
        .expect("the bundle has its helper");

    output.status.success().then_some(output.stdout)
}

/// The frames the shim decodes on the CPU from `input`, a track of
/// `codec`, as `command_line_frames` lays them out, and what the decoder
/// counted
fn shim_frames(
    input: impl Read + Send + 'static,
    container: Container,
    codec: Codec,
    filters: Option<&str>,
) -> Result<(Vec<u8>, DecodeStats), DecodeError> {
    let config = DecoderConfig {
        container,
        codec,
        hardware: None,
        filters: filters.map(str::to_owned),
        frames_held: 0,
    };
    let (mut decoder, opened) = Decoder::open(&config, input)?;
    assert_eq!(opened.device_error, None);

    let mut frames = Vec::new();
    while let Some(frame) = decoder.next_frame()? {
        assert_eq!(frame.layout(), FrameLayout::Planar);
        for plane in 0..3 {
            frame
                .rows(plane)
                .for_each(|row| frames.extend_from_slice(row));
        }
    }

    Ok((frames, decoder.stats()))
}

/// The bytes of a yuv420p10le frame of `width` by `height`
fn frame_len(width: usize, height: usize) -> usize {
    2 * (width * height + 2 * width.div_ceil(2) * height.div_ceil(2))
}

/// Asserts that the shim decodes a `test_source` of `codec` in `container`
/// on the CPU to the command line's frames, of `size` after `filters`
fn assert_decodes_as_the_command_line(
    container: Container,
    codec: Codec,
    filters: Option<&str>,
    (width, height): (usize, usize),
) {
    let dir = tempfile::tempdir().unwrap();
    let source = test_source(dir.path(), container, codec);

    let expected = command_line_frames(&source, container, codec, filters, None)
        .expect("the command line decodes the source");
    let input = File::open(&source).unwrap();
    let (decoded, stats) = shim_frames(input, container, codec, filters).unwrap();

    assert_eq!(decoded.len(), FRAMES * frame_len(width, height));
    assert!(
        decoded == expected,
        "the shim's frames differ from the command line's"
    );
    let clean = DecodeStats {
        frames: FRAMES as u64,
        ..DecodeStats::default()
    };
    assert_eq!(stats, clean);
}

#[test]
fn the_libraries_are_those_of_the_headers() {
    assert!(libraries_match_headers());
}

#[test]
fn a_matroska_track_decodes_to_the_command_lines_frames() {
    assert_decodes_as_the_command_line(Container::Matroska, Codec::Hevc, None, (382, 214));
}

#[test]
fn a_bare_stream_decodes_to_the_command_lines_frames() {
    assert_decodes_as_the_command_line(Container::Hevc, Codec::Hevc, None, (382, 214));
}

#[test]
fn an_av1_track_decodes_to_the_command_lines_frames_through_dav1d() {
    assert_decodes_as_the_command_line(Container::Matroska, Codec::Av1, None, (382, 214));
}

#[test]
fn an_ivf_file_decodes_to_the_command_lines_frames_through_dav1d() {
    assert_decodes_as_the_command_line(Container::Ivf, Codec::Av1, None, (382, 214));
}

#[test]
fn the_filters_change_the_frames_as_on_the_command_line() {
    let filters = "crop=372:206:4:6,scale=190:104";

    assert_decodes_as_the_command_line(Container::Matroska, Codec::Hevc, Some(filters), (190, 104));
}

/// Reads its bytes until `left` runs out, then fails
struct FailingRead {
    bytes: io::Cursor<Vec<u8>>,
    left: usize,
}

impl Read for FailingRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Err(io::Error::other("the source went away"));
        }

        let len = buf.len().min(self.left);
        let read = self.bytes.read(&mut buf[..len])?;
        self.left -= read;
        Ok(read)
    }
}

#[test]
fn a_failed_read_ends_the_decode_with_its_error() {
    let dir = tempfile::tempdir().unwrap();
    let source = test_source(dir.path(), Container::Matroska, Codec::Hevc);
    let bytes = std::fs::read(&source).unwrap();
    let input = FailingRead {
        left: bytes.len() / 2,
        bytes: io::Cursor::new(bytes),
    };

    let failure = shim_frames(input, Container::Matroska, Codec::Hevc, None).unwrap_err();

    let DecodeError::Read(error) = failure else {
        panic!("the decode failed otherwise: {failure}");
    };
    assert_eq!(error.to_string(), "the source went away");
}

/// Whether the command line, decoding `source`, a track of `codec` in
/// `container`, through `api`, gives the frames it gives on the CPU.
/// Intel's Windows driver 32.0.101.8826 gave frames of zeros through
/// Vulkan. An API without a decode of AV1 fails the command line
fn command_line_decodes_right(
    source: &Path,
    container: Container,
    codec: Codec,
    api: HardwareApi,
) -> bool {
    let hwaccel = match api {
        HardwareApi::Vulkan => "vulkan",
        HardwareApi::D3d11va => "d3d11va",
        HardwareApi::Vaapi => "vaapi",
        HardwareApi::VideoToolbox => "videotoolbox",
    };
    let frames = |hwaccel| command_line_frames(source, container, codec, None, hwaccel);
    let through_api = frames(Some(hwaccel));

    through_api.is_some() && through_api == frames(None)
}

/// The hardware APIs ffmpeg decodes through on this platform
fn platform_apis() -> &'static [HardwareApi] {
    if cfg!(target_os = "macos") {
        &[HardwareApi::VideoToolbox]
    } else if cfg!(windows) {
        &[HardwareApi::Vulkan, HardwareApi::D3d11va]
    } else {
        &[HardwareApi::Vulkan, HardwareApi::Vaapi]
    }
}

/// Writes `frame`'s samples into `codes` as yuv420p10le with no bytes
/// between the rows. A P010 frame's samples are shifted down to their codes
fn push_planar_codes(frame: &DecodedFrame, codes: &mut Vec<u8>) {
    let code = |sample: &[u8]| (u16::from_le_bytes([sample[0], sample[1]]) >> 6).to_le_bytes();
    match frame.layout() {
        FrameLayout::Planar => {
            for plane in 0..3 {
                frame
                    .rows(plane)
                    .for_each(|row| codes.extend_from_slice(row));
            }
        }
        FrameLayout::P010 => {
            for row in frame.rows(0) {
                codes.extend(
                    row.as_chunks::<2>()
                        .0
                        .iter()
                        .flat_map(|sample| code(sample)),
                );
            }
            // the chroma plane holds Cb and Cr in turn
            for chroma in [0, 2] {
                for row in frame.rows(1) {
                    let pairs = row.as_chunks::<4>().0.iter();
                    codes.extend(pairs.flat_map(|pair| code(&pair[chroma..chroma + 2])));
                }
            }
        }
        FrameLayout::VulkanImage => panic!("a decoder of its own device gives no images"),
    }
}

#[test]
fn a_hardware_decode_gives_the_command_lines_frames() {
    let dir = tempfile::tempdir().unwrap();
    let tracks = [
        (Codec::Hevc, Container::Matroska),
        (Codec::Av1, Container::Matroska),
        (Codec::Av1, Container::Ivf),
    ];
    for (codec, container) in tracks {
        let source_dir = dir.path().join(format!("{codec:?}-{container:?}"));
        std::fs::create_dir(&source_dir).unwrap();
        let source = test_source(&source_dir, container, codec);
        for &api in platform_apis() {
            // a machine without such a device or such a decode, or a driver
            // whose own decode gives other frames, proves nothing about the
            // shim
            if !command_line_decodes_right(&source, container, codec, api) {
                continue;
            }

            for filters in [None, Some("crop=372:206:4:6")] {
                let config = DecoderConfig {
                    container,
                    codec,
                    hardware: Some(HardwareDevice { api, device: None }),
                    filters: filters.map(str::to_owned),
                    frames_held: 0,
                };
                let (mut decoder, opened) =
                    Decoder::open(&config, File::open(&source).unwrap()).unwrap();
                if opened.device_error.is_some() {
                    continue;
                }

                let mut decoded = Vec::new();
                let mut layouts = Vec::new();
                while let Some(frame) = decoder.next_frame().unwrap() {
                    layouts.push(frame.layout());
                    push_planar_codes(&frame, &mut decoded);
                }
                // a GPU that cannot take the stream proves nothing here
                if decoder.stats().software_fallback {
                    continue;
                }

                // a graph gives planar frames
                let expected = match filters {
                    Some(_) => FrameLayout::Planar,
                    None => FrameLayout::P010,
                };
                let context =
                    format!("{codec:?} in {container:?} through {api:?} with {filters:?}");
                assert!(
                    layouts.iter().all(|&layout| layout == expected),
                    "{context}"
                );

                let expected = command_line_frames(&source, container, codec, filters, None);
                assert!(
                    Some(decoded) == expected,
                    "{context}: the frames differ from the command line's"
                );
            }
        }
    }
}
