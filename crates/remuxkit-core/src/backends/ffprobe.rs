use std::path::Path;

use super::{TOOL_TIMEOUT, absolute_input, output_within};
use crate::error::{AvError, ProbeError};
use crate::probe::SpatialAudio;
use crate::tools::Tools;

/// Run ffprobe with `args` on `input`, returning its stdout. Non-zero
/// exits become [`ProbeError::Exit`] via the `-show_error` section
pub(crate) async fn run(tools: &Tools, args: &[&str], input: &Path) -> Result<Vec<u8>, ProbeError> {
    let mut cmd = tools.ffprobe.command();
    cmd.args(args).arg(absolute_input(input));
    let output = output_within(TOOL_TIMEOUT, &mut cmd)
        .await
        .map_err(|_| ProbeError::Timeout {
            tool: "ffprobe",
            secs: TOOL_TIMEOUT.as_secs(),
        })?
        .map_err(ProbeError::Spawn)?;

    if !output.status.success() {
        let err = parse_error(&output.stdout);
        return Err(ProbeError::Exit {
            status: output.status,
            code: err.code.map(AvError::from),
            message: err
                .string
                .unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).trim().to_owned()),
        });
    }

    Ok(output.stdout)
}

/// Error section of the ffprobe output document, populated by `-show_error`
/// on failure
#[derive(Debug, Default, serde::Deserialize)]
struct RawError {
    code: Option<i32>,
    string: Option<String>,
}

fn parse_error(json: &[u8]) -> RawError {
    #[derive(serde::Deserialize)]
    struct Doc {
        error: RawError,
    }

    serde_json::from_slice::<Doc>(json)
        .map(|d| d.error)
        .unwrap_or_default()
}

/// Whether ffprobe gives a Matroska TrackEntry of TrackType `track_type`
/// and `codec_id` a stream. ffprobe passes over a type other than video,
/// audio, subtitle and metadata. It passes over an entry without a CodecID
/// too, and one whose CodecID's first letter is not its type's
pub(crate) fn gives_matroska_stream(track_type: Option<u64>, codec_id: Option<&str>) -> bool {
    let letter = codec_id.and_then(|codec_id| codec_id.bytes().next());
    // TrackType defaults to 0, which no track has
    matches!(
        (track_type.unwrap_or(0), letter),
        (1, Some(b'V')) | (2, Some(b'A')) | (0x11 | 0x21, Some(b'D' | b'S'))
    )
}

/// Each Matroska CodecID's start, and the starts of the codec names ffprobe
/// gives a track of it. ffprobe names an AC-3 track that holds E-AC-3
/// frames `eac3`. A CodecID whose codec hangs on its CodecPrivate is not
/// here
const MATROSKA_CODEC_NAMES: &[(&str, &[&str])] = &[
    ("A_AAC", &["aac"]),
    ("A_AC3", &["ac3", "eac3"]),
    ("A_ALAC", &["alac"]),
    ("A_ATRAC/AT1", &["atrac1"]),
    ("A_DTS", &["dts"]),
    ("A_EAC3", &["eac3"]),
    ("A_FLAC", &["flac"]),
    ("A_MLP", &["mlp"]),
    ("A_MPEG/L2", &["mp2"]),
    ("A_MPEG/L1", &["mp1"]),
    ("A_MPEG/L3", &["mp3"]),
    ("A_OPUS", &["opus"]),
    ("A_PCM/FLOAT/IEEE", &["pcm_f"]),
    ("A_PCM/INT/BIG", &["pcm_"]),
    ("A_PCM/INT/LIT", &["pcm_"]),
    ("A_REAL/14_4", &["ra_144"]),
    ("A_REAL/28_8", &["ra_288"]),
    ("A_REAL/ATRC", &["atrac3"]),
    ("A_REAL/COOK", &["cook"]),
    ("A_REAL/SIPR", &["sipr"]),
    ("A_TRUEHD", &["truehd"]),
    ("A_TTA1", &["tta"]),
    ("A_VORBIS", &["vorbis"]),
    ("A_WAVPACK4", &["wavpack"]),
    ("D_WEBVTT/", &["webvtt"]),
    ("S_TEXT/UTF8", &["subrip"]),
    ("S_TEXT/ASCII", &["text"]),
    ("S_TEXT/ASS", &["ass"]),
    ("S_TEXT/SSA", &["ass"]),
    ("S_ASS", &["ass"]),
    ("S_SSA", &["ass"]),
    ("S_VOBSUB", &["dvd_subtitle"]),
    ("S_DVBSUB", &["dvb_subtitle"]),
    ("S_HDMV/PGS", &["hdmv_pgs_subtitle"]),
    ("S_HDMV/TEXTST", &["hdmv_text_subtitle"]),
    ("V_AV1", &["av1"]),
    ("V_DIRAC", &["dirac"]),
    ("V_FFV1", &["ffv1"]),
    ("V_JPEG2000", &["jpeg2000"]),
    ("V_MJPEG", &["mjpeg"]),
    ("V_MPEG1", &["mpeg1video"]),
    ("V_MPEG2", &["mpeg2video"]),
    ("V_MPEG4/ISO/AVC", &["h264"]),
    ("V_MPEG4/ISO/", &["mpeg4"]),
    ("V_MPEGH/ISO/HEVC", &["hevc"]),
    ("V_MPEGI/ISO/VVC", &["vvc"]),
    ("V_MPEG4/MS/V3", &["msmpeg4v3"]),
    ("V_PRORES", &["prores"]),
    ("V_THEORA", &["theora"]),
    ("V_UNCOMPRESSED", &["rawvideo"]),
    ("V_VP8", &["vp8"]),
    ("V_VP9", &["vp9"]),
    ("V_REAL/RV", &["rv"]),
];

/// Whether ffprobe's `codec_name` for a Matroska track agrees with the
/// track's `codec_id`. A CodecID the table does not know agrees with any
/// name
pub(crate) fn names_matroska_codec(codec_id: &str, codec_name: &str) -> bool {
    let known = (MATROSKA_CODEC_NAMES.iter()).find(|(start, _)| codec_id.starts_with(start));

    known.is_none_or(|(_, names)| names.iter().any(|name| codec_name.starts_with(name)))
}

/// What ffprobe's profile of an audio track says of its spatial audio. A
/// profile that names Atmos gives no objects or bed. "DTS-HD MA + DTS:X"
/// and "DTS-HD MA + DTS:X IMAX" name DTS:X
pub(crate) fn spatial_audio_of_profile(profile: Option<&str>) -> SpatialAudio {
    match profile {
        Some(profile) if profile.contains("Atmos") => SpatialAudio::Atmos {
            objects: None,
            bed: None,
        },
        Some(profile) if profile.contains("DTS:X") => SpatialAudio::DtsX,
        _ => SpatialAudio::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_error_section() {
        let err = parse_error(br#"{"error": {"code": -2, "string": "No such file or directory"}}"#);
        assert_eq!(err.code, Some(-2));
        assert_eq!(err.string.as_deref(), Some("No such file or directory"));

        let empty = parse_error(b"not json at all");
        assert_eq!(empty.code, None);
        assert_eq!(empty.string, None);
    }

    #[test]
    fn the_profile_names_atmos_and_dts_x() {
        let atmos = SpatialAudio::Atmos {
            objects: None,
            bed: None,
        };
        let cases = [
            (None, SpatialAudio::None),
            (Some("DTS-HD MA"), SpatialAudio::None),
            (Some("DTS-HD MA + DTS:X"), SpatialAudio::DtsX),
            (Some("DTS-HD MA + DTS:X IMAX"), SpatialAudio::DtsX),
            (Some("Dolby TrueHD + Dolby Atmos"), atmos.clone()),
            (Some("Dolby Digital Plus + Dolby Atmos"), atmos),
        ];

        for (profile, expected) in cases {
            assert_eq!(spatial_audio_of_profile(profile), expected, "{profile:?}");
        }
    }
}
