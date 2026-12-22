use iced::widget::{column, container, scrollable, text};
use iced::{Fill, padding};

use super::Message;
use super::goal::{made_dolby_vision, video_heading};
use crate::files::{FileEntry, FileId, Probe, Session};
use crate::focus::Focus;
use crate::jobs::plural;
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::{DecodeOnFacts, SIDE, TITLE_PADDING};

/// The files that an edit of the selection reaches: those that were read
/// and that no job holds. A finished one is reached again once its report
/// is taken away
pub fn reached(files: &[&FileEntry]) -> Vec<FileId> {
    sessions(files).map(|(file, _)| file.id).collect()
}

pub fn sessions<'a>(files: &[&'a FileEntry]) -> impl Iterator<Item = (&'a FileEntry, &'a Session)> {
    files.iter().filter_map(|&file| match &file.probe {
        Probe::Ready(session) if file.job.is_none() => Some((file, &**session)),
        _ => None,
    })
}

/// The table of `files`, which were all read
pub fn view<'a>(
    files: &[&'a FileEntry],
    decode_on: DecodeOnFacts<'_>,
    focus: &Focus,
) -> Element<'a, Message> {
    let video = column![video_heading(files, focus)]
        .extend(made_dolby_vision(files, decode_on, focus))
        .spacing(4);
    let table = scrollable(column![video].spacing(18))
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .width(Fill)
        .height(Fill);

    column![head(files), widgets::hairline(|t| t.border_subtle), table]
        .spacing(14)
        .padding(padding::bottom(14).left(SIDE).right(SIDE))
        .into()
}

/// How many files the edits reach, and which files these are. Those that a
/// job holds or has finished are counted apart
fn head<'a>(files: &[&'a FileEntry]) -> Element<'a, Message> {
    let reached: Vec<&FileEntry> = sessions(files).map(|(file, _)| file).collect();
    let title = widgets::pane_title(plural(reached.len(), "file"));
    let mut facts: Vec<String> = Vec::new();
    match reached[..] {
        [] => {}
        [only] => facts.push(only.name()),
        [first, .., last] => facts.push(format!("{} … {}", first.name(), last.name())),
    }
    let count = |of: fn(&FileEntry) -> bool| files.iter().filter(|file| of(file)).count();
    let held = count(FileEntry::held_by_job);
    if held > 0 {
        facts.push(format!("{held} in the queue"));
    }
    let finished = count(|file| file.job.is_some() && !file.held_by_job());
    if finished > 0 {
        facts.push(format!("{finished} finished"));
    }

    let facts = text(facts.join(" · "))
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph)
        .style(theme::text::dim);

    container(column![title, facts].spacing(4))
        .padding(TITLE_PADDING)
        .into()
}

#[cfg(test)]
mod tests {
    use remuxkit_core::testing::hdr10;
    use remuxkit_core::tools::Tools;

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::{JobState, failed_job};

    #[test]
    fn edits_reach_no_file_with_a_job_or_a_report() {
        let mut files = rail(&[vec![hdr10(0)], vec![hdr10(0)], vec![hdr10(0)]]);
        let ids: Vec<FileId> = files.iter().map(|file| file.id).collect();
        files.get_mut(ids[0]).unwrap().job = Some(JobState::Queued(Tools::default()));
        files.get_mut(ids[1]).unwrap().job = Some(failed_job());

        assert_eq!(reached(&files.iter().collect::<Vec<_>>()), [ids[2]]);
    }
}
