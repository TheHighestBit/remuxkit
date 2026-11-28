mod attachments;
mod block;
mod chain;
mod check;
mod copy;
pub(crate) mod ebml;
mod edit;
pub(crate) mod extract;
mod feed;
mod flac;
// some IDs only the tests' files have
#[allow(dead_code)]
pub(crate) mod id;
mod identify;
#[cfg(test)]
mod identify_tests;
mod identity;
mod index;
mod info;
mod layout;
mod read;
mod splice;
mod tags;
mod track_start;
mod tracks;

use std::io;

pub(crate) use attachments::{AddedAttachment, AttachmentEdits, MediaTypeOf};
#[cfg(test)]
pub(crate) use check::check;
pub(crate) use check::{check_edited_positions, check_positions};
pub(crate) use copy::{Block, Caller, Copier, CopyEdits};
pub(crate) use edit::{
    AttachmentChanges, DeletedAttachment, InPlaceEdits, TrackEdit, edit_in_place,
};
pub(crate) use feed::{
    FeedPart, OneTrackMatroska, read_track_entry, write_feed_frame, write_feed_start,
};
pub(crate) use identify::identify;
pub(crate) use identity::{AttachedFile, ContentEncoding, Identity, TrackEntry};
#[cfg(test)]
pub(crate) use identity::{Colour, ContentCompression, MasteringMetadata, Video};
pub(crate) use splice::{Encoded, EncodedBlock, EncodedStream};
pub(crate) use track_start::read_track_start;
pub(crate) use tracks::{
    BlockAdditionMapping, CodecPrivateEdit, EntryEdits, KeptTrack, MappingEdits, OutputTrack,
    SplicedTrack, codec_id, codec_private, with_codec_private,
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
pub(crate) enum TrackFlag {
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
pub(crate) struct Language {
    /// The legacy Language element: an ISO 639-2 code
    pub(crate) iso_639_2: String,
    /// The LanguageBCP47 element
    pub(crate) bcp47: String,
}

/// The app the tests' files name as their writer
#[cfg(test)]
pub(crate) const TEST_APP: &str = "an app 1.0";

/// What the tests' copies are called with
#[cfg(test)]
pub(crate) const TEST_CALLER: Caller<'static> = Caller {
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

/// An I/O error keeps its kind. A format error is invalid data
impl From<Error> for io::Error {
    fn from(error: Error) -> io::Error {
        match error {
            Error::Io(error) => error,
            Error::Format(reason) => io::Error::new(io::ErrorKind::InvalidData, reason),
        }
    }
}
