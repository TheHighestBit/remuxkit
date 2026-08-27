#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("`{tool}` at `{}` is not usable", path.display())]
    ToolUnavailable {
        tool: &'static str,
        path: std::path::PathBuf,
        #[source]
        source: Option<std::io::Error>,
    },

    #[error("Failed to probe `{}`", path.display())]
    Probe {
        path: std::path::PathBuf,
        #[source]
        source: ProbeError,
    },

    #[error("Failed to launch {tool}")]
    JobSpawn {
        tool: &'static str,
        #[source]
        source: std::io::Error,
    },

    #[error("Invalid remux spec: {}", join(errors))]
    InvalidSpec {
        errors: Vec<crate::remux::SpecError>,
    },

    #[error(transparent)]
    Job(#[from] crate::job::JobError),

    #[error("Failed to move the finished output `{}` into place", tmp.display())]
    Finalize {
        tmp: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Why ffprobe produced no usable document for a file
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("Failed to execute ffprobe")]
    Spawn(#[source] std::io::Error),

    #[error("ffprobe exited with {status}: {message}")]
    Exit {
        status: std::process::ExitStatus,
        /// `error.string` from ffprobe's `-show_error` section, falling back
        /// to raw stderr when no structured error was produced
        message: String,
        /// AVERROR code from `-show_error`, when ffprobe reported one
        code: Option<i32>,
    },

    #[error("Failed to parse raw JSON output from ffprobe")]
    Parse(#[source] serde_path_to_error::Error<serde_json::Error>),
}

impl ProbeError {
    pub(crate) fn at(self, path: &std::path::Path) -> Error {
        Error::Probe {
            path: path.to_owned(),
            source: self,
        }
    }
}

fn join(errors: &[crate::remux::SpecError]) -> String {
    let list: Vec<String> = errors.iter().map(ToString::to_string).collect();
    list.join("; ")
}
