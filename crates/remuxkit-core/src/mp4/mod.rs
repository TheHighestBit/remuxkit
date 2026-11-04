mod boxes;
mod edits;
mod movie;
mod sample_entry;
mod sample_tables;
mod top_level;

#[cfg(test)]
mod damaged_files_tests;
#[cfg(test)]
mod ffprobe_packets_tests;
#[cfg(test)]
mod movie_tests;
#[cfg(test)]
mod sample_tables_tests;

use std::io;

// TODO: step 2 (MP4 entries and times) and step 3 (the probe) use the reader through these
#[allow(unused_imports)]
pub(crate) use self::{
    boxes::{ChildBox, FourCc},
    edits::{EditList, EditRefusal, MediaEdit},
    movie::{MediaHeader, Movie, Refusal, Track, TrackHeader, TrackReference},
    sample_entry::{EntryFields, SampleEntry, SoundExtension, SoundFields, VisualFields},
    sample_tables::{Sample, SampleCountMismatch, SampleTables, Samples},
};

/// Why an MP4 file cannot be read
#[derive(Debug, thiserror::Error)]
pub(crate) enum Mp4Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The box at `path` breaks the format's rules
    #[error("{path}: {reason}")]
    Malformed { path: String, reason: String },
    #[error("the file has no moov box")]
    NoMovie,
    #[error("the moov box takes {0} bytes, more than the reader reads")]
    MovieTooLarge(u64),
    #[error(transparent)]
    Refused(#[from] FileRefusal),
}

/// A kind of file the reader does not read, though the file is sound
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum FileRefusal {
    /// The file has `mvex` in its `moov`, or a top-level `moof`
    #[error("the file is fragmented")]
    Fragmented,
    #[error("the file's moov box is compressed")]
    CompressedMovie,
}
