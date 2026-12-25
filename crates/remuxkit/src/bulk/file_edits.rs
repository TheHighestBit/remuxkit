//! Edits of whole files, not of their tracks

use std::path::{Path, PathBuf};

use remuxkit_core::ops::extract::attachment_path_after_input;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::spec::{ChapterPlan, Edit, same_path};

use crate::files::{Container, Edits, FileEntry, FileId, Files, Probe, Session, default_output};
use crate::workbench::set::set_title;
use crate::workbench::{self, AttachmentPath, chapters_in_output, extract_chapters, name_as_title};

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
    /// No file has a title
    ClearTitle,
    /// Each file's own name as its title
    TitleFromFileName,
    /// Each file has the title that it came with
    OwnTitle,
    /// `Chapter 01` and on as the names of the chapters
    NumberChapterNames,
    ClearChapterNames,
    RemoveChapters,
    /// Each file has the chapters that it came with
    OwnChapters,
    /// Whether the chapters are written to a file of their own beside each
    ExtractChapters(bool),
    /// The files' own attachments
    KeepAttachments,
    ExcludeAttachments,
    /// The files at these paths are attached to every file. An image is its
    /// cover, in place of the one it has
    Attach(Vec<PathBuf>),
    /// The attached file at this path is taken out again
    Detach(PathBuf),
    /// Whether the files' own attachments are written to files beside each
    ExtractAttachments(bool),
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
            FileEdit::ClearTitle => {
                set_title(&mut edits.spec, &context.sources, String::new());
            }
            FileEdit::TitleFromFileName => {
                if let Some(name) = name_as_title(&edits.spec.input) {
                    set_title(&mut edits.spec, &context.sources, name);
                }
            }
            FileEdit::OwnTitle => edits.spec.title = Edit::Keep,
            FileEdit::NumberChapterNames => {
                let input = &context.sources[0].chapters;
                edits.spec.chapters.number_names(input);
            }
            FileEdit::ClearChapterNames => {
                let input = &context.sources[0].chapters;
                edits.spec.chapters.clear_names(input);
            }
            FileEdit::RemoveChapters if holds_chapters(edits, context) => {
                edits.spec.chapters = ChapterPlan::Drop;
            }
            FileEdit::OwnChapters => edits.spec.chapters = ChapterPlan::Keep,
            FileEdit::ExtractChapters(true) if holds_chapters(edits, context) => {
                extract_chapters(&mut edits.spec, true);
            }
            FileEdit::ExtractChapters(false) => extract_chapters(&mut edits.spec, false),
            FileEdit::KeepAttachments => {
                workbench::keep_attachments(&mut edits.spec, &context.sources);
            }
            FileEdit::ExcludeAttachments => {
                workbench::exclude_attachments(&mut edits.spec, &mut edits.replaced_covers);
            }
            FileEdit::Attach(paths) => {
                for path in paths {
                    if !is_attached(edits, path) {
                        workbench::attach(edits, &context.sources, path.clone());
                    }
                }
            }
            FileEdit::Detach(path) => workbench::detach(
                &mut edits.spec,
                &mut edits.replaced_covers,
                &context.sources,
                path,
            ),
            FileEdit::ExtractAttachments(set) => {
                let to: Option<AttachmentPath> = set.then_some(attachment_path_after_input);
                workbench::extract_attachments(&mut edits.spec, &context.sources, to);
            }
            // there are none
            FileEdit::RemoveChapters | FileEdit::ExtractChapters(true) => {}
        }
    }

    /// Whether the edit would change anything in the file of `session`
    pub fn changes(&self, session: &Session) -> bool {
        let mut edits = session.edits().clone();
        self.make(session.context(), &mut edits);

        edits != *session.edits()
    }
}

/// Whether the file at `path` is attached to the output
pub fn is_attached(edits: &Edits, path: &Path) -> bool {
    let mut attached = edits.spec.attached_files();

    attached.any(|(of, _)| same_path(of, path))
}

/// Whether the output holds chapters
pub fn holds_chapters(edits: &Edits, context: &PlanContext) -> bool {
    let input = &context.sources[0];

    chapters_in_output(input, &edits.spec, &context.chapter_files) > 0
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

/// Has the output be an MKV again where [`FileEdit::Container`] made it a
/// WebM. A WebM that was named by hand stays one
pub fn reset_container(edits: &mut Edits) {
    let output = edits.output_path();
    let first = default_output(&edits.spec.input);
    let first = first.with_extension(Container::Webm.extension());
    let by_edit = edits.remux_unchanged || output.file_name() == first.file_name();
    if by_edit && Container::of(&output) == Container::Webm {
        write_to(edits, output.with_extension(Container::Mkv.extension()));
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
