use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use iced::keyboard::{self, Key, Modifiers};
use iced::widget::pane_grid::{self, PaneGrid};
use iced::widget::{column, container};
use iced::{Event, Fill, Padding, Size, Subscription, Task, event, mouse, padding, touch, window};
use remuxkit_core::chapter_file::{ChapterFile, ChapterFileError};
use remuxkit_core::encoder_parameters::SavedSets;
use remuxkit_core::error::Error;
use remuxkit_core::job::{self, JobCanceller, JobEvent};
use remuxkit_core::last_picks::LastPicks;
use remuxkit_core::ops::TriedTrack;
use remuxkit_core::probe::{self, MediaInfo};
use remuxkit_core::spec;
use remuxkit_core::tools::{Devices, Tools};
use tokio::sync::Semaphore;

use crate::bulk;
use crate::covers::{Cover, CoverKey, Covers};
use crate::files::{FileEntry, FileId, Files, JobState, Probe};
use crate::focus::{Focus, Seen};
use crate::jobs;
use crate::keybinds;
use crate::licences;
use crate::parameter_editor;
use crate::saved_sets;
use crate::theme::{self, Element, Theme};
use crate::track_details;
use crate::widgets::stop::{DrawnStop, StopWalk};
use crate::workbench;

mod crops;
mod dialogs;
mod editor_page;
mod keys;
mod last_picks;
mod line_trials;
mod panes;
mod rail;
#[cfg(test)]
mod season_files;
#[cfg(test)]
mod season_keys;
#[cfg(test)]
mod season_order;
#[cfg(test)]
mod season_runs;
#[cfg(test)]
mod season_videos;
#[cfg(test)]
mod seasons;
mod selection;
mod selection_keys;
#[cfg(test)]
mod test_window;
mod update;

use keys::KeyPress;
use last_picks::Picks;
use panes::{DIVIDER_INSET, PANE_MIN_SIZE, PANE_SPACING, Pane, QUEUE_RATIO, RESIZE_LEEWAY};

pub const WINDOW_SIZE: Size = Size::new(1920.0, 1160.0);
pub const MIN_WINDOW_SIZE: Size = Size::new(1180.0, 640.0);

/// Above every pane's content, so the three panes start on one line
const PANE_TOP: f32 = 16.0;
/// Around a rail's content
const RAIL_PADDING: Padding = Padding {
    top: PANE_TOP,
    right: 14.0,
    bottom: 14.0,
    left: 14.0,
};

/// The id of the rail's row of the file `file`, which the keys scroll into
/// view
fn rail_row_id(file: FileId) -> iced::widget::Id {
    iced::widget::Id::from(format!("rail.{file:?}"))
}

/// Probes running at once; each one is four child processes and a 4K
/// frame decode, so a dropped season must not start them all together
const PROBE_CONCURRENCY: usize = 4;

#[derive(Debug)]
pub struct App {
    theme: Theme,
    /// The three panes and their user-dragged split ratios
    panes: pane_grid::State<Pane>,
    /// The window's inner width, which turns pane minimums into ratios
    width: f32,
    tools: Tools,
    /// `None` until the boot-time check returns
    tools_check: Option<Result<(), Arc<Error>>>,
    /// What this machine decodes and encodes on. `None` until the survey
    /// ends
    devices: Option<Devices>,
    last_picks: Picks,
    probe_limit: Arc<Semaphore>,
    files: Files,
    /// Files whose jobs wait for the single job slot, in start order
    queue: VecDeque<FileId>,
    /// The Jobs · Queue split while the QUEUE pane is open
    queue_split: Option<pane_grid::Split>,
    /// Where the user last dragged that split
    queue_ratio: f32,
    /// The current job keep running but the next one starts waiting
    paused: bool,
    shown: Shown,
    /// The files that are edited together
    bulk: bulk::State,
    /// The keys held with a press of the pointer
    modifiers: Modifiers,
    /// Files are being dragged over the window
    drag_over: bool,
    /// The add-files dialog is showing
    dialog_open: bool,
    /// The window was closed; the app exits once no job is running
    closing: bool,
    workbench: workbench::State,
    /// Shown in the workbench's place while open
    page: Option<Page>,
    covers: Covers,
    focus: Focus,
    /// A field was entered since the pointer went down, so where that press
    /// landed no longer matters
    entered: bool,
    /// The saved sets as the store last gave them
    saved_sets: SavedSets,
    /// Why the store's saved sets could not be read or changed, the last
    /// time either was tried
    saved_sets_problem: Option<String>,
}

/// What the workbench and the pane beside it show
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// No file is open
    Nothing,
    File(FileId),
    /// The files edited together
    Selection,
}

impl Shown {
    /// The open file, which the messages of the workbench and of the jobs
    /// pane are about
    fn file(self) -> Option<FileId> {
        match self {
            Shown::Nothing | Shown::Selection => None,
            Shown::File(file) => Some(file),
        }
    }
}

/// A page in the workbench's place. The rail's footer opens the licences
/// and the keybinds. A track's ⓘ opens its details
#[derive(Debug)]
enum Page {
    Licences(licences::State),
    Keybinds,
    TrackDetails(track_details::Page),
    Parameters(parameter_editor::Page),
}

/// Where paths to open come from
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// A dialog. The user is told when the picked folders have no video
    Picked,
    /// The command line or a drop. Each path of a drop comes on its own, so
    /// a folder without a video may be one of many
    Other,
}

#[derive(Debug, Clone)]
pub enum Message {
    ToolsChecked(Result<(), Arc<Error>>),
    /// The saved sets as the store holds them after a read, a save or a
    /// removal
    SavedSets(saved_sets::Held),
    /// What the survey found, and the picks the store held when the app
    /// started
    DevicesSurveyed(Devices, LastPicks),
    AddFiles,
    /// Opens the dialog of folders, where that of files takes none
    AddFolders,
    /// The dialog closed with these paths, or none if the user cancelled
    FilesPicked(Vec<PathBuf>),
    /// One directory's worth of files from a walk
    Found(Vec<PathBuf>),
    /// These folders were picked, and a walk found no file in them
    FoundNothing(Vec<PathBuf>),
    /// The dialog that says so was closed
    ToldOfNothing,
    DragOver(bool),
    FileDropped(PathBuf),
    Probing(FileId),
    Probed(FileId, Result<MediaInfo, Arc<Error>>),
    /// A section's `+` dialog closed with these files, or none
    ExtraPicked(FileId, probe::TrackKind, Vec<PathBuf>),
    ExtraProbed(
        FileId,
        probe::TrackKind,
        PathBuf,
        Result<MediaInfo, Arc<Error>>,
    ),
    /// The attachments `+` dialog closed with these files, or none
    AttachmentsPicked(FileId, Vec<PathBuf>),
    /// A strip's save dialog closed with the extraction's new path, or none
    ExtractPathChosen(FileId, spec::ExtractRef, Option<PathBuf>),
    /// A video section's file dialog closed with this file, or none
    HdrFilePicked(
        FileId,
        spec::TrackRef,
        workbench::HdrFilePurpose,
        Option<PathBuf>,
    ),
    /// What the picked file was read to hold
    HdrFileRead(
        FileId,
        spec::TrackRef,
        PathBuf,
        Result<probe::HdrMetadataFile, probe::HdrMetadataFileError>,
    ),
    /// The dialog of the CHAPTERS `+` closed with this file, or none
    ChapterFilePicked(FileId, Option<PathBuf>),
    /// What the picked chapter file was read to hold
    ChapterFileRead(FileId, PathBuf, Result<ChapterFile, ChapterFileError>),
    /// What a crop detection found of the track, read out of the file at
    /// the path. `None` is a picture without bars
    CropDetected(
        FileId,
        spec::TrackRef,
        PathBuf,
        Result<Option<spec::PictureCrop>, Arc<Error>>,
    ),
    /// The file's edits have been still since its trial of this turn was
    /// due
    LineStill(FileId, u64),
    /// What the file's trial of this turn made of its lines
    LinesTried(FileId, u64, Result<Vec<TriedTrack>, Arc<Error>>),
    /// Shown as a thumbnail on the attachment row
    CoverLoaded(CoverKey, Option<Cover>),
    Select(FileId),
    /// A press on the file's row of the rail
    RailRow(FileId),
    /// Select every file on the rail
    SelectAll,
    /// Show the selected files again, in place of the open one
    BackToSelection,
    /// From the panes of the selected files
    Bulk(bulk::Message),
    /// The modifier keys that are held changed
    Modifiers(Modifiers),
    /// Take the file off the rail; refused while its job runs
    Remove(FileId),
    PaneResized(pane_grid::ResizeEvent),
    WindowOpened(window::Id, f32),
    WindowResized(f32),
    Workbench(workbench::Message),
    Jobs(jobs::Message),
    /// From a running job's stream
    Job(FileId, JobUpdate),
    /// A repaint pulse so elapsed time moves between progress events
    Tick,
    /// The window's close button
    CloseRequested,
    /// The quit dialog closed: `true` to quit though a job runs or waits
    QuitConfirmed(bool),
    /// The window came to the front
    Focused,
    /// A key went down. The flag is set when a widget took it
    Key(KeyPress, bool),
    /// A key no widget took, with the window's stops as drawn
    KeyAmongStops(Key, Modifiers, StopWalk),
    /// A mouse button or a finger went down
    Pressed,
    /// The stop that press landed on, if any
    Placed(Option<DrawnStop>),
    /// PROCESSING opened from the keys, with the window's stops as drawn
    EnterProcessing(StopWalk),
    /// The rail's `Licences`
    OpenLicences,
    Licences(licences::Message),
    /// The rail's `Keybinds`
    OpenKeybinds,
    /// The keybinds' ×
    CloseKeybinds,
    TrackDetails(track_details::Message),
    ParameterEditor(parameter_editor::Message),
    /// A page opened from the keys, with the window's stops as drawn
    EnterPage(StopWalk),
    /// The keys asked for the field that searches an encoder's parameters,
    /// with the window's stops as drawn
    EnterSearch(StopWalk),
    /// A question whether to save over a set gave way to the field of the
    /// set's name, with the window's stops as drawn
    EnterSetName(StopWalk),
}

#[derive(Debug, Clone)]
pub enum JobUpdate {
    /// The driver is up; cancelling becomes possible
    Started(JobCanceller),
    Event(JobEvent),
    Finished(Arc<job::JobReport>),
    Failed(Arc<Error>),
}

impl App {
    pub fn boot() -> (App, Task<Message>) {
        let mut app = App::new(Tools::default());
        let check = {
            let tools = app.tools.clone();
            Task::perform(async move { tools.verify().await }, |r| {
                Message::ToolsChecked(r.map_err(Arc::new))
            })
        };
        let survey = {
            let tools = app.tools.clone();
            let surveying = async move {
                let saved = last_picks::read().await;
                (tools.devices().await, saved)
            };
            Task::perform(surveying, |(devices, saved)| {
                Message::DevicesSurveyed(devices, saved)
            })
        };

        // files given on the command line ("Open with…")
        // does not work on mac when launced via finder
        let open = app.open_all(
            std::env::args_os().skip(1).map(PathBuf::from).collect(),
            Origin::Other,
        );
        let sets = Task::perform(saved_sets::read(), Message::SavedSets);
        (app, Task::batch([check, survey, open, sets]))
    }

    fn new(tools: Tools) -> App {
        // files | workbench | jobs, at 20 / 60 / 20 until dragged
        let panes = pane_grid::State::with_configuration(pane_grid::Configuration::Split {
            axis: pane_grid::Axis::Vertical,
            ratio: 0.2,
            a: Box::new(pane_grid::Configuration::Pane(Pane::Files)),
            b: Box::new(pane_grid::Configuration::Split {
                axis: pane_grid::Axis::Vertical,
                ratio: 0.75,
                a: Box::new(pane_grid::Configuration::Pane(Pane::Workbench)),
                b: Box::new(pane_grid::Configuration::Pane(Pane::Jobs)),
            }),
        });

        App {
            theme: Theme::default(),
            panes,
            width: WINDOW_SIZE.width,
            tools,
            tools_check: None,
            devices: None,
            last_picks: Picks::default(),
            probe_limit: Arc::new(Semaphore::new(PROBE_CONCURRENCY)),
            files: Files::default(),
            queue: VecDeque::new(),
            queue_split: None,
            queue_ratio: QUEUE_RATIO,
            paused: false,
            shown: Shown::Nothing,
            bulk: bulk::State::default(),
            modifiers: Modifiers::empty(),
            drag_over: false,
            dialog_open: false,
            closing: false,
            workbench: workbench::State::default(),
            page: None,
            covers: Covers::default(),
            focus: Focus::default(),
            entered: false,
            saved_sets: SavedSets::default(),
            saved_sets_problem: None,
        }
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        let processing = self.in_processing();
        self.before_message(&message);
        let task = self.handle(message);
        self.bulk.settle_waiting(&self.files);
        self.bulk.settle_in_place(&mut self.files);
        let task = Task::batch([task, self.close_empty_pane()]);
        self.sync_saved_set_names();
        self.sync_starting_line();
        self.bulk.follow_line(&self.files);
        let task = Task::batch([task, self.sync_line_trials(), self.sync_parameter_editor()]);
        self.sync_queue_pane();
        // the language picker offers the active file's own tags
        let tags = match self.active_file().map(|f| &f.probe) {
            Some(Probe::Ready(session)) => workbench::file_tags(&session.context().sources),
            _ => Vec::new(),
        };
        let editing = self.active_file().is_some_and(|f| !f.held_by_job());
        self.workbench.set_file(self.shown.file(), editing, tags);
        let selected = self.files.iter().filter(|file| self.bulk.holds(file.id));
        self.bulk.offer_tags(&selected.collect::<Vec<_>>());
        // after the file is set, which closes PROCESSING when a job starts
        let task = self.after_processing_changed(processing, task);
        self.workbench
            .ring_cursor(self.focus.on_table() && self.focus.seen == Seen::Shown);
        #[cfg(target_os = "macos")]
        crate::macos_quit::set_busy(self.is_busy());

        task
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let events = event::listen_with(|event, status, window| match event {
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                modifiers,
                repeat,
                ..
            }) => {
                let press = KeyPress {
                    key,
                    modifiers,
                    repeat,
                };
                Some(Message::Key(press, status == event::Status::Captured))
            }
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                Some(Message::Modifiers(modifiers))
            }
            Event::Mouse(mouse::Event::ButtonPressed(_))
            | Event::Touch(touch::Event::FingerPressed { .. }) => Some(Message::Pressed),
            Event::Window(window::Event::FileHovered(_)) => Some(Message::DragOver(true)),
            Event::Window(window::Event::FilesHoveredLeft) => Some(Message::DragOver(false)),
            Event::Window(window::Event::FileDropped(path)) => Some(Message::FileDropped(path)),
            Event::Window(window::Event::Opened { size, .. }) => {
                Some(Message::WindowOpened(window, size.width))
            }
            Event::Window(window::Event::Resized(size)) => Some(Message::WindowResized(size.width)),
            Event::Window(window::Event::CloseRequested) => Some(Message::CloseRequested),
            Event::Window(window::Event::Focused) => Some(Message::Focused),
            _ => None,
        });

        let tick = if self.job_running() {
            iced::time::every(Duration::from_millis(500)).map(|_| Message::Tick)
        } else {
            Subscription::none()
        };
        Subscription::batch([
            events,
            workbench::subscription(&self.workbench).map(Message::Workbench),
            tick,
        ])
    }

    pub fn theme(&self) -> Theme {
        self.theme
    }

    fn active_file(&self) -> Option<&FileEntry> {
        self.files.get(self.shown.file()?)
    }

    /// Whether the single job slot is taken
    fn job_running(&self) -> bool {
        self.files
            .iter()
            .any(|f| matches!(f.job, Some(JobState::Running { .. })))
    }

    /// The running job on top, then the queued jobs in order, then the rest
    fn lineup(&self) -> Vec<&FileEntry> {
        self.files
            .iter()
            .filter(|f| matches!(f.job, Some(JobState::Running { .. })))
            .chain(self.queue.iter().filter_map(|id| self.files.get(*id)))
            .collect()
    }

    pub fn view(&self) -> Element<'_, Message> {
        let panes = PaneGrid::new(&self.panes, |_, pane, _| {
            pane_grid::Content::new(match pane {
                Pane::Files => self.files_rail(),
                Pane::Workbench => self.workbench(),
                Pane::Jobs => self.job_rail(),
                Pane::Queue => self.queue_pane(),
            })
        })
        .spacing(PANE_SPACING)
        .min_size(PANE_MIN_SIZE)
        .on_resize(RESIZE_LEEWAY, Message::PaneResized);

        container(panes).style(theme::container::frame).into()
    }

    /// The open file, or a page in its place
    fn workbench(&self) -> Element<'_, Message> {
        let content = match &self.page {
            Some(Page::Licences(licences)) => {
                licences::view(licences, &self.focus).map(Message::Licences)
            }
            Some(Page::Keybinds) => keybinds::view(&self.focus, Message::CloseKeybinds),
            Some(Page::TrackDetails(page)) => {
                track_details::view(page, &self.focus).map(Message::TrackDetails)
            }
            Some(Page::Parameters(page)) => {
                let (of, standing) = match self.shown {
                    Shown::Selection => bulk::line_of_videos(&self.bulk, &self.files, page.line()),
                    _ => {
                        let trial = self.active_file().and_then(|file| file.line_trial.as_ref());
                        let of = format!("Parameters of #{} video", page.track());

                        (of, page.line().standing(page.track(), trial))
                    }
                };
                let saved = parameter_editor::Saved {
                    sets: &self.saved_sets,
                    problem: self.saved_sets_problem.as_deref(),
                };

                parameter_editor::view(page, of, standing, saved, &self.focus)
                    .map(Message::ParameterEditor)
            }
            None if self.shown == Shown::Selection => bulk::view(
                &self.bulk,
                &self.selected_files(),
                self.bulk.can_undo(&self.files),
                &self.focus,
            )
            .map(Message::Bulk),
            None => {
                let file = workbench::view(
                    self.active_file(),
                    &self.workbench,
                    &self.covers,
                    &self.focus,
                )
                .map(Message::Workbench);

                let questions = self.active_file();
                let questions = questions.and_then(|file| bulk::questions_of(file, &self.focus));
                let questions = questions.map(|strips| {
                    container(strips.map(Message::Bulk))
                        .padding([0.0, workbench::SIDE])
                        .into()
                });
                let over: Vec<_> = (self.back_to_selection().into_iter())
                    .chain(questions)
                    .collect();
                match over.is_empty() {
                    true => file,
                    false => column(over).push(file).spacing(8).into(),
                }
            }
        };

        container(content)
            .width(Fill)
            .height(Fill)
            .padding(padding::top(PANE_TOP).right(DIVIDER_INSET))
            .style(theme::container::workbench)
            .into()
    }

    fn job_rail(&self) -> Element<'_, Message> {
        let file = self.active_file();
        let content = match (self.workbench.pane(), file) {
            (
                Some(pane),
                Some(FileEntry {
                    probe: Probe::Ready(session),
                    crop_detections,
                    line_trial,
                    ..
                }),
            ) => {
                let (context, edits) = (session.context(), session.edits());
                let checks = workbench::CheckFacts {
                    crop_detections,
                    line_trial: line_trial.as_ref(),
                };
                workbench::processing(pane, context, edits, checks, self.pick_facts(), &self.focus)
                    .map(Message::Workbench)
            }
            _ if self.shown == Shown::Selection => {
                bulk::pane(&self.bulk, &self.files, self.pick_facts(), &self.focus)
                    .unwrap_or_else(|| {
                        let selected = self.selected_files();
                        bulk::review(&self.bulk, &selected, &self.files, &self.focus)
                    })
                    .map(Message::Bulk)
            }
            _ => {
                let clash = file.and_then(|file| self.clash_in_queue(file.id));
                jobs::view(file, clash, &self.theme, &self.focus).map(Message::Jobs)
            }
        };

        container(content)
            .width(Fill)
            .height(Fill)
            .padding(RAIL_PADDING)
            .style(theme::container::rail)
            .into()
    }

    /// What the app holds for every file, and the panes' pickers offer
    fn pick_facts(&self) -> workbench::PickFacts<'_> {
        workbench::PickFacts {
            decode_on: self.decode_on_facts(),
            encode_on: workbench::EncodeOnFacts {
                devices: self.devices.as_ref(),
                encode_gpus: &self.tools.encode_gpus,
                starts_on: self.workbench.encode_start().on.encoder,
            },
            saved_sets: &self.saved_sets,
        }
    }

    /// What a job can decode on, and what is picked
    fn decode_on_facts(&self) -> workbench::DecodeOnFacts<'_> {
        workbench::DecodeOnFacts {
            devices: self.devices.as_ref(),
            picked: &self.tools.decode_on,
        }
    }

    fn queue_pane(&self) -> Element<'_, Message> {
        let queue = jobs::queue(
            &self.lineup(),
            self.shown.file(),
            self.paused,
            &self.theme,
            &self.focus,
        );

        // under the jobs pane, so less above
        container(queue.map(Message::Jobs))
            .width(Fill)
            .height(Fill)
            .padding(RAIL_PADDING.top(12))
            .style(theme::container::rail)
            .into()
    }
}
