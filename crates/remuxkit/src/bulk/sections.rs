//! The sections below the tracks in the table, which hold what the selected
//! files have as a whole: their title, their chapters and their attachments

use iced::Center;
use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, text};

use super::fields::Fields;
use super::file_edits::FileEdit;
use super::table::{ROW_PADDING, section_heading};
use super::{Message, attachments, chapters, title};
use crate::files::Session;
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Section, Theme};
use crate::widgets::{hairline, hinted, small_button};

/// The sections of `files`, in the order of the view of one file
pub fn view<'a>(
    files: &[&'a Session],
    fields: &'a Fields,
    focus: &Focus,
) -> impl Iterator<Item = Element<'a, Message>> {
    let sections = [
        title::view(files, fields, focus),
        chapters::view(files, focus),
        attachments::view(files, focus),
    ];

    sections.into_iter().flatten()
}

/// A section under its heading, which has its `name` in `ink` and `buttons`.
/// `own` stands after `content`
pub fn section<'a>(
    name: &'static str,
    ink: impl Fn(&Theme) -> text::Style + 'a,
    buttons: impl IntoIterator<Item = Element<'a, Message>>,
    content: Element<'a, Message>,
    own: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let line = row![container(content).width(iced::Fill)]
        .extend(own)
        .spacing(9)
        .align_y(Center);

    column![
        section_heading(name, ink, buttons),
        hairline(|t| t.border_subtle),
        container(line).padding(ROW_PADDING),
    ]
    .into()
}

/// What a section says of the files in one line
pub fn facts<'a>(facts: Vec<String>) -> Element<'a, Message> {
    text(facts.join(" · "))
        .size(theme::text::SMALL)
        .style(theme::text::soft)
        .wrapping(Wrapping::WordOrGlyph)
        .into()
}

/// How many of `files` are as `is` says
pub fn count(files: &[&Session], is: impl Fn(&Session) -> bool) -> usize {
    files.iter().filter(|file| is(file)).count()
}

/// `edited in 3`. `None` for no file
pub fn fact_of(words: &str, count: usize) -> Option<String> {
    (count > 0).then(|| format!("{words} {count}"))
}

/// A button that makes `edit`. It tells in how many of `files` that changes
/// something where they are fewer than `of`, and takes no press where they
/// are none
pub fn edit_button<'a>(
    words: &str,
    edit: FileEdit,
    files: &[&Session],
    of: usize,
    focus: &Focus,
) -> Element<'a, Message> {
    let reached = count(files, |file| edit.changes(file));
    let label = match reached {
        0 => words.to_owned(),
        reached if reached < of => format!("{words} in {reached}"),
        _ => words.to_owned(),
    };
    let button = small_button(label)
        .on_press_maybe((reached > 0).then_some(Message::EditFiles(edit)))
        .style(theme::button::secondary);
    let id = Id::from(format!("bulk.files.{words}"));

    focus.control_if(reached > 0, Area::Workbench, id, button)
}

/// The `↺` that makes `edit`, which gives each of `files` the `what` it came
/// with. None while each has that
pub fn own_button<'a>(
    what: &str,
    edit: FileEdit,
    files: &[&Session],
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    if !files.iter().any(|file| edit.changes(file)) {
        return None;
    }

    let own = button(theme::icon::glyph(theme::icon::RESET).size(theme::text::SMALL))
        .on_press(Message::EditFiles(edit))
        .padding([1, 2])
        .style(theme::button::ghost);
    let own = focus.control(Area::Workbench, Id::from(format!("bulk.own.{what}")), own);

    Some(hinted(
        own,
        format!("Give each file the {what} it came with"),
    ))
}

/// The toggle of `edit`, which has something of `section` written to files
/// of their own. It is set while it is in each of `files` that takes it.
/// `extracted` files have it so far
pub fn extract_button<'a>(
    (words, section): (&str, Section),
    edit: fn(bool) -> FileEdit,
    files: &[&Session],
    extracted: usize,
    focus: &Focus,
) -> Element<'a, Message> {
    let give = edit(true);
    let missing = count(files, |file| give.changes(file));
    let set = missing == 0 && extracted > 0;
    let label = match extracted > 0 && missing > 0 {
        true => format!("{words} in {missing} more"),
        false => words.to_owned(),
    };
    let takes = missing + extracted > 0;
    let extract = small_button(label)
        .on_press_maybe(takes.then_some(Message::EditFiles(edit(!set))))
        .style(theme::button::extract(section, set));
    let id = Id::from(format!("bulk.extract.{section:?}"));

    focus.control_if(takes, Area::Workbench, id, extract)
}
