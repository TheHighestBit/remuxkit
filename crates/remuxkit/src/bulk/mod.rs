mod edits;
mod goal;
mod outputs;
mod questions;
mod review;
mod rows;
mod summary;
mod table;
#[cfg(test)]
mod testing;

use iced::widget::{container, row, text};
use iced::{Center, Fill};
use remuxkit_core::bulk::{DvGoal, RowKey};
use remuxkit_core::probe::TrackKind;

use crate::files::{FileEntry, FileId, Files, Probe};
use crate::focus::Focus;
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::{self, DecodeOnFacts};

pub use edits::{Question, RowEdit, answer, class_reach, follow, make, row_reach, settle};
pub use review::{changing, view as review};
pub use table::reached;

/// What the panes of the selected files send
#[derive(Debug, Clone)]
pub enum Message {
    /// Open the file alone. The selection stays behind it
    Open(FileId),
    /// What becomes of the Dolby Vision in every file. `None` leaves it as
    /// the files came
    Goal(Option<DvGoal>),
    /// Make this edit on the tracks of a row
    Edit(RowKey, RowEdit),
    /// Make this edit on every track of a kind
    EditAll(TrackKind, RowEdit),
    /// The answer to the question that this edit of the row of this name
    /// left in these files: whether it is made there too
    Answer(Vec<FileId>, (String, RowEdit), bool),
    /// From the `Decode on` picker, which every job shares
    DecodeOn(workbench::Message),
    /// Queue the job of every file that will change
    Apply,
    /// Have these files remuxed, or not, although nothing in them changes
    RemuxUnchanged(Vec<FileId>, bool),
    /// Take the queued jobs of these files out of the queue
    Dequeue(Vec<FileId>),
    /// Stop the running jobs of these files
    Cancel(Vec<FileId>),
    /// Run the failed jobs of these files again as they were
    Retry(Vec<FileId>),
    /// Take the reports of these files away, so that edits reach them again
    EditAgain(Vec<FileId>),
}

/// The files that are edited together. A file that is opened alone leaves
/// them as they are
#[derive(Debug, Default)]
pub struct State {
    /// None or at least two. In no order, since the rail has one
    selected: Vec<FileId>,
    /// Where a range starts: the file pressed last, or opened last
    anchor: Option<FileId>,
}

impl State {
    pub fn holds(&self, file: FileId) -> bool {
        self.selected.contains(&file)
    }

    /// The selected files in the order of the rail
    pub fn files(&self, files: &Files) -> Vec<FileId> {
        let ids = files.iter().map(|file| file.id);

        ids.filter(|id| self.holds(*id)).collect()
    }

    /// Has the next range start at `file`
    pub fn start_ranges_at(&mut self, file: FileId) {
        self.anchor = Some(file);
    }

    /// The files from the one a range starts at to `file`, both included
    pub fn range_to(&self, file: FileId, files: &Files) -> Vec<FileId> {
        let ids: Vec<FileId> = files.iter().map(|file| file.id).collect();
        let at = |id: FileId| ids.iter().position(|of| *of == id);
        let Some(to) = at(file) else {
            return Vec::new();
        };
        let from = self.anchor.and_then(at).unwrap_or(to);

        ids[from.min(to)..=from.max(to)].to_vec()
    }

    /// Selects `files` in place of the files selected before. One file is
    /// no selection, and comes back to be opened alone
    pub fn select(&mut self, files: Vec<FileId>) -> Option<FileId> {
        if let [] | [_] = files[..] {
            self.selected.clear();
            return files.first().copied();
        }

        self.selected = files;

        None
    }

    /// Takes `file` out of the selected ones. A file that is left alone is
    /// no selection, and comes back to be opened
    pub fn remove(&mut self, file: FileId) -> Option<FileId> {
        self.selected.retain(|of| *of != file);
        if let [alone] = self.selected[..] {
            self.selected.clear();
            return Some(alone);
        }

        None
    }
}

/// How many of `files` were read. A file that a job edited in place is
/// read again. It counts as read, since its report stands for it
fn read_count(files: &[&FileEntry]) -> usize {
    let unread = |file: &&&FileEntry| {
        file.job.is_none() && matches!(file.probe, Probe::Waiting | Probe::Pending)
    };

    files.len() - files.iter().filter(unread).count()
}

/// The workbench while `files` are selected. It waits until each of them
/// was read, since an edit made before that would miss the others
pub fn view<'a>(
    files: &[&'a FileEntry],
    decode_on: DecodeOnFacts<'a>,
    focus: &'a Focus,
) -> Element<'a, Message> {
    let read = read_count(files);
    if read < files.len() {
        let line = format!("Reading {read} of {}", files.len());
        let reading = row![
            widgets::spinner(18.0, true),
            text(line).style(theme::text::soft)
        ]
        .spacing(10)
        .align_y(Center);

        return container(reading).center(Fill).into();
    }

    table::view(files, decode_on, focus)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use remuxkit_core::testing::{audio, info};

    use super::*;
    use crate::files::failed_job;

    #[test]
    fn a_file_read_again_after_its_job_holds_nothing_up() {
        let mut files = Files::default();
        let (read, _) = files.open("m/read.mkv".into());
        let (reading, _) = files.open("m/reading.mkv".into());
        let (edited, _) = files.open("m/edited.mkv".into());
        let probe = Probe::ready(info(vec![audio(1)]), Path::new("m/read.mkv"));
        files.get_mut(read).unwrap().probe = probe;
        files.get_mut(edited).unwrap().job = Some(failed_job());
        let count = |files: &Files| read_count(&files.iter().collect::<Vec<_>>());
        assert_eq!(count(&files), 2);

        let error = remuxkit_core::error::Error::Job(remuxkit_core::job::JobError::Cancelled);
        files.get_mut(reading).unwrap().probe = Probe::Failed(error.into());
        assert_eq!(count(&files), 3, "a file that did not read is done with");
    }
}
