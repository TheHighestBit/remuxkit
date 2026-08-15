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
}

/// Probe `input` with the `ffprobe` executable found on `PATH`.
///
/// Must be called from within a tokio runtime.
pub async fn probe(input: impl AsRef<Path>) -> Result<Vec<Track>, Error> {
    probe_with("ffprobe".as_ref(), input.as_ref()).await
}

/// Probe `input` with a specific `ffprobe` executable.
///
/// Must be called from within a tokio runtime.
pub async fn probe_with(ffprobe: &Path, input: &Path) -> Result<Vec<Track>, Error> {
    let mut cmd = tokio::process::Command::new(ffprobe);
    cmd.args(["-v", "error", "-print_format", "json", "-show_streams"])
        .arg(input)
        .stdin(Stdio::null());

    // Keep a console window from flashing when spawned from a GUI process
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let output = cmd.output().await.map_err(Error::ProbeSpawn)?;

    if !output.status.success() {
        return Err(Error::ProbeExit {
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    parse_tracks(&output.stdout)
}

fn parse_tracks(json: &[u8]) -> Result<Vec<Track>, Error> {
    let mut de = serde_json::Deserializer::from_slice(json);
    let raw: RawProbeOutput =
        serde_path_to_error::deserialize(&mut de).map_err(Error::ProbeParse)?;

    Ok(raw.streams.into_iter().map(Track::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_probe_document() {
        let json = r#"{
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160},
                {"index": 1, "codec_type": "audio", "codec_name": "dts", "channels": 6}
            ],
            "format": {"filename": "x.mkv"}
        }"#;

        let tracks = parse_tracks(json.as_bytes()).unwrap();
        assert_eq!(tracks.len(), 2);
        assert!(matches!(&tracks[0], Track::Video(v) if v.width == 3840));
        assert!(matches!(&tracks[1], Track::Audio(a) if a.channels == Some(6)));
    }

    #[test]
    fn parse_error_reports_json_path() {
        let json = r#"{"streams": [{"index": 0, "codec_type": "video", "width": "huge"}]}"#;

        match parse_tracks(json.as_bytes()) {
            Err(Error::ProbeParse(e)) => {
                assert_eq!(e.path().to_string(), "streams[0].width")
            }
            other => panic!("expected ProbeParse, got: {other:?}"),
        }
    }
}
