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

    #[error("Failed to extract attachment #{id} from `{}`", path.display())]
    Extract {
        path: std::path::PathBuf,
        id: u64,
        #[source]
        source: ExtractError,
    },

    #[error("Failed to move the finished {} into place; still at {}", plural(tmps.len()), listed(tmps))]
    Finalize {
        /// The staging paths the files stayed at
        tmps: Vec<std::path::PathBuf>,
        /// The first rename's error
        #[source]
        source: std::io::Error,
    },
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "file" } else { "files" }
}

fn listed(paths: &[std::path::PathBuf]) -> String {
    let quoted: Vec<String> = paths.iter().map(|p| format!("`{}`", p.display())).collect();
    quoted.join(", ")
}

/// Why ffprobe produced no usable document for a file
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("Failed to execute ffprobe")]
    Spawn(#[source] std::io::Error),

    #[error("{}", exit_message(.code, .message))]
    Exit {
        status: std::process::ExitStatus,
        /// `error.string` from ffprobe's `-show_error` section, falling back
        /// to raw stderr when no structured error was produced
        message: String,
        /// From `-show_error`, when ffprobe reported one
        code: Option<AvError>,
    },

    #[error("Failed to parse raw JSON output from ffprobe")]
    Parse(#[source] serde_path_to_error::Error<serde_json::Error>),

    #[error("{tool} gave no answer within {secs} seconds")]
    Timeout { tool: &'static str, secs: u64 },
}

/// Why mkvextract wrote no file
#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    #[error("Failed to execute mkvextract")]
    Spawn(#[source] std::io::Error),

    #[error("mkvextract: {message}")]
    Exit {
        status: std::process::ExitStatus,
        /// The `#GUI#error` lines mkvextract printed, joined
        message: String,
    },

    #[error("mkvextract gave no answer within {secs} seconds")]
    Timeout { secs: u64 },
}

/// An error code from ffprobe's `-show_error`. ffmpeg's own are
/// `FFERRTAG`s, four characters packed little-endian and negated; the rest
/// are negated `errno` values
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvError {
    /// `INDA`: no demuxer took the file — a foreign format, or a damaged one
    InvalidData,
    Other(i32),
}

const fn fferrtag(chars: &[u8; 4]) -> i32 {
    -i32::from_le_bytes(*chars)
}

impl AvError {
    /// Custom wording for the error code
    pub fn explain(self) -> Option<&'static str> {
        match self {
            AvError::InvalidData => {
                Some("ffprobe recognised no format: not a media file, or a damaged one")
            }
            AvError::Other(_) => None,
        }
    }
}

const INVALIDDATA: i32 = fferrtag(b"INDA");

impl From<i32> for AvError {
    fn from(code: i32) -> AvError {
        match code {
            INVALIDDATA => AvError::InvalidData,
            _ => AvError::Other(code),
        }
    }
}

/// The explanation when there is one, else ffprobe's words
fn exit_message(code: &Option<AvError>, message: &str) -> String {
    match code.and_then(AvError::explain) {
        Some(explanation) => explanation.to_owned(),
        None => format!("ffprobe: {message}"),
    }
}

impl ProbeError {
    /// The code ffprobe reported, when it ran and reported one
    pub fn code(&self) -> Option<AvError> {
        match self {
            ProbeError::Exit { code, .. } => *code,
            _ => None,
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_fferrtags() {
        // what `ffprobe -show_error` prints for a file no demuxer takes
        assert_eq!(AvError::from(-1094995529), AvError::InvalidData);
        assert_eq!(
            AvError::from(-2),
            AvError::Other(-2),
            "errno values pass through"
        );
    }
}
