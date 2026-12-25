mod attachments;
mod chapters;
mod edits;
mod fields;
mod file_edits;
mod goal;
mod in_place;
mod keys;
mod languages;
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
mod testing;
mod title;
mod undo;
mod video;

use iced::widget::{Id, container, row, text};
use iced::{Center, Fill};
use remuxkit_core::bulk::{DvGoal, RowKey};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::TrackRef;

use crate::files::{FileEntry, FileId, Files, Probe};
use crate::focus::Focus;
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::{self, DecodeOnFacts, SyncDrafts};
use fields::Fields;
use in_place::InPlace;
use keys::Cursor;
use languages::Filter;
use order::Waiting;
use pane::Pane;
use undo::Undo;

pub use edits::{Question, RowEdit, answer, class_reach, follow, make, settle};
pub use fields::Typed;
#[cfg(test)]
pub use fields::{TITLE, name_field};
pub use file_edits::{FileEdit, edit_files, reset_container};
#[cfg(test)]
pub use in_place::Stands;
pub use keys::{BulkKey, CURSOR, bulk_key};
#[cfg(test)]
pub use opened::file_stop;
pub use order::{OrderAnswer, answer_stop};
pub use pane::{line_of_videos, view as pane};
pub use questions::in_file as questions_of;
pub use reset::{leave_out, put_back};
#[cfg(test)]
pub use review::{Group, place_all};
pub use review::{changing, clashes_in_queue, view as review};
pub use table::reached;
pub use undo::{Before, TypedIn};
pub use video::share_line;

/// What the panes of the selected files send
#[derive(Debug, Clone)]
pub enum Message {
    /// Open the file alone. The selection stays behind it
    Open(FileId),
    /// What becomes of the Dolby Vision in every file. `None` leaves it as
    /// the files came
    Goal(Option<DvGoal>),
    /// The same goal, made in other ways too. Files that do not go toward it
    /// any more stay as they are
    GoalWays(DvGoal),
    /// Show the files under the row of this track, or hide them
    Unfold((FileId, TrackRef), bool),
    /// The pencil of a row: its name becomes a field
    EditName(RowKey),
    /// Show the rarer flags of a row, or hide them
    Flags(RowKey),
    /// The name of a row was typed as this
    NameTyped(RowKey, String),
    /// The title of every file was typed as this
    TitleTyped(String),
    /// Enter in the field of a name, or of the title
    NameDone(Typed),
    /// Typed in a language box, to search it
    LanguageTyped(String),
    LanguageClosed,
    /// Make this edit on the tracks of a row
    Edit(RowKey, RowEdit),
    /// Make this edit in every file
    EditFiles(FileEdit),
    /// Ask for the folder that every output goes to
    ChooseFolder,
    /// Ask for a file to attach to every file
    ChooseAttachment,
    /// What was picked in a dialog for these files, which were selected when
    /// it opened. `None` when it was closed without a pick
    Picked(Vec<FileId>, Option<FileEdit>),
    /// Open the pane of the row that has these tracks
    Processing(Vec<(FileId, TrackRef)>),
    /// Open the pane of every kept video track
    VideoProcessing,
    /// From a control of the open pane
    Pane(workbench::Message),
    /// Choose which languages of this kind of track go, or stop choosing
    Languages(Option<TrackKind>),
    /// Clear the language of this tag, or take it back
    ToggleLanguage(String),
    /// Exclude the tracks in the languages that were cleared
    ExcludeLanguages,
    /// From a control that does nothing in a row of many files
    NotTaken,
    /// Take the last edit back
    Undo,
    /// Put every file back as it came
    ResetAll,
    /// Put these tracks back as their files have them
    PutBack(Vec<(FileId, TrackRef)>),
    /// Have later edits of its row pass this file by, or reach it again
    LeaveOut(Vec<(FileId, TrackRef)>, bool),
    /// The answer to whether the tracks of a row go by their order
    Order(OrderAnswer),
    /// Make this edit on every track of a kind
    EditAll(TrackKind, RowEdit),
    /// The answer to the question that this edit of the row of this name
    /// left in these files: whether it is made there too
    Answer(Vec<FileId>, (String, RowEdit), bool),
    /// From the `Decode on` picker, which every job shares
    DecodeOn(workbench::Message),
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
}

impl Message {
    /// Whether it edits the files, so that it can be taken back
    pub fn is_edit(&self) -> bool {
        match self {
            Message::Goal(_)
            | Message::GoalWays(_)
            | Message::Edit(..)
            | Message::EditFiles(_)
            | Message::Picked(..)
            | Message::Pane(_)
            | Message::ResetAll
            | Message::ExcludeLanguages
            | Message::PutBack(_)
            | Message::LeaveOut(..)
            | Message::Order(_)
            | Message::EditAll(..)
            | Message::Answer(..)
            | Message::RemuxUnchanged(..)
            | Message::NameDone(_) => true,
            Message::Open(_)
            | Message::EditName(_)
            | Message::Flags(_)
            | Message::NotTaken
            | Message::Unfold(..)
            | Message::ChooseFolder
            | Message::ChooseAttachment
            | Message::Processing(_)
            | Message::VideoProcessing
            | Message::Languages(_)
            | Message::ToggleLanguage(_)
            | Message::NameTyped(..)
            | Message::TitleTyped(_)
            | Message::LanguageTyped(_)
            | Message::LanguageClosed
            | Message::Undo
            | Message::DecodeOn(_)
            | Message::Apply
            | Message::Dequeue(_)
            | Message::Cancel(_)
            | Message::Retry(_)
            | Message::EditAgain(_) => false,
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
    cursor: Cursor,
    fields: Fields,
    pane: Option<Pane>,
    /// The languages being chosen from
    filter: Option<Filter>,
    pub undo: Undo,
    /// The files where the order of these tracks was said to hold
    ordered: Vec<(RowKey, FileId)>,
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
        self.filter = None;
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

    /// Opens the pane of the row that has `tracks`
    pub fn open_pane(&mut self, tracks: Vec<(FileId, TrackRef)>) {
        self.undo.end_typing();
        self.pane = Some(Pane::Row(tracks, SyncDrafts::default()));
    }

    /// Opens the pane of every kept video track
    pub fn open_video_pane(&mut self) {
        self.undo.end_typing();
        self.pane = Some(Pane::Video(None));
    }

    /// Closes the open pane
    pub fn close_pane(&mut self) {
        self.pane = None;
    }

    /// The first video track that shares its line of parameters with those
    /// of the other files. `None` unless they all have one line
    pub fn sharer_of_line(&self, files: &Files) -> Option<(FileId, TrackRef)> {
        let selected = self.files(files);
        let shares = video::shares_a_line(files, &selected);

        (video::encodable(files, &selected).into_iter().next()).filter(|_| shares)
    }

    /// Has the line of parameters in the open pane follow the edits
    pub fn follow_line(&mut self, files: &Files) {
        let selected = self.files(files);
        if let Some(Pane::Video(line)) = &mut self.pane {
            *line = video::line_of(line.take(), files, &selected);
        }
    }

    /// Whether a pane stands over the review
    pub fn has_pane(&self) -> bool {
        self.pane.is_some()
    }

    /// The tracks of the row that the open pane edits, and none for the pane
    /// of every video track. `None` without an open pane
    pub fn in_pane(&self) -> Option<Vec<(FileId, TrackRef)>> {
        self.pane.as_ref().map(|pane| match pane {
            Pane::Row(tracks, _) => tracks.clone(),
            Pane::Video(_) => Vec::new(),
        })
    }

    /// Starts to choose which languages of `kind` go, or stops
    pub fn choose_languages(&mut self, kind: Option<TrackKind>) {
        self.filter = kind.map(|kind| Filter {
            kind,
            cleared: Vec::new(),
        });
    }

    pub fn toggle_language(&mut self, tag: &str) {
        if let Some(filter) = &mut self.filter {
            filter.toggle(tag);
        }
    }

    /// Excludes the tracks in the languages that were cleared
    pub fn exclude_languages(&mut self, files: &mut Files) {
        let Some(filter) = self.filter.take() else {
            return;
        };
        let selected = self.files(files);
        let reach = languages::reach(files, &selected, &filter);

        edits::make(files, &selected, &reach, &RowEdit::Keep(false));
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
        self.fields.type_text(Typed::Name(row), name);
    }

    /// Notes `title` as the one being typed for every file
    pub fn type_title(&mut self, title: String) {
        self.fields.type_text(Typed::Title, title);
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
        (self.waiting.as_ref()).is_some_and(|waiting| matches!(waiting.edit, RowEdit::Name(_)))
    }

    /// Whether a name or the title is being typed in `field`
    pub fn types_in(&self, field: &Id) -> bool {
        self.fields.types_in(field)
    }

    /// Ends the typing of a name or of the title without an edit. The answer
    /// is whether the field went with it, as that of a name does
    pub fn drop_name(&mut self) -> bool {
        self.fields.drop_typed()
    }

    /// Ends the typing of a name or of the title, and gives it to the tracks
    /// of its row or to the files. `entered` says that Enter ended it. Names
    /// or titles that differ are cleared only by Enter, since an emptied
    /// field may just have been left
    pub fn end_name(&mut self, files: &mut Files, entered: bool) {
        let Some((of, text)) = self.fields.take_typed() else {
            return;
        };
        let selected = self.files(files);
        let differ = || match &of {
            Typed::Name(row) => edits::names_differ(files, &selected, row),
            Typed::Title => title::titles_differ(files, &selected),
        };
        if text.is_empty() && !entered && differ() {
            return;
        }

        match of {
            Typed::Name(row) => self.edit_row(files, row, RowEdit::Name(text)),
            Typed::Title => edit_files(files, &selected, &FileEdit::Title(text)),
        }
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
        let twins = row.without_place();
        let holds = |file: FileId| {
            self.ordered
                .iter()
                .any(|(of, at)| *of == twins && *at == file)
        };

        if reach.by_order && !reach.tracks.iter().all(|(file, _)| holds(*file)) {
            self.waiting = Some(Waiting { row, edit });
            return;
        }

        edits::make(files, &selected, &reach, &edit);
        match &edit {
            RowEdit::Audio(set) => edits::follow_copies(files, &selected, &row, Some(set)),
            RowEdit::Remove => edits::follow_copies(files, &selected, &row, None),
            _ => {}
        }
    }

    /// Drops an edit that waits for whether the order holds, once no file is
    /// left that this is asked about: the files left the rail, or a job holds
    /// them. Nothing would show the question any more
    pub fn settle_waiting(&mut self, files: &Files) {
        let selected = self.files(files);
        self.waiting
            .take_if(|waiting| order::ordered(files, &selected, &waiting.row).is_none());
    }

    /// Does what the user says of the edit that waits for the order
    pub fn answer_order(&mut self, files: &mut Files, answer: OrderAnswer) {
        let Some(Waiting { row, edit }) = self.waiting.take() else {
            return;
        };
        let selected = self.files(files);
        let ordered = order::ordered(files, &selected, &row);
        let Some(ordered) = ordered.filter(|_| answer != OrderAnswer::Cancel) else {
            return;
        };

        let twins = row.without_place();
        for (file, tracks) in ordered.files {
            // the order does not hold in a file that is skipped, so it is
            // asked about again once it is taken back in
            if answer == OrderAnswer::All || !ordered.skip.contains(&file) {
                self.ordered.push((twins.clone(), file));
            } else if let Some(session) = files.get_mut(file).and_then(FileEntry::editable) {
                session.edit(|_, edits| edits.left_out.extend(tracks));
            }
        }
        self.edit_row(files, row, edit);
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
    decode_on: DecodeOnFacts<'a>,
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

    table::view(state, files, can_undo, decode_on, focus)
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
    fn a_name_and_the_title_are_typed_one_at_a_time() {
        let (mut files, mut state, row) = named(["One", "Two"]);
        state.type_title("Show".to_owned());
        assert!(state.types_in(&fields::TITLE));
        assert!(!state.types_in(&fields::name_field(&row)));

        // Escape gives it up
        state.drop_name();
        assert!(!state.types_in(&fields::TITLE));
        state.end_name(&mut files, true);
        assert!(files.iter().all(|file| match &file.probe {
            Probe::Ready(session) => session.plan().changes.is_empty(),
            _ => false,
        }));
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
