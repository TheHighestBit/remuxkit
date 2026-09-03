use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::futures::{SinkExt, stream};
use iced::widget::pane_grid;
use iced::window::Window;
use iced::{Task, window};
use remuxkit_core::error::Error;
use remuxkit_core::job::{JobError, JobEvent};
use remuxkit_core::probe::{self, MediaInfo};
use remuxkit_core::remux;
use remuxkit_core::tools::Tools;
use tokio::sync::mpsc;

use super::dialogs::{pick_attachments, pick_extra, pick_files, pick_output};
use super::{App, JobUpdate, Message};
use crate::covers::{self, CoverKey};
use crate::files::{
    self, Edits, FileEntry, FileId, Files, JobState, Pick, PickFailure, Probe, Run,
};
use crate::jobs;
use crate::workbench;

impl App {
    pub(super) fn handle(&mut self, message: Message) -> Task<Message> {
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
                if self.active == Some(id) {
                    return self.load_covers(id);
                }

                Task::none()
            }
            Message::Select(id) => {
                self.active = Some(id);
                self.load_covers(id)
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
            Message::Workbench(workbench::Message::Add(kind)) => self.pick_for_active(
                move |parent| pick_extra(parent, kind),
                move |id, paths| Message::ExtraPicked(id, kind, paths),
            ),
            Message::Workbench(workbench::Message::AddAttachment) => {
                self.pick_for_active(pick_attachments, Message::AttachmentsPicked)
            }
            Message::AttachmentsPicked(id, paths) => {
                self.dialog_open = false;
                if let Some((sources, edits, plan)) = editing(&mut self.files, Some(id)) {
                    for path in paths {
                        workbench::attach(edits, sources, path);
                    }
                    replan(sources, edits, plan);
                }

                self.load_covers(id)
            }
            Message::CoverLoaded(key, cover) => {
                self.covers.insert(key, cover);
                Task::none()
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

    /// A file dialog parented to the window, one at a time and only while
    /// the active file takes edits; `picked` carries the paths back, none
    /// when the user cancels
    fn pick_for_active<F>(
        &mut self,
        dialog: impl Fn(&dyn Window) -> F + Clone + Send + 'static,
        picked: impl Fn(FileId, Vec<PathBuf>) -> Message + Clone + Send + 'static,
    ) -> Task<Message>
    where
        F: Future<Output = Vec<PathBuf>> + Send + 'static,
    {
        if self.dialog_open || editing(&mut self.files, self.active).is_none() {
            return Task::none();
        }
        let Some(id) = self.active else {
            return Task::none();
        };

        self.dialog_open = true;
        window::latest().then(move |window| {
            let picked = picked.clone();
            let picked = move |paths| picked(id, paths);
            match window {
                Some(window) => window::run(window, dialog.clone())
                    .then(move |paths| Task::perform(paths, picked.clone())),
                None => Task::done(picked(Vec::new())),
            }
        })
    }

    /// Decode the covers the file's rows show, those not claimed before.
    /// An input's is extracted first, an attached image is read as picked
    fn load_covers(&mut self, id: FileId) -> Task<Message> {
        let Some(file) = self.files.get(id) else {
            return Task::none();
        };
        let Probe::Ready { sources, edits, .. } = &file.probe else {
            return Task::none();
        };

        let dir = self.covers.dir().map(Path::to_owned);
        let mut tasks = Vec::new();
        for a in &sources[0].attachments {
            let (Some(key), Some(dir)) = (covers::key_for(&sources[0], a), &dir) else {
                continue;
            };
            if !self.covers.claim(key.clone()) {
                continue;
            }

            let tools = self.tools.clone();
            let input = file.path.clone();
            let id = a.id;
            let dest = match &key {
                CoverKey::Uid(uid) => dir.join(uid.to_string()),
                CoverKey::File(path) => path.clone(),
            };

            tasks.push(Task::perform(
                async move {
                    tools.extract_attachment(&input, id, &dest).await.ok()?;
                    covers::load(dest).await
                },
                move |cover| Message::CoverLoaded(key.clone(), cover),
            ));
        }

        for (path, name) in edits.spec.attached_files() {
            let Some(key) = covers::attached_key(path, name) else {
                continue;
            };
            if !self.covers.claim(key.clone()) {
                continue;
            }

            tasks.push(Task::perform(covers::load(path.to_owned()), move |cover| {
                Message::CoverLoaded(key.clone(), cover)
            }));
        }

        Task::batch(tasks)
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

    /// Open user-given paths: files are opened, directories are walked in
    /// the background and stream back as [`Message::Found`] batches
    pub(super) fn open_all(&mut self, paths: Vec<PathBuf>) -> Task<Message> {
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

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use remuxkit_core::job::JobOutcome;

    use super::*;
    use crate::app::panes::Pane;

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

    /// A PNG signature and IHDR chunk, all `cover_name` reads
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend(13u32.to_be_bytes());
        bytes.extend(b"IHDR");
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0]);
        bytes
    }

    #[test]
    fn the_active_file_gets_its_covers_loaded() {
        use remuxkit_core::probe::Attachment;

        let mut app = App::new(Tools::default());
        let (a, _) = app.files.open("a.mkv".into());
        let (b, _) = app.files.open("b.mkv".into());
        let cover = |uid| Attachment {
            id: 1,
            filename: Some("cover.png".to_owned()),
            mimetype: Some("image/png".to_owned()),
            size: Some(861),
            description: None,
            uid: Some(uid),
        };
        let info = |uid| MediaInfo {
            attachments: vec![cover(uid)],
            container: remuxkit_core::probe::ContainerInfo {
                format: Some("matroska,webm".to_owned()),
                ..Default::default()
            },
            tracks: vec![audio(0)],
        };

        // the active file's probe starts the load
        app.active = Some(a);
        let _ = app.handle(Message::Probed(a, Ok(info(10))));
        assert!(!app.covers.claim(CoverKey::Uid(10)));

        // a file probed in the background waits for its turn
        let _ = app.handle(Message::Probed(b, Ok(info(20))));
        assert!(app.covers.claim(CoverKey::Uid(20)), "not yet");
        app.covers.insert(CoverKey::Uid(20), None);

        let _ = app.handle(Message::Select(b));
        assert!(!app.covers.claim(CoverKey::Uid(20)));
    }

    #[test]
    fn picked_attachments_join_the_active_file() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![audio(0)],
        };
        app.files.get_mut(id).unwrap().probe = Probe::ready(info, Path::new("a.mkv"));
        app.dialog_open = true;
        let attached = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready { edits, plan, .. } => (
                edits.spec.attached_files().count(),
                plan.changes
                    .iter()
                    .filter(|c| matches!(c, remux::Change::Attach { .. }))
                    .count(),
            ),
            _ => unreachable!(),
        };

        let picked = vec!["x.ttf".into(), "x.ttf".into()];
        let _ = app.handle(Message::AttachmentsPicked(id, picked));
        assert!(!app.dialog_open);
        assert_eq!(attached(&app), (1, 1), "a file picked twice attaches once");
        assert!(
            app.covers.claim(CoverKey::File("x.ttf".into())),
            "a font is no cover"
        );

        // a picked image is decoded for its row
        let dir = tempfile::tempdir().unwrap();
        let art = dir.path().join("art.png");
        std::fs::write(&art, png_header(200, 300)).unwrap();
        let _ = app.handle(Message::AttachmentsPicked(id, vec![art.clone()]));
        assert_eq!(attached(&app), (2, 2));
        assert!(!app.covers.claim(CoverKey::File(art)), "claimed on pick");

        app.files.get_mut(id).unwrap().job = Some(JobState::Queued);
        let _ = app.handle(Message::AttachmentsPicked(id, vec!["y.ttf".into()]));
        assert_eq!(
            attached(&app),
            (2, 2),
            "a file with a job takes no attachments"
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
