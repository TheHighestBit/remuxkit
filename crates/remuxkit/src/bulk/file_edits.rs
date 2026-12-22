//! Edits of whole files, not of their tracks

use remuxkit_core::plan::PlanContext;

use crate::files::{Edits, FileEntry, FileId, Files, Probe, Session};

/// What an edit sets in every file it reaches
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEdit {
    /// Whether a job may write over files that are there already
    Overwrite(bool),
}

impl FileEdit {
    fn make(&self, _context: &PlanContext, edits: &mut Edits) {
        match self {
            FileEdit::Overwrite(set) => edits.spec.overwrite = *set,
        }
    }

    /// Whether the edit would change anything in the file of `session`
    fn changes(&self, session: &Session) -> bool {
        let mut edits = session.edits().clone();
        self.make(session.context(), &mut edits);

        edits != *session.edits()
    }
}

/// Makes `edit` in those of `ids` that were read and that no job holds. A
/// file that has it already stays as it is, so that Undo finds an edit only
/// where something changed
pub fn edit_files(files: &mut Files, ids: &[FileId], edit: &FileEdit) {
    for id in ids {
        let file = files.get_mut(*id).filter(|file| takes(file, edit));
        if let Some(session) = file.and_then(FileEntry::editable) {
            session.edit(|context, edits| edit.make(context, edits));
        }
    }
}

/// Whether `edit` reaches `file` and changes something there
fn takes(file: &FileEntry, edit: &FileEdit) -> bool {
    match &file.probe {
        Probe::Ready(session) => file.job.is_none() && edit.changes(session),
        _ => false,
    }
}
