mod attachments;
#[cfg(test)]
mod check;
mod copy;
pub(crate) mod ebml;
mod edit;
// TODO: Step::Extract, the encodes' extraction and the GUI's covers run through it
#[allow(dead_code)]
mod extract;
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
mod splice;
mod tags;
mod track_start;
mod tracks;

use std::io;

pub(crate) use attachments::{AddedAttachment, AttachmentEdits};
#[cfg(test)]
pub(crate) use check::check;
pub(crate) use copy::{Block, Copier, CopyEdits};
pub(crate) use edit::{
    AttachmentChanges, DeletedAttachment, InPlaceEdits, TrackEdit, edit_in_place,
};
pub(crate) use feed::{FeedPart, read_track_entry, write_feed_frame, write_feed_start};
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
