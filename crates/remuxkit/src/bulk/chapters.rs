//! The chapters of the selected files

use iced::Center;
use iced::widget::{row, space};
use remuxkit_core::probe::SourceChapters;
use remuxkit_core::spec::{ChapterPlan, ExtractRef};

use super::Message;
use super::file_edits::{FileEdit, holds_chapters};
use super::keys::Heading;
use super::presses::edit_files;
use super::sections::{Fact, Top, count, fact_of, own_button};
use crate::files::Session;
use crate::focus::Focus;
use crate::jobs::plural;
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
    let edited = count(files, |file| {
        has_some(file) && file.edits().spec.chapters != ChapterPlan::Keep
    });
    let facts = (without_any(files).into_iter())
        .chain(not_edited(files))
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

/// The most files that a hint names
const NAMED: usize = 10;

/// The files that came without chapters, once others have some
fn without_any(files: &[&Session]) -> Option<Fact> {
    let none = |file: &&&Session| !has_some(file) && !is_removed(file);
    let names = names_of(files.iter().filter(none));

    let words = match &names[..] {
        [] => return None,
        [name] => format!("{name} has none"),
        names => format!("{} have none", plural(names.len(), "file")),
    };
    let hint = (names.len() > 1).then(|| listed(&names).join("\n"));

    Some(Fact { words, hint })
}

fn names_of<'a>(files: impl Iterator<Item = &'a &'a Session>) -> Vec<String> {
    let names = files.filter_map(|file| file.edits().spec.input.file_name());

    names
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

/// The first of `names`, and how many more there are
fn listed(names: &[String]) -> Vec<String> {
    let more = names.len().saturating_sub(NAMED);
    let more = (more > 0).then(|| format!("and {more} more"));

    names.iter().take(NAMED).cloned().chain(more).collect()
}

/// The files whose chapters cannot be edited, which `Number names` and
/// `Clear names` pass by. `None` without one
fn not_edited(files: &[&Session]) -> Option<Fact> {
    let names = names_of(files.iter().filter(|file| has_some(file) && !is_list(file)));
    let (words, hint) = match &names[..] {
        [] => return None,
        [name] => (
            format!("{name} cannot be edited"),
            "Its chapters can only be kept or removed as a whole".to_owned(),
        ),
        names => {
            let whole = "Their chapters can only be kept or removed as a whole".to_owned();
            let lines = [vec![whole], listed(names)].concat();

            (
                format!("{} cannot be edited", plural(names.len(), "file")),
                lines.join("\n"),
            )
        }
    };

    Some(Fact {
        words,
        hint: Some(hint),
    })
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use remuxkit_core::testing::{numbered_chapters, numbered_matroska_info, video};

    use super::*;

    /// A file whose chapters are in two editions, or are a list
    fn file(name: &str, editions: bool) -> Session {
        let mut probe = numbered_matroska_info(vec![video(0)]);
        probe.chapters = match editions {
            true => SourceChapters::Other {
                editions: 2,
                chapters: 4,
            },
            false => numbered_chapters(2),
        };

        Session::new(probe, &PathBuf::from("m").join(name))
    }

    /// What is said of the files that cannot be edited
    fn said(files: &[Session]) -> Option<(String, String)> {
        let fact = not_edited(&files.iter().collect::<Vec<_>>())?;

        Some((fact.words, fact.hint.unwrap()))
    }

    #[test]
    fn the_files_whose_chapters_cannot_be_edited_are_named() {
        let plain = || file("plain.mkv", false);
        assert_eq!(said(&[plain()]), None);

        let (words, _) = said(&[plain(), file("a.mkv", true)]).unwrap();
        assert_eq!(words, "a.mkv cannot be edited");

        let many: Vec<Session> = (0..12).map(|at| file(&format!("{at}.mkv"), true)).collect();
        let (words, hint) = said(&many).unwrap();
        assert_eq!(words, "12 files cannot be edited");
        let names: Vec<&str> = hint.lines().skip(1).collect();
        assert_eq!(
            (names[0], names[9], names[10]),
            ("0.mkv", "9.mkv", "and 2 more")
        );

        // those that lose their chapters have none to edit
        let mut removed = file("a.mkv", true);
        removed.edit(|_, edits| edits.spec.chapters = ChapterPlan::Drop);
        assert_eq!(said(&[removed]), None);
    }
}
