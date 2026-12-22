//! The cursor of the table, which its keys act on

use iced::widget::Id;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::TrackRef;

use super::file_edits::FileEdit;
use super::rows::{TableRow, table_rows};
use super::table::sessions;
use super::{Message, State, chapters};
use crate::files::{FileEntry, FileId, Files, Session};
use crate::workbench::TableKey;

/// The row or the heading under the cursor, with what is open under it. The
/// keys scroll it into view
pub const CURSOR: Id = Id::new("bulk.cursor");

/// The heading of a section of the table
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heading {
    Tracks(TrackKind),
    Title,
    Chapters,
    Attachments,
}

/// What the cursor can be on
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    Heading(Heading),
    /// The row of tracks at this place among them all
    Row(usize),
}

/// The lines of the table that shows `rows` of `files`, in its order
pub fn lines(rows: &[TableRow<'_>], files: &[&Session]) -> Vec<Line> {
    let kinds = [TrackKind::Video, TrackKind::Audio, TrackKind::Subtitle];
    let of_kinds = kinds.into_iter().flat_map(|kind| {
        let of_kind = rows.iter().enumerate();
        let of_kind = of_kind.filter(|(_, row)| row.kind() == kind);
        let of_kind: Vec<Line> = of_kind.map(|(at, _)| Line::Row(at)).collect();
        let heading = Line::Heading(Heading::Tracks(kind));

        (!of_kind.is_empty())
            .then_some(heading)
            .into_iter()
            .chain(of_kind)
    });
    let of_files = [
        (Heading::Title, !files.is_empty()),
        (Heading::Chapters, chapters::have_a_section(files)),
        (Heading::Attachments, !files.is_empty()),
    ];
    let of_files = of_files.into_iter().filter(|(_, shown)| *shown);

    of_kinds
        .chain(of_files.map(|(heading, _)| Line::Heading(heading)))
        .collect()
}

/// The cursor of the table
#[derive(Debug, Default)]
pub struct Cursor {
    /// `None` until a key or a press puts it somewhere. It is on the first
    /// line until then
    on: Option<Held>,
    /// The place of that among the lines of then
    place: usize,
}

/// What the cursor was put on
#[derive(Debug)]
enum Held {
    Heading(Heading),
    /// A row by its tracks. The key of a copy's row changes with its encode
    Row(Vec<(FileId, TrackRef)>),
}

impl Cursor {
    /// The place among `lines` where the cursor is. A row that is gone leaves
    /// it at the line that took its place. `None` without a line
    fn place(&self, lines: &[Line], rows: &[TableRow<'_>]) -> Option<usize> {
        let line = self.on.as_ref().and_then(|held| match held {
            Held::Heading(heading) => Some(Line::Heading(*heading)),
            Held::Row(tracks) => tracks.iter().find_map(|track| {
                let has_it = |row: &TableRow<'_>| row.tracks().any(|of| of == *track);

                rows.iter().position(has_it).map(Line::Row)
            }),
        });
        let found = line.and_then(|line| lines.iter().position(|of| *of == line));
        let last = lines.len().checked_sub(1)?;

        Some(found.unwrap_or(self.place.min(last)))
    }

    /// What the cursor is on among `lines`
    pub fn line(&self, lines: &[Line], rows: &[TableRow<'_>]) -> Option<Line> {
        Some(lines[self.place(lines, rows)?])
    }
}

/// The table as the keys find it
struct Drawn<'a> {
    rows: Vec<TableRow<'a>>,
    lines: Vec<Line>,
}

impl<'a> Drawn<'a> {
    fn of(state: &State, files: &'a Files) -> Drawn<'a> {
        let selected = files.iter().filter(|file| state.holds(file.id));
        let selected: Vec<&FileEntry> = selected.collect();
        let read: Vec<(&FileEntry, &Session)> = sessions(&selected).collect();
        let (rows, _) = table_rows(&read, None);
        let read: Vec<&Session> = read.into_iter().map(|(_, session)| session).collect();
        let lines = lines(&rows, &read);

        Drawn { rows, lines }
    }

    /// The cursor on the line at `place`
    fn cursor_at(&self, place: usize) -> Option<Cursor> {
        let held = match *self.lines.get(place)? {
            Line::Heading(heading) => Held::Heading(heading),
            Line::Row(row) => Held::Row(self.rows[row].tracks().collect()),
        };

        Some(Cursor {
            on: Some(held),
            place,
        })
    }

    /// The line with the control that sent `message`. `None` for one that is
    /// not of a line of the table
    fn pressed(&self, message: &Message) -> Option<Line> {
        let row = |is: &dyn Fn(&TableRow<'_>) -> bool| self.rows.iter().position(is);
        let with_one_of = |tracks: &[(FileId, TrackRef)]| {
            row(&|row| row.tracks().any(|track| tracks.contains(&track)))
        };

        let heading = match message {
            Message::Edit(key, _) | Message::NameTyped(key, _) => {
                return row(&|row| row.key == *key).map(Line::Row);
            }
            Message::Unfold(track, _) => return with_one_of(&[*track]).map(Line::Row),
            Message::Processing(tracks)
            | Message::PutBack(tracks)
            | Message::LeaveOut(tracks, _) => return with_one_of(tracks).map(Line::Row),
            Message::EditAll(kind, _) | Message::Languages(Some(kind)) => Heading::Tracks(*kind),
            Message::Goal(_) | Message::GoalWays(_) | Message::VideoProcessing => {
                Heading::Tracks(TrackKind::Video)
            }
            Message::TitleTyped(_) => Heading::Title,
            Message::EditFiles(edit) => heading_of(edit)?,
            Message::ChooseAttachment => Heading::Attachments,
            _ => return None,
        };

        Some(Line::Heading(heading))
    }
}

/// The heading whose section has the control for `edit`. The review has
/// those of the others
fn heading_of(edit: &FileEdit) -> Option<Heading> {
    match edit {
        FileEdit::Title(_) | FileEdit::TitleFromFileName | FileEdit::OwnTitle => {
            Some(Heading::Title)
        }
        FileEdit::NumberChapterNames
        | FileEdit::ClearChapterNames
        | FileEdit::RemoveChapters
        | FileEdit::OwnChapters
        | FileEdit::ExtractChapters(_) => Some(Heading::Chapters),
        FileEdit::KeepAttachments
        | FileEdit::ExcludeAttachments
        | FileEdit::Attach(_)
        | FileEdit::Detach(_)
        | FileEdit::ExtractAttachments(_) => Some(Heading::Attachments),
        FileEdit::Overwrite(_)
        | FileEdit::Folder(_)
        | FileEdit::BesideInput
        | FileEdit::Container(_)
        | FileEdit::InPlace(_) => None,
    }
}

impl State {
    /// Moves the cursor as `key` says. Any other key leaves it where it is,
    /// and it holds what is there from then on
    pub fn move_cursor(&mut self, files: &Files, key: Option<TableKey>) {
        let table = Drawn::of(self, files);
        let Some(at) = self.cursor.place(&table.lines, &table.rows) else {
            return;
        };
        let last = table.lines.len() - 1;
        let to = key.map_or(at, |key| key.step(at, last));

        self.cursor = table.cursor_at(to).unwrap_or_default();
    }

    /// Puts the cursor on the line whose control sent `message`. The answer
    /// is whether there is one
    pub fn point_cursor(&mut self, files: &Files, message: &Message) -> bool {
        let table = Drawn::of(self, files);
        let line = table.pressed(message);
        let place = line.and_then(|line| table.lines.iter().position(|of| *of == line));
        let Some(cursor) = place.and_then(|place| table.cursor_at(place)) else {
            return false;
        };
        self.cursor = cursor;

        true
    }
}
