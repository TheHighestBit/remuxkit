#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("Failed to parse raw JSON output from ffprobe")]
    ProbeParse(#[source] serde_path_to_error::Error<serde_json::Error>),
}
