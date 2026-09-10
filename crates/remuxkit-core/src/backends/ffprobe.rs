use std::path::Path;

use super::{TOOL_TIMEOUT, absolute_input, command, output_within};
use crate::error::{AvError, ProbeError};
use crate::tools::Tools;

/// Run ffprobe with `args` on `input`, returning its stdout. Non-zero
/// exits become [`ProbeError::Exit`] via the `-show_error` section
pub(crate) async fn run(tools: &Tools, args: &[&str], input: &Path) -> Result<Vec<u8>, ProbeError> {
    let mut cmd = command(&tools.ffprobe);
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
}
