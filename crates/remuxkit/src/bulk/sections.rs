//! The sections below the tracks in the table, which hold what the selected
//! files have as a whole: their title, their chapters and their attachments

use iced::Center;
use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, text};

use super::fields::Fields;
use super::file_edits::FileEdit;
use super::keys::Heading;
use super::presses::edit_files;
use super::table::{ROW_PADDING, section_heading};
use super::{Message, attachments, chapters, title};
use crate::files::Session;
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Theme};
use crate::widgets::{hairline, hinted, small_button};

/// The sections of `files` with their headings, in the order of the view of
/// one file. `focus` has the focus that each is drawn with
pub fn view<'a, 'f>(
    files: &[&'a Session],
    fields: &'a Fields,
    focus: impl Fn(Heading) -> &'f Focus,
) -> impl Iterator<Item = (Heading, Element<'a, Message>)> {
    let title = title::view(files, fields, focus(Heading::Title));
    let chapters = chapters::view(files, focus(Heading::Chapters));
    let attachments = attachments::view(files, focus(Heading::Attachments));
    let sections = [
        (Heading::Title, title),
        (Heading::Chapters, chapters),
        (Heading::Attachments, attachments),
    ];

    (sections.into_iter()).filter_map(|(heading, section)| Some((heading, section?)))
}

/// A section under its heading, which has its `name` in `ink` and `buttons`.
/// `own` stands after `content`. The heading shows the cursor as `focus` says
pub fn section<'a>(
    name: &'static str,
    ink: impl Fn(&Theme) -> text::Style + 'a,
    buttons: impl IntoIterator<Item = Element<'a, Message>>,
    content: Element<'a, Message>,
    own: Option<Element<'a, Message>>,
    focus: &Focus,
) -> Element<'a, Message> {
    let line = row![container(content).width(iced::Fill)]
        .extend(own)
        .spacing(9)
        .align_y(Center);

    column![
        section_heading(name, ink, buttons, focus),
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
