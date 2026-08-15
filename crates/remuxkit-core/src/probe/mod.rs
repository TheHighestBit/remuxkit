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
/// Must be called from within a tokio runtime.
pub async fn probe_with(ffprobe: &Path, input: &Path) -> Result<MediaInfo, Error> {
    let mut cmd = tokio::process::Command::new(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_streams",
        "-show_format",
        "-show_error",
    ])
    .arg(input)
    .stdin(Stdio::null());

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

    parse(&output.stdout)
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
