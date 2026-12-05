//! Reads, writes and edits Matroska files: the header readers, the reader
//! of a file's clusters, what a writer writes with, the editor of a file
//! in place, and the checker of a file's positions

mod attachments;
mod block;
mod chain;
mod check;
/// The copy of one Matroska file with some of its tracks' frames replaced.
/// remuxkit uses it until the muxer takes its place
#[doc(hidden)]
pub mod copy;
pub mod ebml;
mod edit;
pub mod encoding;
mod entry;
mod feed;
mod flac;
pub mod id;
mod identify;
#[cfg(test)]
mod identify_tests;
pub mod identity;
mod index;
mod info;
mod layout;
mod muxer;
mod packet;
mod read;
mod reader;
mod source_track;
mod splice;
mod tags;
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub mod testing;
mod track_start;
mod tracks;
mod webm;

use std::io;

pub use attachments::{AddedAttachment, MediaTypeOf};
#[cfg(any(test, feature = "test-util"))]
pub use check::check;
pub use check::{Checked, check_edited_positions, check_positions};
pub use edit::{AttachmentChanges, DeletedAttachment, InPlaceEdits, TrackEdit, edit_in_place};
pub use entry::TrackEntry;
pub use feed::{
    OneTrackMatroska, PacketFeed, read_track_entry, write_feed_frame, write_feed_start,
};
pub use flac::FlacTotals;
pub use identify::identify;
pub use identity::Identity;
pub use muxer::{
    Attachment, AttachmentData, BlockTimes, Finished, Head, Muxer, MuxerOptions, TimestampScale,
    TrackNumber, TrackStatistics,
};
pub use packet::{Additions, Frames, Packet, PacketBuf};
pub use reader::{
    AttachedFile, Chapters, DocType, MatroskaFile, MatroskaStream, SegmentInfo, Tags, Warning,
};
pub use source_track::SourceTrack;
pub use splice::{Encoded, EncodedBlock, EncodedStream};
pub use track_start::{TrackStart, read_track_start};
pub use tracks::{BlockAdditionMapping, EntryEdits, codec_id, codec_private, with_codec_private};

// What the copy alone is asked with and answers with, hidden as it is
#[doc(hidden)]
pub use attachments::AttachmentEdits;
#[doc(hidden)]
pub use feed::FeedPart;
#[doc(hidden)]
pub use tracks::{
    CodecPrivateEdit, CodecPrivateOf, KeptTrack, MappingEdits, OutputTrack, SplicedTrack,
};

/// Tri-state edit for values where mkvmerge distinguishes "don't touch"
/// from "set" and "remove"
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Edit<T> {
    /// Keep whatever the source has
    #[default]
    Keep,
    Set(T),
    /// Remove the value from the output
    Clear,
}

/// A flag of a track's entry that an edit sets. Their order here is the
/// order an edit writes them in
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TrackFlag {
    Default,
    Forced,
    HearingImpaired,
    VisualImpaired,
    Commentary,
    Original,
    TextDescriptions,
}

/// A track's language as its entry stores it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Language {
    /// The legacy Language element: an ISO 639-2 code
    pub iso_639_2: String,
    /// The LanguageBCP47 element
    pub bcp47: String,
}

/// The app the tests' files name as their writer
#[cfg(test)]
pub(crate) const TEST_APP: &str = "an app 1.0";

/// What the tests' copies are called with
#[cfg(test)]
pub(crate) const TEST_CALLER: copy::Caller<'static> = copy::Caller {
    app: TEST_APP,
    media_type: test_media_type,
    codec_private: first_two_bytes,
};

/// The CodecPrivate the tests' caller gives a track: the first two bytes of
/// the one it has. One of fewer fails with a message that names the track
#[cfg(test)]
pub(crate) fn first_two_bytes(track: u64, codec_private: &[u8]) -> Result<Vec<u8>, String> {
    match codec_private.get(..2) {
        Some(kept) => Ok(kept.to_vec()),
        None => Err(format!(
            "the CodecPrivate of track {track} has fewer than two bytes"
        )),
    }
}

/// The media type the tests' attached files get. A PNG is told by the
/// start of its bytes, whatever its name. A font and a text file are told
/// by their extension
#[cfg(test)]
pub(crate) fn test_media_type(path: &std::path::Path, start: &[u8]) -> &'static str {
    if start.starts_with(b"\x89PNG") {
        return "image/png";
    }

    match path.extension().and_then(|extension| extension.to_str()) {
        Some("otf") => "font/otf",
        Some("txt") => "text/plain",
        _ => "application/octet-stream",
    }
}

/// The data of one block: one frame as a Matroska block stores it
pub type Frame<'a> = &'a [u8];

/// A `Frame` held on its own
pub type FrameBuf = Vec<u8>;

/// Why a read, a write or an edit of a Matroska file failed
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The file is not Matroska as this crate reads it, or what a caller
    /// gave breaks the rules of the call
    #[error("{0}")]
    Format(String),
    /// A reader cannot give a block of the track of TrackNumber `number`,
    /// or a muxer cannot take a packet of the output's track `number`.
    /// `reason` says what the track is or has, as `has data that does not
    /// inflate`
    #[error("track {number} {reason}")]
    Track { number: u64, reason: String },
}

/// An I/O error keeps its kind. A format error is invalid data
impl From<Error> for io::Error {
    fn from(error: Error) -> io::Error {
        match error {
            Error::Io(error) => error,
            Error::Format(reason) => io::Error::new(io::ErrorKind::InvalidData, reason),
            error @ Error::Track { .. } => {
                io::Error::new(io::ErrorKind::InvalidData, error.to_string())
            }
        }
    }
}
