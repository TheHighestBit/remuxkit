use std::path::{Path, PathBuf};

use crate::backends::{TOOL_TIMEOUT, command, output_within};
use crate::error::Error;

/// Where the external binaries are. Construct one at startup and call
/// [`Tools::verify`] before doing anything else; the `backends` run them
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffprobe: PathBuf,
    pub mkvmerge: PathBuf,
    pub mkvpropedit: PathBuf,
    pub mkvextract: PathBuf,
    pub mediainfo: PathBuf,
    pub dovi_tool: PathBuf,
}

impl Default for Tools {
    /// Resolve every tool from `PATH`
    fn default() -> Self {
        Tools {
            ffprobe: "ffprobe".into(),
            mkvmerge: "mkvmerge".into(),
            mkvpropedit: "mkvpropedit".into(),
            mkvextract: "mkvextract".into(),
            mediainfo: "mediainfo".into(),
            dovi_tool: "dovi_tool".into(),
        }
    }
}

impl Tools {
    /// Locate each tool with the standard policy: a `tools` directory next
    /// to the running executable (the shipped layout), then a `tools`
    /// directory under the current directory (the dev layout), then `PATH`.
    ///
    /// Explicit user-provided paths take precedence over all of thi
    pub fn discover() -> Tools {
        Tools {
            ffprobe: locate("ffprobe"),
            mkvmerge: locate("mkvmerge"),
            mkvpropedit: locate("mkvpropedit"),
            mkvextract: locate("mkvextract"),
            mediainfo: locate("mediainfo"),
            dovi_tool: locate("dovi_tool"),
        }
    }

    /// Check that every tool can actually be launched
    pub async fn verify(&self) -> Result<(), Error> {
        check(&self.ffprobe, "ffprobe", &["-version"]).await?;
        check(&self.mkvmerge, "mkvmerge", &["--version"]).await?;
        check(&self.mkvpropedit, "mkvpropedit", &["--version"]).await?;
        check(&self.mkvextract, "mkvextract", &["--version"]).await?;
        check(&self.mediainfo, "mediainfo", &["--Version"]).await?;
        // TODO: a warning below dovi_tool 2.3.4, with tool discovery
        check(&self.dovi_tool, "dovi_tool", &["--version"]).await?;
        Ok(())
    }
}

fn locate(name: &str) -> PathBuf {
    let dirs = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("tools")))
        .into_iter()
        .chain(std::iter::once(PathBuf::from("tools")));

    locate_in(dirs, name)
}

/// First `dirs` entry containing the tool wins; bare name (resolved via
/// `PATH` at spawn time) otherwise
fn locate_in(dirs: impl IntoIterator<Item = PathBuf>, name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);

    for dir in dirs {
        let path = dir.join(&file);
        if path.is_file() {
            return std::path::absolute(&path).unwrap_or(path);
        }
    }

    name.into()
}

async fn check(path: &Path, tool: &'static str, args: &[&str]) -> Result<(), Error> {
    let unavailable = |source| Error::ToolUnavailable {
        tool,
        path: path.to_owned(),
        source,
    };

    let mut cmd = command(path);
    cmd.args(args);
    let output = output_within(TOOL_TIMEOUT, &mut cmd)
        .await
        .map_err(|_| unavailable(Some(std::io::ErrorKind::TimedOut.into())))?
        .map_err(|e| unavailable(Some(e)))?;

    if output.status.success() {
        Ok(())
    } else {
        Err(unavailable(None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verify_fails_for_missing_tool() {
        let tools = Tools {
            ffprobe: "definitely-not-a-real-ffprobe".into(),
            ..Default::default()
        };

        match tools.verify().await {
            Err(Error::ToolUnavailable { tool, .. }) => assert_eq!(tool, "ffprobe"),
            other => panic!("expected ToolUnavailable, got: {other:?}"),
        }
    }

    #[test]
    fn locate_prefers_tools_dir() {
        let dir = std::env::temp_dir().join("remuxkit-locate-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = format!("fakeprobe{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(dir.join(&file), b"").unwrap();

        let found = locate_in([dir.clone()], "fakeprobe");
        assert_eq!(found, dir.join(&file));
        assert!(found.is_absolute());

        assert_eq!(
            locate_in([dir], "missing-tool"),
            PathBuf::from("missing-tool"),
            "falls back to PATH resolution"
        );
    }
}
