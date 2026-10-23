use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::decode::{
    Container, DecodeError, DecodeStats, DecodedFrame, Decoder, DecoderConfig, FrameLayout,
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
    }
}

/// A second of ffmpeg's test picture as 10-bit HEVC in `container`, written
/// by the bundle's ffmpeg into `dir`. x265 codes its 382 by 214 as 384 by
/// 216, with a conformance window. A keyframe every 8 frames and B-frames
/// make several IRAP pictures and reordered frames
fn test_source(dir: &Path, container: Container) -> PathBuf {
    let path = dir.join("source");
    let output = Command::new(TEST_HELPER)
        .arg(LinkedTool::Ffmpeg.selector())
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi"])
        .args(["-i", "testsrc2=size=382x214:rate=24:duration=1"])
        .args(["-pix_fmt", "yuv420p10le", "-c:v", "libx265"])
        .args(["-x265-params", "log-level=error:keyint=8:bframes=3"])
        .args(["-f", ffmpeg_format(container)])
        .arg(&path)
        .output()
        .expect("the bundle has its helper");
    assert!(output.status.success(), "{output:?}");

    path
}

/// The frames the command line decodes from `source`, yuv420p10le one after
/// another. `filters` run on the decoded picture. `hwaccel` names the
/// hardware API that decodes, where the CPU does not
fn command_line_frames(
    source: &Path,
    container: Container,
    filters: Option<&str>,
    hwaccel: Option<&str>,
) -> Vec<u8> {
    let mut command = Command::new(TEST_HELPER);
    command
        .arg(LinkedTool::Ffmpeg.selector())
        .args(["-nostdin", "-v", "error"]);
    if let Some(hwaccel) = hwaccel {
        command.args(["-hwaccel", hwaccel]);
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
    assert!(output.status.success(), "{output:?}");

    output.stdout
}

/// The frames the shim decodes from `input`, as `command_line_frames` lays
/// them out, and what the decoder counted
fn shim_frames(
    input: impl Read + Send + 'static,
    container: Container,
    filters: Option<&str>,
) -> Result<(Vec<u8>, DecodeStats), DecodeError> {
    let config = DecoderConfig {
        container,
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

/// Asserts that the shim decodes a `test_source` in `container` to the
/// command line's frames, of `size` after `filters`
fn assert_decodes_as_the_command_line(
    container: Container,
    filters: Option<&str>,
    (width, height): (usize, usize),
) {
    let dir = tempfile::tempdir().unwrap();
    let source = test_source(dir.path(), container);

    let expected = command_line_frames(&source, container, filters, None);
    let (decoded, stats) = shim_frames(File::open(&source).unwrap(), container, filters).unwrap();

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
    assert_decodes_as_the_command_line(Container::Matroska, None, (382, 214));
}

#[test]
fn a_bare_stream_decodes_to_the_command_lines_frames() {
    assert_decodes_as_the_command_line(Container::Hevc, None, (382, 214));
}

#[test]
fn the_filters_change_the_frames_as_on_the_command_line() {
    let filters = "crop=372:206:4:6,scale=190:104";

    assert_decodes_as_the_command_line(Container::Matroska, Some(filters), (190, 104));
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
    let source = test_source(dir.path(), Container::Matroska);
    let bytes = std::fs::read(&source).unwrap();
    let input = FailingRead {
        left: bytes.len() / 2,
        bytes: io::Cursor::new(bytes),
    };

    let failure = shim_frames(input, Container::Matroska, None).unwrap_err();

    let DecodeError::Read(error) = failure else {
        panic!("the decode failed otherwise: {failure}");
    };
    assert_eq!(error.to_string(), "the source went away");
}

/// The hardware APIs ffmpeg decodes HEVC through on this platform
/// Whether the command line, decoding the Matroska `source` through `api`,
/// gives the frames it gives on the CPU. Intel's Windows driver
/// 32.0.101.8826 gave frames of zeros through Vulkan
fn command_line_decodes_right(source: &Path, api: HardwareApi) -> bool {
    let hwaccel = match api {
        HardwareApi::Vulkan => "vulkan",
        HardwareApi::D3d11va => "d3d11va",
        HardwareApi::Vaapi => "vaapi",
        HardwareApi::VideoToolbox => "videotoolbox",
    };
    let through_api = command_line_frames(source, Container::Matroska, None, Some(hwaccel));

    through_api == command_line_frames(source, Container::Matroska, None, None)
}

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
    let source = test_source(dir.path(), Container::Matroska);
    for &api in platform_apis() {
        for filters in [None, Some("crop=372:206:4:6")] {
            let config = DecoderConfig {
                container: Container::Matroska,
                hardware: Some(HardwareDevice { api, device: None }),
                filters: filters.map(str::to_owned),
                frames_held: 0,
            };
            let (mut decoder, opened) =
                Decoder::open(&config, File::open(&source).unwrap()).unwrap();
            // this machine has no such device, or a driver whose own decode
            // gives other frames, which proves nothing about the shim
            if opened.device_error.is_some() || !command_line_decodes_right(&source, api) {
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
            assert!(layouts.iter().all(|&layout| layout == expected), "{api:?}");

            let expected = command_line_frames(&source, Container::Matroska, filters, None);
            let context = format!("{api:?} with {filters:?}");
            assert!(
                decoded == expected,
                "{context}: the frames differ from the command line's"
            );
        }
    }
}
