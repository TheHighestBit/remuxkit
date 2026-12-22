//! The attachments of the selected files

use std::path::Path;

use iced::widget::{Id, column, container, row};
use iced::{Center, Fill};
use remuxkit_core::spec::{ExtractRef, attachment_name, same_path};

use super::Message;
use super::file_edits::{FileEdit, is_attached};
use super::sections::{count, edit_button, fact_of, facts, section};
use crate::files::Session;
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Section};
use crate::widgets::{close, cut_text, hinted, mono, small_button};

const ATTACH: Id = Id::new("bulk.attach");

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

/// How many of `files` have attachments, the edits of all of them, and the
/// files that were attached. `None` without a file
pub fn view<'a>(files: &[&'a Session], focus: &Focus) -> Option<Element<'a, Message>> {
    if files.is_empty() {
        return None;
    }

    let having = count(files, |file| own(file) > 0);
    let excluded = count(files, |file| kept(file) < own(file));
    let extracted = count(files, is_extracted);
    let line = std::iter::once(format!("{having} of {} have attachments", files.len()))
        .chain(fact_of("excluded in", excluded))
        .chain(fact_of("extracted from", extracted));

    let attach = small_button("Attach a file…")
        .on_press(Message::ChooseAttachment)
        .style(theme::button::secondary);
    let attach = hinted(attach, "Attach cover art or a font to every file");
    let attach = focus.control(Area::Workbench, ATTACH, attach);
    let edits = [
        ("Keep all", FileEdit::KeepAttachments),
        ("Exclude all", FileEdit::ExcludeAttachments),
    ];
    let edits = edits.map(|(words, edit)| edit_button(words, edit, files, having, focus));
    let extract = extraction(files);
    let words = match extract {
        FileEdit::ExtractAttachments(false) => "Extract none",
        _ => "Extract all",
    };
    let extract = edit_button(words, extract, files, having, focus);
    let content = column![facts(line.collect())]
        .extend(attached(files, focus))
        .spacing(6);

    Some(section(
        "ATTACHMENTS",
        theme::text::section(Section::Attachments),
        std::iter::once(attach).chain(edits).chain([extract]),
        content.into(),
        None,
        focus,
    ))
}

/// A line for each file that was attached to some of `files`: its name, how
/// many have it, and the `×` that takes it out of them
fn attached<'a>(files: &[&'a Session], focus: &Focus) -> Vec<Element<'a, Message>> {
    let mut found: Vec<(&Path, Option<&str>)> = Vec::new();
    for (path, name) in files
        .iter()
        .flat_map(|file| file.edits().spec.attached_files())
    {
        if !found.iter().any(|(of, _)| same_path(of, path)) {
            found.push((path, name));
        }
    }

    let lines = found.into_iter().map(|(path, name)| {
        let having = count(files, |file| is_attached(file.edits(), path));
        let title = cut_text(
            attachment_name(path, name),
            theme::font::UI,
            theme::text::SMALL,
            theme::text::soft,
        );
        let title = hinted(title, path.display().to_string());
        let having = format!("attached to {having} of {}", files.len());
        let having = mono(having)
            .size(theme::text::SMALL)
            .style(theme::text::dim);
        let detach = close().on_press(Message::EditFiles(FileEdit::Detach(path.to_owned())));
        let id = Id::from(format!("bulk.detach.{}", path.display()));
        let detach = focus.control(Area::Workbench, id, detach);

        row![container(title).width(Fill), having, detach]
            .spacing(8)
            .align_y(Center)
            .into()
    });

    lines.collect()
}
