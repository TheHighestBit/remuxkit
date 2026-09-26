mod ebml;
mod id;

use std::io;

/// Why a Matroska copy failed
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The input is not Matroska as the copy reads it
    #[error("{0}")]
    Format(String),
}
