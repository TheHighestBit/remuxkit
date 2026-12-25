//! The output settings of the selected files, which stand over what will
//! happen to them, as those of one file do

use std::path::{Path, PathBuf};

use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, space, text};
use iced::{Center, Fill};
use remuxkit_core::spec::{Destination, RemuxSpec};

use super::Message;
use super::file_edits::FileEdit;
use super::in_place::Stands;
use super::outputs::named;
use super::rows::Common;
use super::table::sessions;
use crate::files::{Container, FileEntry, Session};
use crate::focus::{Area, Focus};
use crate::jobs::{SECTION_GAP, dim_line, heading};
use crate::theme::{self, Element};
use crate::widgets::{Tone, glyph_button, hinted, selectable_mono, small_button, strip};

const IN_PLACE: Id = Id::new("review.in_place");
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

/// `*.remux.mkv`: the name of the output of `file`, with `*` for that of its
/// input. `None` for one that was given another name
fn name_pattern(file: &Session) -> Option<String> {
    let output = file.edits().output_path();
    let output = output.file_name()?.to_string_lossy().into_owned();
    let input = spec(file).input.file_stem()?.to_string_lossy();
    let after = output.strip_prefix(&*input)?;

    after.starts_with('.').then(|| format!("*{after}"))
}

/// How all the outputs of `files` are named after their inputs. `None`
/// where they are not all named alike
fn names_of(files: &[&Session]) -> Option<String> {
    let written = files.iter();
    let written = written.filter(|file| spec(file).destination.writes_container());

    match Common::of(written.map(|file| name_pattern(file)))? {
        Common::Same(names) => names,
        Common::Mixed => None,
    }
}

fn spec(file: &Session) -> &RemuxSpec {
    &file.edits().spec
}

/// The settings that the outputs of `files` share. `in_place` is how the
/// files stand with being edited in place. `None` while no edit reaches any
/// of them
pub fn view<'a>(
    files: &[&FileEntry],
    in_place: &Stands,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let (files, read): (Vec<&FileEntry>, Vec<&Session>) = sessions(files).unzip();
    let overwrite = Common::of(read.iter().map(|file| spec(file).overwrite))?;

    let is_matroska = |file: &&Session| file.context().sources[0].container.is_matroska();
    let edits_in_place = *in_place == Stands::On;
    let can = *in_place != Stands::Off || read.iter().any(is_matroska);
    let in_place_switch = can.then(|| in_place_switch(in_place, focus));
    // an edit in place replaces no other file than its own
    let replaces = |file: &&Session| !spec(file).extracts.is_empty();
    let replaces = !edits_in_place || read.iter().any(replaces);
    let overwrite = replaces.then(|| overwrite_switch(&overwrite, focus));
    let writes = |file: &&Session| spec(file).destination.writes_container();
    let writes = !edits_in_place && read.iter().any(writes);
    let head = heading("OUTPUT".to_owned())
        .push(space().width(Fill))
        .extend(in_place_switch)
        .extend(overwrite)
        .extend(writes.then(|| choose_folder(focus)));
    let section = column![head].spacing(SECTION_GAP);
    let in_place = in_place_line(&files, &read, in_place);

    if edits_in_place {
        return Some(section.extend(in_place).into());
    }
    if !writes {
        let only = dim_line("Extractions only".to_owned());
        return Some(section.push(only).extend(in_place).into());
    }

    let place = Place::of(&read).map(|place| place_line(&place, names_of(&read), focus));
    let container = Common::of(read.iter().map(|file| container_of(file)));
    let container = container.map(|container| container_bar(&container, focus));

    Some(
        section
            .extend(place)
            .extend(container)
            .extend(in_place)
            .into(),
    )
}

/// The button that sends every output to one folder
fn choose_folder<'a>(focus: &Focus) -> Element<'a, Message> {
    let choose = small_button("Choose…")
        .on_press(Message::ChooseFolder)
        .style(theme::button::secondary);
    let choose = hinted(choose, "Puts every output in one folder");

    focus.control(Area::Right, FOLDER, choose)
}

/// A press withdraws what was asked for, also while some of the files need
/// a new one
fn in_place_switch<'a>(stands: &Stands, focus: &Focus) -> Element<'a, Message> {
    let button = small_button("In place")
        .on_press(Message::EditFiles(FileEdit::InPlace(
            *stands == Stands::Off,
        )))
        .style(theme::button::in_place(*stands == Stands::On));
    let hint = match stands {
        Stands::Off | Stands::On => "Edits the source files in place",
        Stands::Held { .. } => "Asked for. Press to write new files whatever the files need",
    };

    focus.control(Area::Right, IN_PLACE, hinted(button, hint))
}

fn overwrite_switch<'a>(overwrite: &Common<bool>, focus: &Focus) -> Element<'a, Message> {
    // a press where only some have it gives it to the others
    let set = !overwrite.is(&true);
    let button = small_button("Overwrite").on_press(Message::EditFiles(FileEdit::Overwrite(set)));
    let (button, hint) = match overwrite {
        Common::Same(set) => (
            button.style(theme::button::pill(*set)),
            "Replaces outputs that are there already",
        ),
        Common::Mixed => (
            button.style(theme::button::pill_of_some),
            "Replaces outputs that are there already. Only some of the files have it on",
        ),
    };

    focus.control(Area::Right, OVERWRITE, hinted(button, hint))
}

/// What is said of the files that are edited in place, or that keep the
/// others from it. `read` holds what was read of `files`
fn in_place_line<'a>(
    files: &[&FileEntry],
    read: &[&Session],
    stands: &Stands,
) -> Option<Element<'a, Message>> {
    let warning = |words: String| {
        text(words)
            .size(theme::text::SMALL)
            .style(theme::text::warning)
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    };
    let in_place = files.iter().zip(read);
    let in_place = in_place.filter(|(_, session)| session.edits().spec.in_place());
    let in_place: Vec<&FileEntry> = in_place.map(|(file, _)| *file).collect();
    let some = (!in_place.is_empty())
        .then(|| format!("Edits the source file directly: {}", named(&in_place)));

    match stands {
        Stands::On => Some(warning("Edits the source files directly".to_owned())),
        Stands::Off => some.map(warning),
        Stands::Held { by, why } => {
            let first = files.iter().find(|file| Some(&file.id) == by.first())?;
            let held = match by.len() {
                1 => format!("{} needs a new file", first.name()),
                count => format!("{} and {} more need new files", first.name(), count - 1),
            };
            let held = strip(format!("Not in place: {held} ({why})"), Tone::Warning);

            Some(
                column![held]
                    .extend(some.map(warning))
                    .spacing(SECTION_GAP)
                    .into(),
            )
        }
    }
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

/// Where the outputs go and what they are called, by the pattern `names`, and
/// the `↺` that puts each beside its file again
fn place_line<'a>(place: &Place, names: Option<String>, focus: &Focus) -> Element<'a, Message> {
    let line: Element<'a, Message> = match place {
        Place::BesideInput => text(match names {
            Some(names) => format!("Beside each file, as {names}"),
            None => "Beside each file".to_owned(),
        })
        .font(theme::font::UI_MEDIUM)
        .wrapping(Wrapping::WordOrGlyph)
        .into(),
        Place::Folder(folder) => selectable_mono(match names {
            Some(names) => folder.join(names).display().to_string(),
            None => folder.display().to_string(),
        })
        .style(theme::text::dim)
        .wrapping(Wrapping::WordOrGlyph)
        .into(),
        Place::Mixed => dim_line("mixed folders".to_owned()).into(),
    };
    let back = (*place != Place::BesideInput).then(|| {
        let back =
            glyph_button(theme::icon::RESET).on_press(Message::EditFiles(FileEdit::BesideInput));
        let back = hinted(back, "Puts each output beside its file");

        focus.control(Area::Right, BESIDE_INPUT, back)
    });

    row![container(line).width(Fill)]
        .extend(back)
        .spacing(6)
        .align_y(Center)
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
    fn the_outputs_are_named_only_where_all_are_named_alike() {
        let mut files = rail(&[vec![audio(1)], vec![audio(1)]]);
        let names = |files: &Files| {
            let files: Vec<&FileEntry> = files.iter().collect();
            let read: Vec<&Session> = sessions(&files).map(|(_, session)| session).collect();
            names_of(&read)
        };
        assert_eq!(names(&files).as_deref(), Some("*.remux.mkv"));

        let first = files.iter().next().unwrap().id;
        let session = files.get_mut(first).and_then(FileEntry::editable).unwrap();
        session.edit(|_, edits| edits.set_output_path("m/Film.mkv".into()));
        assert_eq!(names(&files), None);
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
