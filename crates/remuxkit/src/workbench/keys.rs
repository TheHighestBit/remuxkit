use std::path::PathBuf;

use iced::Task;
use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use iced::widget::Id;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::{MediaInfo, TrackKind};
use remuxkit_core::spec::{ExtractRef, TrackFlag, TrackRef, offers};

use super::attachments::attachment_counts;
use super::chapters::chapters_in_output;
use super::processing::{Scope, class_wide};
use super::tracks::class_counts;
use super::update::{extractable, update};
use super::{Message, State};
use crate::files::Edits;
use crate::widgets::reveal;

/// How many rows PageUp and PageDown move the cursor
const PAGE_ROWS: usize = 10;

/// A row of the track table that the cursor can be on
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorRow {
    /// The group row of a class
    Group(TrackKind),
    /// The group row of the chapters
    Chapters,
    /// The group row of the attachments
    Attachments,
    Track(TrackRef),
    /// A chapter of the list a person edits, by its row's index in the list
    Chapter(usize),
    /// An attachment of the input, by its id
    Attachment(u64),
    /// A file attached to the output
    Attached(PathBuf),
}

impl CursorRow {
    /// The id of the row's card, which the keys scroll into view
    pub fn id(&self) -> Id {
        Id::from(match self {
            CursorRow::Group(kind) => format!("row.group.{kind}"),
            CursorRow::Chapters => "row.chapters".to_owned(),
            CursorRow::Attachments => "row.attachments".to_owned(),
            CursorRow::Track(track) => format!("row.track.{track}"),
            CursorRow::Chapter(index) => format!("row.chapter.{index}"),
            CursorRow::Attachment(id) => format!("row.attachment.{id}"),
            CursorRow::Attached(path) => format!("row.attached.{}", path.display()),
        })
    }
}

/// A key the track table answers. Each acts on the row under the cursor
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableKey {
    Up,
    Down,
    /// Home: the first row
    First,
    /// End: the last row
    Last,
    PageUp,
    PageDown,
    /// Alt+↑: the track one place up its class
    MoveUp,
    /// Alt+↓: the track one place down its class
    MoveDown,
    /// Keep the track if excluded, exclude it if kept. On a group row,
    /// keep all, or exclude all once all are kept
    Keep,
    Flag(TrackFlag),
    /// Extract the row. On a group row, extract all, or none once all are
    /// extracted. On the chapters' group row, extract the chapters
    Extract,
    /// Open the row's PROCESSING, or the class's on a group row, or close
    /// it. On a chapter's row, type its time
    Processing,
    Rename,
    /// Open the row's language box
    Language,
    /// Add tracks of the row's class from another file, attach files, or
    /// take a chapter file in. The app opens the dialog, as
    /// `add_for_cursor` says
    Add,
    /// What the row's `×` does. On the chapters' group row, remove all
    Remove,
    /// A new chapter, from any row of the chapters
    NewChapter,
    /// Name each chapter by its number, on the chapters' group row
    NumberNames,
    /// Leave each chapter without a name, on the chapters' group row
    ClearNames,
    /// Show what the probe knows of the row's track. The app opens the
    /// page, as `details_for_cursor` says
    Details,
}

/// The table's key for a press. A key held with Ctrl or the logo key is
/// left to the system, and Alt moves a track
pub fn table_key(key: &Key, modifiers: Modifiers) -> Option<TableKey> {
    if modifiers.control() || modifiers.logo() {
        return None;
    }

    if modifiers.alt() {
        return match key.as_ref() {
            Key::Named(Named::ArrowUp) => Some(TableKey::MoveUp),
            Key::Named(Named::ArrowDown) => Some(TableKey::MoveDown),
            _ => None,
        };
    }

    let letter = |c: &str| match c.to_ascii_lowercase().as_str() {
        "d" => Some(TableKey::Flag(TrackFlag::Default)),
        "f" => Some(TableKey::Flag(TrackFlag::Forced)),
        "s" => Some(TableKey::Flag(TrackFlag::HearingImpaired)),
        "v" => Some(TableKey::Flag(TrackFlag::VisualImpaired)),
        "c" => Some(TableKey::Flag(TrackFlag::Commentary)),
        "o" => Some(TableKey::Flag(TrackFlag::Original)),
        "t" => Some(TableKey::Flag(TrackFlag::TextDescriptions)),
        "e" => Some(TableKey::Extract),
        "l" => Some(TableKey::Language),
        "a" => Some(TableKey::Add),
        "i" => Some(TableKey::Details),
        "n" => Some(TableKey::NewChapter),
        "m" => Some(TableKey::NumberNames),
        "x" => Some(TableKey::ClearNames),
        _ => None,
    };

    match key.as_ref() {
        Key::Named(Named::ArrowUp) => Some(TableKey::Up),
        Key::Named(Named::ArrowDown) => Some(TableKey::Down),
        Key::Named(Named::Home) => Some(TableKey::First),
        Key::Named(Named::End) => Some(TableKey::Last),
        Key::Named(Named::PageUp) => Some(TableKey::PageUp),
        Key::Named(Named::PageDown) => Some(TableKey::PageDown),
        Key::Named(Named::Space) => Some(TableKey::Keep),
        Key::Named(Named::Enter) => Some(TableKey::Processing),
        Key::Named(Named::F2) => Some(TableKey::Rename),
        // a Mac's delete key sends Backspace
        Key::Named(Named::Delete | Named::Backspace) => Some(TableKey::Remove),
        Key::Character(c) => letter(c),
        _ => None,
    }
}

impl TableKey {
    /// The key only moves the cursor, and edits nothing
    pub fn moves_cursor(self) -> bool {
        matches!(
            self,
            TableKey::Up
                | TableKey::Down
                | TableKey::First
                | TableKey::Last
                | TableKey::PageUp
                | TableKey::PageDown
        )
    }

    /// The row that the key moves the cursor to from the one at `at`, where
    /// `last` is the last one
    pub fn step(self, at: usize, last: usize) -> usize {
        match self {
            TableKey::Up => at.saturating_sub(1),
            TableKey::Down => (at + 1).min(last),
            TableKey::First => 0,
            TableKey::Last => last,
            TableKey::PageUp => at.saturating_sub(PAGE_ROWS),
            TableKey::PageDown => (at + PAGE_ROWS).min(last),
            _ => at,
        }
    }
}

/// The row a pointer press acts on, so the keys carry on from there
pub fn pressed_row(message: &Message) -> Option<CursorRow> {
    match message {
        Message::Toggle(track)
        | Message::Flag(track, _)
        | Message::Flags(track)
        | Message::Extract(track)
        | Message::EditName(track)
        | Message::Language(track, _)
        | Message::Details(track)
        | Message::Processing(Some(Scope::Track(track))) => Some(CursorRow::Track(*track)),
        Message::KeepAll(kind)
        | Message::ExcludeAll(kind)
        | Message::ExtractAll(kind)
        | Message::ExtractNone(kind)
        | Message::Add(kind)
        | Message::Processing(Some(Scope::Class(kind))) => Some(CursorRow::Group(*kind)),
        Message::KeepAllAttachments
        | Message::ExcludeAllAttachments
        | Message::ExtractAllAttachments
        | Message::ExtractNoneAttachments
        | Message::AddAttachment => Some(CursorRow::Attachments),
        Message::ToggleAttachment(id) | Message::ExtractAttachment(id) => {
            Some(CursorRow::Attachment(*id))
        }
        Message::AddChapter
        | Message::ImportChapters
        | Message::ExtractChapters
        | Message::NumberChapterNames
        | Message::ClearChapterNames
        | Message::RemoveAllChapters => Some(CursorRow::Chapters),
        Message::EditChapterName(index)
        | Message::EditChapterTime(index)
        | Message::ChapterStart(index, _) => Some(CursorRow::Chapter(*index)),
        _ => None,
    }
}

/// Act on `key`. A cursor on no row goes to the first row, and the key
/// does nothing more, so no key acts on a row that cannot be seen
pub(super) fn on_key(
    state: &mut State,
    edits: &mut Edits,
    context: &PlanContext,
    key: TableKey,
) -> Task<Message> {
    state.language_open = None;
    let Some(info) = context.sources.first() else {
        return Task::none();
    };
    let rows = row_order(edits, info);
    let at = (state.cursor.as_ref()).and_then(|c| rows.iter().position(|r| r == c));
    let Some(at) = at.filter(|_| !key.moves_cursor()) else {
        return step_cursor(state, edits, info, key);
    };

    let message = match &rows[at] {
        CursorRow::Track(track) => track_message(state, edits, context, *track, key),
        CursorRow::Group(kind) => group_message(state, edits, context, *kind, key),
        CursorRow::Chapters => chapters_message(edits, context, info, key),
        CursorRow::Chapter(index) => match key {
            TableKey::Processing => Some(Message::EditChapterTime(*index)),
            TableKey::Rename => Some(Message::EditChapterName(*index)),
            TableKey::Remove => Some(Message::RemoveChapter(*index)),
            TableKey::NewChapter => Some(Message::AddChapter),
            _ => None,
        },
        CursorRow::Attachments => attachments_message(edits, info, key),
        CursorRow::Attachment(id) => match key {
            TableKey::Keep => Some(Message::ToggleAttachment(*id)),
            TableKey::Extract if info.container.extraction_reads_attachments() => {
                Some(Message::ExtractAttachment(*id))
            }
            _ => None,
        },
        CursorRow::Attached(path) => match key {
            TableKey::Remove => Some(Message::RemoveAttachment(path.clone())),
            _ => None,
        },
    };

    let Some(message) = message else {
        // L opens the box of a row that comes into view
        return match key {
            TableKey::Language => reveal_cursor(state),
            _ => Task::none(),
        };
    };

    // the chapters after a removed one are named by an index one lower, so
    // the removed chapter's index names another row
    let removed_chapter = matches!((&rows[at], key), (CursorRow::Chapter(_), TableKey::Remove));
    let task = update(state, edits, context, message);
    // a row the key took away leaves the cursor on the row in its place
    let rows = row_order(edits, info);
    let here = (state.cursor.as_ref())
        .filter(|_| !removed_chapter)
        .and_then(|c| rows.iter().position(|r| r == c));
    let shown = match here {
        Some(here) => {
            state.cursor_place = here;
            match key {
                TableKey::MoveUp | TableKey::MoveDown => reveal_cursor(state),
                _ => Task::none(),
            }
        }
        None => {
            set_cursor(state, &rows, at.min(rows.len().saturating_sub(1)));
            reveal_cursor(state)
        }
    };

    Task::batch([task, shown])
}

/// Whether `message` only moves the table's cursor. It edits nothing, so
/// the file needs no new plan
pub fn only_moves_cursor(message: &Message) -> bool {
    match message {
        Message::PlaceCursor => true,
        Message::TableKey(key) => key.moves_cursor(),
        _ => false,
    }
}

/// Moves the table's cursor as `message` asks. `edits` and `context` are
/// the open file's
pub fn move_cursor(
    state: &mut State,
    edits: &Edits,
    context: &PlanContext,
    message: Message,
) -> Task<Message> {
    let Some(info) = context.sources.first() else {
        return Task::none();
    };

    match message {
        Message::PlaceCursor => place_cursor(state, edits, info),
        Message::TableKey(key) => step_cursor(state, edits, info, key),
        Message::Details(track) => {
            point_cursor(state, edits, info, CursorRow::Track(track));
            Task::none()
        }
        _ => Task::none(),
    }
}

/// Moves the cursor a row or a page as `key` asks, and scrolls its row into
/// view. A cursor on no row goes to the first row, and the key does
/// nothing more. `info` is the file's own source
fn step_cursor(state: &mut State, edits: &Edits, info: &MediaInfo, key: TableKey) -> Task<Message> {
    state.language_open = None;
    let rows = row_order(edits, info);
    let at = (state.cursor.as_ref()).and_then(|c| rows.iter().position(|r| r == c));
    let Some(at) = at else {
        return place_cursor(state, edits, info);
    };

    set_cursor(state, &rows, key.step(at, rows.len() - 1));

    reveal_cursor(state)
}

/// Puts the cursor on the row at `at` in `rows`
fn set_cursor(state: &mut State, rows: &[CursorRow], at: usize) {
    state.cursor = rows.get(at).cloned();
    state.cursor_place = at;
}

/// Puts the cursor on `row`, as a press on it does
pub(super) fn point_cursor(state: &mut State, edits: &Edits, info: &MediaInfo, row: CursorRow) {
    let rows = row_order(edits, info);
    match rows.iter().position(|r| *r == row) {
        Some(at) => set_cursor(state, &rows, at),
        None => state.cursor = Some(row),
    }
}

/// What `key` does on the row of `track`
fn track_message(
    state: &mut State,
    edits: &Edits,
    context: &PlanContext,
    track: TrackRef,
    key: TableKey,
) -> Option<Message> {
    let kept = edits.spec.tracks.iter().find(|t| t.track_ref() == track);
    let selection = kept.or_else(|| edits.parked.iter().find(|t| t.track_ref() == track));

    match key {
        // a derived track is made of its encode alone, so only an
        // extraction lets it be excluded
        TableKey::Keep if track.is_derived() && !extracted(edits, track) => None,
        TableKey::Keep => Some(Message::Toggle(track)),
        // the flags and the name are only shown on a kept row
        TableKey::Flag(flag) => kept.map(|_| Message::Flag(track, flag)),
        TableKey::Rename => kept.map(|_| Message::EditName(track)),
        TableKey::Language => {
            // every kept row has its box, `und` at the least
            if kept.is_some() {
                state.language_open = Some(track);
            }

            None
        }
        TableKey::Extract => {
            let extractable = |s| extractable(&edits.spec, &context.sources, s);
            selection
                .is_some_and(extractable)
                .then_some(Message::Extract(track))
        }
        TableKey::Processing => {
            let offered = (context.sources.get(track.source))
                .is_some_and(|probe| !offers(track, probe).is_empty());
            let open = state.processing() == Some(Scope::Track(track));
            offered.then(|| Message::Processing((!open).then_some(Scope::Track(track))))
        }
        // a borrowed track and a derived track leave by their ×
        TableKey::Remove => {
            (track.source != 0 || track.is_derived()).then_some(Message::Remove(track))
        }
        TableKey::MoveUp | TableKey::MoveDown => {
            let kind = selection?.kind;
            let class: Vec<TrackRef> = (edits.order.iter().copied())
                .filter(|&r| kind_of(edits, r) == Some(kind))
                .collect();
            let at = class.iter().position(|&r| r == track)?;
            let to = match key {
                TableKey::MoveUp => at.checked_sub(1)?,
                _ => Some(at + 1).filter(|&to| to < class.len())?,
            };

            Some(Message::Move(track, to))
        }
        TableKey::Up
        | TableKey::Down
        | TableKey::First
        | TableKey::Last
        | TableKey::PageUp
        | TableKey::PageDown
        | TableKey::Add
        | TableKey::Details
        | TableKey::NewChapter
        | TableKey::NumberNames
        | TableKey::ClearNames => None,
    }
}

/// What `key` does on the group row of `kind`
fn group_message(
    state: &State,
    edits: &Edits,
    context: &PlanContext,
    kind: TrackKind,
    key: TableKey,
) -> Option<Message> {
    let counts = class_counts(edits, &context.sources, kind);
    match key {
        TableKey::Keep if counts.kept < counts.selectable => Some(Message::KeepAll(kind)),
        TableKey::Keep => (counts.excludable > 0).then_some(Message::ExcludeAll(kind)),
        TableKey::Extract if counts.clear > 0 => Some(Message::ExtractAll(kind)),
        TableKey::Extract => (counts.extractable > 0).then_some(Message::ExtractNone(kind)),
        TableKey::Processing => {
            let open = state.processing() == Some(Scope::Class(kind));
            (class_wide(&edits.spec, &context.sources, kind))
                .then(|| Message::Processing((!open).then_some(Scope::Class(kind))))
        }
        _ => None,
    }
}

/// What `key` does on the group row of the attachments. `info` is the
/// file's own source
fn attachments_message(edits: &Edits, info: &MediaInfo, key: TableKey) -> Option<Message> {
    let counts = attachment_counts(info, &edits.spec);
    match key {
        TableKey::Keep if counts.kept < counts.input => Some(Message::KeepAllAttachments),
        TableKey::Keep => (counts.kept > 0).then_some(Message::ExcludeAllAttachments),
        TableKey::Extract if !counts.extractable => None,
        TableKey::Extract if counts.clear => Some(Message::ExtractAllAttachments),
        TableKey::Extract => counts.set.then_some(Message::ExtractNoneAttachments),
        _ => None,
    }
}

/// What `key` does on the group row of the chapters: what the row's
/// buttons do, each where the row shows its button. `info` is the file's
/// own source
fn chapters_message(
    edits: &Edits,
    context: &PlanContext,
    info: &MediaInfo,
    key: TableKey,
) -> Option<Message> {
    let spec = &edits.spec;
    let in_output = chapters_in_output(info, spec, &context.chapter_files);
    let extracted = (spec.extracts.iter()).any(|e| e.subject() == ExtractRef::Chapters);
    let list = spec.chapters.rows_to_edit(&info.chapters);
    let has_rows = list.as_ref().is_some_and(|rows| !rows.is_empty());
    match key {
        TableKey::NewChapter => list.map(|_| Message::AddChapter),
        TableKey::NumberNames => has_rows.then_some(Message::NumberChapterNames),
        TableKey::ClearNames => has_rows.then_some(Message::ClearChapterNames),
        TableKey::Remove => (in_output > 0).then_some(Message::RemoveAllChapters),
        TableKey::Extract => (in_output > 0 || extracted).then_some(Message::ExtractChapters),
        _ => None,
    }
}

/// What A adds from the cursor's row: tracks of its class from another
/// file, files to attach, or a chapter file's chapters. The app opens the
/// dialog
pub fn add_for_cursor(state: &State, edits: &Edits) -> Option<Message> {
    match state.cursor.as_ref()? {
        CursorRow::Group(kind) => Some(Message::Add(*kind)),
        CursorRow::Track(track) => kind_of(edits, *track).map(Message::Add),
        CursorRow::Chapters | CursorRow::Chapter(_) => Some(Message::ImportChapters),
        CursorRow::Attachments | CursorRow::Attachment(_) | CursorRow::Attached(_) => {
            Some(Message::AddAttachment)
        }
    }
}

/// The track whose details I shows: the cursor's track. A derived track
/// has no probe of its own, and a group row no track
pub fn details_for_cursor(state: &State) -> Option<TrackRef> {
    match state.cursor.as_ref()? {
        CursorRow::Track(track) if !track.is_derived() => Some(*track),
        _ => None,
    }
}

/// Whether an extraction carries the track
fn extracted(edits: &Edits, track: TrackRef) -> bool {
    (edits.spec.extracts.iter()).any(|e| e.subject() == ExtractRef::Track(track))
}

/// The class of the kept or parked `track`
fn kind_of(edits: &Edits, track: TrackRef) -> Option<TrackKind> {
    (edits.spec.tracks.iter().chain(&edits.parked))
        .find(|t| t.track_ref() == track)
        .map(|t| t.kind)
}

/// Puts a cursor on no row on the row at its last place, and scrolls its
/// row into view. A cursor that was never placed goes to the first row.
/// `info` is the file's own source
pub(super) fn place_cursor(state: &mut State, edits: &Edits, info: &MediaInfo) -> Task<Message> {
    let rows = row_order(edits, info);
    match (state.cursor.as_ref()).and_then(|c| rows.iter().position(|r| r == c)) {
        Some(at) => state.cursor_place = at,
        None => {
            let at = state.cursor_place.min(rows.len().saturating_sub(1));
            set_cursor(state, &rows, at);
        }
    }

    reveal_cursor(state)
}

fn reveal_cursor(state: &State) -> Task<Message> {
    match &state.cursor {
        Some(row) => reveal(row.id()),
        None => Task::none(),
    }
}

/// The rows the cursor can be on, in the order the table shows them. Each
/// class's group row comes first, then its tracks in the user's order.
/// The chapters' group row follows, with the rows of the list a person
/// edits. The attachments' group row, the input's attachments and the
/// attached files close it. `info` is the file's own source
fn row_order(edits: &Edits, info: &MediaInfo) -> Vec<CursorRow> {
    let mut rows = Vec::new();
    for kind in [TrackKind::Video, TrackKind::Audio, TrackKind::Subtitle] {
        rows.push(CursorRow::Group(kind));
        rows.extend(
            (edits.order.iter().copied())
                .filter(|&r| kind_of(edits, r) == Some(kind))
                .map(CursorRow::Track),
        );
    }

    rows.push(CursorRow::Chapters);
    let chapters = edits.spec.chapters.rows_to_edit(&info.chapters);
    rows.extend((chapters.iter().flatten()).map(|row| CursorRow::Chapter(row.index)));

    rows.push(CursorRow::Attachments);
    rows.extend(info.attachments.iter().map(|a| CursorRow::Attachment(a.id)));
    rows.extend(
        (edits.spec.attached_files()).map(|(path, _)| CursorRow::Attached(path.to_owned())),
    );

    rows
}

#[cfg(test)]
mod tests {
    use iced::keyboard::key::Named;

    use super::*;

    #[test]
    fn the_flag_keys_read_like_the_flag_slots() {
        let none = Modifiers::empty();
        let key = |c: &str| table_key(&Key::Character(c.into()), none);
        assert_eq!(key("d"), Some(TableKey::Flag(TrackFlag::Default)));
        assert_eq!(key("F"), Some(TableKey::Flag(TrackFlag::Forced)));
        assert_eq!(key("s"), Some(TableKey::Flag(TrackFlag::HearingImpaired)));
        assert_eq!(key("c"), Some(TableKey::Flag(TrackFlag::Commentary)));
        assert_eq!(key("q"), None);
        assert_eq!(
            table_key(&Key::Named(Named::Space), Modifiers::CTRL),
            None,
            "a shortcut is the system's"
        );
        assert_eq!(
            table_key(&Key::Named(Named::ArrowUp), Modifiers::ALT),
            Some(TableKey::MoveUp)
        );
        assert_eq!(table_key(&Key::Character("d".into()), Modifiers::ALT), None);
    }

    #[test]
    fn the_chapters_have_letters_that_no_flag_has() {
        let key = |c: &str| table_key(&Key::Character(c.into()), Modifiers::empty());
        assert_eq!(key("n"), Some(TableKey::NewChapter));
        assert_eq!(key("M"), Some(TableKey::NumberNames));
        assert_eq!(key("x"), Some(TableKey::ClearNames));
    }
}
