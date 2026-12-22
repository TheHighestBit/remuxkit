//! The questions of the selected files, as the review asks them

use iced::Fill;
use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, text};

use super::Message;
use super::edits::{Question, RowEdit, Why};
use crate::files::{FileEntry, FileId, Probe};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element};
use crate::widgets::{Tone, small_button, strip};

/// Files with the same question. One answer is for all of them
struct Asked<'a> {
    question: &'a Question,
    files: Vec<&'a FileEntry>,
}

/// The questions of `files`, each once with the files that have it
fn asked<'a>(files: &[&'a FileEntry]) -> Vec<Asked<'a>> {
    let mut asked: Vec<Asked<'a>> = Vec::new();
    for &file in files {
        let Probe::Ready(session) = &file.probe else {
            continue;
        };
        for question in &session.edits().questions {
            let same = |of: &&mut Asked<'_>| {
                let of = of.question;
                (&of.about, &of.edit, &of.why, of.tracks.len())
                    == (
                        &question.about,
                        &question.edit,
                        &question.why,
                        question.tracks.len(),
                    )
            };
            match asked.iter_mut().find(same) {
                Some(of) => of.files.push(file),
                None => asked.push(Asked {
                    question,
                    files: vec![file],
                }),
            }
        }
    }

    asked
}

/// Each question of `files` with its files and its two answers
pub fn view<'a>(files: &[&'a FileEntry], focus: &Focus) -> Vec<Element<'a, Message>> {
    let asked = asked(files).into_iter().enumerate();
    let block = |(at, Asked { question, files }): (usize, Asked<'a>)| {
        let names = files.iter().map(|file| {
            let name = text(file.name())
                .size(theme::text::SMALL)
                .wrapping(Wrapping::WordOrGlyph);
            let open = button(name)
                .on_press(Message::Open(file.id))
                .width(Fill)
                .padding([2, 0])
                .style(theme::button::ghost);
            let id = Id::from(format!("review.asked.{at}.{:?}", file.id));

            focus.control(Area::Right, id, open)
        });
        let of: Vec<FileId> = files.iter().map(|file| file.id).collect();
        let answers = question.answers(files.len());
        let answers = [(answers.0, true), (answers.1, false)].map(|(words, yes)| {
            let about = (question.about.clone(), question.edit.clone());
            let answer = small_button(words)
                .on_press(Message::Answer(of.clone(), about, yes))
                .style(theme::button::secondary);
            let id = Id::from(format!("review.answer.{at}.{yes}"));

            focus.control(Area::Right, id, answer)
        });

        column![strip(question.words(), Tone::Warning)]
            .push(column(names))
            .push(container(row(answers).spacing(6).wrap()))
            .spacing(6)
            .into()
    };

    asked.map(block).collect()
}

impl Question {
    /// `2 tracks match PGS en`, or `Excluding AC-3 5.1 en takes its last
    /// main audio`
    pub fn words(&self) -> String {
        match &self.why {
            Why::Alike => match self.tracks.len() {
                1 => format!(
                    "Only 1 track matches {}, where others have more",
                    self.about
                ),
                count => format!("{count} tracks match {}", self.about),
            },
            Why::Loses(lost) => {
                let lost: Vec<String> = lost.iter().map(ToString::to_string).collect();

                format!("Excluding {} takes {}", self.about, lost.join(" and "))
            }
        }
    }

    /// The two answers of `files` files: that the edit is made there too,
    /// and that it is not
    pub fn answers(&self, files: usize) -> (String, String) {
        let these = if files == 1 {
            "this file"
        } else {
            "these files"
        };
        let them = match self.tracks.len() {
            1 => "it".to_owned(),
            2 => "both".to_owned(),
            count => format!("all {count}"),
        };

        match &self.why {
            Why::Alike => (self.edit.done_to(&them), format!("Leave {these} alone")),
            Why::Loses(_) => {
                let them = if self.tracks.len() == 1 { "it" } else { "them" };

                (
                    format!("Exclude {them} there too"),
                    format!("Keep {them} in {these}"),
                )
            }
        }
    }
}

impl RowEdit {
    /// The edit as a button says it: `Exclude both`
    pub fn done_to(&self, them: &str) -> String {
        match self {
            RowEdit::Keep(true) => format!("Keep {them}"),
            RowEdit::Keep(false) => format!("Exclude {them}"),
            RowEdit::Flag(flag, true) => format!("Set {flag} on {them}"),
            RowEdit::Flag(flag, false) => format!("Clear {flag} on {them}"),
            RowEdit::Language(tag) => format!("Set {them} to {tag}"),
            RowEdit::Name(name) if name.is_empty() => format!("Take the name off {them}"),
            RowEdit::Name(name) => format!("Name {them} {name}"),
        }
    }
}
