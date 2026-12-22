//! The output settings of the selected files, which stand above Apply

use std::path::{Path, PathBuf};

use iced::Fill;
use iced::widget::text::Wrapping;
use iced::widget::{Id, column, row, space, text};

use super::Message;
use super::file_edits::FileEdit;
use super::rows::Common;
use super::table::sessions;
use crate::files::{Edits, FileEntry};
use crate::focus::{Area, Focus};
use crate::jobs::{SECTION_GAP, dim_line, heading};
use crate::theme::{self, Element};
use crate::widgets::{hinted, selectable_mono, small_button};

const OVERWRITE: Id = Id::new("review.overwrite");
const FOLDER: Id = Id::new("review.folder");
const BESIDE_INPUT: Id = Id::new("review.beside_input");

/// Where the outputs of some files go
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Each to the folder of its input
    BesideInput,
    /// All to this folder
    Folder(PathBuf),
    Mixed,
}

impl Place {
    /// Where the outputs of `edits` go. `None` without a file
    fn of(edits: &[&Edits]) -> Option<Place> {
        let folder = |edits: &&Edits| edits.output_path().parent().map(Path::to_owned);
        let beside = |edits: &&Edits| folder(edits).as_deref() == edits.spec.input.parent();
        if !edits.is_empty() && edits.iter().all(beside) {
            return Some(Place::BesideInput);
        }

        Some(match Common::of(edits.iter().map(folder))? {
            Common::Same(Some(folder)) => Place::Folder(folder),
            _ => Place::Mixed,
        })
    }
}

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

    Some(
        column![heading]
            .extend(Place::of(&edits).map(|place| place_lines(&place, focus)))
            .spacing(SECTION_GAP)
            .into(),
    )
}

/// Where the outputs go, and the buttons that send them all elsewhere
fn place_lines<'a>(place: &Place, focus: &Focus) -> Element<'a, Message> {
    let line: Element<'a, Message> = match place {
        Place::BesideInput => text("Beside each file")
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph)
            .into(),
        Place::Folder(folder) => selectable_mono(folder.display().to_string())
            .wrapping(Wrapping::WordOrGlyph)
            .into(),
        Place::Mixed => dim_line("mixed folders".to_owned()).into(),
    };
    let choose = small_button("Choose folder…")
        .on_press(Message::ChooseFolder)
        .style(theme::button::secondary);
    let choose = focus.control(Area::Right, FOLDER, choose);
    let back = (*place != Place::BesideInput).then(|| {
        let back = small_button("Beside each file")
            .on_press(Message::EditFiles(FileEdit::BesideInput))
            .style(theme::button::secondary);

        focus.control(Area::Right, BESIDE_INPUT, back)
    });

    column![line, row![choose].extend(back).spacing(6).wrap()]
        .spacing(SECTION_GAP)
        .into()
}

#[cfg(test)]
mod tests {
    use remuxkit_core::testing::audio;

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::{FileId, Files};

    fn place(files: &Files) -> Option<Place> {
        let files: Vec<&FileEntry> = files.iter().collect();
        let edits: Vec<&Edits> = sessions(&files).map(|(_, read)| read.edits()).collect();

        Place::of(&edits)
    }

    #[test]
    fn it_says_where_the_outputs_go() {
        let mut files = rail(&[vec![audio(1)], vec![audio(1)]]);
        let ids: Vec<FileId> = files.iter().map(|file| file.id).collect();
        let write_to = |files: &mut Files, id, path: &str| {
            let session = files.get_mut(id).and_then(FileEntry::editable).unwrap();
            session.edit(|_, edits| edits.set_output_path(path.into()));
        };
        // the two inputs share a folder too
        assert_eq!(place(&files), Some(Place::BesideInput));

        write_to(&mut files, ids[0], "out/0.mkv");
        assert_eq!(place(&files), Some(Place::Mixed));
        write_to(&mut files, ids[1], "out/1.mkv");
        assert_eq!(place(&files), Some(Place::Folder("out".into())));
        assert_eq!(place(&Files::default()), None);
    }
}
