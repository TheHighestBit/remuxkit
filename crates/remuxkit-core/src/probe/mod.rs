mod convert;
mod types;

pub use types::*;

use std::path::Path;
use std::process::Stdio;

use crate::error::Error;

/// Top-level document shape of `ffprobe -print_format json` output
#[derive(Debug, serde::Deserialize)]
struct RawProbeOutput {
    #[serde(default)]
    streams: Vec<RawStream>,
    #[serde(default)]
    format: RawFormat,
}

/// Probe `input` with the `ffprobe` executable found on `PATH`.
///
/// Must be called from within a tokio runtime.
pub async fn probe(input: impl AsRef<Path>) -> Result<MediaInfo, Error> {
    probe_with("ffprobe".as_ref(), input.as_ref()).await
}

/// Probe `input` with a specific `ffprobe` executable.
///
/// Runs two ffprobe invocations in parallel: one for stream/format metadata
/// and one decoding the first video frame for bitstream analysis.
///
/// Must be called from within a tokio runtime.
pub async fn probe_with(ffprobe: &Path, input: &Path) -> Result<MediaInfo, Error> {
    const METADATA_ARGS: &[&str] = &[
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_streams",
        "-show_format",
        "-show_error",
    ];
    const FRAME_ARGS: &[&str] = &[
        "-v",
        "error",
        "-print_format",
        "json",
        "-select_streams",
        "v:0",
        "-read_intervals",
        "%+#1",
        "-show_frames",
        "-show_error",
    ];

    let (metadata, frames) = tokio::join!(
        run_ffprobe(ffprobe, METADATA_ARGS, input),
        run_ffprobe(ffprobe, FRAME_ARGS, input),
    );

    let mut info = parse(&metadata?)?;
    if let Some(frame) = frames.ok().and_then(|out| parse_first_frame(&out)) {
        convert::attach_bitstream(&mut info.tracks, frame);
    }

    Ok(info)
}

async fn run_ffprobe(ffprobe: &Path, args: &[&str], input: &Path) -> Result<Vec<u8>, Error> {
    let mut cmd = tokio::process::Command::new(ffprobe);
    cmd.args(args).arg(input).stdin(Stdio::null());

    // Keep a console window from flashing when spawned from a GUI process
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let output = cmd.output().await.map_err(Error::ProbeSpawn)?;

    if !output.status.success() {
        let err = parse_error(&output.stdout);
        return Err(Error::ProbeExit {
            status: output.status,
            code: err.code,
            message: err
                .string
                .unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).trim().to_owned()),
        });
    }

    Ok(output.stdout)
}

/// Error section of the output document, populated by `-show_error` on failure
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

fn parse_first_frame(json: &[u8]) -> Option<RawFrame> {
    #[derive(serde::Deserialize)]
    struct Doc {
        #[serde(default)]
        frames: Vec<RawFrame>,
    }

    serde_json::from_slice::<Doc>(json)
        .ok()?
        .frames
        .into_iter()
        .next()
}

fn parse(json: &[u8]) -> Result<MediaInfo, Error> {
    let mut de = serde_json::Deserializer::from_slice(json);
    let raw: RawProbeOutput =
        serde_path_to_error::deserialize(&mut de).map_err(Error::ProbeParse)?;

    Ok(MediaInfo {
        container: raw.format.into(),
        tracks: raw.streams.into_iter().map(Track::from).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_document() {
        let json = r#"{
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160,
                 "side_data_list": [
                    {"side_data_type": "Content light level metadata", "max_content": 1114, "max_average": 109},
                    {"side_data_type": "Mastering display metadata", "red_x": "11408507/16777216", "min_luminance": "50/10000", "max_luminance": "4000/1"},
                    {"side_data_type": "DOVI configuration record", "dv_profile": 8, "dv_level": 10, "rpu_present_flag": 1, "el_present_flag": 0, "bl_present_flag": 1, "dv_bl_signal_compatibility_id": 1}
                 ]},
                {"index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6}
            ],
            "format": {
                "filename": "x.mkv",
                "format_name": "matroska,webm",
                "duration": "8971.463000",
                "size": "34215479539",
                "bit_rate": "24189987",
                "tags": {"title": "Some Movie"}
            }
        }"#;

        let info = parse(json.as_bytes()).unwrap();
        assert_eq!(info.tracks.len(), 2);
        assert!(matches!(&info.tracks[1], Track::Audio(a) if a.channels == Some(6)));

        let Track::Video(v) = &info.tracks[0] else {
            panic!("expected video track")
        };
        assert_eq!(v.width, 3840);
        assert!(matches!(v.hdr, HdrFormat::DolbyVision(_)));
        let h = v.hdr10.expect("hdr10 info parsed from side data");
        assert_eq!(h.max_cll, Some(1114));
        assert_eq!(h.max_fall, Some(109));
        assert_eq!(h.max_luminance, Some(4000.0));

        let c = &info.container;
        assert_eq!(c.format.as_deref(), Some("matroska,webm"));
        assert_eq!(c.duration_secs, Some(8971.463));
        assert_eq!(c.size_bytes, Some(34_215_479_539));
        assert_eq!(c.bit_rate, Some(24_189_987));
        assert_eq!(c.title.as_deref(), Some("Some Movie"));
    }

    #[test]
    fn parses_document_without_format() {
        let info = parse(br#"{"streams": []}"#).unwrap();
        assert!(info.tracks.is_empty());
        assert_eq!(info.container.format, None);
        assert_eq!(info.container.duration_secs, None);
    }

    #[test]
    fn parses_first_frame() {
        let json = r#"{
            "frames": [
                {"pict_type": "I", "interlaced_frame": 0,
                 "color_primaries": "bt2020", "color_transfer": "smpte2084",
                 "side_data_list": [
                    {"side_data_type": "Dolby Vision RPU Data"},
                    {"side_data_type": "Mastering display metadata", "max_luminance": "4000/1"}
                 ]},
                {"pict_type": "P"}
            ]
        }"#;

        let f = parse_first_frame(json.as_bytes()).expect("first frame");
        assert_eq!(f.pict_type.as_deref(), Some("I"));
        assert_eq!(f.color_transfer.as_deref(), Some("smpte2084"));
        assert_eq!(f.side_data_list.len(), 2);

        assert!(parse_first_frame(br#"{"frames": []}"#).is_none());
        assert!(parse_first_frame(b"garbage").is_none());
    }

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
    fn parse_error_reports_json_path() {
        let json = r#"{"streams": [{"index": 0, "codec_type": "video", "width": "huge"}]}"#;

        match parse(json.as_bytes()) {
            Err(Error::ProbeParse(e)) => {
                assert_eq!(e.path().to_string(), "streams[0].width")
            }
            other => panic!("expected ProbeParse, got: {other:?}"),
        }
    }
}
