//! The attachments of the selected files

use std::path::Path;

use iced::widget::{Id, column};
use remuxkit_core::spec::{ExtractRef, same_path};

use super::Message;
use super::file_edits::{FileEdit, is_attached};
use super::keys::Heading;
use super::presses::edit_files;
use super::sections::{Top, count, fact_of};
use crate::files::Session;
use crate::focus::{Area, Focus};
use crate::theme::{Element, Section};
use crate::widgets::close;
use crate::workbench::table::{
    CLOSE, OptionalColumns, add_button, all_or_none, attached_row, extract_pair,
};

/// How many attachments `file` came with
fn own(file: &Session) -> usize {
    file.context().sources[0].attachments.len()
}

fn kept(file: &Session) -> usize {
    file.edits().spec.kept_attachments().count()
}

fn is_extracted(file: &Session) -> bool {
    let mut extracts = file.edits().spec.extracts.iter();

    extracts.any(|extract| matches!(extract.subject(), ExtractRef::Attachment(_)))
}

/// Extracts every attachment of `files`, or none once all are
pub fn extraction(files: &[&Session]) -> FileEdit {
    let extract = FileEdit::ExtractAttachments(true);
    let all_are = files.iter().any(|file| is_extracted(file))
        && !files.iter().any(|file| extract.changes(file));

    FileEdit::ExtractAttachments(!all_are)
}

/// Whether a row of `files` has the `×` of a file that was attached
pub fn have_a_close(files: &[&Session]) -> bool {
    (files.iter()).any(|file| file.edits().spec.attached_files().next().is_some())
}

/// How many of `files` have attachments in their output, the edits of all of
/// them, and the files that were attached. `None` without a file
pub fn view<'a>(
    files: &[&'a Session],
    columns: OptionalColumns,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    if files.is_empty() {
        return None;
    }

    let attached_to = |file: &Session| file.edits().spec.attached_files().next().is_some();
    let having = count(files, |file| kept(file) > 0 || attached_to(file));
    let excluded = count(files, |file| kept(file) < own(file));
    let extracted = count(files, is_extracted);
    let facts = fact_of("excluded in", excluded)
        .into_iter()
        .chain(fact_of("extracted from", extracted));

    let extract = |on| edit_files(FileEdit::ExtractAttachments(on), files);
    let (extract_all, extract_none) = (extract(true), extract(false));
    // keep-all and exclude-all act on what the files came with
    let actions = files.iter().any(|file| own(file) > 0).then(|| {
        let actions = all_or_none(
            edit_files(FileEdit::KeepAttachments, files),
            edit_files(FileEdit::ExcludeAttachments, files),
            columns,
        );
        let extractable = extract_all.is_some() || extract_none.is_some();

        extract_pair(actions, extractable, extract_all, extract_none, columns)
    });
    let top = Top {
        heading: Heading::Attachments,
        section: Section::Attachments,
        having,
        after: Some(add_button(
            Section::Attachments,
            Message::ChooseAttachment,
            "Attach cover art or a font to every file",
        )),
        actions,
        facts: facts.collect(),
    };
    let top = top.view(files.len(), columns, focus);

    Some(column![top].extend(attached(files, columns, focus)).into())
}

/// A row for each file that was attached to some of `files`, with how many
/// have it, and the `×` that takes it out of them
fn attached<'a>(
    files: &[&'a Session],
    columns: OptionalColumns,
    focus: &Focus,
) -> Vec<Element<'a, Message>> {
    let mut found: Vec<(&Path, Option<&str>)> = Vec::new();
    for (path, name) in files
        .iter()
        .flat_map(|file| file.edits().spec.attached_files())
    {
        if !found.iter().any(|(of, _)| same_path(of, path)) {
            found.push((path, name));
        }
    }

    let rows = found.into_iter().map(|(path, name)| {
        let having = count(files, |file| is_attached(file.edits(), path));
        let detach = close()
            .width(CLOSE)
            .on_press(Message::EditFiles(FileEdit::Detach(path.to_owned())));
        let id = Id::from(format!("bulk.detach.{}", path.display()));
        let detach = focus.control(Area::Workbench, id, detach);
        let of = format!("{having}/{}", files.len());

        attached_row(Some(of), path, name, None, detach, columns, None)
    });

    rows.collect()
}
