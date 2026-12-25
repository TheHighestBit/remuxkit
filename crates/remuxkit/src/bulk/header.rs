//! What stands over the table of the selected files: the title that their
//! outputs get, and what the files are

use iced::widget::Id;
use iced::widget::text::Wrapping;
use iced::widget::{column, container, row};
use iced::{Center, Fill, Right, padding};
use remuxkit_core::probe::display::{format_duration, format_size};

use super::Message;
use super::fields::{Fields, TITLE, Typed};
use super::file_edits::FileEdit;
use super::presses::edit_files;
use super::rows::Common;
use super::table::sessions;
use crate::files::{FileEntry, FileId, Files, Probe, Session};
use crate::focus::{Area, Focus};
use crate::jobs::plural;
use crate::theme::{self, Element};
use crate::widgets::{Chip, hinted, mono, small_button};
use crate::workbench::{MAP_GAP, SIDE, header, shown_title};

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

/// The header of `files`, as that of one file, with the `map` of their
/// outputs. `can_undo` says that an edit can be taken back
pub fn view<'a>(
    files: &[&'a FileEntry],
    fields: &'a Fields,
    map: Option<Element<'a, Message>>,
    can_undo: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let reached: Vec<(&FileEntry, &Session)> = sessions(files).collect();
    let read: Vec<&Session> = reached.iter().map(|(_, session)| *session).collect();
    let locked = read.is_empty();
    // those that a job holds or has finished show the title they have
    let titled = match locked {
        true => files.iter().filter_map(|file| session(file)).collect(),
        false => read.clone(),
    };
    let (shown, hint) = match title(&titled) {
        Some(Common::Same(title)) => (title, "untitled"),
        Some(Common::Mixed) => ("", "mixed"),
        None => ("", "untitled"),
    };
    let shown = fields.typed(&Typed::Title).unwrap_or(shown);
    let field = header::title_box(hint, shown);
    let field = match locked {
        true => field.into(),
        false => focus.field(
            Area::Workbench,
            TITLE,
            field
                .on_input(Message::TitleTyped)
                .on_submit(Message::NameDone(Typed::Title)),
        ),
    };

    let button = |words: &'static str, edit| {
        let press = edit_files(edit, &read);
        let enabled = press.is_some();
        let button = small_button(words)
            .on_press_maybe(press)
            .style(theme::button::secondary);
        let id = Id::from(format!("bulk.title.{words}"));

        focus.control_if(enabled, Area::Workbench, id, button)
    };
    let own = edit_files(FileEdit::OwnTitle, &read).map(|press| {
        let own = header::own_title().on_press(press);
        let own = focus.control(Area::Workbench, Id::new("bulk.title.own"), own);

        hinted(own, "Give each file the title it came with")
    });
    let empty = shown.is_empty() && !locked;
    let differ = empty && hint == "mixed";
    let actions = (own.into_iter())
        .chain(empty.then(|| button("Use file names", FileEdit::TitleFromFileName)))
        .chain(differ.then(|| button("Clear titles", FileEdit::Title(String::new()))));

    let names = match files {
        [first, .., last] => format!("{} … {}", first.name(), last.name()),
        _ => String::new(),
    };
    let names = mono(names)
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph)
        .style(theme::text::dim);
    let undo = small_button("Undo")
        .on_press_maybe(can_undo.then_some(Message::Undo))
        .style(theme::button::secondary);
    let undo = focus.control_if(can_undo, Area::Workbench, Id::new("bulk.undo"), undo);
    let end = row![container(names).width(Fill).align_x(Right), undo]
        .spacing(9)
        .align_y(Center);
    let lines = header::lines(field, actions.collect(), end.into(), facts(files, &read));

    container(column![lines].extend(map).spacing(MAP_GAP))
        .padding(padding::bottom(14).left(SIDE).right(SIDE))
        .into()
}

fn session(file: &FileEntry) -> Option<&Session> {
    match &file.probe {
        Probe::Ready(session) => Some(session),
        _ => None,
    }
}

/// `11 files` · `4K HEVC 10-bit` · `1:02:03 · 148.2 GiB` · `1 in the queue`:
/// how many of `files` the edits reach, which are `read`, what all of these
/// are, and how long and how big they are together. Once a job holds or has
/// finished them all, all are counted
fn facts(files: &[&FileEntry], read: &[&Session]) -> Vec<Chip> {
    let counted = match read.len() {
        0 => files.len(),
        reached => reached,
    };
    let inputs = || read.iter().map(|file| &file.context().sources[0]);
    let mut shared = inputs().next().map_or_else(Vec::new, header::track_facts);
    for input in inputs() {
        let of_file = header::track_facts(input);
        shared.retain(|fact| of_file.iter().any(|of| of.label() == fact.label()));
    }

    let length: Option<f64> = inputs().map(|input| input.container.duration_secs).sum();
    let size: Option<u64> = inputs().map(|input| input.container.size_bytes).sum();
    let together: Vec<String> = [length.map(format_duration), size.map(format_size)]
        .into_iter()
        .flatten()
        .filter(|_| !read.is_empty())
        .collect();
    let held = files.iter().filter(|file| file.held_by_job()).count();
    let finished = files.iter();
    let finished = finished.filter(|file| file.job.is_some() && !file.held_by_job());
    let jobs = [(held, "in the queue"), (finished.count(), "finished")];
    let jobs = jobs.into_iter().filter(|(count, _)| *count > 0);

    std::iter::once(Chip::new(plural(counted, "file"), |t| t.text))
        .chain(shared)
        .chain((!together.is_empty()).then(|| Chip::new(together.join(" · "), |t| t.text_dim)))
        .chain(jobs.map(|(count, words)| Chip::new(format!("{count} {words}"), |t| t.text_dim)))
        .collect()
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{audio, dolby_vision_7, hdr10};

    use super::*;
    use crate::bulk::testing::rail;

    /// What the header says of the files of `rail`
    fn said(rail: &Files) -> Vec<String> {
        let files: Vec<&FileEntry> = rail.iter().collect();
        let read: Vec<&Session> = sessions(&files).map(|(_, session)| session).collect();
        let facts = facts(&files, &read);

        facts.iter().map(|fact| fact.label().to_owned()).collect()
    }

    #[test]
    fn the_facts_are_those_that_every_file_has() {
        let of = |files: &[Vec<Track>]| said(&rail(files));
        let one = of(&[vec![hdr10(0), audio(1)]]);
        assert_eq!(one[0], "1 file");
        let same = of(&[vec![hdr10(0), audio(1)], vec![hdr10(0), audio(1)]]);
        assert_eq!(same[0], "2 files");
        assert_eq!(same[1..], one[1..]);
        assert!(one.contains(&"HDR10".to_owned()), "{one:?}");

        let differ = of(&[vec![hdr10(0)], vec![dolby_vision_7(0)]]);
        assert!(!differ.contains(&"HDR10".to_owned()), "{differ:?}");
    }
}
