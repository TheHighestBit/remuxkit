mod appending;
mod elements;
mod front_return;
mod moved_elements;
mod pass_phases;
mod placement;
mod plan_overlay;
mod room_search;
mod rooms;
mod seek_head_plan;
mod segment_cut;
mod voids;
mod writes;

#[cfg(test)]
mod appending_tests;
#[cfg(test)]
mod edit_against_mkvpropedit_tests;
#[cfg(test)]
mod edit_tests;
#[cfg(test)]
mod front_tests;
#[cfg(test)]
mod plan_overlay_tests;
#[cfg(test)]
mod rooms_tests;
#[cfg(test)]
mod seek_head_plan_tests;
#[cfg(test)]
mod segment_cut_tests;
#[cfg(test)]
mod test_files;

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use super::id::{self, Id};
use super::layout::Layout;
use super::{AddedAttachment, Edit, EntryEdits, Error, MediaTypeOf};

/// What an edit in place changes in a Matroska file
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InPlaceEdits {
    pub(crate) title: Edit<String>,
    pub(crate) tracks: Vec<TrackEdit>,
    /// `None` leaves the attachments as they are
    pub(crate) attachments: Option<AttachmentChanges>,
    /// Every Chapters goes. So do the Tags' targets that name a chapter
    pub(crate) drop_chapters: bool,
}

impl InPlaceEdits {
    /// The IDs of the elements the edits may write. Every edit may write the
    /// SeekHeads
    pub(crate) fn written_ids(&self) -> Vec<Id> {
        let mut ids = vec![id::SEEK_HEAD];
        if self.title != Edit::Keep {
            ids.push(id::INFO);
        }

        if !self.tracks.is_empty() {
            ids.push(id::TRACKS);
        }

        if self.attachments.is_some() {
            ids.push(id::ATTACHMENTS);
        }

        if self.attachments.is_some() || self.drop_chapters {
            ids.push(id::TAGS);
        }

        ids
    }
}

/// What an edit in place sets in the entry of one track
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrackEdit {
    /// The entry's TrackNumber. `None` for a track the probe found no entry
    /// of, which fails the edit
    pub(crate) number: Option<u64>,
    /// Checked against the entry's TrackUID when given
    pub(crate) uid: Option<u64>,
    /// How a message names the track
    pub(crate) label: String,
    pub(crate) entry: EntryEdits,
}

/// What an edit in place makes of the attachments
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AttachmentChanges {
    pub(crate) deleted: Vec<DeletedAttachment>,
    /// Written after the attachments that stay
    pub(crate) added: Vec<AddedAttachment>,
}

/// An attachment an edit in place deletes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeletedAttachment {
    /// Its place, as the probe numbers the attachments
    pub(crate) place: u64,
    /// Checked against the file's FileUID when given
    pub(crate) uid: Option<u64>,
}

/// Edits the Matroska file `path` in place. A stop at any point leaves the
/// old or the new values readable. Nothing is written when the edit is
/// refused. `media_type` names the media type of each file the edit
/// attaches. `progress` hears the share of the bytes written
pub(crate) fn edit_in_place(
    path: &Path,
    edits: &InPlaceEdits,
    media_type: MediaTypeOf,
    progress: &mut dyn FnMut(f32),
) -> Result<(), Error> {
    let plan = plan(path, edits, media_type)?;

    writes::apply(path, &plan, progress)
}

/// The writes that make `edits` to the file `path`. `media_type` names the
/// media type of each file they attach
fn plan(path: &Path, edits: &InPlaceEdits, media_type: MediaTypeOf) -> Result<writes::Plan, Error> {
    let mut input = BufReader::new(File::open(path)?);
    let layout = Layout::read(&mut input)?;
    let changes = elements::changes(&mut input, &layout, edits, media_type)?;

    room_search::plan(&mut input, &layout, changes)
}

/// The failure of an edit the file does not allow
fn refused(reason: String) -> Error {
    Error::Format(reason)
}
