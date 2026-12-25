//! What stands over the table of the selected files: the edits of their
//! titles, and what the files are

use iced::widget::Id;
use iced::widget::text::Wrapping;
use iced::widget::{column, container, row, text};
use iced::{Center, Color, Fill, Right, padding};
use remuxkit_core::probe::display::{format_duration, format_size};

use super::Message;
use super::file_edits::FileEdit;
use super::presses::edit_files;
use super::table::sessions;
use crate::files::{FileEntry, JobState, Session};
use crate::focus::{Area, Focus};
use crate::jobs::plural;
use crate::theme::{self, Element, Theme};
use crate::widgets::{Chip, hinted, mono, small_button};
use crate::workbench::{MAP_GAP, SIDE, header};

/// The buttons that set the titles of the files in `read`. A title belongs
/// to one file, so none is typed for them all
fn titles<'a>(read: &[&Session], focus: &Focus) -> Vec<Element<'a, Message>> {
    let button = |words: &'static str, edit| {
        let press = edit_files(edit, read);
        let enabled = press.is_some();
        let button = small_button(words)
            .on_press_maybe(press)
            .style(theme::button::secondary);
        let id = Id::from(format!("bulk.titles.{words}"));

        focus.control_if(enabled, Area::Workbench, id, button)
    };
    let own = edit_files(FileEdit::OwnTitle, read).map(|press| {
        let own = header::own_title().on_press(press);
        let own = focus.control(Area::Workbench, Id::new("bulk.titles.own"), own);

        hinted(own, "Give each file the title it came with")
    });

    [
        button("Use file names", FileEdit::TitleFromFileName),
        button("Clear titles", FileEdit::ClearTitle),
    ]
    .into_iter()
    .chain(own)
    .collect()
}

/// The header of `files`, as that of one file, with the `map` of their
/// outputs. `can_undo` says that an edit can be taken back
pub fn view<'a>(
    files: &[&'a FileEntry],
    map: Option<Element<'a, Message>>,
    can_undo: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let reached: Vec<(&FileEntry, &Session)> = sessions(files).collect();
    let read: Vec<&Session> = reached.iter().map(|(_, session)| *session).collect();
    // a job holds or has finished them all, and their titles stay
    let locked = read.is_empty();
    let (label, titles) = match locked {
        true => ("", Vec::new()),
        false => ("Titles", titles(&read, focus)),
    };
    let label = text(label).font(theme::font::UI_MEDIUM);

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
    let lines = header::lines(label.into(), titles, end.into(), facts(files, &read));

    container(column![lines].extend(map).spacing(MAP_GAP))
        .padding(padding::bottom(14).left(SIDE).right(SIDE))
        .into()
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
    let count = |job: fn(&JobState) -> bool| {
        let jobs = files.iter().filter_map(|file| file.job.as_ref());
        jobs.filter(|of| job(of)).count()
    };
    let done = count(|job| matches!(job, JobState::Done { .. }));
    let failed = count(|job| matches!(job, JobState::Failed { .. }));
    let dim: fn(&Theme) -> Color = |t| t.text_dim;
    let jobs = [
        (held, "in the queue", dim),
        (done, "done", dim),
        (failed, "failed", |t| t.danger),
    ];
    let jobs = jobs.into_iter().filter(|(count, ..)| *count > 0);

    std::iter::once(Chip::new(plural(counted, "file"), |t| t.text))
        .chain(shared)
        .chain((!together.is_empty()).then(|| Chip::new(together.join(" · "), |t| t.text_dim)))
        .chain(jobs.map(|(count, words, color)| Chip::new(format!("{count} {words}"), color)))
        .collect()
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{audio, dolby_vision_7, hdr10};

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::{Files, failed_job};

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

    #[test]
    fn jobs_that_failed_are_not_told_as_done() {
        let mut rail = rail(&[vec![hdr10(0)], vec![hdr10(0)], vec![hdr10(0)]]);
        for file in rail.iter_mut().take(2) {
            file.job = Some(failed_job());
        }

        let said = said(&rail);
        assert!(said.contains(&"2 failed".to_owned()), "{said:?}");
        assert!(!said.iter().any(|fact| fact.ends_with("done")), "{said:?}");
    }
}
