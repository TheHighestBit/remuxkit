use std::path::Path;

use super::{PQ_COLOUR, run_tool};
use crate::tools::ToolProgram;

/// The width and height of the picture of `encode_av1_test_pattern`
pub const AV1_PATTERN_SIZE: (u16, u16) = (256, 144);

/// The frame rate of the picture of `encode_av1_test_pattern`, as a
/// fraction
pub const AV1_PATTERN_RATE: (u32, u32) = (24000, 1001);

/// How many frames `encode_av1_test_pattern` encodes: two GOPs of 24
pub const AV1_PATTERN_FRAMES: usize = 48;

/// Static HDR10 metadata in libsvtav1's form. libsvtav1 writes it after the
/// sequence header of each key unit. The mastering display has BT.2020
/// primaries and runs from 0.0001 to 1000 nits. MaxCLL is 1000 and MaxFALL
/// 400
pub const SVT_STATIC_HDR10_PARAMS: &str = "mastering-display=G(0.17,0.797)B(0.131,0.046)\
                                           R(0.708,0.292)WP(0.3127,0.329)L(1000,0.0001):\
                                           content-light=1000,400";

/// Encodes `AV1_PATTERN_FRAMES` frames of a PQ test pattern of
/// `AV1_PATTERN_SIZE` at `AV1_PATTERN_RATE` with libsvtav1, into `output`
/// in the container `format`. Its GOPs hide frames and show them later.
/// With `static_hdr10`, libsvtav1 takes those parameters
pub fn encode_av1_test_pattern(
    ffmpeg: &ToolProgram,
    output: &Path,
    format: &str,
    static_hdr10: Option<&str>,
) {
    let to = output.to_string_lossy();
    let ((width, height), (rate, scale)) = (AV1_PATTERN_SIZE, AV1_PATTERN_RATE);
    // a 10-bit picture, tagged with BT.2020 primaries and matrix and with
    // PQ. The tags change no sample
    let pq_test_pattern = format!(
        "testsrc2=size={width}x{height}:rate={rate}/{scale},format=yuv420p10le,{PQ_COLOUR}"
    );
    let input = ["-v", "error", "-y", "-f", "lavfi", "-i", &pq_test_pattern];
    let encoder = ["-c:v", "libsvtav1", "-preset", "11", "-crf", "40"];
    // a GOP of 24 frames, whose mini-GOPs hide frames for later
    let gop = ["-g", "24"];
    let static_hdr10: Vec<&str> = (static_hdr10.into_iter())
        .flat_map(|params| ["-svtav1-params", params])
        .collect();
    let frames = AV1_PATTERN_FRAMES.to_string();
    let written = ["-frames:v", &frames, "-f", format, &to];
    let args = [&input[..], &encoder, &gop, &static_hdr10, &written].concat();
    run_tool(ffmpeg, &args);
}

/// Writes an HEVC twin of the AV1 track of `av1` to `to`, in Matroska.
/// libdav1d decodes the track, and x265 codes its frames without loss. The
/// twin's frames carry the track's static HDR10 metadata
pub fn lossless_hevc_twin(ffmpeg: &ToolProgram, av1: &Path, to: &Path) {
    let (from, to) = (av1.to_string_lossy(), to.to_string_lossy());
    let decode = ["-v", "error", "-y", "-c:v", "libdav1d", "-i", &from];
    let lossless = [
        "-c:v",
        "libx265",
        "-x265-params",
        "lossless=1:log-level=error",
    ];
    let frames = ["-pix_fmt", "yuv420p10le", "-fps_mode", "passthrough"];
    let written = ["-f", "matroska", &to];
    run_tool(
        ffmpeg,
        &[&decode[..], &lossless, &frames, &written].concat(),
    );
}
