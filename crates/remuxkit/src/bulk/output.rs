//! The output settings of the selected files, which stand above Apply

use std::path::{Path, PathBuf};

use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, space, text};
use iced::{Center, Fill};
use remuxkit_core::spec::Destination;

use super::Message;
use super::file_edits::FileEdit;
use super::rows::Common;
use super::table::sessions;
use crate::files::{Container, FileEntry, Session};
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
    /// Where the outputs of `files` go. `None` without a file
    fn of(files: &[&Session]) -> Option<Place> {
        let folder = |file: &&Session| file.edits().output_path().parent().map(Path::to_owned);
        let beside = |file: &&Session| folder(file).as_deref() == file.edits().spec.input.parent();
        if !files.is_empty() && files.iter().all(beside) {
            return Some(Place::BesideInput);
        }

        Some(match Common::of(files.iter().map(folder))? {
            Common::Same(Some(folder)) => Place::Folder(folder),
            _ => Place::Mixed,
        })
    }
}

/// What `file` is in once its job is done. `None` while it stays in a
/// container that no job writes, or keeps its own though its output is named
/// as another
fn container_of(file: &Session) -> Option<Container> {
    let (edits, context) = (file.edits(), file.context());
    let is_new_file = matches!(edits.spec.destination, Destination::NewFile { .. });
    let written =
        is_new_file && (!file.plan().changes.is_empty() || edits.remuxes_unchanged(context));
    let known = written || edits.new_container(context).is_none();

    known.then(|| Container::of(&edits.output_path()))
}

/// The settings that the outputs of `files` share. `None` while no edit
/// reaches any of them
pub fn view<'a>(files: &[&FileEntry], focus: &Focus) -> Option<Element<'a, Message>> {
    let files: Vec<&Session> = sessions(files).map(|(_, session)| session).collect();
    let writes = |file: &&Session| file.edits().spec.destination.writes_container();

    let overwrite = Common::of(files.iter().map(|file| file.edits().spec.overwrite))?;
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

    if !files.iter().any(writes) {
        let only = dim_line("Extractions only".to_owned());
        return Some(column![heading, only].spacing(SECTION_GAP).into());
    }

    let place = Place::of(&files).map(|place| place_lines(&place, focus));
    let container = Common::of(files.iter().map(|file| container_of(file)));
    let container = container.map(|container| container_bar(&container, focus));

    Some(
        column![heading]
            .extend(place)
            .extend(container)
            .spacing(SECTION_GAP)
            .into(),
    )
}

/// The containers that the files can become, side by side. The one that all
/// of them become is raised
fn container_bar<'a>(shown: &Common<Option<Container>>, focus: &Focus) -> Element<'a, Message> {
    let choices = [Container::Mkv, Container::Webm].map(|container| {
        let name = text(container.to_string())
            .font(theme::font::UI_MEDIUM)
            .width(Fill)
            .align_x(Center);
        let press = button(name)
            .width(Fill)
            .padding([4, 8])
            .style(theme::button::segment(shown.is(&Some(container))))
            .on_press(Message::EditFiles(FileEdit::Container(container)));
        let id = Id::from(format!("review.container.{container}"));

        focus.control(Area::Right, id, press)
    });
    let bar = container(row(choices).spacing(2))
        .padding(2)
        .width(Fill)
        .style(theme::container::segments);
    let mixed = (*shown == Common::Mixed).then(|| dim_line("mixed".to_owned()));

    row![bar]
        .extend(mixed.map(Element::from))
        .spacing(8)
        .align_y(Center)
        .into()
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
    let choose = small_button("Folder…")
        .on_press(Message::ChooseFolder)
        .style(theme::button::secondary);
    let choose = hinted(choose, "Puts every output in one folder");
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
    use remuxkit_core::spec::Edit;
    use remuxkit_core::testing::audio;

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::{Edits, FileId, Files, Probe};

    fn place(files: &Files) -> Option<Place> {
        let files: Vec<&FileEntry> = files.iter().collect();
        let read: Vec<&Session> = sessions(&files).map(|(_, session)| session).collect();

        Place::of(&read)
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

    #[test]
    fn a_file_is_in_the_container_it_was_in_until_it_is_written_to_another() {
        let mut files = rail(&[vec![audio(1)]]);
        let id = files.iter().next().unwrap().id;
        let mut container = |edit: fn(&mut Edits)| {
            let file = files.get_mut(id).unwrap();
            file.editable().unwrap().edit(|_, edits| edit(edits));

            match &file.probe {
                Probe::Ready(session) => container_of(session),
                _ => unreachable!(),
            }
        };
        assert_eq!(container(|_| {}), Some(Container::Mkv));

        // named as a WebM, but nothing has it written
        assert_eq!(
            container(|edits| edits.set_output_path("m/0.webm".into())),
            None
        );
        let written = container(|edits| edits.remux_unchanged = true);
        assert_eq!(written, Some(Container::Webm));
        let written = container(|edits| {
            edits.remux_unchanged = false;
            edits.spec.title = Edit::Set("New".to_owned());
        });
        assert_eq!(written, Some(Container::Webm));
    }
}
