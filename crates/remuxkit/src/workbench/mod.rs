use std::path::PathBuf;

use iced::widget::scrollable::AbsoluteOffset;
use iced::widget::text::Wrapping;
use iced::widget::{column, combo_box, container, operation, responsive, stack, text};
use iced::{Center, Fill, Task, padding};
use remuxkit_core::languages::tag_for;
use remuxkit_core::probe::{MediaInfo, Track};
use remuxkit_core::remux::{TrackFlag, TrackKind, TrackRef, TrackSelection};

use crate::covers::Covers;
use crate::files::{self, FileEntry, FileId, Probe};
use crate::theme::{self, Element, Theme};
use crate::widgets;
use crate::workbench::languages::Entry;

mod attachments;
mod header;
mod labels;
mod languages;
mod rows;
mod tracks;
mod update;

use header::header;
use tracks::tracks;
pub use update::{add, attach, borrow, offers, reset, reset_all, update};

/// Widget state kept between views
#[derive(Debug)]
pub struct State {
    file: Option<FileId>,
    /// The tags the open file uses; the picker offers them beside the list
    file_tags: Vec<String>,
    /// One search state serves every row's language picker: only one can be
    /// open at a time, and it is rebuilt fresh whenever one closes
    language_picker: combo_box::State<Entry>,
    /// The track whose flag strip is open, if any
    flags_open: Option<TrackRef>,
}

impl Default for State {
    fn default() -> State {
        State {
            file: None,
            file_tags: Vec::new(),
            language_picker: combo_box::State::new(languages::entries(&[])),
            flags_open: None,
        }
    }
}

impl State {
    pub fn set_file(&mut self, file: Option<FileId>, tags: Vec<String>) {
        if file != self.file {
            self.file = file;
            self.flags_open = None;
        }

        if tags != self.file_tags {
            self.file_tags = tags;
            self.reset_picker();
        }
    }

    fn reset_picker(&mut self) {
        self.language_picker = combo_box::State::new(languages::entries(&self.file_tags));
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
    /// The container title as typed; empty clears it
    Title(String),
    /// A track's name as typed; empty clears it
    Name(TrackRef, String),
    Language(TrackRef, Entry),
    /// A language picker lost focus without a pick
    LanguagePickerClosed,
}

/// Below this pane width the flag pills fold away behind the row's `…`
const COMPACT_BELOW: f32 = 700.0;

const TEXT_INSET: f32 = 6.0;

/// The gutter the drag grips sit in
const HANDLE: f32 = 18.0;

/// The track list's scrollable, so a drag can scroll it
const TRACKS: &str = "workbench.tracks";

/// Outside `update` because a locked pane's scroll events still need
/// to be passed through.
pub fn scroll(dy: f32) -> Task<Message> {
    operation::scroll_by(TRACKS, AbsoluteOffset { x: 0.0, y: dy })
}

/// The centre pane: the active file's container and tracks
pub fn view<'a>(
    file: Option<&'a FileEntry>,
    state: &'a State,
    covers: &'a Covers,
) -> Element<'a, Message> {
    let Some(file) = file else {
        return container(
            column![
                text("No file open").style(theme::text::faint),
                text("Drop video files anywhere on the window, or use the card on the left")
                    .size(theme::text::SMALL)
                    .style(theme::text::faint),
            ]
            .spacing(4)
            .align_x(Center),
        )
        .center(Fill)
        .into();
    };

    match &file.probe {
        Probe::Pending => column![
            heading(file.name()),
            text("probing…").style(theme::text::faint)
        ]
        .spacing(6)
        .into(),
        Probe::Failed(e) => column![
            heading(file.name()),
            text(files::describe(e))
                .style(theme::text::danger)
                .wrapping(Wrapping::WordOrGlyph)
        ]
        .spacing(6)
        .into(),
        Probe::Ready(session) => {
            let (sources, edits, plan) = (session.sources(), session.edits(), session.plan());
            let content = column![
                header(file, &sources[0], &edits.spec),
                container(responsive(move |size| tracks(
                    sources,
                    edits,
                    &file.picks,
                    &plan.warnings,
                    state,
                    covers,
                    size.width < COMPACT_BELOW
                )))
                .padding(padding::left(TEXT_INSET))
            ]
            .spacing(16);

            if file.job.is_some() {
                stack![content, widgets::veil(Message::Scroll)].into()
            } else {
                content.into()
            }
        }
    }
}

fn heading<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::TITLE)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::WordOrGlyph)
}
