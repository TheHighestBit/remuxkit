//! The chapters of the selected files

use remuxkit_core::probe::SourceChapters;
use remuxkit_core::spec::{ChapterPlan, ExtractRef};

use super::Message;
use super::file_edits::{FileEdit, holds_chapters};
use super::sections::{count, edit_button, extract_button, fact_of, facts, own_button, section};
use crate::files::Session;
use crate::focus::Focus;
use crate::theme::{self, Element, Section};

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

/// How many of `files` have chapters, and the edits of all of them. `None`
/// while no file has any
pub fn view<'a>(files: &[&Session], focus: &Focus) -> Option<Element<'a, Message>> {
    let having = count(files, has_some);
    let removed = count(files, is_removed);
    let extracted = count(files, is_extracted);
    if having + removed + extracted == 0 {
        return None;
    }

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
    let extract = extract_button(
        ("Extract", Section::Chapters),
        FileEdit::ExtractChapters,
        files,
        extracted,
        focus,
    );
    let own = own_button("chapters", FileEdit::OwnChapters, files, focus);

    Some(section(
        "CHAPTERS",
        theme::text::section(Section::Chapters),
        buttons.into_iter().chain([extract]),
        facts(line.collect()),
        own,
    ))
}
