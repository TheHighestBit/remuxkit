mod attachments;
mod chapters;
mod edits;
mod fields;
mod file_edits;
mod header;
mod in_place;
mod keys;
mod opened;
mod order;
mod output;
mod outputs;
mod pane;
mod presses;
mod questions;
mod reset;
mod review;
mod rows;
mod sections;
mod shown;
mod summary;
mod sync;
mod table;
#[cfg(test)]
pub mod testing;
mod undo;
mod video;

use iced::widget::{Id, container, row, text};
use iced::{Center, Fill};
use remuxkit_core::bulk::RowKey;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::TrackRef;

use crate::files::{FileEntry, FileId, Files, Probe};
use crate::focus::Focus;
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::{self, EncodeStart};
use fields::Fields;
use in_place::InPlace;
use keys::Cursor;
use order::{Held, Waiting};
use pane::Pane;
use undo::{Before, Undo};

pub use attachments::AttachmentKey;
pub use edits::{Question, RowEdit, answer, class_reach, follow, make, settle};
#[cfg(test)]
pub use fields::name_field;
pub use file_edits::{FileEdit, edit_files, reset_container};
#[cfg(test)]
pub use in_place::Stands;
pub use keys::{BulkKey, CURSOR, bulk_key};
#[cfg(test)]
pub use opened::file_stop;
pub use order::{OrderAnswer, answer_stop};
pub use pane::{Scope, line_of_videos, view as pane};
pub use questions::in_file as questions_of;
pub use reset::{ignore, put_back};
#[cfg(test)]
pub use review::{Group, place_all};
pub use review::{changing, clashes_in_queue, over_an_open_file, view as review};
pub use table::reached;
pub use undo::TypedIn;

/// What the panes of the selected files send
#[derive(Debug, Clone)]
pub enum Message {
    /// Open the file alone. The selection stays behind it
    Open(FileId),
    /// Show the files under the row of this track, or hide them
    Unfold((FileId, TrackRef), bool),
    /// Show the files that hold this attachment under its row, or hide them
    UnfoldAttachment(AttachmentKey, bool),
    /// The pointer came over a row or its block of the map, or left it
    Hover(RowKey, bool),
    PointerLeftMap,
    /// The pencil of a row: its name becomes a field
    EditName(RowKey),
    /// Show the rarer flags of a row, or hide them
    Flags(RowKey),
    /// The name of a row was typed as this
    NameTyped(RowKey, String),
    /// Enter in the field of the name of a row
    NameDone(RowKey),
    /// Typed in a language box, to search it
    LanguageTyped(String),
    LanguageClosed,
    /// Make this edit on the tracks of a row
    Edit(RowKey, RowEdit),
    /// Make this edit in every file
    EditFiles(FileEdit),
    /// Ask for the folder that every output goes to
    ChooseFolder,
    /// Ask for files to attach to every file
    ChooseAttachments,
    /// What was picked in a dialog for these files, which were selected when
    /// it opened. `None` when it was closed without a pick
    Picked(Vec<FileId>, Option<FileEdit>),
    /// Open the pane of these tracks
    Processing(Scope),
    /// From a control of the open pane
    Pane(workbench::Message),
    /// From a control that does nothing in a row of many files
    NotTaken,
    /// Take the last edit back
    Undo,
    /// Put every file back as it came
    ResetAll,
    /// Put these tracks back as their files have them
    PutBack(Vec<(FileId, TrackRef)>),
    /// Have later edits of its row pass this file by, or reach it again
    Ignore(Vec<(FileId, TrackRef)>, bool),
    /// The answer to whether the tracks of a row go by their order
    Order(OrderAnswer),
    /// Make this edit on every track of a kind
    EditAll(TrackKind, RowEdit),
    /// The answer to the question that this edit of the row of this name
    /// left in these files: whether it is made there too
    Answer(Vec<FileId>, (String, RowEdit), bool),
    /// Queue the job of every file that will change
    Apply,
    /// Have these files remuxed, or not, although nothing in them changes
    RemuxUnchanged(Vec<FileId>, bool),
    /// Take the queued jobs of these files out of the queue
    Dequeue(Vec<FileId>),
    /// Stop the running jobs of these files
    Cancel(Vec<FileId>),
    /// Run the failed jobs of these files again as they were
    Retry(Vec<FileId>),
    /// Take the reports of these files away, so that edits reach them again
    EditAgain(Vec<FileId>),
    /// Show what the job of this file wrote in the file manager
    OpenFolder(FileId),
}

impl Message {
    /// Whether it edits the files, so that it can be taken back
    pub fn is_edit(&self) -> bool {
        match self {
            Message::Edit(..)
            | Message::EditFiles(_)
            | Message::Picked(..)
            | Message::Pane(_)
            | Message::ResetAll
            | Message::PutBack(_)
            | Message::Ignore(..)
            | Message::Order(_)
            | Message::EditAll(..)
            | Message::Answer(..)
            | Message::RemuxUnchanged(..)
            | Message::NameDone(_) => true,
            Message::Open(_)
            | Message::Hover(..)
            | Message::PointerLeftMap
            | Message::EditName(_)
            | Message::Flags(_)
            | Message::NotTaken
            | Message::Unfold(..)
            | Message::UnfoldAttachment(..)
            | Message::ChooseFolder
            | Message::ChooseAttachments
            | Message::Processing(_)
            | Message::NameTyped(..)
            | Message::LanguageTyped(_)
            | Message::LanguageClosed
            | Message::Undo
            | Message::Apply
            | Message::Dequeue(_)
            | Message::Cancel(_)
            | Message::Retry(_)
            | Message::EditAgain(_)
            | Message::OpenFolder(_) => false,
        }
    }
}

/// The files that are edited together. A file that is opened alone leaves
/// them as they are
#[derive(Debug, Default)]
pub struct State {
    /// None or at least two. In no order, since the rail has one
    selected: Vec<FileId>,
    /// Where a range starts: the file pressed last, or opened last
    anchor: Option<FileId>,
    /// The edit that waits until the user says that the order holds
    waiting: Option<Waiting>,
    /// A track of each row that is open. The key of a copy's row changes
    /// with its encode, so a row is held by its track
    open: Vec<(FileId, TrackRef)>,
    /// The attachments whose rows are open
    open_attachments: Vec<AttachmentKey>,
    cursor: Cursor,
    /// The row that the pointer is over, or whose block it is over
    hovered: Option<RowKey>,
    fields: Fields,
    pane: Option<Pane>,
    /// What the pane edited that the page of every parameter took the place
    /// of
    behind: Option<Scope>,
    pub undo: Undo,
    /// The files among which the order of these tracks was said to hold. It
    /// says nothing of files that two answers were given for: each half of a
    /// season can have an order of its own
    ordered: Vec<(RowKey, Vec<FileId>)>,
    /// Whether the files are edited in place, as last settled
    in_place: InPlace,
}

impl State {
    pub fn holds(&self, file: FileId) -> bool {
        self.selected.contains(&file)
    }

    /// The selected files in the order of the rail
    pub fn files(&self, files: &Files) -> Vec<FileId> {
        let ids = files.iter().map(|file| file.id);

        ids.filter(|id| self.holds(*id)).collect()
    }

    /// The pointer came over `row` or its block of the map, or left it
    pub fn hover(&mut self, row: RowKey, over: bool) {
        // the pointer may be over another row before it says that it left
        // this one
        if over {
            self.hovered = Some(row);
        } else if self.hovered == Some(row) {
            self.hovered = None;
        }
    }

    pub fn leave_map(&mut self) {
        self.hovered = None;
    }

    /// Has the next range start at `file`
    pub fn start_ranges_at(&mut self, file: FileId) {
        self.anchor = Some(file);
    }

    /// The files from the one a range starts at to `file`, both included
    pub fn range_to(&self, file: FileId, files: &Files) -> Vec<FileId> {
        let ids: Vec<FileId> = files.iter().map(|file| file.id).collect();
        let at = |id: FileId| ids.iter().position(|of| *of == id);
        let Some(to) = at(file) else {
            return Vec::new();
        };
        let from = self.anchor.and_then(at).unwrap_or(to);

        ids[from.min(to)..=from.max(to)].to_vec()
    }

    /// Selects `files` in place of the files selected before. One file is
    /// no selection, and comes back to be opened alone
    pub fn select(&mut self, files: Vec<FileId>) -> Option<FileId> {
        self.waiting = None;
        self.pane = None;
        if let [] | [_] = files[..] {
            self.selected.clear();
            return files.first().copied();
        }

        self.selected = files;

        None
    }

    /// Opens the row of `track`, or closes the one that `track` holds open
    pub fn unfold(&mut self, track: (FileId, TrackRef), open: bool) {
        self.open.retain(|of| *of != track);
        if open {
            self.open.push(track);
        }
    }

    /// Opens the row of the attachment of `key`, or closes it
    pub fn unfold_attachment(&mut self, key: AttachmentKey, open: bool) {
        self.open_attachments.retain(|of| *of != key);
        if open {
            self.open_attachments.push(key);
        }
    }

    /// The language boxes offer the tags of `files` beside the others
    pub fn offer_tags(&mut self, files: &[&FileEntry]) {
        let sessions = table::sessions(files);
        let mut tags: Vec<String> = sessions
            .flat_map(|(_, session)| workbench::file_tags(&session.context().sources))
            .collect();
        tags.sort_unstable();
        tags.dedup();

        self.fields.offer_tags(tags);
    }

    /// Searches the languages for `typed`
    pub fn search_languages(&mut self, typed: &str) {
        self.fields.rank_languages(typed);
    }

    pub fn end_language_search(&mut self) {
        self.fields.reset_languages();
    }

    /// Makes the name of `row` a field, and gives the id of that
    pub fn edit_name(&mut self, row: RowKey) -> Id {
        let field = fields::name_field(&row);
        self.fields.begin_name(row);

        field
    }

    /// Shows the rarer flags of `row`, or hides them
    pub fn toggle_flags(&mut self, row: RowKey) {
        self.fields.toggle_flags(row);
    }

    /// Notes `name` as the one being typed for `row`. An edit that waited is
    /// given up, as by any other edit
    pub fn type_name(&mut self, row: RowKey, name: String) {
        self.waiting = None;
        self.fields.type_name(row, name);
    }

    /// How the selected files stand with being edited in place
    #[cfg(test)]
    pub fn in_place(&self) -> &Stands {
        self.in_place.stands()
    }

    /// Whether an edit waits until the user says that the order holds
    pub fn waits(&self) -> bool {
        self.waiting.is_some()
    }

    /// Whether that edit is a name, which was typed before the field was
    /// left
    pub fn name_waits(&self) -> bool {
        (self.waiting.as_ref())
            .is_some_and(|waiting| matches!(waiting.edit, Held::Row(RowEdit::Name(_))))
    }

    /// Whether a name is being typed in `field`
    pub fn types_in(&self, field: &Id) -> bool {
        self.fields.types_in(field)
    }

    /// Ends the typing of a name without an edit. The answer is whether one
    /// was being typed
    pub fn drop_name(&mut self) -> bool {
        self.fields.drop_typed()
    }

    /// Ends the typing of a name, and gives it to the tracks of its row.
    /// `entered` says that Enter ended it. Names that differ are cleared only
    /// by Enter, since an emptied field may just have been left
    pub fn end_name(&mut self, files: &mut Files, entered: bool) {
        let Some((row, name)) = self.fields.take_typed() else {
            return;
        };
        let differ = || edits::names_differ(files, &self.files(files), &row);
        if name.is_empty() && !entered && differ() {
            return;
        }

        self.edit_row(files, row, RowEdit::Name(name));
    }

    /// Makes `edit` on the row `row` of the selected files. An edit that
    /// goes by the order of the tracks waits first, unless the order was
    /// said to hold in each of its files
    pub fn edit_row(&mut self, files: &mut Files, row: RowKey, edit: RowEdit) {
        self.waiting = None;
        let selected = self.files(files);
        let Some(reach) = edits::row_reach(files, &selected, &row) else {
            return;
        };
        if !self.order_holds(&row, &reach) {
            self.waiting = Some(Waiting {
                row,
                edit: Held::Row(edit),
            });
            return;
        }

        edits::make(files, &selected, &reach, &edit);
        match &edit {
            RowEdit::Audio(set) => edits::follow_copies(files, &selected, &row, Some(set)),
            RowEdit::Remove => edits::follow_copies(files, &selected, &row, None),
            _ => {}
        }
    }

    /// Whether the tracks of `reach`, those of `row`, need no order to be
    /// matched, or theirs was said to hold in all of its files together
    fn order_holds(&self, row: &RowKey, reach: &edits::Reach) -> bool {
        let twins = row.of_order();
        let among_all = |(of, files): &(RowKey, Vec<FileId>)| {
            *of == twins && reach.tracks.iter().all(|(file, _)| files.contains(file))
        };

        !reach.by_order || self.ordered.iter().any(among_all)
    }

    /// How `selected` are ahead of an edit. `sources` is for an edit that can
    /// take the files' sources away
    pub fn before(&self, files: &Files, selected: &[FileId], sources: bool) -> Before {
        Before::of(files, selected, sources, self.ordered.len())
    }

    /// Gives up the edit that waits for whether the order holds, as another
    /// edit takes its place
    pub fn give_up_waiting(&mut self) {
        self.waiting = None;
    }

    /// Whether the page of every parameter waits for whether the order holds,
    /// since each edit in it is one of the row
    pub fn page_waits(&self) -> bool {
        let waiting = self.waiting.as_ref().map(|waiting| &waiting.edit);

        matches!(
            waiting,
            Some(Held::Pane(workbench::Message::OpenParameterEditor(_)))
        )
    }

    /// Whether Undo has something to give up or to take back
    pub fn can_undo(&self, files: &Files) -> bool {
        self.waits() || self.undo.is_ready(files, &self.files(files))
    }

    /// Gives up the name that is being typed, or the edit that waits for
    /// whether the order holds. The answer is whether there was one
    pub fn give_up_unmade(&mut self) -> bool {
        let typed = self.drop_name();

        self.waiting.take().is_some() || typed
    }

    /// Takes the last edit back, and what was said of the order since
    pub fn take_back(&mut self, files: &mut Files) {
        let selected = self.files(files);
        if let Some(answers) = self.undo.take_back(files, &selected) {
            self.ordered.truncate(answers);
            self.close_unset_sections();
        }
    }

    /// Forgets what was said of the order of tracks
    pub fn forget_orders(&mut self) {
        self.ordered.clear();
    }

    /// Drops an edit that waits for whether the order holds, once no file is
    /// left that this is asked about: the files left the rail, or a job holds
    /// them. Nothing would show the question any more
    pub fn settle_waiting(&mut self, files: &Files) {
        let selected = self.files(files);
        self.waiting
            .take_if(|waiting| order::ordered(files, &selected, &waiting.row).is_none());
    }

    /// Does what the user says of the edit that waits for the order. An
    /// encode that this switches on starts as `start` says
    pub fn answer_order(&mut self, files: &mut Files, start: &EncodeStart, answer: OrderAnswer) {
        let Some(Waiting { row, edit }) = self.waiting.take() else {
            return;
        };
        let selected = self.files(files);
        let ordered = order::ordered(files, &selected, &row);
        let Some(ordered) = ordered.filter(|_| answer != OrderAnswer::Cancel) else {
            return;
        };

        let mut holds = Vec::new();
        for (file, tracks) in ordered.files {
            // the order does not hold in a file that is skipped, so it is
            // asked about again once it is ignored no more
            if answer == OrderAnswer::All || !ordered.skip.contains(&file) {
                holds.push(file);
            } else if let Some(session) = files.get_mut(file).and_then(FileEntry::editable) {
                // a copy goes by the order of its source
                session.edit(|_, edits| {
                    let copies = edits.order.iter();
                    let copies = copies.filter(|of| of.is_derived() && tracks.contains(&of.base()));
                    edits.ignored.extend(tracks.iter().chain(copies));
                });
            }
        }
        self.ordered.push((row.of_order(), holds));
        match edit {
            Held::Row(edit) => self.edit_row(files, row, edit),
            Held::Pane(message) => self.edit_in_pane(files, start, message),
        }
    }

    /// Takes `file` out of the selected ones. A file that is left alone is
    /// no selection, and comes back to be opened
    pub fn remove(&mut self, file: FileId) -> Option<FileId> {
        self.selected.retain(|of| *of != file);
        if let [alone] = self.selected[..] {
            self.selected.clear();
            return Some(alone);
        }

        None
    }
}

/// How many of `files` were read. A file that a job edited in place is
/// read again. It counts as read, since its report stands for it
fn read_count(files: &[&FileEntry]) -> usize {
    let unread = |file: &&&FileEntry| {
        file.job.is_none() && matches!(file.probe, Probe::Waiting | Probe::Pending)
    };

    files.len() - files.iter().filter(unread).count()
}

/// The workbench while `files` are selected. It waits until each of them
/// was read, since an edit made before that would miss the others
pub fn view<'a>(
    state: &'a State,
    files: &[&'a FileEntry],
    can_undo: bool,
    focus: &'a Focus,
) -> Element<'a, Message> {
    let read = read_count(files);
    if read < files.len() {
        let line = format!("Reading {read} of {}", files.len());
        let reading = row![
            widgets::spinner(18.0, true),
            text(line).style(theme::text::soft)
        ]
        .spacing(10)
        .align_y(Center);

        return container(reading).center(Fill).into();
    }

    table::view(state, files, can_undo, focus)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{audio, info};

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::failed_job;
    use crate::workbench::shown_track;

    #[test]
    fn a_file_read_again_after_its_job_holds_nothing_up() {
        let mut files = Files::default();
        let (read, _) = files.open("m/read.mkv".into());
        let (reading, _) = files.open("m/reading.mkv".into());
        let (edited, _) = files.open("m/edited.mkv".into());
        let probe = Probe::ready(info(vec![audio(1)]), Path::new("m/read.mkv"));
        files.get_mut(read).unwrap().probe = probe;
        files.get_mut(edited).unwrap().job = Some(failed_job());
        let count = |files: &Files| read_count(&files.iter().collect::<Vec<_>>());
        assert_eq!(count(&files), 2);

        let error = remuxkit_core::error::Error::Job(remuxkit_core::job::JobError::Cancelled);
        files.get_mut(reading).unwrap().probe = Probe::Failed(error.into());
        assert_eq!(count(&files), 3, "a file that did not read is done with");
    }

    /// Two selected files whose only audio tracks have these names, and the
    /// row of the two
    fn named(names: [&str; 2]) -> (Files, State, RowKey) {
        let file = |name: &str| {
            let mut track = audio(1);
            if let Track::Audio(audio) = &mut track {
                audio.common.title = Some(name.to_owned());
            }
            vec![track]
        };
        let files = rail(&names.map(file));
        let mut state = State::default();
        state.select(files.iter().map(|file| file.id).collect());
        let read: Vec<&FileEntry> = files.iter().collect();
        let read: Vec<_> = table::sessions(&read).collect();
        let row = rows::table_rows(&read, None).0.remove(0).key;

        (files, state, row)
    }

    fn names(files: &Files) -> Vec<Option<String>> {
        let name = |file: &FileEntry| match &file.probe {
            Probe::Ready(session) => shown_track(TrackRef::input(1), session)?.title,
            _ => None,
        };

        files.iter().map(name).collect()
    }

    #[test]
    fn a_name_is_given_to_every_file_once_its_typing_ends() {
        let (mut files, mut state, row) = named(["One", "Two"]);
        state.type_name(row.clone(), "Main".to_owned());
        assert!(state.types_in(&fields::name_field(&row)));
        assert_eq!(names(&files), [Some("One".into()), Some("Two".into())]);

        state.end_name(&mut files, false);
        assert_eq!(names(&files), [Some("Main".into()), Some("Main".into())]);
        assert!(!state.types_in(&fields::name_field(&row)));
    }

    #[test]
    fn a_field_left_empty_takes_no_names_that_differ() {
        let (mut files, mut state, row) = named(["One", "Two"]);
        state.type_name(row.clone(), String::new());
        state.end_name(&mut files, false);
        assert_eq!(names(&files), [Some("One".into()), Some("Two".into())]);

        state.type_name(row, String::new());
        state.end_name(&mut files, true);
        assert_eq!(names(&files), [None, None], "Enter says that it is meant");
    }
}
