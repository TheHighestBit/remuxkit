mod boxes;
mod clock;
mod codec_private;
mod edits;
mod enhancement_layer;
mod entry;
mod file_order;
mod movie;
mod payload;
mod sample_entry;
mod sample_tables;
mod top_level;
mod track_entry;

#[cfg(test)]
mod clock_tests;
#[cfg(test)]
mod damaged_files_tests;
#[cfg(test)]
mod enhancement_layer_tests;
#[cfg(test)]
mod entry_tests;
#[cfg(test)]
mod ffmpeg_encode_times_tests;
#[cfg(test)]
mod ffprobe_packets_tests;
#[cfg(test)]
mod file_order_tests;
#[cfg(test)]
mod mkvmerge_tests;
#[cfg(test)]
mod movie_tests;
#[cfg(test)]
mod sample_tables_tests;

use std::io;

pub(crate) use self::{
    clock::{
        CarryEditRefusal, Move, Packing, TrackClock, millis_of_nearest_tick, nanos_of_nearest_tick,
    },
    enhancement_layer::{EnhancementLayerSets, with_enhancement_layer_sets},
    entry::{
        Colour, EntryError, EntryRefusal, MatroskaEntry, MediaFacts, colr_colour, display_size,
        projection_pose, specified_colour,
    },
    file_order::{FileOrderReader, TrackBlocks},
    movie::{Movie, Refusal, Track},
    payload::PayloadChange,
    sample_tables::SampleCountMismatch,
};

// TODO: step 11 (the bake) uses the rest of the reader through these
#[allow(unused_imports)]
pub(crate) use self::{
    boxes::{ChildBox, FourCc},
    clock::{TimedBlock, TimedBlocks},
    edits::{EditList, EditRefusal, MediaEdit},
    entry::{AudioFacts, DolbyVisionRecord, VideoFacts},
    file_order::Mp4Frame,
    movie::{MediaHeader, TrackHeader, TrackReference},
    sample_entry::{EntryFields, SampleEntry, SoundExtension, SoundFields, VisualFields},
    sample_tables::{ChunkSamples, Chunks, Sample, SampleTables, Samples},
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
    #[error("a sample of track {track_id} at byte {offset} runs past the end of the file")]
    SampleOutsideFile { track_id: u32, offset: u64 },
    #[error("a sample of track {track_id} takes {size} bytes, more than the reader reads")]
    SampleTooLarge { track_id: u32, size: u64 },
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
