use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::futures::{SinkExt, stream};
use iced::widget::pane_grid::{self, PaneGrid};
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, progress_bar, row, scrollable, space, text};
use iced::window::Window;
use iced::{Event, Fill, Size, Subscription, Task, event, window};
use remuxkit_core::error::Error;
use remuxkit_core::job::{JobCanceller, JobError, JobEvent, JobOutcome};
use remuxkit_core::probe::display::{format_duration, format_size};
use remuxkit_core::probe::{self, MediaInfo};
use remuxkit_core::remux;
use remuxkit_core::tools::Tools;
use tokio::sync::{Semaphore, mpsc};

use crate::files::{
    self, Edits, FileEntry, FileId, Files, JobState, Pick, PickFailure, Probe, Run, describe,
};
use crate::jobs;
use crate::theme::{self, Element, Theme};
use crate::workbench;

pub const WINDOW_SIZE: Size = Size::new(1680.0, 1050.0);
pub const MIN_WINDOW_SIZE: Size = Size::new(1000.0, 640.0);

const RAIL_MIN_WIDTH: f32 = 220.0;
const WORKBENCH_MIN_WIDTH: f32 = 540.0;
/// The divider between panes
const PANE_SPACING: f32 = 1.0;
/// The drag backstop; the rails' widths are held by `clamp_panes`
const PANE_MIN_SIZE: f32 = 120.0;
/// The jobs pane's share of the right rail when QUEUE first opens under it
const QUEUE_RATIO: f32 = 0.8;

/// Probes running at once; each one is four child processes and a 4K
/// frame decode, so a dropped season must not start them all together
const PROBE_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Pane {
    Files,
    Workbench,
    Jobs,
    /// Under Jobs while jobs run or wait
    Queue,
}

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
    active: Option<FileId>,
    /// Files are being dragged over the window
    drag_over: bool,
    /// The add-files dialog is showing
    dialog_open: bool,
    /// The window was closed; the app exits once no job is running
    closing: bool,
    workbench: workbench::State,
}

#[derive(Debug, Clone)]
pub enum Message {
    ToolsChecked(Result<(), Arc<Error>>),
    AddFiles,
    /// The dialog closed with these paths, or none if the user cancelled
    FilesPicked(Vec<PathBuf>),
    /// One directory's worth of files from a walk
    Found(Vec<PathBuf>),
    DragOver(bool),
    FileDropped(PathBuf),
    Probed(FileId, Result<MediaInfo, Arc<Error>>),
    /// A section's `+` dialog closed with these files, or none
    ExtraPicked(FileId, remux::TrackKind, Vec<PathBuf>),
    ExtraProbed(
        FileId,
        remux::TrackKind,
        PathBuf,
        Result<MediaInfo, Arc<Error>>,
    ),
    Select(FileId),
    /// Take the file off the rail; refused while its job runs
    Remove(FileId),
    PaneResized(pane_grid::ResizeEvent),
    WindowResized(f32),
    Workbench(workbench::Message),
    Jobs(jobs::Message),
    /// From a running job's stream
    Job(FileId, JobUpdate),
    /// A repaint pulse so elapsed time moves between progress events
    Tick,
    /// The window's close button
    CloseRequested,
}

#[derive(Debug, Clone)]
pub enum JobUpdate {
    /// The driver is up; cancelling becomes possible
    Started(JobCanceller),
    Event(JobEvent),
    Finished(Arc<remux::JobReport>),
    Failed(Arc<Error>),
}

impl App {
    pub fn boot() -> (App, Task<Message>) {
        let mut app = App::new(Tools::discover());
        let check = {
            let tools = app.tools.clone();
            Task::perform(async move { tools.verify().await }, |r| {
                Message::ToolsChecked(r.map_err(Arc::new))
            })
        };

        // files given on the command line ("Open with…")
        // does not work on mac when launced via finder
        let open = app.open_all(std::env::args_os().skip(1).map(PathBuf::from).collect());
        (app, Task::batch([check, open]))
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
            probe_limit: Arc::new(Semaphore::new(PROBE_CONCURRENCY)),
            files: Files::default(),
            queue: VecDeque::new(),
            queue_split: None,
            queue_ratio: QUEUE_RATIO,
            paused: false,
            active: None,
            drag_over: false,
            dialog_open: false,
            closing: false,
            workbench: workbench::State::default(),
        }
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.handle(message);
        self.sync_queue_pane();
        // the language picker offers the active file's own tags
        let tags = match self.active_file().map(|f| &f.probe) {
            Some(Probe::Ready { sources, .. }) => workbench::file_tags(sources),
            _ => Vec::new(),
        };
        self.workbench.set_file(self.active, tags);
        task
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ToolsChecked(result) => {
                self.tools_check = Some(result);
                Task::none()
            }
            Message::AddFiles => {
                if self.dialog_open {
                    return Task::none();
                }
                self.dialog_open = true;

                // parented to the window so it is modal and stays on top
                window::latest().then(|id| match id {
                    Some(id) => window::run(id, pick_files)
                        .then(|picked| Task::perform(picked, Message::FilesPicked)),
                    None => Task::done(Message::FilesPicked(Vec::new())),
                })
            }
            Message::FilesPicked(paths) => {
                self.dialog_open = false;
                self.open_all(paths)
            }
            Message::Found(paths) => self.open_files(paths),
            Message::DragOver(over) => {
                self.drag_over = over;
                Task::none()
            }
            Message::FileDropped(path) => {
                self.drag_over = false;
                self.open_all(vec![path])
            }
            Message::Probed(id, result) => {
                if let Some(file) = self.files.get_mut(id) {
                    file.probe = match result {
                        Ok(info) => Probe::ready(info, &file.path),
                        Err(e) => Probe::Failed(e),
                    };
                }
                Task::none()
            }
            Message::Select(id) => {
                self.active = Some(id);
                Task::none()
            }
            Message::Remove(id) => {
                let running = self
                    .files
                    .get(id)
                    .is_some_and(|f| matches!(f.job, Some(JobState::Running { .. })));
                if running {
                    return Task::none();
                }

                if self.active == Some(id) {
                    // the next file takes over, or the previous one at the end
                    let ids: Vec<FileId> = self.files.iter().map(|f| f.id).collect();
                    let at = ids.iter().position(|i| *i == id);
                    self.active = at
                        .and_then(|at| {
                            ids.get(at + 1)
                                .or_else(|| at.checked_sub(1).and_then(|p| ids.get(p)))
                        })
                        .copied();
                }
                self.queue.retain(|q| *q != id);
                self.files.remove(id);
                Task::none()
            }
            Message::PaneResized(pane_grid::ResizeEvent { split, ratio }) => {
                self.panes.resize(split, ratio);
                if Some(split) == self.queue_split {
                    self.queue_ratio = ratio;
                }
                self.clamp_panes();
                Task::none()
            }
            Message::WindowResized(width) => {
                self.width = width;
                self.clamp_panes();
                Task::none()
            }
            Message::Workbench(workbench::Message::Add(kind)) => {
                if self.dialog_open || editing(&mut self.files, self.active).is_none() {
                    return Task::none();
                }
                let Some(id) = self.active else {
                    return Task::none();
                };

                self.dialog_open = true;
                window::latest().then(move |window| {
                    let picked = move |paths| Message::ExtraPicked(id, kind, paths);
                    match window {
                        Some(window) => window::run(window, move |parent| pick_extra(parent, kind))
                            .then(move |path| Task::perform(path, picked)),
                        None => Task::done(picked(Vec::new())),
                    }
                })
            }
            Message::ExtraPicked(id, kind, paths) => {
                self.dialog_open = false;
                let Some((sources, edits, plan)) = editing(&mut self.files, Some(id)) else {
                    return Task::none();
                };

                // a file already among the sources reuses the probe
                let mut unknown = Vec::new();
                let mut refused = Vec::new();
                let mut borrowed = Vec::new();
                for path in paths {
                    let known = edits
                        .spec
                        .sources()
                        .position(|p| remux::same_path(p, &path));
                    match known {
                        Some(source) if workbench::offers(&sources[source], kind) => {
                            workbench::borrow(edits, sources, kind, source);
                            borrowed.push(path);
                        }
                        Some(_) => refused.push(path),
                        None => unknown.push(path),
                    }
                }
                replan(sources, edits, plan);

                // picking a failed one again retries it; a borrow that
                // landed clears its old error strip
                let file = self.files.get_mut(id).expect("editing found it");
                file.picks.retain(|p| {
                    p.kind != kind
                        || !(unknown.contains(&p.path)
                            || refused.contains(&p.path)
                            || borrowed.contains(&p.path))
                });
                file.picks.extend(refused.into_iter().map(|path| Pick {
                    kind,
                    path,
                    failure: Some(PickFailure::NoTracks),
                }));
                file.picks.extend(unknown.iter().map(|path| Pick {
                    kind,
                    path: path.clone(),
                    failure: None,
                }));

                Task::batch(unknown.into_iter().map(|path| {
                    self.probe(path.clone(), move |r| {
                        Message::ExtraProbed(id, kind, path.clone(), r)
                    })
                }))
            }
            Message::ExtraProbed(id, kind, path, result) => {
                let Some(file) = self.files.get_mut(id) else {
                    return Task::none();
                };

                file.picks.retain(|p| !(p.kind == kind && p.path == path));
                let info = match result {
                    Ok(info) => info,
                    Err(error) => {
                        file.picks.push(Pick {
                            kind,
                            path,
                            failure: Some(PickFailure::Probe(error)),
                        });
                        return Task::none();
                    }
                };

                let Some((sources, edits, plan)) = editing(&mut self.files, Some(id)) else {
                    // unreachable through the UI: Remux waits for
                    // pending picks, and `+` is refused under a job
                    return Task::none();
                };
                if workbench::add(edits, sources, kind, path.clone(), info) {
                    replan(sources, edits, plan);
                    return Task::none();
                }

                let file = self.files.get_mut(id).expect("editing found it");
                file.picks.push(Pick {
                    kind,
                    path,
                    failure: Some(PickFailure::NoTracks),
                });

                Task::none()
            }
            Message::Workbench(workbench::Message::Dismiss(kind, path)) => {
                if let Some(file) = self.active.and_then(|id| self.files.get_mut(id)) {
                    file.picks.retain(|p| !(p.kind == kind && p.path == path));
                }

                Task::none()
            }
            Message::Workbench(message) => match editing(&mut self.files, self.active) {
                Some((sources, edits, plan)) => {
                    let task = workbench::update(&mut self.workbench, edits, sources, message)
                        .map(Message::Workbench);
                    replan(sources, edits, plan);
                    task
                }
                None => match message {
                    workbench::Message::Scroll(dy) => workbench::scroll(dy).map(Message::Workbench),
                    _ => Task::none(),
                },
            },
            Message::Jobs(jobs::Message::ChooseOutput) => {
                if self.dialog_open {
                    return Task::none();
                }

                let Some((target, current)) = self.active_file().and_then(|f| match &f.probe {
                    Probe::Ready { edits, .. } => Some((f.id, edits.spec.target().to_path_buf())),
                    _ => None,
                }) else {
                    return Task::none();
                };

                self.dialog_open = true;
                window::latest().then(move |id| {
                    let current = current.clone();
                    let chosen =
                        move |path| Message::Jobs(jobs::Message::OutputChosen(target, path));

                    match id {
                        Some(id) => window::run(id, move |parent| pick_output(parent, &current))
                            .then(move |picked| Task::perform(picked, chosen)),
                        None => Task::done(chosen(None)),
                    }
                })
            }
            Message::Jobs(jobs::Message::OutputChosen(id, path)) => {
                self.dialog_open = false;
                if let Some(path) = path
                    && let Some(file) = self.files.get_mut(id)
                    && file.job.is_none()
                    && let Probe::Ready {
                        sources,
                        edits,
                        plan,
                    } = &mut file.probe
                {
                    // the save dialog already asked the user about replacing an
                    // existing file
                    edits.spec.destination = remux::Destination::NewFile {
                        overwrite: path.exists(),
                        path,
                    };
                    replan(sources, edits, plan);
                }
                Task::none()
            }
            Message::Jobs(jobs::Message::Reset(change)) => {
                if let Some((sources, edits, plan)) = editing(&mut self.files, self.active) {
                    workbench::reset(edits, sources, &change);
                    replan(sources, edits, plan);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::ResetAll) => {
                if let Some((sources, edits, plan)) = editing(&mut self.files, self.active) {
                    workbench::reset_all(edits, sources);
                    replan(sources, edits, plan);
                }
                if let Some(file) = self.active.and_then(|id| self.files.get_mut(id)) {
                    file.picks.retain(|p| p.failure.is_none());
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::Overwrite(set)) => {
                if let Some((sources, edits, plan)) = editing(&mut self.files, self.active) {
                    edits.spec.set_overwrite(set);
                    replan(sources, edits, plan);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::InPlace(set)) => {
                if let Some((sources, edits, plan)) = editing(&mut self.files, self.active) {
                    edits.set_in_place(set);
                    replan(sources, edits, plan);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::Remux) => {
                let Some(file) = self.active.and_then(|id| self.files.get_mut(id)) else {
                    return Task::none();
                };
                let Probe::Ready { plan, .. } = &file.probe else {
                    return Task::none();
                };
                if !plan.errors.is_empty()
                    || matches!(file.job, Some(JobState::Queued | JobState::Running { .. }))
                    || file.picks.iter().any(|p| p.failure.is_none())
                {
                    return Task::none();
                }

                file.job = Some(JobState::Queued);
                let id = file.id;
                self.queue.push_back(id);
                self.pump()
            }
            Message::Jobs(jobs::Message::Dequeue) => {
                if let Some(file) = self.active.and_then(|id| self.files.get_mut(id))
                    && matches!(file.job, Some(JobState::Queued))
                {
                    file.job = None;
                    let id = file.id;
                    self.queue.retain(|q| *q != id);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::Select(id)) => self.handle(Message::Select(id)),
            Message::Jobs(jobs::Message::Pause(paused)) => {
                self.paused = paused;
                self.pump()
            }
            Message::Jobs(jobs::Message::Move(id, to)) => {
                if let Some(from) = self.queue.iter().position(|q| *q == id) {
                    self.queue.remove(from);
                    self.queue.insert(to.min(self.queue.len()), id);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::Scroll(dy)) => jobs::scroll(dy).map(Message::Jobs),
            Message::Jobs(jobs::Message::Cancel) => {
                if let Some(file) = self.active.and_then(|id| self.files.get_mut(id)) {
                    cancel(file);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::OpenFolder) => {
                if let Some(file) = self.active_file()
                    && let Some(JobState::Done { run, .. } | JobState::Failed { run, .. }) =
                        &file.job
                {
                    reveal(run.spec.target());
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::EditAsNew) => {
                if let Some(file) = self.active.and_then(|id| self.files.get_mut(id))
                    && matches!(
                        file.job,
                        Some(JobState::Done { .. } | JobState::Failed { .. })
                    )
                {
                    file.job = None;
                    refresh_plan(file);
                }

                Task::none()
            }
            Message::Job(id, update) => {
                if let Some(file) = self.files.get_mut(id) {
                    match update {
                        JobUpdate::Started(c) => {
                            if let Some(JobState::Running { canceller, .. }) = &mut file.job {
                                *canceller = Some(c);
                            }
                            // the close came before the driver was up
                            if self.closing {
                                cancel(file);
                            }
                        }
                        JobUpdate::Event(JobEvent::Progress(p)) => {
                            if let Some(JobState::Running { progress, .. }) = &mut file.job {
                                *progress = Some(p);
                            }
                        }
                        JobUpdate::Event(JobEvent::Warning(w)) => {
                            if let Some(JobState::Running { run, .. }) = &mut file.job {
                                run.warnings.push(w);
                            }
                        }
                        // error lines reappear in the final failure report
                        JobUpdate::Event(JobEvent::Error(_)) => {}
                        // the slot is free: the queue's head can start
                        JobUpdate::Finished(report) => {
                            let Some((run, took)) = end_run(file) else {
                                return Task::none();
                            };
                            let in_place = run.spec.in_place();
                            file.job = Some(JobState::Done { run, report, took });

                            // an in-place job rewrote the source: what the
                            // workbench shows is stale, so probe it afresh
                            if in_place {
                                file.probe = Probe::Pending;
                                let path = file.path.clone();
                                let probe = self.probe(path, move |r| Message::Probed(id, r));

                                return Task::batch([probe, self.pump()]);
                            }

                            refresh_plan(file);
                            return self.pump();
                        }
                        JobUpdate::Failed(e) => {
                            let Some((run, took)) = end_run(file) else {
                                return Task::none();
                            };
                            let ran = matches!(
                                e.as_ref(),
                                Error::Job(JobError::Failed { .. } | JobError::Io(_))
                            );
                            let in_place = run.spec.in_place();
                            file.job = match e.as_ref() {
                                Error::Job(JobError::Cancelled) => None,
                                _ => Some(JobState::Failed {
                                    run,
                                    error: e,
                                    took,
                                }),
                            };

                            // a failed mkvpropedit may have half-written the
                            // source: re-probe rather than trust stale metadata
                            if in_place && ran {
                                file.probe = Probe::Pending;
                                let path = file.path.clone();
                                let probe = self.probe(path, move |r| Message::Probed(id, r));
                                return Task::batch([probe, self.pump()]);
                            }

                            refresh_plan(file);
                            return self.pump();
                        }
                    }
                }

                Task::none()
            }
            Message::Tick => Task::none(),
            Message::CloseRequested => {
                self.closing = true;
                self.queue.clear();
                for file in self.files.iter_mut() {
                    match file.job {
                        Some(JobState::Queued) => file.job = None,
                        Some(JobState::Running { .. }) => cancel(file),
                        _ => {}
                    }
                }

                self.pump()
            }
        }
    }

    /// Start the queue's head once the single job slot is free; with the
    /// window closed, a free slot means there is nothing left to wait for
    fn pump(&mut self) -> Task<Message> {
        let busy = self
            .files
            .iter()
            .any(|f| matches!(f.job, Some(JobState::Running { .. })));
        if busy {
            return Task::none();
        }

        if self.closing {
            return iced::exit();
        }

        if self.paused {
            return Task::none();
        }

        while let Some(id) = self.queue.pop_front() {
            if let Some(file) = self.files.get_mut(id)
                && matches!(file.job, Some(JobState::Queued))
                && let Probe::Ready { edits, .. } = &file.probe
            {
                let spec = edits.spec.clone();
                file.job = Some(JobState::Running {
                    run: Run {
                        spec: spec.clone(),
                        warnings: Vec::new(),
                    },
                    progress: None,
                    started: Instant::now(),
                    canceller: None,
                    cancelling: false,
                });

                return run_job(self.tools.clone(), spec, id);
            }
        }

        Task::none()
    }

    /// Open the QUEUE pane while jobs run or wait, at the height it last had
    fn sync_queue_pane(&mut self) {
        let wanted = !self.lineup().is_empty();
        match self.queue_split {
            None if wanted => {
                if let Some(jobs) = self.pane_of(Pane::Jobs)
                    && let Some((_, split)) =
                        self.panes
                            .split(pane_grid::Axis::Horizontal, jobs, Pane::Queue)
                {
                    self.panes.resize(split, self.queue_ratio);
                    self.queue_split = Some(split);
                }
            }
            Some(_) if !wanted => {
                if let Some(queue) = self.pane_of(Pane::Queue) {
                    self.panes.close(queue);
                }
                self.queue_split = None;
            }
            _ => {}
        }
    }

    fn pane_of(&self, which: Pane) -> Option<pane_grid::Pane> {
        self.panes
            .iter()
            .find(|(_, pane)| **pane == which)
            .map(|(id, _)| *id)
    }

    /// Hold the workbench at [`WORKBENCH_MIN_WIDTH`]
    fn clamp_panes(&mut self) {
        let pane_grid::Node::Split {
            id: outer,
            ratio: files,
            b: rest,
            ..
        } = self.panes.layout().clone()
        else {
            return;
        };

        let pane_grid::Node::Split {
            id: inner,
            ratio: workbench,
            ..
        } = *rest
        else {
            return;
        };

        let (files, workbench) = clamp_ratios(self.width, files, workbench);
        self.panes.resize(outer, files);
        self.panes.resize(inner, workbench);
    }

    /// Open user-given paths: files are opened, directories are walked in
    /// the background and stream back as [`Message::Found`] batches
    fn open_all(&mut self, paths: Vec<PathBuf>) -> Task<Message> {
        let (dirs, files): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .map(|p| std::path::absolute(&p).unwrap_or(p))
            .partition(|p| p.is_dir());

        let mut tasks = vec![self.open_files(files)];
        if !dirs.is_empty() {
            tasks.push(walk(dirs));
        }
        Task::batch(tasks)
    }

    fn open_files(&mut self, files: Vec<PathBuf>) -> Task<Message> {
        let mut probes = Vec::new();
        for path in files {
            let (id, needs_probe) = self.files.open(path.clone());
            if self.active.is_none() {
                self.active = Some(id);
            }

            if needs_probe {
                probes.push(self.probe(path, move |r| Message::Probed(id, r)));
            }
        }

        Task::batch(probes)
    }

    fn probe(
        &self,
        path: PathBuf,
        done: impl Fn(Result<MediaInfo, Arc<Error>>) -> Message + Send + 'static,
    ) -> Task<Message> {
        let tools = self.tools.clone();
        let limit = Arc::clone(&self.probe_limit);
        Task::perform(
            async move {
                let _permit = limit.acquire_owned().await.expect("never closed");
                probe::probe_with(&tools, &path).await
            },
            move |r| done(r.map_err(Arc::new)),
        )
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let events = event::listen_with(|event, _status, _window| match event {
            Event::Window(window::Event::FileHovered(_)) => Some(Message::DragOver(true)),
            Event::Window(window::Event::FilesHoveredLeft) => Some(Message::DragOver(false)),
            Event::Window(window::Event::FileDropped(path)) => Some(Message::FileDropped(path)),
            Event::Window(window::Event::Opened { size, .. } | window::Event::Resized(size)) => {
                Some(Message::WindowResized(size.width))
            }
            Event::Window(window::Event::CloseRequested) => Some(Message::CloseRequested),
            _ => None,
        });

        let running = self
            .files
            .iter()
            .any(|f| matches!(f.job, Some(JobState::Running { .. })));
        if running {
            return Subscription::batch([
                events,
                iced::time::every(Duration::from_millis(500)).map(|_| Message::Tick),
            ]);
        }

        events
    }

    pub fn theme(&self) -> Theme {
        self.theme
    }

    fn active_file(&self) -> Option<&FileEntry> {
        self.files.get(self.active?)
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
        .on_resize(6, Message::PaneResized);

        container(panes).style(theme::container::frame).into()
    }

    fn files_rail(&self) -> Element<'_, Message> {
        let drop_zone = button(
            text("Drop files or folders here, or click to add")
                .width(Fill)
                .center(),
        )
        .on_press(Message::AddFiles)
        .width(Fill)
        .padding([13, 10])
        .style(theme::button::drop_zone(self.drag_over));

        let list = scrollable(column(self.files.iter().map(|f| self.file_row(f))).spacing(4))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .height(Fill);

        container(column![drop_zone, list, self.tools_footer()].spacing(12))
            .width(Fill)
            .height(Fill)
            .padding([14, 12])
            .style(theme::container::rail)
            .into()
    }

    fn file_row<'a>(&'a self, file: &'a FileEntry) -> Element<'a, Message> {
        // the job's state or the probe's in case no job is running
        let (status, style): (String, fn(&Theme) -> text::Style) = match (&file.probe, &file.job) {
            (Probe::Pending, _) => ("probing…".to_owned(), theme::text::faint),
            (Probe::Failed(e), _) => (describe(e.as_ref()), theme::text::danger),
            (Probe::Ready { sources, .. }, None) => (summary(&sources[0]), theme::text::dim),
            (_, Some(job)) => job_status(job),
        };

        let mut name = row![].spacing(6).align_y(iced::Center);
        if let Some(color) = file.job.as_ref().map(|j| self.theme.job_color(j)) {
            name = name.push(
                container(space())
                    .width(7)
                    .height(7)
                    .style(theme::container::dot(color)),
            );
        }
        let removable = !matches!(file.job, Some(JobState::Running { .. }));
        name = name
            .push(
                text(file.name())
                    .font(theme::font::UI_MEDIUM)
                    .wrapping(Wrapping::WordOrGlyph)
                    .width(Fill),
            )
            .push(
                button(theme::icon::glyph(theme::icon::CLOSE).size(theme::text::SMALL))
                    .on_press_maybe(removable.then_some(Message::Remove(file.id)))
                    .padding([1, 3])
                    .style(theme::button::ghost),
            );

        let mut body = column![
            name,
            text(status)
                .size(theme::text::SMALL)
                .font(theme::font::MONO)
                .wrapping(Wrapping::WordOrGlyph)
                .style(style),
        ]
        .spacing(4);

        if let Some(JobState::Running { progress, .. }) = &file.job {
            body = body.push(
                progress_bar(0.0..=1.0, progress.unwrap_or(0.0))
                    .girth(3)
                    .length(Fill),
            );
        }

        button(body)
            .on_press(Message::Select(file.id))
            .width(Fill)
            .padding([9, 10])
            .style(theme::button::file_row(self.active == Some(file.id)))
            .into()
    }

    /// The running job on top, then the queued jobs in order, then the rest
    fn lineup(&self) -> Vec<&FileEntry> {
        self.files
            .iter()
            .filter(|f| matches!(f.job, Some(JobState::Running { .. })))
            .chain(self.queue.iter().filter_map(|id| self.files.get(*id)))
            .collect()
    }

    fn tools_footer(&self) -> Element<'_, Message> {
        let line = match &self.tools_check {
            None => text("checking tools…").style(theme::text::faint),
            Some(Ok(())) => text("ffprobe · mkvmerge · mediainfo").style(theme::text::faint),
            Some(Err(e)) => text(describe(e)).style(theme::text::warning),
        };
        line.size(theme::text::SMALL)
            .font(theme::font::MONO)
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    }

    fn workbench(&self) -> Element<'_, Message> {
        container(workbench::view(self.active_file(), &self.workbench).map(Message::Workbench))
            .width(Fill)
            .height(Fill)
            .padding([16, 18])
            .style(theme::container::workbench)
            .into()
    }

    fn job_rail(&self) -> Element<'_, Message> {
        container(jobs::view(self.active_file(), &self.theme).map(Message::Jobs))
            .width(Fill)
            .height(Fill)
            .padding([16, 14])
            .style(theme::container::rail)
            .into()
    }

    fn queue_pane(&self) -> Element<'_, Message> {
        let queue = jobs::queue(&self.lineup(), self.active, self.paused, &self.theme);

        container(queue.map(Message::Jobs))
            .width(Fill)
            .height(Fill)
            .padding([12, 14])
            .style(theme::container::rail)
            .into()
    }
}

/// The rail row's one-word job status, `remuxing · 62%`, `done · 5.9 GiB`
fn job_status(job: &JobState) -> (String, fn(&Theme) -> text::Style) {
    match job {
        JobState::Queued => ("queued".to_owned(), theme::text::dim),
        JobState::Running {
            cancelling: true, ..
        } => ("cancelling…".to_owned(), theme::text::dim),
        JobState::Running { run, progress, .. } => {
            let in_place = run.spec.in_place();
            let verb = if in_place { "applying" } else { "remuxing" };
            let line = match progress {
                // mkvpropedit reports no progress
                None if in_place => "applying…".to_owned(),
                None => "starting…".to_owned(),
                Some(p) => format!("{verb} · {:.0}%", p * 100.0),
            };
            (line, theme::text::dim)
        }
        JobState::Done { report, .. } => {
            let mut line = match report.outcome {
                JobOutcome::Success => "done".to_owned(),
                JobOutcome::SuccessWithWarnings => "done · with warnings".to_owned(),
            };
            if let Some(size) = report.output.as_ref().and_then(|o| o.container.size_bytes) {
                line.push_str(&format!(" · {}", format_size(size)));
            }
            (line, |t: &Theme| text::Style {
                color: Some(t.success),
            })
        }
        JobState::Failed { .. } => ("failed".to_owned(), theme::text::danger),
    }
}

/// Take a running job's `Run` out of the file for its report, with how
/// long it ran
fn end_run(file: &mut FileEntry) -> Option<(Run, Duration)> {
    match file.job.take() {
        Some(JobState::Running { run, started, .. }) => Some((run, started.elapsed())),
        other => {
            file.job = other;
            None
        }
    }
}

/// Show `target` in the file manager
fn reveal(target: &Path) {
    let folder = target.parent().unwrap_or(target);
    let mut cmd;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd = std::process::Command::new("explorer");
        if target.is_file() {
            // one token: explorer splits `/select,` from the path itself
            cmd.raw_arg(format!("/select,\"{}\"", target.display()));
        } else {
            cmd.arg(folder);
        }
    }

    #[cfg(target_os = "macos")]
    {
        cmd = std::process::Command::new("open");
        if target.is_file() {
            cmd.arg("-R").arg(target);
        } else {
            cmd.arg(folder);
        }
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        cmd = std::process::Command::new("xdg-open");
        cmd.arg(folder);
    }

    // waited for on a thread so the child is reaped
    std::thread::spawn(move || {
        let _ = cmd.status();
    });
}

/// Ask a running job to stop and clean up
fn cancel(file: &mut FileEntry) {
    if let Some(JobState::Running {
        canceller: Some(canceller),
        cancelling,
        ..
    }) = &mut file.job
    {
        canceller.cancel();
        *cancelling = true;
    }
}

/// The active file's edits, while no job holds them
fn editing(
    files: &mut Files,
    active: Option<FileId>,
) -> Option<(&mut Vec<MediaInfo>, &mut Edits, &mut remux::Plan)> {
    let file = files.get_mut(active?)?;
    if file.job.is_some() {
        return None;
    }

    match &mut file.probe {
        Probe::Ready {
            sources,
            edits,
            plan,
        } => Some((sources, edits, plan)),
        _ => None,
    }
}

/// Once the job finishes the output now exists so the plan's validation is stale
fn refresh_plan(file: &mut FileEntry) {
    if let Probe::Ready {
        sources,
        edits,
        plan,
    } = &mut file.probe
    {
        replan(sources, edits, plan);
    }
}

/// Recompute a file's plan after anything changed. In-place consent is
/// dropped the moment the edits stop qualifying for it, so the spec never
/// carries an impossible in-place request and the jobs pane only offers
/// the toggle while it can actually run
fn replan(sources: &[MediaInfo], edits: &mut Edits, plan: &mut remux::Plan) {
    if edits.spec.in_place() && !remux::in_place_possible(&edits.spec, sources) {
        edits.set_in_place(false);
    }

    *plan = remux::plan(&edits.spec, sources);
}

/// Drive one job as a stream of messages: the canceller first, events as
/// they come, then the report
fn run_job(tools: Tools, spec: remux::RemuxSpec, id: FileId) -> Task<Message> {
    Task::stream(iced::stream::channel(16, async move |mut out| {
        let mut job = remux::run(&tools, &spec);
        let started = Message::Job(id, JobUpdate::Started(job.canceller()));
        let _ = out.send(started).await;

        while let Some(event) = job.events.recv().await {
            let _ = out.send(Message::Job(id, JobUpdate::Event(event))).await;
        }

        let update = match job.wait().await {
            Ok(report) => JobUpdate::Finished(Arc::new(report)),
            Err(e) => JobUpdate::Failed(Arc::new(e)),
        };
        let _ = out.send(Message::Job(id, update)).await;
    }))
}

/// Walk `dirs` on a blocking thread, streaming each directory's videos as
/// they are found. Dropping the stream (e.g. the app exiting) ends the
/// walk at the next directory
fn walk(dirs: Vec<PathBuf>) -> Task<Message> {
    let (tx, rx) = mpsc::channel(8);
    tokio::task::spawn_blocking(move || {
        files::find_videos(
            &dirs,
            |batch| tx.blocking_send(batch).is_ok(),
            || tx.is_closed(),
        );
    });

    Task::stream(stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|batch| (batch, rx))
    }))
    .map(Message::Found)
}

/// The split ratios that keep every pane at its floor in a window `width`
/// wide: `files` splits files | rest, `workbench` splits workbench | jobs.
/// A range is left alone when the window is too narrow to honour it
fn clamp_ratios(width: f32, files: f32, workbench: f32) -> (f32, f32) {
    let clamp = |ratio: f32, lo: f32, hi: f32| if lo <= hi { ratio.clamp(lo, hi) } else { ratio };

    let files = clamp(
        files,
        RAIL_MIN_WIDTH / width,
        1.0 - (WORKBENCH_MIN_WIDTH + RAIL_MIN_WIDTH + 2.0 * PANE_SPACING) / width,
    );
    let rest = (1.0 - files) * width - PANE_SPACING;
    let workbench = clamp(
        workbench,
        WORKBENCH_MIN_WIDTH / rest,
        1.0 - RAIL_MIN_WIDTH / rest,
    );

    (files, workbench)
}

/// The add-files dialog, owned by `parent`
fn pick_files(parent: &dyn Window) -> impl Future<Output = Vec<PathBuf>> + Send + use<> {
    let picked = rfd::AsyncFileDialog::new()
        .set_title("Add files")
        .add_filter("Media files", &files::media_extensions())
        .add_filter("Video files", files::VIDEO_EXTENSIONS)
        .add_filter("All files", &["*"])
        .set_parent(parent)
        .pick_files();

    async move {
        picked
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|h| h.path().to_owned())
            .collect()
    }
}

/// A section's `+` dialog, owned by `parent`
fn pick_extra(
    parent: &dyn Window,
    kind: remux::TrackKind,
) -> impl Future<Output = Vec<PathBuf>> + Send + use<> {
    let mut label = kind.to_string();
    label[..1].make_ascii_uppercase();
    let picked = rfd::AsyncFileDialog::new()
        .set_title(format!("Add {kind} tracks"))
        .add_filter(format!("{label} files"), &files::extensions(kind))
        .add_filter("All files", &["*"])
        .set_parent(parent)
        .pick_files();

    async move {
        picked
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|h| h.path().to_owned())
            .collect()
    }
}

/// The save dialog for a job's output path, owned by `parent` and
/// starting from `current`
fn pick_output(
    parent: &dyn Window,
    current: &Path,
) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_title("Save remux as")
        .add_filter("Matroska / WebM", &["mkv", "mka", "mks", "webm"])
        .add_filter("All files", &["*"])
        .set_parent(parent);

    if let Some(dir) = current.parent() {
        dialog = dialog.set_directory(dir);
    }

    if let Some(name) = current.file_name() {
        dialog = dialog.set_file_name(name.to_string_lossy());
    }

    let picked = dialog.save_file();
    async move { picked.await.map(|h| h.path().to_owned()) }
}

/// "8 tracks · 3:08:36 · 31.9 GiB", with whatever the probe knew
fn summary(info: &MediaInfo) -> String {
    let c = &info.container;
    let tracks = match info.tracks.len() {
        1 => "1 track".to_owned(),
        n => format!("{n} tracks"),
    };
    [
        Some(tracks),
        c.duration_secs.map(format_duration),
        c.size_bytes.map(format_size),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use super::*;

    /// Pane widths in pixels for a pair of ratios, as the grid lays them out
    fn widths(width: f32, files: f32, workbench: f32) -> (f32, f32, f32) {
        let files_px = files * width;
        let rest = width - files_px - PANE_SPACING;
        let workbench_px = workbench * rest;
        (files_px, workbench_px, rest - workbench_px - PANE_SPACING)
    }

    #[test]
    fn default_split_is_left_alone() {
        assert_eq!(clamp_ratios(1440.0, 0.2, 0.75), (0.2, 0.75));
    }

    #[test]
    fn workbench_keeps_its_floor() {
        // the files rail dragged wide
        let (f, w) = clamp_ratios(1440.0, 0.6, 2.0 / 3.0);
        let (files, workbench, jobs) = widths(1440.0, f, w);
        assert!(
            workbench >= WORKBENCH_MIN_WIDTH - 0.5,
            "workbench {workbench}"
        );
        assert!(jobs >= RAIL_MIN_WIDTH - 0.5, "jobs {jobs}");
        assert!(files < 0.6 * 1440.0, "the files rail gave way");

        // the jobs rail dragged wide
        let (f, w) = clamp_ratios(1440.0, 0.25, 0.2);
        let (_, workbench, _) = widths(1440.0, f, w);
        assert!(
            workbench >= WORKBENCH_MIN_WIDTH - 0.5,
            "workbench {workbench}"
        );

        // the window shrunk with wide rails
        let (f, w) = clamp_ratios(MIN_WINDOW_SIZE.width, 0.4, 0.5);
        let (files, workbench, jobs) = widths(MIN_WINDOW_SIZE.width, f, w);
        assert!(
            workbench >= WORKBENCH_MIN_WIDTH - 0.5,
            "workbench {workbench}"
        );
        assert!(files >= RAIL_MIN_WIDTH - 0.5 && jobs >= RAIL_MIN_WIDTH - 0.5);
    }

    #[test]
    fn too_narrow_a_window_is_left_to_the_grid() {
        // nothing fits: the ratios pass through and the grid's min_size rules
        assert_eq!(clamp_ratios(600.0, 0.3, 0.5), (0.3, 0.5));
    }

    fn audio(index: u32) -> remuxkit_core::probe::Track {
        use remuxkit_core::probe::{AudioTrack, SpatialAudio, Track, TrackCommon};

        Track::Audio(AudioTrack {
            common: TrackCommon {
                index,
                codec: "test".to_owned(),
                codec_id: None,
                language: None,
                language_ietf: None,
                title: None,
                default: false,
                forced: false,
                hearing_impaired: false,
                visual_impaired: false,
                commentary: false,
                original: false,
                text_descriptions: false,
                duration_secs: None,
                bit_rate: None,
                size_bytes: None,
                uid: None,
            },
            channels: None,
            channel_layout: None,
            sample_rate: None,
            profile: None,
            commercial: None,
            spatial: SpatialAudio::None,
        })
    }

    #[test]
    fn replan_drops_impossible_in_place_consent() {
        let info = MediaInfo {
            attachments: Vec::new(),
            container: remuxkit_core::probe::ContainerInfo {
                format: Some("matroska,webm".to_owned()),
                ..Default::default()
            },
            tracks: vec![audio(0), audio(1)],
        };
        let mut edits = Edits::new(remux::RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv"));
        let mut plan = remux::plan(&edits.spec, from_ref(&info));

        // consent with a qualifying edit stands
        edits
            .spec
            .track_mut(remux::TrackRef::input(1))
            .unwrap()
            .forced = Some(true);
        edits.set_in_place(true);
        replan(from_ref(&info), &mut edits, &mut plan);
        assert!(edits.spec.in_place());
        assert!(plan.errors.is_empty(), "got: {:?}", plan.errors);

        // dropping a track disqualifies: consent is withdrawn and the
        // plan falls back to a staged remux
        edits
            .spec
            .select_tracks(&[remux::TrackRef::input(0)])
            .unwrap();
        replan(from_ref(&info), &mut edits, &mut plan);
        assert!(!edits.spec.in_place());
        assert_eq!(edits.spec.target(), Path::new("out.mkv"));
        assert!(plan.errors.is_empty(), "got: {:?}", plan.errors);

        // qualifying again does not silently re-enable consent
        edits.spec.tracks = remux::RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv").tracks;
        edits
            .spec
            .track_mut(remux::TrackRef::input(1))
            .unwrap()
            .forced = Some(true);
        replan(from_ref(&info), &mut edits, &mut plan);
        assert!(remux::in_place_possible(&edits.spec, from_ref(&info)));
        assert!(!edits.spec.in_place());
    }

    #[test]
    fn the_lineup_leads_with_the_running_job() {
        let mut app = App::new(Tools::default());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: Vec::new(),
        };
        let (second, _) = app.files.open("b.mkv".into());
        let (running, _) = app.files.open("a.mkv".into());
        let (first, _) = app.files.open("c.mkv".into());
        app.files.get_mut(running).unwrap().job = Some(JobState::Running {
            run: Run {
                spec: remux::RemuxSpec::keeping_all(&info, "a.mkv", "out.mkv"),
                warnings: Vec::new(),
            },
            progress: None,
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });
        for id in [first, second] {
            app.files.get_mut(id).unwrap().job = Some(JobState::Queued);
            app.queue.push_back(id);
        }

        let lineup: Vec<FileId> = app.lineup().iter().map(|f| f.id).collect();
        assert_eq!(lineup, [running, first, second]);
    }

    #[test]
    fn removing_a_file_leaves_the_queue_and_moves_the_selection() {
        let mut app = App::new(Tools::default());
        let (a, _) = app.files.open("a.mkv".into());
        let (b, _) = app.files.open("b.mkv".into());
        let (c, _) = app.files.open("c.mkv".into());
        app.files.get_mut(b).unwrap().job = Some(JobState::Queued);
        app.queue.push_back(b);
        app.active = Some(b);

        let _ = app.handle(Message::Remove(b));
        assert!(app.files.get(b).is_none());
        assert!(app.queue.is_empty());
        assert_eq!(app.active, Some(c), "the next file takes over");

        let _ = app.handle(Message::Remove(c));
        assert_eq!(app.active, Some(a), "at the end, the previous one");
        assert!(app.files.open("b.mkv".into()).1, "the path is free again");
    }

    #[test]
    fn a_running_file_stays_on_the_rail() {
        let mut app = App::new(Tools::default());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: Vec::new(),
        };
        let (id, _) = app.files.open("a.mkv".into());
        app.files.get_mut(id).unwrap().job = Some(JobState::Running {
            run: Run {
                spec: remux::RemuxSpec::keeping_all(&info, "a.mkv", "out.mkv"),
                warnings: Vec::new(),
            },
            progress: None,
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });

        let _ = app.handle(Message::Remove(id));
        assert!(app.files.get(id).is_some());
    }

    #[test]
    fn a_dragged_queue_row_takes_its_new_place() {
        let mut app = App::new(Tools::default());
        let ids: Vec<FileId> = ["a.mkv", "b.mkv", "c.mkv"]
            .map(|name| app.files.open(name.into()).0)
            .to_vec();
        for id in &ids {
            app.files.get_mut(*id).unwrap().job = Some(JobState::Queued);
            app.queue.push_back(*id);
        }
        let (a, b, c) = (ids[0], ids[1], ids[2]);

        let _ = app.handle(Message::Jobs(jobs::Message::Move(c, 0)));
        assert_eq!(app.queue, [c, a, b]);
        let _ = app.handle(Message::Jobs(jobs::Message::Move(a, 9)));
        assert_eq!(app.queue, [c, b, a], "past the end lands last");
    }

    #[test]
    fn a_paused_queue_holds_its_head() {
        let mut app = App::new(Tools::default());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: Vec::new(),
        };
        let (id, _) = app.files.open("a.mkv".into());
        let file = app.files.get_mut(id).unwrap();
        file.probe = Probe::ready(info, Path::new("a.mkv"));
        file.job = Some(JobState::Queued);
        app.queue.push_back(id);

        app.paused = true;
        let _ = app.pump();
        assert!(matches!(
            app.files.get(id).unwrap().job,
            Some(JobState::Queued)
        ));
        assert_eq!(app.queue.len(), 1);

        let _ = app.handle(Message::Jobs(jobs::Message::Pause(false)));
        assert!(matches!(
            app.files.get(id).unwrap().job,
            Some(JobState::Running { .. })
        ));
        assert!(app.queue.is_empty());
    }

    #[test]
    fn the_queue_pane_opens_with_the_lineup_and_closes_after() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        app.active = Some(id);
        assert!(app.pane_of(Pane::Queue).is_none());

        app.files.get_mut(id).unwrap().job = Some(JobState::Queued);
        app.queue.push_back(id);
        let _ = app.update(Message::Tick);
        assert!(app.pane_of(Pane::Queue).is_some());

        let _ = app.update(Message::Jobs(jobs::Message::Dequeue));
        assert!(app.pane_of(Pane::Queue).is_none());
        assert!(app.pane_of(Pane::Jobs).is_some());
    }

    #[test]
    fn closing_stops_the_running_job_and_drops_the_queue() {
        let bogus = Tools {
            ffprobe: "definitely-not-a-real-ffprobe".into(),
            ..Default::default()
        };
        let mut app = App::new(bogus.clone());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: Vec::new(),
        };
        let spec = remux::RemuxSpec::keeping_all(&info, "a.mkv", "out.mkv");
        let (running, _) = app.files.open("a.mkv".into());
        let (queued, _) = app.files.open("b.mkv".into());
        app.files.get_mut(running).unwrap().job = Some(JobState::Running {
            run: Run {
                spec: spec.clone(),
                warnings: Vec::new(),
            },
            progress: None,
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });
        app.files.get_mut(queued).unwrap().job = Some(JobState::Queued);
        app.queue.push_back(queued);

        let _ = app.handle(Message::CloseRequested);
        assert!(app.closing);
        assert!(app.queue.is_empty());
        assert!(
            app.files.get(queued).unwrap().job.is_none(),
            "a queued job never touched the disk: nothing to wait for"
        );

        // the driver came up after the close: it is told to stop at once
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let job = {
            let _rt = rt.enter();
            remux::run(&bogus, &spec)
        };
        let _ = app.handle(Message::Job(running, JobUpdate::Started(job.canceller())));
        assert!(matches!(
            app.files.get(running).unwrap().job,
            Some(JobState::Running {
                cancelling: true,
                ..
            })
        ));
    }

    #[test]
    fn an_in_place_finish_keeps_its_run_while_the_source_is_reprobed() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: Vec::new(),
        };
        let mut spec = remux::RemuxSpec::keeping_all(&info, "a.mkv", "out.mkv");
        spec.destination = remux::Destination::InPlace;
        let file = app.files.get_mut(id).unwrap();
        file.probe = Probe::ready(info, Path::new("a.mkv"));
        file.job = Some(JobState::Running {
            run: Run {
                spec,
                warnings: vec!["boo".to_owned()],
            },
            progress: None,
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });

        let report = Arc::new(remux::JobReport {
            outcome: JobOutcome::Success,
            verification: remux::Verification::Clean,
            output: None,
        });
        let _ = app.handle(Message::Job(id, JobUpdate::Finished(report)));

        let file = app.files.get(id).unwrap();
        assert!(
            matches!(file.probe, Probe::Pending),
            "the edited source is probed afresh"
        );
        assert!(
            matches!(
                &file.job,
                Some(JobState::Done { run, .. }) if run.spec.in_place() && run.warnings == ["boo"]
            ),
            "the report still describes what ran: {:?}",
            file.job
        );

        let _ = app.handle(Message::Jobs(jobs::Message::EditAsNew));
        assert!(
            app.files.get(id).unwrap().job.is_some(),
            "only the active file leaves its report"
        );
        app.active = Some(id);
        let _ = app.handle(Message::Jobs(jobs::Message::EditAsNew));
        assert!(app.files.get(id).unwrap().job.is_none());
    }

    #[test]
    fn a_file_with_a_job_takes_no_edits() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        app.active = Some(id);
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0), audio(1)],
        };
        let file = app.files.get_mut(id).unwrap();
        file.probe = Probe::ready(info, Path::new("a.mkv"));
        file.job = Some(JobState::Queued);

        let kept = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready { edits, .. } => edits.spec.tracks.len(),
            _ => unreachable!(),
        };
        let exclude = Message::Workbench(workbench::Message::ExcludeAll(remux::TrackKind::Audio));
        let _ = app.handle(exclude.clone());
        assert_eq!(kept(&app), 2, "queued: the spec is what will run");

        app.files.get_mut(id).unwrap().job = None;
        let _ = app.handle(exclude);
        assert_eq!(kept(&app), 0, "editing again once nothing holds the file");
    }

    #[test]
    fn remux_waits_for_a_probing_pick() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0)],
        };
        app.files.get_mut(id).unwrap().probe = Probe::ready(info, Path::new("a.mkv"));
        app.active = Some(id);
        let kind = remux::TrackKind::Audio;

        // a pick still probing holds the job back
        app.files.get_mut(id).unwrap().picks.push(Pick {
            kind,
            path: "x.ac3".into(),
            failure: None,
        });
        let _ = app.handle(Message::Jobs(jobs::Message::Remux));
        assert!(app.files.get(id).unwrap().job.is_none());
        assert!(app.queue.is_empty());

        // a failed one is resolved: it only strips, never blocks
        app.files.get_mut(id).unwrap().picks[0].failure = Some(PickFailure::NoTracks);
        let _ = app.handle(Message::Jobs(jobs::Message::Remux));
        assert!(matches!(
            app.files.get(id).unwrap().job,
            Some(JobState::Queued | JobState::Running { .. })
        ));
    }

    #[test]
    fn a_probe_landing_after_the_job_starts_changes_nothing() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0)],
        };
        app.files.get_mut(id).unwrap().probe = Probe::ready(info.clone(), Path::new("a.mkv"));
        app.files.get_mut(id).unwrap().job = Some(JobState::Queued);

        let _ = app.handle(Message::ExtraProbed(
            id,
            remux::TrackKind::Audio,
            "x.ac3".into(),
            Ok(info),
        ));
        let file = app.files.get(id).unwrap();
        assert!(file.picks.is_empty());
        let Probe::Ready { sources, edits, .. } = &file.probe else {
            unreachable!()
        };
        assert_eq!(
            (sources.len(), edits.spec.extras.len()),
            (1, 0),
            "nothing changed under the job"
        );
    }

    #[test]
    fn a_successful_repick_clears_the_old_strip() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0)],
        };
        app.files.get_mut(id).unwrap().probe = Probe::ready(info, Path::new("a.mkv"));
        let kind = remux::TrackKind::Audio;

        // x.ac3 became a source through an earlier probe…
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0)],
        };
        let _ = app.handle(Message::ExtraProbed(id, kind, "x.ac3".into(), Ok(extra)));
        // …but an old failed pick of it still shows a strip
        app.files.get_mut(id).unwrap().picks.push(Pick {
            kind,
            path: "x.ac3".into(),
            failure: Some(PickFailure::NoTracks),
        });

        let _ = app.handle(Message::ExtraPicked(id, kind, vec!["x.ac3".into()]));
        assert!(
            app.files.get(id).unwrap().picks.is_empty(),
            "the borrow clears the stale strip"
        );
    }

    #[test]
    fn a_probed_extra_joins_the_active_file() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0), audio(1)],
        };
        app.files.get_mut(id).unwrap().probe = Probe::ready(info, Path::new("a.mkv"));
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0)],
        };
        let probed = |r| Message::ExtraProbed(id, remux::TrackKind::Audio, "x.ac3".into(), r);
        let borrowed = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready {
                sources,
                edits,
                plan,
            } => (
                sources.len(),
                edits.spec.extras.len(),
                plan.changes
                    .iter()
                    .filter(|c| matches!(c, remux::Change::Add { .. }))
                    .count(),
            ),
            _ => unreachable!(),
        };

        let _ = app.handle(probed(Ok(extra.clone())));
        assert_eq!(borrowed(&app), (2, 1, 1));

        app.files.get_mut(id).unwrap().job = Some(JobState::Queued);
        let _ = app.handle(probed(Ok(extra)));
        assert_eq!(
            borrowed(&app),
            (2, 1, 1),
            "a file with a job takes no extras"
        );
    }

    #[test]
    fn a_failed_pick_stays_until_dismissed_or_picked_again() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0)],
        };
        app.files.get_mut(id).unwrap().probe = Probe::ready(info, Path::new("a.mkv"));
        app.active = Some(id);
        let kind = remux::TrackKind::Subtitle;
        let picked = |paths: &[&str]| {
            Message::ExtraPicked(id, kind, paths.iter().map(PathBuf::from).collect())
        };
        let failed = |path: &str| {
            let error = Error::Probe {
                path: path.into(),
                source: remuxkit_core::error::ProbeError::Spawn(std::io::Error::other("boom")),
            };
            Message::ExtraProbed(id, kind, path.into(), Err(Arc::new(error)))
        };
        let picks = |app: &App| -> Vec<(String, bool)> {
            let file = app.files.get(id).unwrap();
            file.picks
                .iter()
                .map(|p| (p.path.display().to_string(), p.failure.is_some()))
                .collect()
        };

        let _ = app.handle(picked(&["x.srt", "y.srt"]));
        assert_eq!(
            picks(&app),
            [("x.srt".to_owned(), false), ("y.srt".to_owned(), false)],
            "both probing"
        );

        let _ = app.handle(failed("x.srt"));
        let _ = app.handle(failed("y.srt"));
        assert_eq!(
            picks(&app),
            [("x.srt".to_owned(), true), ("y.srt".to_owned(), true)]
        );

        let _ = app.handle(picked(&["y.srt"]));
        assert_eq!(
            picks(&app),
            [("x.srt".to_owned(), true), ("y.srt".to_owned(), false)],
            "picked again: probing, its failure gone"
        );

        let _ = app.handle(Message::Workbench(workbench::Message::Dismiss(
            kind,
            "x.srt".into(),
        )));
        assert_eq!(picks(&app), [("y.srt".to_owned(), false)], "dismissed");
    }

    #[test]
    fn a_file_without_the_class_is_refused_with_a_reason() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0)],
        };
        app.files.get_mut(id).unwrap().probe = Probe::ready(info.clone(), Path::new("a.mkv"));
        let kind = remux::TrackKind::Subtitle;
        let strips = |app: &App| -> Vec<String> {
            let file = app.files.get(id).unwrap();
            file.picks
                .iter()
                .map(|p| {
                    let reason = p.failure.as_ref().map(|f| f.reason(p.kind, &p.path));
                    format!("{} · {}", p.path.display(), reason.unwrap_or_default())
                })
                .collect()
        };

        // the input itself, for a class it has none of
        let _ = app.handle(Message::ExtraPicked(id, kind, vec!["a.mkv".into()]));
        assert_eq!(strips(&app), ["a.mkv · no subtitle tracks"]);

        // a probed extra with none of the class
        let _ = app.handle(Message::ExtraProbed(id, kind, "x.mkv".into(), Ok(info)));
        assert_eq!(
            strips(&app),
            ["a.mkv · no subtitle tracks", "x.mkv · no subtitle tracks"]
        );
        let Probe::Ready { sources, edits, .. } = &app.files.get(id).unwrap().probe else {
            unreachable!()
        };
        assert_eq!(
            (sources.len(), edits.spec.extras.len()),
            (1, 0),
            "never became a source"
        );
    }
}
