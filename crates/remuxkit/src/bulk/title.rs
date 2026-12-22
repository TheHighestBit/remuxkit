//! The title of the selected files

use iced::Center;
use iced::widget::{Id, button, column, container, row, text_input};

use super::Message;
use super::fields::{Fields, TITLE};
use super::file_edits::FileEdit;
use super::rows::Common;
use super::table::{ROW_PADDING, section_heading, sessions};
use crate::files::{FileEntry, FileId, Files, Session};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element};
use crate::widgets::{hairline, hinted, small_button};
use crate::workbench::shown_title;

const TITLE_RESET: Id = Id::new("bulk.title_reset");

/// The title that the outputs of `files` have in common. `None` without a
/// file
fn title<'a>(files: &[&'a Session]) -> Option<Common<&'a str>> {
    let titles = files.iter().map(|file| {
        let (edits, context) = (file.edits(), file.context());
        shown_title(&context.sources[0], &edits.spec)
    });

    Common::of(titles)
}

/// Whether those of `selected` that edits reach have different titles
pub fn titles_differ(files: &Files, selected: &[FileId]) -> bool {
    let selected: Vec<&FileEntry> = selected.iter().filter_map(|id| files.get(*id)).collect();
    let read: Vec<&Session> = sessions(&selected).map(|(_, session)| session).collect();

    title(&read) == Some(Common::Mixed)
}

/// The title that every file gets, and the edits that give each its own.
/// `None` without a file
pub fn view<'a>(
    files: &[&'a Session],
    fields: &'a Fields,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let (shown, hint) = match title(files)? {
        Common::Same(title) => (title, "untitled"),
        Common::Mixed => ("", "mixed"),
    };
    let shown = fields.title().unwrap_or(shown);
    let empty = shown.is_empty();
    let field = text_input(hint, shown)
        .on_input(Message::TitleTyped)
        .on_submit(Message::NameDone)
        .font(match empty {
            true => theme::font::UI_ITALIC,
            false => theme::font::UI,
        })
        .size(theme::text::BODY)
        .padding([4, 8])
        .style(theme::text_input::title(empty));
    let field = focus.field(Area::Workbench, TITLE, field);

    let takes = |edit: &FileEdit| files.iter().any(|file| edit.changes(file));
    let buttons = [
        ("Use file names", FileEdit::TitleFromFileName),
        ("Clear titles", FileEdit::Title(String::new())),
    ];
    let buttons = buttons.map(|(words, edit)| {
        let enabled = takes(&edit);
        let button = small_button(words)
            .on_press_maybe(enabled.then_some(Message::EditFiles(edit)))
            .style(theme::button::secondary);
        let id = Id::from(format!("bulk.title.{words}"));

        focus.control_if(enabled, Area::Workbench, id, button)
    });
    let reset = takes(&FileEdit::OwnTitle).then(|| {
        let reset = button(theme::icon::glyph(theme::icon::RESET).size(theme::text::SMALL))
            .on_press(Message::EditFiles(FileEdit::OwnTitle))
            .padding([1, 2])
            .style(theme::button::ghost);
        let reset = focus.control(Area::Workbench, TITLE_RESET, reset);

        hinted(reset, "Give each file the title it came with")
    });
    let line = row![field].extend(reset).spacing(9).align_y(Center);

    Some(
        column![
            section_heading("TITLE", theme::text::soft, buttons),
            hairline(|t| t.border_subtle),
            container(line).padding(ROW_PADDING),
        ]
        .into(),
    )
}
