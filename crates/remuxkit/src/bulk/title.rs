//! The title of the selected files

use iced::widget::{Id, text_input};

use super::Message;
use super::fields::{Fields, TITLE, Typed};
use super::file_edits::FileEdit;
use super::presses::edit_files;
use super::rows::Common;
use super::sections::{edit_button, own_button, section};
use super::table::sessions;
use crate::files::{FileEntry, FileId, Files, Session};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element};
use crate::workbench::shown_title;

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
    let shown = fields.typed(&Typed::Title).unwrap_or(shown);
    let empty = shown.is_empty();
    let field = text_input(hint, shown)
        .on_input(Message::TitleTyped)
        .on_submit(Message::NameDone(Typed::Title))
        .font(match empty {
            true => theme::font::UI_ITALIC,
            false => theme::font::UI,
        })
        .size(theme::text::BODY)
        .padding([4, 8])
        .style(theme::text_input::title(empty));
    let field = focus.field(Area::Workbench, TITLE, field);

    let all = files.len();
    let buttons = [
        ("Use file names", FileEdit::TitleFromFileName),
        ("Clear titles", FileEdit::Title(String::new())),
    ];
    let buttons = buttons.map(|(words, edit)| {
        let enabled = edit_files(edit.clone(), files).is_some();
        let button = edit_button(words, edit, files, all);
        let id = Id::from(format!("bulk.title.{words}"));

        focus.control_if(enabled, Area::Workbench, id, button)
    });
    let reset = own_button("title", FileEdit::OwnTitle, files, focus);

    Some(section(
        "TITLE",
        theme::text::soft,
        buttons,
        field,
        reset,
        focus,
    ))
}
