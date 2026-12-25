//! The questions of the selected files, as the review asks them

use iced::Fill;
use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, row, text};
use remuxkit_core::probe::display::channels_label;
use remuxkit_core::spec::{TrackFlag, kbps_label};

use super::Message;
use super::edits::{Question, RowEdit, Why};
use super::sync::SyncEdit;
use crate::files::{FileEntry, FileId, Probe};
use crate::focus::{Area, Focus};
use crate::jobs::dim_line;
use crate::theme::{self, Element};
use crate::widgets::{Tone, card_button, small_button, strip, strip_text, strip_with};
use crate::workbench::AudioEdit;

/// The questions that edits of many files left in `file`, while it is open
/// alone, each with its two answers
pub fn in_file<'a>(file: &'a FileEntry, focus: &Focus) -> Option<Element<'a, Message>> {
    let Probe::Ready(session) = &file.probe else {
        return None;
    };
    // a job took the file as it is, so nothing in it can be answered now
    let questions = &session.edits().questions;
    if questions.is_empty() || file.held_by_job() {
        return None;
    }

    let strips = questions.iter().enumerate().map(|(at, question)| {
        // the rows below show these numbers
        let tracks = question.tracks.iter().map(|track| format!("#{track}"));
        let tracks = tracks.collect::<Vec<_>>().join(", ");
        let words = format!("{} · {tracks}", question.words());
        let words = strip_text(words).style(theme::text::warning);
        let stop = |yes| format!("file.answer.{at}.{yes}");
        let answers = answers(question, vec![file.id], Area::Workbench, stop, focus);
        let content = column![words, answers].spacing(6);

        strip_with(content.into(), |t| t.warning, [6, 10])
    });

    Some(column(strips).spacing(4).into())
}

/// The two answers to `question` for `files`. `stop` names the stop of each.
/// They are small in the table, as its other buttons are
fn answers<'a>(
    question: &Question,
    files: Vec<FileId>,
    area: Area,
    stop: impl Fn(bool) -> String,
    focus: &Focus,
) -> Element<'a, Message> {
    let (yes, no) = question.answers(files.len());
    let answers = [(yes, true), (Some(no), false)].into_iter();
    let answers = answers.filter_map(|(words, yes)| Some((words?, yes)));
    let answers = answers.map(|(words, yes)| {
        let about = (question.about.clone(), question.edit.clone());
        let answer = match area {
            Area::Workbench => small_button(words).style(theme::button::secondary),
            _ => card_button(words),
        };
        let answer = answer.on_press(Message::Answer(files.clone(), about, yes));

        focus.control(area, Id::from(stop(yes)), answer)
    });

    row(answers).spacing(6).wrap().into()
}

/// Files with the same question. One answer is for all of them
struct Asked<'a> {
    question: &'a Question,
    files: Vec<(&'a FileEntry, &'a Question)>,
}

/// The questions of `files`, each once with the files that have it. What an
/// exclusion takes can differ between them
fn asked<'a>(files: &[&'a FileEntry]) -> Vec<Asked<'a>> {
    let mut asked: Vec<Asked<'a>> = Vec::new();
    for &file in files {
        let Probe::Ready(session) = &file.probe else {
            continue;
        };
        for question in &session.edits().questions {
            match asked.iter_mut().find(|of| of.question.is_that_of(question)) {
                Some(of) => of.files.push((file, question)),
                None => asked.push(Asked {
                    question,
                    files: vec![(file, question)],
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
        // what each file would lose stands by its name where that differs
        let differ = files.iter().any(|(_, of)| of.why != question.why);
        let names = files.iter().map(|(file, question)| {
            let name = text(file.name())
                .size(theme::text::SMALL)
                .wrapping(Wrapping::WordOrGlyph);
            let lost = differ.then(|| dim_line(format!("{} left", question.lost())).into());
            let open = button(column![name].extend(lost).spacing(2))
                .on_press(Message::Open(file.id))
                .width(Fill)
                .padding([2, 0])
                .style(theme::button::ghost);
            let id = Id::from(format!("review.asked.{at}.{:?}", file.id));

            focus.control(Area::Right, id, open)
        });
        let of: Vec<FileId> = files.iter().map(|(file, _)| file.id).collect();
        let stop = |yes| format!("review.answer.{at}.{yes}");
        let answers = answers(question, of, Area::Right, stop, focus);

        let words = match differ {
            true => format!(
                "{} leaves these files without what others keep",
                question.taking()
            ),
            false => question.words(),
        };

        column![strip(words, Tone::Warning)]
            .push(column(names))
            .push(answers)
            .spacing(6)
            .into()
    };

    asked.map(block).collect()
}

impl Question {
    /// `2 tracks match PGS en`, or `Excluding AC-3 5.1 en leaves no main
    /// audio`
    pub fn words(&self) -> String {
        match &self.why {
            Why::Alike => match self.tracks.len() {
                1 => format!(
                    "Only 1 track matches {}, where others have more",
                    self.about
                ),
                count => format!("{count} tracks match {}", self.about),
            },
            Why::Loses(_) => format!("{} leaves {}", self.taking(), self.lost()),
        }
    }

    /// `Excluding PGS en`, for a question about a loss
    fn taking(&self) -> String {
        let taking = match self.edit {
            RowEdit::Remove => "Removing",
            _ => "Excluding",
        };

        format!("{taking} {}", self.about)
    }

    /// `no main audio`. Empty for a question that is not about a loss
    fn lost(&self) -> String {
        let lost: Vec<String> = match &self.why {
            Why::Alike => Vec::new(),
            Why::Loses(lost) => lost.iter().map(ToString::to_string).collect(),
        };

        lost.join(" and ")
    }

    /// Whether one answer is for this question and for `other`
    fn is_that_of(&self, other: &Question) -> bool {
        let alike =
            |question: &Question| (question.why == Why::Alike).then_some(question.tracks.len());

        (&self.about, &self.edit, alike(self)) == (&other.about, &other.edit, alike(other))
    }

    /// The two answers of `files` files: that the edit is made there too,
    /// and that it is not. Only one track of a kind can be the default one,
    /// so the first is `None` where several would be
    pub fn answers(&self, files: usize) -> (Option<String>, String) {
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
            Why::Alike => {
                let default = self.edit == RowEdit::Flag(TrackFlag::Default, true);
                let one = !default || self.tracks.len() == 1;

                (
                    one.then(|| self.edit.done_to(&them)),
                    format!("Leave {these} alone"),
                )
            }
            Why::Loses(_) => {
                let them = if self.tracks.len() == 1 { "it" } else { "them" };

                (
                    Some(format!("{} there too", self.edit.done_to(them))),
                    format!("Keep {them} in {these}"),
                )
            }
        }
    }
}

impl RowEdit {
    /// The edit without its tracks: `Exclude`, or `Set to en`
    pub fn done(&self) -> String {
        match self {
            RowEdit::Keep(true) => "Keep".to_owned(),
            RowEdit::Keep(false) => "Exclude".to_owned(),
            RowEdit::Remove => "Remove".to_owned(),
            RowEdit::Flag(flag, true) => format!("Set {flag}"),
            RowEdit::Flag(flag, false) => format!("Clear {flag}"),
            RowEdit::Language(tag) => format!("Set to {tag}"),
            RowEdit::Name(name) if name.is_empty() => "Take the name off".to_owned(),
            RowEdit::Name(name) => format!("Name it {name}"),
            RowEdit::Audio(set) => match encoded(set) {
                Some(to) => format!("Encode{to}"),
                None => "Stop the encode".to_owned(),
            },
            RowEdit::Copy(_) => "Add a copy".to_owned(),
            RowEdit::Extract(true) => "Extract".to_owned(),
            RowEdit::Extract(false) => "Do not extract".to_owned(),
            RowEdit::Sync(set) if set.on == Some(false) => "Stop the sync".to_owned(),
            RowEdit::Sync(set) => format!("Sync{}", synced(*set)),
        }
    }

    /// The edit as a button says it: `Exclude both`
    pub fn done_to(&self, them: &str) -> String {
        match self {
            RowEdit::Keep(true) => format!("Keep {them}"),
            RowEdit::Keep(false) => format!("Exclude {them}"),
            RowEdit::Remove => format!("Remove {them}"),
            RowEdit::Flag(flag, true) => format!("Set {flag} on {them}"),
            RowEdit::Flag(flag, false) => format!("Clear {flag} on {them}"),
            RowEdit::Language(tag) => format!("Set {them} to {tag}"),
            RowEdit::Name(name) if name.is_empty() => format!("Take the name off {them}"),
            RowEdit::Name(name) => format!("Name {them} {name}"),
            RowEdit::Audio(set) => match encoded(set) {
                Some(to) => format!("Encode {them}{to}"),
                None => format!("Do not encode {them}"),
            },
            RowEdit::Copy(set) => {
                let named = set.iter().any(|edit| matches!(edit, AudioEdit::Codec(_)));
                let start = if named { "" } else { " to AC-3" };
                let to = encoded(set).unwrap_or_default();

                format!("Encode a copy of {them}{start}{to}")
            }
            RowEdit::Extract(true) => format!("Extract {them}"),
            RowEdit::Extract(false) => format!("Do not extract {them}"),
            RowEdit::Sync(set) if set.on == Some(false) => format!("Do not sync {them}"),
            RowEdit::Sync(set) => format!("Sync {them}{}", synced(*set)),
        }
    }
}

/// ` to AC-3 5.1 at 448 kbps`: what `set` sets of an audio encode. `None`
/// where it is switched off
fn encoded(set: &[AudioEdit]) -> Option<String> {
    let mut words = String::new();
    let to = |words: &str| if words.is_empty() { " to" } else { "" };
    for edit in set {
        words = match edit {
            AudioEdit::Encode(false) => return None,
            AudioEdit::Encode(true) | AudioEdit::Downmix(None) => words,
            AudioEdit::Codec(codec) => format!("{words}{} {codec}", to(&words)),
            AudioEdit::Downmix(Some(mix)) => {
                format!("{words}{} {}", to(&words), channels_label(mix.channels()))
            }
            AudioEdit::Bitrate(kbps) => format!("{words} at {}", kbps_label(*kbps)),
        };
    }

    Some(words)
}

/// ` by +250 ms`. Empty while nothing moves
fn synced(set: SyncEdit) -> String {
    set.words()
        .map_or_else(String::new, |words| format!(" by {words}"))
}

#[cfg(test)]
mod tests {
    use remuxkit_core::bulk::Loss;
    use remuxkit_core::spec::TrackRef;

    use super::*;

    #[test]
    fn only_one_of_the_tracks_alike_can_be_the_default() {
        let tracks = || vec![TrackRef::input(2), TrackRef::input(3)];
        let answer = |flag, set| {
            let edit = RowEdit::Flag(flag, set);
            Question::for_tests(edit, tracks(), Why::Alike).answers(1).0
        };
        assert_eq!(answer(TrackFlag::Default, true), None);
        assert_eq!(
            answer(TrackFlag::Default, false).as_deref(),
            Some("Clear default on both")
        );
        assert_eq!(
            answer(TrackFlag::Forced, true).as_deref(),
            Some("Set forced on both")
        );
    }

    #[test]
    fn an_encode_that_waits_names_all_that_was_set() {
        use remuxkit_core::spec::{AudioCodec, Downmix};

        let done = |set: &[AudioEdit]| RowEdit::Audio(set.to_vec()).done_to("both");
        let on = AudioEdit::Encode(true);
        let ac3 = AudioEdit::Codec(AudioCodec::Ac3);
        assert_eq!(done(&[on]), "Encode both");
        assert_eq!(
            done(&[on, ac3, AudioEdit::Bitrate(448)]),
            "Encode both to AC-3 at 448 kbps"
        );
        let stereo = AudioEdit::Downmix(Some(Downmix::Stereo));
        assert_eq!(done(&[on, ac3, stereo]), "Encode both to AC-3 2.0");
        assert_eq!(done(&[AudioEdit::Encode(false)]), "Do not encode both");
    }

    #[test]
    fn a_sync_that_waits_names_what_was_typed() {
        use crate::workbench::SyncField;

        let shift = |typed| SyncEdit::typed(SyncField::Shift, typed).unwrap();
        let stretch = SyncEdit::typed(SyncField::Stretch, "25/24").unwrap();
        let on = SyncEdit::switched(true);
        let done = |set: SyncEdit| RowEdit::Sync(set).done_to("both");
        assert_eq!(done(on), "Sync both");
        let shifted = shift("-1500").after(shift("-1").after(on));
        assert_eq!(done(shifted), "Sync both by -1500 ms");
        assert_eq!(
            done(stretch.after(shifted)),
            "Sync both by -1500 ms × 25/24"
        );
        let off = SyncEdit::switched(false).after(shifted);
        assert_eq!(done(off), "Do not sync both");
    }

    #[test]
    fn a_question_names_the_edit_in_its_answers() {
        let mut question = Question::for_tests(
            RowEdit::Keep(false),
            vec![TrackRef::input(2), TrackRef::input(3)],
            Why::Alike,
        );
        assert_eq!(question.words(), "2 tracks match PGS en");
        let (yes, no) = question.answers(1);
        assert_eq!(
            (yes.as_deref(), &*no),
            (Some("Exclude both"), "Leave this file alone")
        );

        question.why = Why::Loses(vec![Loss::MainAudio]);
        question.tracks.pop();
        assert_eq!(question.words(), "Excluding PGS en leaves no main audio");
        let (yes, no) = question.answers(3);
        assert_eq!(
            (yes.as_deref(), &*no),
            (Some("Exclude it there too"), "Keep it in these files")
        );
    }
}
