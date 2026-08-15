use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::error::Error;

/// The external binaries remuxkit shells out to.
///
/// All subprocess invocations live in this module. Construct one at startup
/// and call [`Tools::verify`] before doing anything else.
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffprobe: PathBuf,
    pub mkvmerge: PathBuf,
}

impl Default for Tools {
    /// Resolve every tool from `PATH`
    fn default() -> Self {
        Tools {
            ffprobe: "ffprobe".into(),
            mkvmerge: "mkvmerge".into(),
        }
    }
}

impl Tools {
    /// Check that every tool can actually be launched
    pub async fn verify(&self) -> Result<(), Error> {
        check(&self.ffprobe, "ffprobe", &["-version"]).await?;
        check(&self.mkvmerge, "mkvmerge", &["--version"]).await?;
        Ok(())
    }

    /// Run ffprobe with `args` on `input`, returning its stdout. Non-zero
    /// exits become [`Error::ProbeExit`] via the `-show_error` section.
    pub(crate) async fn run_ffprobe(&self, args: &[&str], input: &Path) -> Result<Vec<u8>, Error> {
        let output = command(&self.ffprobe)
            .args(args)
            .arg(input)
            .output()
            .await
            .map_err(Error::ProbeSpawn)?;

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

    /// `mkvmerge -J` identification, best-effort per file: `None` when
    /// mkvmerge cannot read this particular input
    pub(crate) async fn mkvmerge_identify(&self, input: &Path) -> Option<Vec<u8>> {
        let output = command(&self.mkvmerge)
            .arg("-J")
            .arg(input)
            .output()
            .await
            .ok()?;

        // 0 = clean, 1 = identified with warnings
        matches!(output.status.code(), Some(0 | 1)).then_some(output.stdout)
    }
}

fn command(program: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.stdin(Stdio::null());

    // Keep a console window from flashing when spawned from a GUI process
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    cmd
}

async fn check(path: &Path, tool: &'static str, args: &[&str]) -> Result<(), Error> {
    let output = command(path)
        .args(args)
        .output()
        .await
        .map_err(|e| Error::ToolUnavailable {
            tool,
            path: path.to_owned(),
            source: Some(e),
        })?;

    if output.status.success() {
        Ok(())
    } else {
        Err(Error::ToolUnavailable {
            tool,
            path: path.to_owned(),
            source: None,
        })
    }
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

    #[tokio::test]
    async fn verify_fails_for_missing_tool() {
        let tools = Tools {
            ffprobe: "definitely-not-a-real-ffprobe".into(),
            mkvmerge: "mkvmerge".into(),
        };

        match tools.verify().await {
            Err(Error::ToolUnavailable { tool, .. }) => assert_eq!(tool, "ffprobe"),
            other => panic!("expected ToolUnavailable, got: {other:?}"),
        }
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
}
