//! The sections below the tracks in the table, which hold what the selected
//! files have as a whole: their chapters and their attachments

use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, text};

use super::attachments::AttachmentKey;
use super::file_edits::FileEdit;
use super::keys::Heading;
use super::presses::edit_files;
use super::shown::heading_id;
use super::{Message, attachments, chapters};
use crate::files::{FileEntry, Session};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Section};
use crate::widgets::{STRIP_RULE, hairline, hinted};
use crate::workbench::table::{OptionalColumns, STRIP_PADDING, group_row, section_heading};

/// The sections of `files` with their headings, in the order of the view of
/// one file. `open` are the attachments whose files show. `focus` has the
/// focus that each is drawn with
pub fn view<'a, 'f>(
    files: &[(&'a FileEntry, &'a Session)],
    open: &[AttachmentKey],
    columns: OptionalColumns,
    focus: impl Fn(Heading) -> &'f Focus,
) -> impl Iterator<Item = (Heading, Element<'a, Message>)> {
    let read: Vec<&Session> = files.iter().map(|(_, session)| *session).collect();
    let chapters = chapters::view(&read, columns, focus(Heading::Chapters));
    let attachments = attachments::view(files, open, columns, focus(Heading::Attachments));
    let sections = [
        (Heading::Chapters, chapters),
        (Heading::Attachments, attachments),
    ];

    (sections.into_iter()).filter_map(|(heading, section)| Some((heading, section?)))
}

/// Something to say of the files in the line below a heading
#[derive(Debug, PartialEq, Eq)]
pub struct Fact {
    pub words: String,
    /// What shows on hover
    pub hint: Option<String>,
}

/// What the heading of a section holds
pub struct Top<'a> {
    pub heading: Heading,
    pub section: Section,
    /// How many of the files have what the section is about
    pub having: usize,
    /// After the count
    pub after: Option<Element<'a, Message>>,
    pub actions: Option<Element<'a, Message>>,
    /// What else there is to say of the files, in a line below the heading
    pub facts: Vec<Fact>,
}

impl<'a> Top<'a> {
    /// The heading over the sections of `of` files. It shows the cursor as
    /// `focus` says
    pub fn view(self, of: usize, columns: OptionalColumns, focus: &Focus) -> Element<'a, Message> {
        let count = format!("{}/{of}", self.having);
        let name = match self.heading {
            Heading::Attachments => "attachments",
            Heading::Chapters | Heading::Tracks(_) => "chapters",
        };
        let title = section_heading(name, count, self.section);
        let cursor = Some((heading_id(self.heading), focus.rings_row()));
        let heading = group_row(
            title,
            self.after,
            false,
            self.actions,
            None,
            columns,
            cursor,
        );
        let facts = (!self.facts.is_empty()).then(|| {
            let said = |words: String| {
                text(words)
                    .size(theme::text::SMALL)
                    .style(theme::text::soft)
                    .wrapping(Wrapping::WordOrGlyph)
            };
            let facts = self.facts.into_iter().enumerate().flat_map(|(at, fact)| {
                let words = said(fact.words);
                let words = match fact.hint {
                    Some(hint) => hinted(words, hint),
                    None => words.into(),
                };

                (at > 0)
                    .then(|| said("·".to_owned()).into())
                    .into_iter()
                    .chain([words])
            });
            let facts = row(facts).spacing(4).wrap();
            // in line with the names of the tracks
            let padding = STRIP_PADDING.left(STRIP_PADDING.left + STRIP_RULE);
            let facts = container(facts).padding(padding);

            column![facts, hairline(|t| t.border_subtle)].into()
        });

        column![heading].extend(facts).into()
    }
}

/// How many of `files` are as `is` says
pub fn count(files: &[&Session], is: impl Fn(&Session) -> bool) -> usize {
    files.iter().filter(|file| is(file)).count()
}

/// `edited in 3`. `None` for no file
pub fn fact_of(words: &str, count: usize) -> Option<Fact> {
    (count > 0).then(|| Fact {
        words: format!("{words} {count}"),
        hint: None,
    })
}

/// The `↺` that makes `edit`, which gives each of `files` the `what` it came
/// with. None while each has that
pub fn own_button<'a>(
    what: &str,
    edit: FileEdit,
    files: &[&Session],
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let press = edit_files(edit, files)?;

    let own = button(theme::icon::glyph(theme::icon::RESET).size(theme::text::SMALL))
        .on_press(press)
        .padding([1, 2])
        .style(theme::button::ghost);
    let own = focus.control(Area::Workbench, Id::from(format!("bulk.own.{what}")), own);

    Some(hinted(
        own,
        format!("Give each file the {what} it came with"),
    ))
}
