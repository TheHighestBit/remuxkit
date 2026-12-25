//! The attachments of the selected files

use std::collections::HashMap;
use std::path::Path;

use iced::widget::{Id, column, row, space};
use iced::{Center, Fill};
use remuxkit_core::probe::Attachment;
use remuxkit_core::spec::{ExtractRef, same_path};

use super::Message;
use super::file_edits::{FileEdit, is_attached};
use super::keys::Heading;
use super::opened::{CHIP_PADDING, open_alone, under_a_row};
use super::presses::edit_files;
use super::sections::{Top, count, fact_of};
use crate::files::{FileEntry, Session};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Section};
use crate::widgets::{self, Chip, chip, close, hinted, lead, mono};
use crate::workbench::table::{
    AttachmentOfMany, CLOSE, EXTRACT, FLAGS, GAP, HANDLE, INFO, OP, OUT, OptionalColumns,
    add_button, all_or_none, attached_row, extract_pair, format_cell, size_cell,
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
/// them, the attachments they came with, and the files that were attached.
/// `open` are the attachments whose files show. `None` without a file
pub fn view<'a>(
    of: &[(&'a FileEntry, &'a Session)],
    open: &[AttachmentKey],
    columns: OptionalColumns,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    if of.is_empty() {
        return None;
    }
    let files: Vec<&Session> = of.iter().map(|(_, session)| *session).collect();
    let files = &files[..];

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

    let rows = alike(of).into_iter().map(|alike| {
        let open = open.contains(&alike.key);
        alike.view(of.len(), open, columns, focus)
    });

    Some(
        column![top]
            .extend(rows)
            .extend(attached(files, columns, focus))
            .into(),
    )
}

/// What the attachments on one row have in common
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttachmentKey {
    name: Option<String>,
    mimetype: Option<String>,
}

impl AttachmentKey {
    pub fn of(attachment: &Attachment) -> AttachmentKey {
        AttachmentKey {
            name: attachment.filename.clone(),
            mimetype: attachment.mimetype.clone(),
        }
    }

    /// The stop of the arrow of its row
    pub fn stop(&self) -> Id {
        Id::from(format!("bulk.attachment.{self:?}"))
    }
}

/// The attachments of one key that a file came with
struct InFile<'a> {
    file: &'a FileEntry,
    attachments: Vec<&'a Attachment>,
    /// How many of them the output keeps
    kept: usize,
}

/// The attachments that share a row
struct Alike<'a> {
    key: AttachmentKey,
    files: Vec<InFile<'a>>,
}

/// The attachments that `files` came with. Those of one name and one type
/// share a row, in the order they are first met in
fn alike<'a>(files: &[(&'a FileEntry, &'a Session)]) -> Vec<Alike<'a>> {
    let mut rows: Vec<Alike<'a>> = Vec::new();
    let mut places: HashMap<(Option<&str>, Option<&str>), usize> = HashMap::new();
    for (file, session) in files {
        let kept: Vec<u64> = session.edits().spec.kept_attachments().collect();
        for attachment in &session.context().sources[0].attachments {
            let name = attachment.filename.as_deref();
            let mimetype = attachment.mimetype.as_deref();
            let place = *places.entry((name, mimetype)).or_insert_with(|| {
                rows.push(Alike {
                    key: AttachmentKey::of(attachment),
                    files: Vec::new(),
                });

                rows.len() - 1
            });
            let row = &mut rows[place].files;
            if row.last().is_none_or(|last| last.file.id != file.id) {
                row.push(InFile {
                    file,
                    attachments: Vec::new(),
                    kept: 0,
                });
            }
            if let Some(last) = row.last_mut() {
                last.attachments.push(attachment);
                last.kept += usize::from(kept.contains(&attachment.id));
            }
        }
    }

    rows
}

impl<'a> Alike<'a> {
    /// How many of its files keep it
    fn kept_in(&self) -> usize {
        self.files.iter().filter(|file| file.kept > 0).count()
    }

    /// The row in the table of `of` files, with its files under it while it
    /// is `open`. It takes no edit: a single attachment is edited in its file
    fn view(
        self,
        of: usize,
        open: bool,
        columns: OptionalColumns,
        focus: &Focus,
    ) -> Element<'a, Message> {
        let (glyph, hint) = match open {
            true => (theme::icon::CHEVRON, "Hide the files"),
            false => (theme::icon::CHEVRON_RIGHT, "Show the files"),
        };
        let unfold = Message::UnfoldAttachment(self.key.clone(), !open);
        let arrow = widgets::glyph_button(glyph)
            .padding(0)
            .on_press(unfold.clone());
        let arrow = focus.control(Area::Workbench, self.key.stop(), arrow);
        let (kept, all) = (self.kept_in(), self.files.len());
        let some_kept = (kept > 0 && kept < all)
            .then(|| Chip::new(format!("kept in {kept} of {all}"), |t| t.accent));
        let sizes = self.files.iter().flat_map(|file| &file.attachments);

        let row = AttachmentOfMany {
            info: hinted(arrow, hint),
            on_press: unfold,
            count: format!("{all}/{of}"),
            name: self.key.name.clone(),
            mimetype: self.key.mimetype.clone().unwrap_or_default(),
            size: sizes.map(|attachment| attachment.size).sum(),
            kept: kept > 0,
            chips: some_kept.into_iter().collect(),
        };
        let lines = open.then(|| {
            let lines = self.files.iter();
            under_a_row(lines.map(|file| file.view(kept > 0, columns, focus)))
        });

        column![row.view(columns)].extend(lines).into()
    }
}

impl<'a> InFile<'a> {
    /// The line of the file. `row_kept` says that another file, or this one,
    /// keeps the attachment
    fn view(
        &self,
        row_kept: bool,
        columns: OptionalColumns,
        focus: &Focus,
    ) -> Element<'a, Message> {
        let ink: fn(&theme::Theme) -> iced::widget::text::Style = match self.kept > 0 {
            true => theme::text::dim,
            false => theme::text::faint,
        };
        let ids = self.attachments.iter().map(|of| format!("#{}", of.id));
        let ids = mono(ids.collect::<Vec<_>>().join(" "))
            .size(theme::text::SMALL)
            .style(ink);
        let stop = format!(
            "bulk.file.{:?}.attachment.{}",
            self.file.id, self.attachments[0].id
        );
        let open = open_alone(self.file, Id::from(stop), theme::text::soft, focus);
        let excluded = (row_kept && self.kept == 0).then(|| Chip::new("excluded", |t| t.text_dim));
        let name = lead(open).spare(excluded.map(|of| chip(of, CHIP_PADDING)));

        let mut line = row![
            space().width(HANDLE),
            space().width(INFO),
            ids.width(OUT).center(),
            name
        ]
        .spacing(GAP)
        .align_y(Center)
        .width(Fill);
        if !columns.compact {
            let size = self.attachments.iter().map(|of| of.size).sum();
            line = line
                .push(format_cell(String::new(), ink, columns.format))
                .push(size_cell(size, ink));
        }
        let rest = columns.lang + GAP + FLAGS + GAP + EXTRACT + GAP + OP;
        let close = columns.close.then(|| space().width(CLOSE).into());

        line.push(space().width(rest)).extend(close).into()
    }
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

#[cfg(test)]
mod tests {
    use remuxkit_core::testing::{attachment, numbered_matroska_info, video};

    use super::*;
    use crate::bulk::table::sessions;
    use crate::files::{Files, Probe};

    /// Files with attachments of these names
    fn holding(names: &[&[Option<&str>]]) -> Files {
        let mut files = Files::default();
        for (at, names) in names.iter().enumerate() {
            let path = Path::new("m").join(format!("{at}.mkv"));
            let (id, _) = files.open(path.clone());
            let mut probe = numbered_matroska_info(vec![video(0)]);
            for (id, name) in (1..).zip(*names) {
                let mut attached = attachment(id);
                attached.filename = name.map(str::to_owned);
                probe.attachments.push(attached);
            }
            let session = Session::new(probe, &path);
            files.get_mut(id).unwrap().probe = Probe::Ready(Box::new(session));
        }

        files
    }

    /// The name of each row, how many files hold it and how many keep it
    fn rows(files: &Files) -> Vec<(Option<String>, usize, usize)> {
        let entries: Vec<&FileEntry> = files.iter().collect();
        let read: Vec<_> = sessions(&entries).collect();
        let rows = alike(&read).into_iter();

        rows.map(|row| (row.key.name.clone(), row.files.len(), row.kept_in()))
            .collect()
    }

    #[test]
    fn the_attachments_of_one_name_share_a_row() {
        let (font, cover) = (Some("a.ttf"), Some("cover.jpg"));
        let mut files = holding(&[&[font], &[], &[cover, font], &[None, None]]);
        let named = |name: &str| Some(name.to_owned());
        assert_eq!(
            rows(&files),
            [
                (named("a.ttf"), 2, 2),
                (named("cover.jpg"), 1, 1),
                // two without a name in one file are in one file
                (None, 1, 1)
            ]
        );

        // one that no output keeps has its row still
        let third = files.iter_mut().nth(2).unwrap().editable().unwrap();
        third.edit(|_, edits| edits.spec.attachments.clear());
        assert_eq!(
            rows(&files)[..2],
            [(named("a.ttf"), 2, 1), (named("cover.jpg"), 1, 0)]
        );
    }

    #[test]
    fn a_name_of_another_type_has_a_row_of_its_own() {
        let mut files = holding(&[&[Some("cover")], &[Some("cover")]]);
        let first = files.iter_mut().next().unwrap();
        let mut probe = numbered_matroska_info(vec![video(0)]);
        let mut attached = attachment(1);
        attached.filename = Some("cover".to_owned());
        attached.mimetype = Some("image/webp".to_owned());
        probe.attachments.push(attached);
        first.probe = Probe::Ready(Box::new(Session::new(probe, Path::new("m/0.mkv"))));
        assert_eq!(rows(&files).len(), 2);
    }
}
