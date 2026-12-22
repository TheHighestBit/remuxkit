use crate::files::{FileId, Files};
use crate::theme::{self, Element};
use crate::widgets;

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

/// The workbench while several files are selected
pub fn view<'a, Message: 'a>(count: usize) -> Element<'a, Message> {
    widgets::nothing_here(theme::icon::FILM, format!("{count} files selected"), None)
}
