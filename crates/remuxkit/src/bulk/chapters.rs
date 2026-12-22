//! The chapters of the selected files

use iced::widget::Id;
use remuxkit_core::probe::SourceChapters;
use remuxkit_core::spec::{ChapterPlan, ExtractRef};

use super::Message;
use super::file_edits::{FileEdit, holds_chapters};
use super::sections::{count, edit_button, fact_of, facts, own_button, section};
use crate::files::Session;
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Section};
use crate::widgets::small_button;

fn has_some(file: &Session) -> bool {
    holds_chapters(file.edits(), file.context())
}

fn is_extracted(file: &Session) -> bool {
    let mut extracts = file.edits().spec.extracts.iter();

    extracts.any(|extract| extract.subject() == ExtractRef::Chapters)
}

/// Whether the names and the times of the chapters take edits. Those of a
/// format that is not supported can only be kept or removed
fn is_list(file: &Session) -> bool {
    let input = &file.context().sources[0].chapters;

    file.edits().spec.chapters.rows_to_edit(input).is_some()
}

/// Whether the output leaves out the chapters of the input
fn is_removed(file: &Session) -> bool {
    file.context().sources[0].chapters != SourceChapters::None && !has_some(file)
}

/// Whether the table shows the chapters of `files`, which it does once one
/// of them has any
pub fn have_a_section(files: &[&Session]) -> bool {
    (files.iter()).any(|file| has_some(file) || is_removed(file) || is_extracted(file))
}

/// How many of `files` have chapters, and the edits of all of them. `None`
/// while no file has any
pub fn view<'a>(files: &[&Session], focus: &Focus) -> Option<Element<'a, Message>> {
    if !have_a_section(files) {
        return None;
    }

    let having = count(files, has_some);
    let removed = count(files, is_removed);
    let extracted = count(files, is_extracted);
    let whole = count(files, |file| has_some(file) && !is_list(file));
    let whole = (whole > 0).then(|| format!("{whole} can only be kept or removed as a whole"));
    let edited = count(files, |file| {
        has_some(file) && file.edits().spec.chapters != ChapterPlan::Keep
    });
    let line = std::iter::once(format!(
        "{} of {} have chapters",
        having + removed,
        files.len()
    ))
    .chain(whole)
    .chain(fact_of("edited in", edited))
    .chain(fact_of("removed from", removed))
    .chain(fact_of("extracted from", extracted));

    let buttons = [
        ("Number names", FileEdit::NumberChapterNames),
        ("Clear names", FileEdit::ClearChapterNames),
        ("Remove all", FileEdit::RemoveChapters),
    ];
    let buttons = buttons.map(|(words, edit)| edit_button(words, edit, files, having, focus));
    let extract = extract_button(files, extracted, focus);
    let own = own_button("chapters", FileEdit::OwnChapters, files, focus);

    Some(section(
        "CHAPTERS",
        theme::text::section(Section::Chapters),
        buttons.into_iter().chain([extract]),
        facts(line.collect()),
        own,
        focus,
    ))
}

/// What the toggle that has the chapters written to files of their own does.
/// It is set while each of `files` that takes it has it, and then takes it
/// back. `None` where no file takes it
pub fn extraction(files: &[&Session]) -> Option<FileEdit> {
    let give = FileEdit::ExtractChapters(true);
    if files.iter().any(|file| give.changes(file)) {
        return Some(give);
    }

    let extracted = files.iter().any(|file| is_extracted(file));

    extracted.then_some(FileEdit::ExtractChapters(false))
}

/// That toggle. `extracted` files have their chapters extracted so far
fn extract_button<'a>(files: &[&Session], extracted: usize, focus: &Focus) -> Element<'a, Message> {
    let press = extraction(files);
    let set = press == Some(FileEdit::ExtractChapters(false));
    let missing = count(files, |file| FileEdit::ExtractChapters(true).changes(file));
    let label = match extracted > 0 && missing > 0 {
        true => format!("Extract in {missing} more"),
        false => "Extract".to_owned(),
    };
    let takes = press.is_some();
    let extract = small_button(label)
        .on_press_maybe(press.map(Message::EditFiles))
        .style(theme::button::extract(Section::Chapters, set));
    let id = Id::new("bulk.files.extract_chapters");

    focus.control_if(takes, Area::Workbench, id, extract)
}
