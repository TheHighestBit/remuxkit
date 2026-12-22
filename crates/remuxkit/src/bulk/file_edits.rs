//! Edits of whole files, not of their tracks

use std::path::PathBuf;

use remuxkit_core::plan::PlanContext;
use remuxkit_core::spec::Edit;

use crate::files::{Container, Edits, FileEntry, FileId, Files, Probe, Session};
use crate::workbench::name_as_title;
use crate::workbench::set::set_title;

/// What an edit sets in every file it reaches
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEdit {
    /// Whether a job may write over files that are there already
    Overwrite(bool),
    /// The outputs go to this folder, each under the name it has
    Folder(PathBuf),
    /// Each output goes to the folder of its input
    BesideInput,
    /// What every file becomes. One that is in another container is remuxed
    /// to it even when nothing else changes
    Container(Container),
    /// Whether the files are edited in place once each of them can be
    InPlace(bool),
    /// The title of every file. Empty for none
    Title(String),
    /// Each file's own name as its title
    TitleFromFileName,
    /// Each file has the title that it came with
    OwnTitle,
}

impl FileEdit {
    fn make(&self, context: &PlanContext, edits: &mut Edits) {
        match self {
            FileEdit::Overwrite(set) => edits.spec.overwrite = *set,
            FileEdit::Folder(folder) => {
                let output = edits.output_path();
                write_to(edits, folder.join(output.file_name().unwrap_or_default()));
            }
            FileEdit::BesideInput => {
                let output = edits.output_path();
                let name = output.file_name().unwrap_or_default();
                write_to(edits, edits.spec.input.with_file_name(name));
            }
            FileEdit::Container(container) => {
                let output = edits.output_path();
                // `.mka` and `.mks` name an MKV too
                if Container::of(&output) != *container {
                    write_to(edits, output.with_extension(container.extension()));
                }
                edits.remux_unchanged = edits.new_container(context).is_some();
            }
            FileEdit::InPlace(set) => {
                edits.in_place_with_others = *set;
                // the consent that the file gave alone ends too
                if !set {
                    edits.set_in_place(false);
                }
            }
            FileEdit::Title(title) => {
                set_title(&mut edits.spec, &context.sources, title.clone());
            }
            FileEdit::TitleFromFileName => {
                if let Some(name) = name_as_title(&edits.spec.input) {
                    set_title(&mut edits.spec, &context.sources, name);
                }
            }
            FileEdit::OwnTitle => edits.spec.title = Edit::Keep,
        }
    }

    /// Whether the edit would change anything in the file of `session`
    pub fn changes(&self, session: &Session) -> bool {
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

/// Has the output go to `path`. One that would take the place of its input
/// gets another name
fn write_to(edits: &mut Edits, path: PathBuf) {
    let input = &edits.spec.input;
    let path = match path == *input {
        true => {
            let stem = input.file_stem().unwrap_or_default().to_string_lossy();
            let extension = Container::of(&path).extension();
            input.with_file_name(format!("{stem}.remux.{extension}"))
        }
        false => path,
    };

    if path != edits.output_path() {
        edits.set_output_path(path);
    }
}
