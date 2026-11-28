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
pub struct InPlaceEdits {
    pub title: Edit<String>,
    pub tracks: Vec<TrackEdit>,
    /// `None` leaves the attachments as they are
    pub attachments: Option<AttachmentChanges>,
    /// Every Chapters goes. So do the Tags' targets that name a chapter
    pub drop_chapters: bool,
}

impl InPlaceEdits {
    /// The IDs of the elements the edits may write. Every edit may write the
    /// SeekHeads
    pub fn written_ids(&self) -> Vec<Id> {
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
pub struct TrackEdit {
    /// The entry's TrackNumber. `None` for a track the probe found no entry
    /// of, which fails the edit
    pub number: Option<u64>,
    /// Checked against the entry's TrackUID when given
    pub uid: Option<u64>,
    /// How a message names the track
    pub label: String,
    pub entry: EntryEdits,
}

/// What an edit in place makes of the attachments
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachmentChanges {
    pub deleted: Vec<DeletedAttachment>,
    /// Written after the attachments that stay
    pub added: Vec<AddedAttachment>,
}

/// An attachment an edit in place deletes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletedAttachment {
    /// Its place, as the probe numbers the attachments
    pub place: u64,
    /// Checked against the file's FileUID when given
    pub uid: Option<u64>,
}

/// Edits the Matroska file `path` in place. A stop at any point leaves the
/// old or the new values readable. Nothing is written when the edit is
/// refused. An element that starts with a CRC-32 is changed only when its
/// data matches it, and then gets the CRC-32 of its new data. `media_type`
/// names the media type of each file the edit attaches. `progress` hears
/// the share of the bytes written
pub fn edit_in_place(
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
    let plan = room_search::plan(&mut input, &layout, changes)?;

    // every element is a descendant of a Segment that has a CRC-32. The
    // whole file would be read to verify it, and again for the new one. A
    // plan may write though the edits name no element: it drops a SeekHead's
    // stale entry, and brings Info back ahead of the clusters
    if !plan.steps.is_empty() && layout.all(id::CRC_32).next().is_some() {
        return Err(refused(
            "the Segment has a CRC-32 of the whole file, which an edit in place does not \
             compute"
                .to_owned(),
        ));
    }

    Ok(plan)
}

/// The failure of an edit the file does not allow
fn refused(reason: String) -> Error {
    Error::Format(reason)
}
