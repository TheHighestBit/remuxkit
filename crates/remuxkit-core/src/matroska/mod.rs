#[cfg(test)]
mod check;
mod copy;
pub(crate) mod ebml;
// some IDs only the tests' files have
#[allow(dead_code)]
pub(crate) mod id;
mod index;
mod info;
mod tags;
mod tracks;

use std::io;

#[cfg(test)]
pub(crate) use check::check;
pub(crate) use copy::{Copier, CopyEdits};
// TODO: drop the allow once the planner builds the copy's edits
#[allow(unused_imports)]
pub(crate) use tracks::{BlockAdditionMapping, KeptTrack, MappingEdits};

/// The data of one block: one frame as a Matroska block stores it
pub(crate) type Frame<'a> = &'a [u8];

/// A `Frame` held on its own
pub(crate) type FrameBuf = Vec<u8>;

/// Why a Matroska copy failed
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The input is not Matroska as the copy reads it, or the frames given
    /// back break the copy's rules
    #[error("{0}")]
    Format(String),
}
