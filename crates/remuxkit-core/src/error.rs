#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("Failed to execute ffprobe")]
    ProbeSpawn(#[source] std::io::Error),

    #[error("ffprobe exited with {status}: {stderr}")]
    ProbeExit {
        status: std::process::ExitStatus,
        stderr: String,
    },

    #[error("Failed to parse raw JSON output from ffprobe")]
    ProbeParse(#[source] serde_path_to_error::Error<serde_json::Error>),
}
