//! Edits of whole files, not of their tracks

use std::path::{Path, PathBuf};

use remuxkit_core::plan::PlanContext;

use crate::files::{Edits, FileEntry, FileId, Files, Probe, Session, default_output};

/// What an edit sets in every file it reaches
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEdit {
    /// Whether a job may write over files that are there already
    Overwrite(bool),
    /// The outputs go to this folder, each under the name it has
    Folder(PathBuf),
    /// Each output goes to the folder of its input
    BesideInput,
}

impl FileEdit {
    fn make(&self, _context: &PlanContext, edits: &mut Edits) {
        match self {
            FileEdit::Overwrite(set) => edits.spec.overwrite = *set,
            FileEdit::Folder(folder) => move_output(edits, folder),
            FileEdit::BesideInput => {
                if let Some(folder) = edits.spec.input.parent().map(Path::to_owned) {
                    move_output(edits, &folder);
                }
            }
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

/// Has the output go to `folder` under the name it has. One that was named
/// as its input takes another name where the input is
fn move_output(edits: &mut Edits, folder: &Path) {
    let before = edits.output_path();
    let moved = folder.join(before.file_name().unwrap_or_default());
    let path = match moved == edits.spec.input {
        true => default_output(&edits.spec.input),
        false => moved,
    };

    if path != before {
        edits.set_output_path(path);
    }
}
