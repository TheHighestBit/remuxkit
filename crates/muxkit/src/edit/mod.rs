mod appending;
mod chapter_elements;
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
mod chapter_element_tests;
#[cfg(test)]
mod chapter_list_tests;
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
use super::{AddedAttachment, ChapterRow, Chapters, Edit, EntryEdits, Error, MediaTypeOf};

/// What an edit in place changes in a Matroska file
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InPlaceEdits {
    pub title: Edit<String>,
    pub tracks: Vec<TrackEdit>,
    /// `None` leaves the attachments as they are
    pub attachments: Option<AttachmentChanges>,
    pub chapters: ChapterEdit,
}

/// What an edit in place makes of the chapters
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ChapterEdit {
    /// The file's, as they are
    #[default]
    Keep,
    /// Every Chapters goes. So do the Tags' targets that name a chapter or
    /// an edition
    Drop,
    /// These rows, written over the file's chapters as `Chapters::of_rows`
    /// writes them. Every Chapters of the file gives way to the one they
    /// make. Of several, the rows are written over the ones a read takes:
    /// the first that a SeekHead lists, and without one the first in the
    /// file. The Tags keep the targets of the chapters and the editions
    /// the file then holds. A list without a row is `Drop`.
    ///
    /// Rows that state the chapters of the file's one Chapters leave that
    /// element as it is. The Tags are held to the list all the same.
    ///
    /// The file's Chapters have to match the CRC-32 they start with. So
    /// has a chapter, its EditionEntry or its ChapterDisplay that the rows
    /// change. The DocTypeVersion is raised to 4 where the rows add a
    /// ChapLanguageBCP47 to a chapter.
    ///
    /// Fails for a file whose Chapters only the search of its end found,
    /// where no SeekHead lists others. An edit writes no such element
    List(Vec<ChapterRow>),
    /// These Chapters, in place of every Chapters of the file. Nothing of
    /// the file's chapters stays. The Tags keep the targets of the
    /// chapters and the editions the new ones hold. Chapters without an
    /// edition are `Drop`.
    ///
    /// Chapters with the data of the file's one Chapters leave that
    /// element as it is. Where the file's Chapters start with a CRC-32,
    /// the new ones start with the CRC-32 of their own data. The
    /// DocTypeVersion is raised to 4 where they add a ChapLanguageBCP47
    /// to a chapter. Fails as `List` does for Chapters that only the
    /// search of the file's end found
    Element(Chapters),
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

        let writes_chapters = match &self.chapters {
            ChapterEdit::Keep | ChapterEdit::Drop => false,
            ChapterEdit::List(rows) => !rows.is_empty(),
            ChapterEdit::Element(chapters) => !chapters.is_empty(),
        };
        if writes_chapters {
            ids.push(id::CHAPTERS);
        }

        if self.attachments.is_some() || self.chapters != ChapterEdit::Keep {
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
