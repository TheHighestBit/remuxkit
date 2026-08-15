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

    #[error("Failed to execute ffprobe")]
    ProbeSpawn(#[source] std::io::Error),

    #[error("ffprobe exited with {status}: {message}")]
    ProbeExit {
        status: std::process::ExitStatus,
        /// `error.string` from ffprobe's `-show_error` section, falling back
        /// to raw stderr when no structured error was produced
        message: String,
        /// AVERROR code from `-show_error`, when ffprobe reported one
        code: Option<i32>,
    },

    #[error("Failed to parse raw JSON output from ffprobe")]
    ProbeParse(#[source] serde_path_to_error::Error<serde_json::Error>),

    #[error("Failed to launch {tool}")]
    JobSpawn {
        tool: &'static str,
        #[source]
        source: std::io::Error,
    },
}
