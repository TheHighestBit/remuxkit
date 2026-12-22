//! The output settings of the selected files, which stand above Apply

use iced::Fill;
use iced::widget::{Id, space};

use super::Message;
use super::file_edits::FileEdit;
use super::rows::Common;
use super::table::sessions;
use crate::files::{Edits, FileEntry};
use crate::focus::{Area, Focus};
use crate::jobs::heading;
use crate::theme::{self, Element};
use crate::widgets::{hinted, small_button};

const OVERWRITE: Id = Id::new("review.overwrite");

/// The settings that the outputs of `files` share. `None` while no edit
/// reaches any of them
pub fn view<'a>(files: &[&FileEntry], focus: &Focus) -> Option<Element<'a, Message>> {
    let edits: Vec<&Edits> = (sessions(files))
        .map(|(_, session)| session.edits())
        .collect();

    let overwrite = Common::of(edits.iter().map(|edits| edits.spec.overwrite))?;
    // a press where only some have it gives it to the others
    let set = !overwrite.is(&true);
    let button = small_button("Overwrite").on_press(Message::EditFiles(FileEdit::Overwrite(set)));
    let (button, hint) = match overwrite {
        Common::Same(set) => (
            button.style(theme::button::pill(set)),
            "Replaces existing files",
        ),
        Common::Mixed => (
            button.style(theme::button::pill_of_some),
            "Replaces existing files. Only some of the files have it on",
        ),
    };
    let button = hinted(button, hint);
    let heading = heading("OUTPUT".to_owned())
        .push(space().width(Fill))
        .push(focus.control(Area::Right, OVERWRITE, button));

    Some(heading.into())
}
