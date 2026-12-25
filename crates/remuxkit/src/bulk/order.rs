//! Rows that only their order tells apart. The first edit of one asks
//! whether the order holds, and shows the sizes of the tracks

use iced::widget::{Id, column, container, row, space, text};
use iced::{Fill, Right};
use remuxkit_core::bulk::{
    BulkFile, OrderEvidence, Row, RowKey, SizeLine, SizeOrder, order_evidence, ordinal, rows,
};
use remuxkit_core::probe::display::format_size_range;
use remuxkit_core::spec::TrackRef;

use super::Message;
use super::edits::{RowEdit, bulk_files, compared};
use crate::files::{FileEntry, FileId, Files, Session};
use crate::focus::{Area, Focus};
use crate::jobs::plural;
use crate::theme::{self, Element};
use crate::widgets::{mono, small_button, strip_with};
use crate::workbench;

/// An edit of a row that waits until the user says that the order holds
#[derive(Debug)]
pub struct Waiting {
    pub row: RowKey,
    pub edit: Held,
}

#[derive(Debug)]
pub enum Held {
    Row(RowEdit),
    /// What a control of the open pane says to the video tracks of the row
    Pane(workbench::Message),
}

impl Held {
    /// The edit without its tracks: `Exclude`
    fn done(&self) -> String {
        match self {
            Held::Row(edit) => edit.done(),
            Held::Pane(_) => "Edit".to_owned(),
        }
    }

    /// The edit as a question asks for it: `Exclude the 2nd PGS en`
    fn done_to(&self, them: &str) -> String {
        match self {
            Held::Row(edit) => edit.done_to(them),
            Held::Pane(_) => format!("Edit {them}"),
        }
    }
}

/// What to do with the edit that waits
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderAnswer {
    /// The order holds in every file
    All,
    /// It holds in all but those whose sizes fall the other way. They are
    /// ignored in the rows
    Skip,
    Cancel,
}

/// The files whose tracks of `row` and of its twins go by their order, each
/// with those tracks. `skip` holds the files that have them the other way
/// round
pub struct Ordered {
    pub files: Vec<(FileId, Vec<TrackRef>)>,
    pub skip: Vec<FileId>,
}

pub fn ordered(files: &Files, selected: &[FileId], row: &RowKey) -> Option<Ordered> {
    let read = compared(files, selected);
    let compared = bulk_files(&read);
    let sessions: Vec<&Session> = read.iter().map(|(_, session)| *session).collect();
    let rows = rows(&compared);
    let at = rows.iter().position(|of| of.key == *row)?;
    let evidence = evidence(at, &rows, &compared, &sessions)?;
    let mut tracks: Vec<(FileId, Vec<TrackRef>)> = Vec::new();
    let asked = |place: usize| {
        let mut lines = evidence.lines.iter();
        lines.any(|line| line.files.contains(&place))
    };
    for row in &evidence.rows {
        let members = rows[*row].members.iter();
        for (place, track) in members.filter(|(place, _)| asked(*place)) {
            let file = read[*place].0;
            match tracks.iter_mut().find(|(of, _)| *of == file) {
                Some((_, tracks)) => tracks.push(*track),
                None => tracks.push((file, vec![*track])),
            }
        }
    }

    Some(Ordered {
        files: tracks,
        skip: evidence.skip.iter().map(|place| read[*place].0).collect(),
    })
}

/// The stop of the button that gives `answer`
pub fn answer_stop(answer: OrderAnswer) -> Id {
    Id::from(format!("bulk.order.{answer:?}"))
}

/// What the sizes say of the order of the row at place `at` of `rows`, the
/// rows of `files`, which `sessions` hold. An edit of the row passes the
/// files by that are ignored in it, so they have no say
pub fn evidence(
    at: usize,
    rows: &[Row],
    files: &[BulkFile<'_>],
    sessions: &[&Session],
) -> Option<OrderEvidence> {
    let row = rows.get(at)?;
    let ignored = row.members.iter().filter(|(place, track)| {
        let ignored = &sessions[*place].edits().ignored;
        ignored.contains(track)
    });
    let ignored: Vec<usize> = ignored.map(|(place, _)| *place).collect();
    let mut rows = rows.to_vec();
    for row in &mut rows {
        row.members.retain(|(place, _)| !ignored.contains(place));
    }

    order_evidence(at, &rows, files)
}

/// The strip under the rows of `evidence`, whose edit waits. `files` are
/// those the table compares
pub fn strip<'a>(
    waiting: &Waiting,
    evidence: &OrderEvidence,
    files: &[(&FileEntry, &Session)],
    focus: &Focus,
) -> Element<'a, Message> {
    let of_rows = evidence.rows.len();
    let about = waiting.row.without_place();
    let nth = waiting.row.place().map(ordinal).unwrap_or_default();
    let named = match evidence.name {
        Some(_) => "the same name",
        None => "no name",
    };
    let says_something =
        |line: &SizeLine| !matches!(line.order, SizeOrder::Alike | SizeOrder::Unknown);
    let check = match evidence.lines.iter().any(says_something) {
        true => ", so check the sizes",
        false => "",
    };
    let words = format!(
        "{}? The tracks have {named}. Only their order tells them apart{check}.",
        waiting.edit.done_to(&format!("the {nth} {about}"))
    );
    let heads = (1..=of_rows as u16).map(|nth| cell(ordinal(nth)).into());
    let head = row![space().width(LABEL)].extend(heads).spacing(GAP);
    let lines = evidence.lines.iter().map(|line| size_line(line, files));

    let all: usize = evidence.lines.iter().map(|line| line.files.len()).sum();
    let skip = &evidence.skip[..];
    let skipped = (!skip.is_empty()).then(|| {
        let names = match skip {
            [only] => files[*only].0.name(),
            _ => plural(skip.len(), "file"),
        };
        let words = format!(
            "{} in {}, ignore {names}",
            waiting.edit.done(),
            all - skip.len()
        );

        (words, OrderAnswer::Skip)
    });
    let in_all = format!("{} in all {all}", waiting.edit.done());
    let answers = (skipped.into_iter())
        .chain([
            (in_all, OrderAnswer::All),
            ("Cancel".to_owned(), OrderAnswer::Cancel),
        ])
        .map(|(words, answer)| {
            let button = small_button(words)
                .on_press(Message::Order(answer))
                .style(theme::button::secondary);

            focus.control(Area::Workbench, answer_stop(answer), button)
        });

    let words = text(words)
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph);
    let content = column![words, head]
        .extend(lines)
        .push(row(answers).spacing(6).wrap())
        .spacing(6);

    strip_with(
        content.into(),
        |t| t.accent,
        crate::workbench::table::STRIP_PADDING,
    )
}

const LABEL: f32 = 170.0;
const SIZES: f32 = 140.0;
const GAP: f32 = 10.0;

/// `9 files   14.0–19.0 MiB   21.0–27.0 MiB`
fn size_line<'a>(line: &SizeLine, files: &[(&FileEntry, &Session)]) -> Element<'a, Message> {
    let label = match line.files[..] {
        [only] => files[only].0.name(),
        _ => plural(line.files.len(), "file"),
    };
    let label = text(label)
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph)
        .width(LABEL);
    let sizes = line.sizes.iter().map(|sizes| {
        let shown = sizes.map(|(least, most)| format_size_range(least, most));
        cell(shown.unwrap_or_else(|| "—".to_owned())).into()
    });
    let ink = match line.order {
        SizeOrder::Usual => theme::text::dim,
        _ => theme::text::warning,
    };
    let order = text(line.order.to_string())
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph)
        .style(ink)
        .width(Fill);

    row![label].extend(sizes).push(order).spacing(GAP).into()
}

fn cell<'a>(shown: String) -> impl Into<Element<'a, Message>> {
    container(mono(shown).size(theme::text::SMALL))
        .width(SIZES)
        .align_x(Right)
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{subtitle, video};

    use super::*;
    use crate::bulk::State;
    use crate::bulk::testing::rail;

    /// A file with two nameless subtitle tracks of these sizes
    fn file(first: u64, second: u64) -> Vec<Track> {
        let sized = |id, bytes| {
            let mut track = subtitle(id);
            if let Track::Subtitle(subtitle) = &mut track {
                subtitle.common.size_bytes = Some(bytes);
            }
            track
        };

        vec![video(0), sized(1, first), sized(2, second)]
    }

    /// Five files, of which the fourth has its subtitles the other way
    /// round. The first four are selected
    fn season() -> (Files, State) {
        let usual = || file(1000, 2000);
        let files = rail(&[usual(), usual(), usual(), file(2000, 1000), usual()]);
        let mut state = State::default();
        state.select(files.iter().take(4).map(|file| file.id).collect());

        (files, state)
    }

    /// Presses the row of the `nth` subtitles
    fn press(files: &mut Files, state: &mut State, nth: u16, edit: RowEdit) {
        let selected = state.files(files);
        let row = {
            let read = compared(files, &selected);
            let rows = rows(&bulk_files(&read)).into_iter();
            let mut rows = rows.filter(|row| row.key.place() == Some(nth));
            rows.next().expect("a row").key
        };
        state.edit_row(files, row, edit);
    }

    fn kept(files: &Files) -> Vec<usize> {
        let count = |file: &FileEntry| match &file.probe {
            crate::files::Probe::Ready(session) => session.edits().spec.tracks.len(),
            _ => 0,
        };

        files.iter().map(count).collect()
    }

    const EXCLUDE: RowEdit = RowEdit::Keep(false);

    #[test]
    fn nothing_is_edited_until_the_order_is_said_to_hold() {
        let (mut files, mut state) = season();
        press(&mut files, &mut state, 2, EXCLUDE);
        assert_eq!(kept(&files), [3; 5]);
        state.answer_order(
            &mut files,
            workbench::State::default().encode_start(),
            OrderAnswer::Cancel,
        );
        assert_eq!(kept(&files), [3; 5]);

        press(&mut files, &mut state, 2, EXCLUDE);
        state.answer_order(
            &mut files,
            workbench::State::default().encode_start(),
            OrderAnswer::All,
        );
        assert_eq!(kept(&files), [2, 2, 2, 2, 3]);
    }

    #[test]
    fn a_skipped_file_is_ignored_in_both_rows_and_not_asked_about_again() {
        let (mut files, mut state) = season();
        press(&mut files, &mut state, 2, EXCLUDE);
        state.answer_order(
            &mut files,
            workbench::State::default().encode_start(),
            OrderAnswer::Skip,
        );
        assert_eq!(kept(&files), [2, 2, 2, 3, 3]);

        let forced = RowEdit::Flag(remuxkit_core::spec::TrackFlag::Forced, true);
        press(&mut files, &mut state, 1, forced);
        assert!(state.waiting.is_none(), "the answer was for both rows");
        press(&mut files, &mut state, 2, RowEdit::Keep(true));
        assert_eq!(kept(&files), [3; 5]);
    }

    #[test]
    fn a_file_that_joins_the_selection_is_asked_about() {
        let (mut files, mut state) = season();
        press(&mut files, &mut state, 2, EXCLUDE);
        state.answer_order(
            &mut files,
            workbench::State::default().encode_start(),
            OrderAnswer::All,
        );
        state.select(files.iter().map(|file| file.id).collect());

        press(&mut files, &mut state, 2, RowEdit::Keep(true));
        assert!(state.waiting.is_some());
        assert_eq!(kept(&files), [2, 2, 2, 2, 3]);
    }
}
