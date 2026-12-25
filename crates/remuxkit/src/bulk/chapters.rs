//! The chapters of the selected files

use iced::Center;
use iced::widget::{row, space};
use remuxkit_core::probe::SourceChapters;
use remuxkit_core::spec::{ChapterPlan, ExtractRef};

use super::Message;
use super::file_edits::{FileEdit, holds_chapters};
use super::keys::Heading;
use super::presses::edit_files;
use super::sections::{Top, count, fact_of, own_button};
use crate::files::Session;
use crate::focus::Focus;
use crate::theme::{Element, Section};
use crate::workbench::table::{GAP, OptionalColumns, extract_cell, extract_pill, group_button};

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

/// How many of `files` have chapters in their output, and the edits of all of
/// them. `None` while no file has any
pub fn view<'a>(
    files: &[&Session],
    columns: OptionalColumns,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    if !have_a_section(files) {
        return None;
    }

    let having = count(files, has_some);
    let whole = count(files, |file| has_some(file) && !is_list(file));
    let whole = (whole > 0).then(|| format!("{whole} can only be kept or removed as a whole"));
    let edited = count(files, |file| {
        has_some(file) && file.edits().spec.chapters != ChapterPlan::Keep
    });
    let facts = (whole.into_iter())
        .chain(fact_of("edited in", edited))
        .chain(fact_of("removed from", count(files, is_removed)))
        .chain(fact_of("extracted from", count(files, is_extracted)));

    let button = |label, short, whole, edit| {
        group_button(label, short, whole, edit_files(edit, files), columns)
    };
    let buttons = row![
        button(
            "Number names",
            "Number",
            "Number chapter names",
            FileEdit::NumberChapterNames,
        ),
        button(
            "Clear names",
            "Clear",
            "Clear chapter names",
            FileEdit::ClearChapterNames,
        ),
        button(
            "Remove all",
            "Remove",
            "Remove all chapters",
            FileEdit::RemoveChapters,
        ),
    ];
    let extract = extraction(files);
    let pill: Element<'_, Message> = match extract {
        Some(extract) => {
            let set = extract == FileEdit::ExtractChapters(false);
            extract_pill(Section::Chapters, set, Message::EditFiles(extract))
        }
        None => space().into(),
    };
    let actions = row![buttons.spacing(6), extract_cell(pill)]
        .spacing(GAP)
        .align_y(Center);

    let top = Top {
        heading: Heading::Chapters,
        section: Section::Chapters,
        having,
        after: own_button("chapters", FileEdit::OwnChapters, files, focus),
        actions: Some(actions.into()),
        facts: facts.collect(),
    };

    Some(top.view(files.len(), columns, focus))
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
