use std::path::PathBuf;
use std::time::Duration;

use iced::widget::scrollable::AbsoluteOffset;
use iced::widget::{Id, column, combo_box, container, operation, responsive, space, text_editor};
use iced::{Event, Subscription, Task, event, mouse, padding, touch};
use remuxkit_core::bulk::DvGoal;
use remuxkit_core::encoder_parameters::SavedSet;
use remuxkit_core::languages::tag_for;
use remuxkit_core::probe::{MediaInfo, Track, TrackKind};
use remuxkit_core::spec::{ExtractRef, TrackFlag, TrackRef, TrackSelection};
use remuxkit_core::tools::DecodeOn;

use crate::covers::Covers;
use crate::files::{self, FileEntry, FileId, JobState, Probe};
use crate::focus::{Area, Focus, TABLE};
use crate::theme::{self, Element};
use crate::widgets::{self, Tone};
pub(crate) use crate::workbench::languages::Entry;

mod attachments;
mod chapters;
pub mod goal;
pub mod header;
mod keys;
mod labels;
pub mod languages;
pub mod output_map;
mod processing;
mod row_press;
mod rows;
pub mod set;
mod skeleton;
mod tracks;
mod update;

pub use chapters::chapters_in_output;
use header::header;
pub use header::name_as_title;
#[cfg(test)]
pub use header::shown_title;
pub use keys::{
    CursorRow, TableKey, add_for_cursor, details_for_cursor, move_cursor, only_moves_cursor,
    pressed_row, table_key,
};
use output_map::output_map;
#[cfg(test)]
pub use processing::Area as ActiveAreaPick;
use processing::Pane;
pub use processing::Scope;
pub(crate) use processing::encode_on_label;
pub use processing::{
    AudioEdit, BACK, CheckFacts, DecodeOnFacts, EncodeOnFacts, EncodeOnPick, HdrFilePurpose,
    Luminance, ManyTrack, PickFacts, Side, Subject, SyncDrafts, SyncField, Typed, VideoEdit,
    extracts_metadata, first_goal, first_hdr10plus, processing, processing_of_many,
    takes_dolby_vision_edit, takes_encode,
};
pub(crate) use processing::{
    LineField, ShownLine, line_field, line_field_of_many, line_view, saved_picker, standing_of_all,
};
pub use rows::TrackRow;
use skeleton::skeleton;
pub use tracks::shown_track;
use tracks::tracks;
pub use update::{
    AttachmentPath, add, add_copy, attach, borrow, copy_format, copy_like, detach, edit_audio,
    edit_line, edit_rpus, edit_video, exclude_attachments, extract_attachments, extract_chapters,
    extract_metadata_of, extract_track, extracts_track, has_edit_behind, import_chapters,
    keep_attachments, match_dolby_vision_to_webm, offers, probed_track, remove_track, reset,
    reset_all, set_sync, take_set, type_line, type_set, update,
};

/// The parts of the table of tracks. The table of many files is drawn with
/// them too
pub mod table {
    pub use super::attachments::{AttachmentOfMany, attached_row};
    pub use super::row_press::{FieldStops, RowPress, RowState};
    pub use super::rows::{
        CLOSE, EXTRACT, FLAGS, GAP, HANDLE, INFO, InMany, LANG, OP, OUT, OptionalColumns, ROW_PAD,
        STRIP_PADDING, Widest, extract_cell, extract_pill, format_cell, size_cell, track_row,
    };
    pub use super::tracks::{
        add_button, all_or_none, column_labels, extract_pair, gear_of_all, group_button, group_row,
        kept_count, section_heading,
    };
}

/// A field of a row that takes typing
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowField {
    TrackName(TrackRef),
    /// A chapter's name. The chapter is named by its row's index in the
    /// list a person edits
    ChapterName(usize),
    /// A chapter's time, by the same index
    ChapterTime(usize),
}

impl RowField {
    /// The field's id, so that a press in its row can focus it
    fn id(self) -> Id {
        match self {
            RowField::TrackName(track) => Id::from(format!("name.{track}")),
            RowField::ChapterName(index) => Id::from(format!("chapter.name.{index}")),
            RowField::ChapterTime(index) => Id::from(format!("chapter.time.{index}")),
        }
    }
}

/// Widget state kept between views
#[derive(Debug)]
pub struct State {
    file: Option<FileId>,
    /// The tags the open file uses; the picker offers them beside the list
    file_tags: Vec<String>,
    /// One search state serves every row's language picker: only one can be
    /// open at a time, and it is rebuilt fresh whenever one closes. A closed
    /// box shows its tag as its selection, never this state's text
    language_picker: combo_box::State<Entry>,
    /// The track whose flag strip is open, if any
    flags_open: Option<TrackRef>,
    /// The field of a row that is typed in, if any
    typing_in: Option<RowField>,
    /// The text typed in a chapter's time field. The chapter moves to it
    /// once the typing ends
    time_draft: String,
    /// The chapter file that was picked last and did not read, and why
    refused_chapter_file: Option<(PathBuf, String)>,
    /// The PROCESSING view the right pane shows, if any
    processing: Option<Pane>,
    /// The track whose row or block on the output map the pointer is
    /// over. Both light up
    hovered: Option<TrackRef>,
    /// The file takes edits: it is open and no job holds it
    editing: bool,
    /// The row the table's keys act on. A press on a row moves it there
    cursor: Option<CursorRow>,
    /// The cursor shows once a key has been pressed, and until Escape
    cursor_shown: bool,
    /// The track whose language box L opened. The box gets a press of its
    /// own, since iced cannot focus it by id
    language_open: Option<TrackRef>,
    /// A language box is open and takes the typing. iced's walks do not
    /// see its text input
    language_typing: bool,
    /// The cursor's place among the table's rows. A cursor whose row is
    /// gone goes to the row at this place
    cursor_place: usize,
    /// How a track's encode starts when it is switched on
    encode_start: EncodeStart,
}

/// How a video track's encode starts when it is switched on
#[derive(Debug, Clone)]
pub struct EncodeStart {
    /// The last `Encode on` pick, of this session or an earlier one
    pub on: EncodeOnPick,
    /// Whether it starts in expert mode
    pub expert: bool,
    /// The saved set the line of its encoder starts as, on a track that
    /// has no line of its own to come back to
    pub set: Option<SavedSet>,
}

impl Default for EncodeStart {
    fn default() -> EncodeStart {
        EncodeStart {
            on: EncodeOnPick::CPU,
            expert: false,
            set: None,
        }
    }
}

impl Default for State {
    fn default() -> State {
        State {
            file: None,
            file_tags: Vec::new(),
            language_picker: combo_box::State::new(languages::entries(&[])),
            flags_open: None,
            typing_in: None,
            time_draft: String::new(),
            refused_chapter_file: None,
            processing: None,
            hovered: None,
            editing: false,
            cursor: None,
            cursor_shown: false,
            language_open: None,
            language_typing: false,
            cursor_place: 0,
            encode_start: EncodeStart::default(),
        }
    }
}

/// While a row's field is typed in, every press is reported so the edit
/// can end once one has taken the focus away
pub fn subscription(state: &State) -> Subscription<Message> {
    if state.typing_in.is_none() {
        return Subscription::none();
    }

    event::listen_with(|event, _status, _window| match event {
        Event::Mouse(mouse::Event::ButtonPressed(_))
        | Event::Touch(touch::Event::FingerPressed { .. }) => Some(Message::Pressed),
        _ => None,
    })
}

impl State {
    /// `editing` is off while the file is locked
    pub fn set_file(&mut self, file: Option<FileId>, editing: bool, tags: Vec<String>) {
        if file != self.file || !editing {
            self.flags_open = None;
            self.end_typing();
            self.processing = None;
        }

        if file != self.file {
            self.file = file;
            self.refused_chapter_file = None;
            self.hovered = None;
            self.cursor = None;
            self.cursor_shown = false;
            self.language_open = None;
            self.language_typing = false;
            self.cursor_place = 0;
        }

        self.editing = editing;

        if tags != self.file_tags {
            self.file_tags = tags;
            self.reset_picker();
        }
    }

    /// The table's keys act: the file takes edits and nothing is being
    /// typed
    pub fn takes_keys(&self) -> bool {
        self.editing && !self.typing()
    }

    /// A row's field or a language box takes the typing
    pub fn typing(&self) -> bool {
        self.typing_in.is_some() || self.language_typing
    }

    /// Sets whether the row under the cursor shows its ring
    pub fn ring_cursor(&mut self, shown: bool) {
        self.cursor_shown = shown;
    }

    /// Ends the typing in a row's field, as Escape does. A chapter's time
    /// that was typed and not entered is dropped
    pub fn end_typing(&mut self) {
        self.typing_in = None;
        self.time_draft.clear();
    }

    /// A picked chapter file was read. `refused` holds a file that did not
    /// read, and why. The chapters of any other file took the place of
    /// the list
    pub fn chapter_file_read(&mut self, refused: Option<(PathBuf, String)>) {
        if refused.is_none() {
            self.end_chapter_typing();
        }

        self.refused_chapter_file = refused;
    }

    /// Ends the typing in a chapter's field, after the list that the
    /// field's row was in has gone
    fn end_chapter_typing(&mut self) {
        let in_chapter = matches!(
            self.typing_in,
            Some(RowField::ChapterName(_) | RowField::ChapterTime(_))
        );
        if in_chapter {
            self.end_typing();
        }
    }

    fn reset_picker(&mut self) {
        self.language_picker = combo_box::State::new(languages::entries(&self.file_tags));
    }

    /// Orders the language picker's list for what is typed in it, the best
    /// fits first. The typed text stays in the box
    pub fn rank_picker(&mut self, typed: &str) {
        let entries = languages::ranked(&self.file_tags, typed);
        let typed = Entry::bare(typed);
        self.language_picker = combo_box::State::with_selection(entries, Some(&typed));
    }

    pub fn pane(&self) -> Option<&Pane> {
        self.processing.as_ref()
    }

    pub fn encode_start(&self) -> &EncodeStart {
        &self.encode_start
    }

    /// Has each encode switched on from now on start on `pick`
    pub fn start_encodes_on(&mut self, pick: EncodeOnPick) {
        self.encode_start.on = pick;
    }

    /// Has each encode switched on from now on start in expert mode, or in
    /// simple mode, and a line of the encoder of `set` start as `set`
    pub fn start_lines_at(&mut self, expert: bool, set: Option<SavedSet>) {
        self.encode_start.expert = expert;
        self.encode_start.set = set;
    }

    /// The pointer entered the row or the block of `track`, or left it.
    /// A late leave of one track never clears the next one's light
    pub fn hover(&mut self, track: TrackRef, entered: bool) {
        if entered {
            self.hovered = Some(track);
        } else if self.hovered == Some(track) {
            self.hovered = None;
        }
    }

    pub fn clear_hover(&mut self) {
        self.hovered = None;
    }

    /// What PROCESSING edits while it is open
    pub fn processing(&self) -> Option<Scope> {
        self.processing.as_ref().map(|p| p.scope)
    }

    /// The open pane when it edits `scope`
    fn pane_in(&mut self, scope: Scope) -> Option<&mut Pane> {
        self.processing.as_mut().filter(|p| p.scope == scope)
    }

    fn close_missing(&mut self, rows: &[TrackRef]) {
        if self.flags_open.is_some_and(|t| !rows.contains(&t)) {
            self.flags_open = None;
        }
        if let Some(Scope::Track(track)) = self.processing()
            && !rows.contains(&track)
        {
            self.processing = None;
        }
    }
}

/// The language tags the selectable tracks of every source carry, for
/// [`State::set_file`]
pub fn file_tags(sources: &[MediaInfo]) -> Vec<String> {
    let mut tags: Vec<String> = sources
        .iter()
        .flat_map(|s| &s.tracks)
        .filter(|t| TrackSelection::keeping(t).is_some())
        .filter_map(Track::common)
        .filter_map(|c| {
            c.language_ietf
                .as_deref()
                .or(c.language.as_deref().map(tag_for))
        })
        .map(str::to_owned)
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

/// Edits to the active file's spec
#[derive(Debug, Clone)]
pub enum Message {
    /// Keep the track if excluded, exclude it if kept
    Toggle(TrackRef),
    KeepAll(TrackKind),
    ExcludeAll(TrackKind),
    /// Switch an attachment between kept and excluded
    ToggleAttachment(u64),
    KeepAllAttachments,
    ExcludeAllAttachments,
    /// Attach files
    AddAttachment,
    /// Take an attached file's row away
    RemoveAttachment(PathBuf),
    /// Borrow this class's tracks from another file; the app runs the dialog
    Add(TrackKind),
    /// Take a borrowed track's row away, with its edits
    Remove(TrackRef),
    /// Show what the probe knows of the track. The app opens the page
    Details(TrackRef),
    /// Take a failed pick's strip away
    Dismiss(TrackKind, PathBuf),
    /// A row dragged to a new position among the rows of its class
    Move(TrackRef, usize),
    /// A drag near the edge of the track list wants it scrolled by this much
    Scroll(f32),
    /// Flip a flag; setting default demotes the rest of the class
    Flag(TrackRef, TrackFlag),
    /// Open the track's strip of rarer flags, or close it
    Flags(TrackRef),
    /// Write the track to a file of its own; again to clear the extraction
    Extract(TrackRef),
    /// The same for an input attachment
    ExtractAttachment(u64),
    /// Set the pill on every extractable row of the class that has it clear
    ExtractAll(TrackKind),
    ExtractAllAttachments,
    /// Clear the pill on every row of the class
    ExtractNone(TrackKind),
    ExtractNoneAttachments,
    /// Write the track's RPUs to a file of their own; again to clear the
    /// extraction
    ExtractRpu(TrackRef),
    /// Write the track's HDR10+ metadata to a JSON file of its own; again
    /// to clear the extraction
    ExtractHdr10Plus(TrackRef),
    /// Pick the extraction's path; the app runs the dialog
    ChooseExtract(ExtractRef),
    /// Pick a hdr metadata file for a video section
    PickFile(TrackRef, HdrFilePurpose),
    /// Find the black bars of a video track. The app runs the detection
    DetectCrop(TrackRef),
    /// Decode measured, encoded and baked tracks on this. Every job queued
    /// after the pick uses it. The app holds the choice
    PickDecodeOn(DecodeOn),
    /// Encode the track on this encoder, and run the encoder on this GPU.
    /// The app holds the GPU. Every job queued after the pick runs the
    /// encoder there. A pick switches no encode on. An encode switched on
    /// after the pick starts on the encoder, at the pick's start of HEVC.
    /// The third value is the quality start of the encode's codec on the
    /// entry the picker showed before the pick
    PickEncodeOn(TrackRef, EncodeOnPick, Option<u8>),
    /// One control of a video section says what it now holds
    VideoEdit(TrackRef, VideoEdit),
    /// What becomes of the Dolby Vision of many tracks. `None` leaves each
    /// as it came. Only the pane of many files sends it
    Goal(Option<DvGoal>),
    /// The same goal, made in other ways too. A track that does not go
    /// toward it any more stays as it is
    GoalWays(DvGoal),
    /// What was typed into the field of a value that many tracks do not
    /// share is no value. Nothing changes
    NotTaken,
    /// What the keys or the pointer did in the field of a video encode's
    /// line of parameters
    EncoderLine(TrackRef, text_editor::Action),
    /// Make the parameters of this saved set the line of parameters of
    /// the track's video encode
    TakeSet(TrackRef, SavedSet),
    /// Show every parameter of the encoder of the track's encode. The app
    /// opens the page
    OpenParameterEditor(TrackRef),
    /// One control of an audio track's encode section says what it now
    /// holds
    AudioEdit(TrackRef, AudioEdit),
    /// Add a track derived from this track and show its PROCESSING. The
    /// derived track is an encode of this track
    AddDerived(TrackRef),
    /// Show a track's or a class's PROCESSING view in the right pane.
    /// `None` returns to the job
    Processing(Option<Scope>),
    /// The sync switched on or off for everything in scope. On keeps a
    /// track's own sync, and starts the rest at no shift
    SyncSwitch(Scope, bool),
    /// Text typed into one of the sync's fields; the syncs in scope follow
    /// whenever it reads as a value
    SyncDraft(Scope, SyncField, String),
    /// The container title as typed; empty clears it
    Title(String),
    /// The row's `✎`: the name becomes a field
    EditName(TrackRef),
    /// A track's name as typed; empty clears it
    Name(TrackRef, String),
    /// A chapter row's `✎`: the name becomes a field. The chapter is named
    /// by its row's index in the list a person edits
    EditChapterName(usize),
    /// A chapter's name as typed; empty leaves it without a name
    ChapterName(usize, String),
    /// A press on a chapter's time: the time becomes a field
    EditChapterTime(usize),
    /// The text typed in a chapter's time field
    ChapterTimeTyped(String),
    /// The `↺` by a chapter's time: the chapter starts here again
    ChapterStart(usize, Duration),
    /// `New chapter` of CHAPTERS: a new chapter, whose time field opens
    AddChapter,
    /// The `+` of CHAPTERS: take the chapters of a chapter file. The app
    /// runs the dialog
    ImportChapters,
    /// Take away the strip of a chapter file that did not read
    DismissChapterFile,
    /// Write the output's chapters to a file of their own; again to clear
    /// the extraction
    ExtractChapters,
    /// A chapter row's `×`
    RemoveChapter(usize),
    /// `Number names` of CHAPTERS: each chapter is named by its number
    NumberChapterNames,
    /// `Clear names` of CHAPTERS: no chapter has a name
    ClearChapterNames,
    /// `Remove all` of CHAPTERS: the output holds no chapters
    RemoveAllChapters,
    /// Enter in a row's field
    TypingDone,
    /// A press anywhere while a row's field is typed in
    Pressed,
    /// Whether the field kept the focus through that press
    TypingFocus(bool),
    Language(TrackRef, Entry),
    /// A language picker lost focus without a pick
    LanguagePickerClosed,
    /// A language picker opened its list and takes the typing
    LanguagePickerOpened,
    /// The text typed in a language picker
    LanguageTyped(String),
    /// The pointer entered (`true`) or left a track's row or its block on
    /// the output map. The app passes it to [`State::hover`] without a
    /// replan
    Hover(TrackRef, bool),
    /// The pointer left the output map, which clears the hover. A block
    /// keeps its hover state by its place in the bar. A press can move
    /// another track into that place
    PointerLeftMap,
    /// A key of the track table. It acts on the row under the cursor
    TableKey(TableKey),
    /// The focus came to the table. A cursor on no row goes to the first
    /// row. The cursor's row scrolls into view
    PlaceCursor,
}

/// The track list's scrollable, so a drag can scroll it
const TRACKS: &str = "workbench.tracks";

/// The pane's side padding, where the table's rows bring their own
pub const SIDE: f32 = 18.0;
/// Inside the title box, so a name shown in its place sits where the
/// box's text does
pub const TITLE_PADDING: [f32; 2] = [4.0, 9.0];

/// Between the line of facts and the output map under it
pub const MAP_GAP: f32 = 14.0;

pub fn scroll(dy: f32) -> Task<Message> {
    operation::scroll_by(TRACKS, AbsoluteOffset { x: 0.0, y: dy })
}

/// The centre pane: the active file's container and tracks
pub fn view<'a>(
    file: Option<&'a FileEntry>,
    state: &'a State,
    covers: &'a Covers,
    focus: &Focus,
) -> Element<'a, Message> {
    let Some(file) = file else {
        return widgets::nothing_here(
            theme::icon::FILM,
            "No file open",
            Some("Drop video files on the window or click the card on the left"),
        );
    };

    match &file.probe {
        Probe::Waiting | Probe::Pending => {
            // the name sits where the title box will, over the room the
            // line of facts will take, so the table does not move once
            // they come
            let facts = space().height(theme::text::SMALL * 1.3);
            let header = column![
                container(widgets::pane_title(file.name())).padding(TITLE_PADDING),
                facts
            ]
            .spacing(9);
            let header = column![header, output_map::placeholder()].spacing(MAP_GAP);
            column![
                container(header).padding(padding::bottom(14).left(SIDE).right(SIDE)),
                skeleton(matches!(file.probe, Probe::Pending)),
            ]
            .into()
        }
        // the name where the title box would be, and the error where the
        // line of facts would start
        Probe::Failed(e) => container(
            column![
                container(widgets::pane_title(file.name())).padding(TITLE_PADDING),
                widgets::strip(files::describe(e), Tone::Danger)
            ]
            .spacing(9),
        )
        .padding([0.0, SIDE])
        .into(),
        Probe::Ready(session) => {
            let context = session.context();
            let (sources, edits, plan) = (&context.sources, session.edits(), session.plan());
            let held = match &file.job {
                Some(JobState::Queued(_)) => Some("Job queued. Remove it from the queue to edit."),
                Some(JobState::Running { .. }) => Some("Job running."),
                Some(JobState::Done { .. } | JobState::Failed { .. }) | None => None,
            };
            let locked = held.is_some();
            let header = column![
                header(file, &sources[0], &edits.spec, locked, focus),
                output_map(sources, edits, &plan.estimate, state, locked),
            ]
            .spacing(MAP_GAP);
            let header = container(header).padding(padding::bottom(14).left(SIDE).right(SIDE));
            let table = responsive(move |size| {
                tracks(
                    context,
                    edits,
                    &file.picks,
                    &plan.warnings,
                    state,
                    covers,
                    size.width,
                )
            });

            // while a job holds the file, its tracks show through the cover
            // and only scroll
            if let Some(line) = held {
                let table = widgets::cover(line, widgets::inert(table));
                let table = focus.region(Area::Workbench, TABLE, false, table);
                return column![header, table].into();
            }

            column![header, focus.region(Area::Workbench, TABLE, false, table)].into()
        }
    }
}
