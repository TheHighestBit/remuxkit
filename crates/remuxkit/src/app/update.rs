use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::futures::{SinkExt, stream};
use iced::widget::pane_grid;
use iced::window::Window;
use iced::{Task, window};
use remuxkit_core::chapter_file::{self, ChapterFile, ChapterFileError};
use remuxkit_core::error::Error;
use remuxkit_core::job::{self, JobError, JobEvent};
use remuxkit_core::probe::{self, MediaInfo};
use remuxkit_core::tools::Tools;
use remuxkit_core::{plan, spec};
use tokio::sync::mpsc;

use super::dialogs::{
    confirm_quit, pick_attachments, pick_chapter_file, pick_extra, pick_extract, pick_files,
    pick_folders, pick_hdr_file, pick_output, tell_of_nothing,
};
use super::rail::ADD_FILES;
use super::{App, JobUpdate, Message, Origin, Page, Shown};
use crate::bulk;
use crate::covers;
use crate::files::{
    self, EditableSession, FileEntry, FileId, Files, JobState, Pick, PickFailure, Probe, Run,
    Standing,
};
use crate::focus::{Area, Focus, RAIL};
use crate::jobs;
use crate::licences;
use crate::track_details;
use crate::workbench;

impl App {
    pub(super) fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Key(press, captured) => self.on_key(press, captured),
            Message::KeyAmongStops(key, modifiers, stops) => {
                self.on_key_among_stops(key, modifiers, stops)
            }
            Message::Pressed => self.on_press(),
            Message::Placed(found) => self.on_placed(found),
            Message::EnterProcessing(stops) => self.on_enter_processing(stops),
            Message::OpenLicences => self.open_page(Page::Licences(licences::State::default())),
            Message::OpenKeybinds => self.open_page(Page::Keybinds),
            Message::Licences(licences::Message::Close)
            | Message::CloseKeybinds
            | Message::TrackDetails(track_details::Message::Close) => self.close_page(),
            Message::Licences(message) => match &mut self.page {
                Some(Page::Licences(licences)) => licences.update(message).map(Message::Licences),
                _ => Task::none(),
            },
            Message::TrackDetails(message) => match &mut self.page {
                Some(Page::TrackDetails(page)) => page.update(message).map(Message::TrackDetails),
                _ => Task::none(),
            },
            Message::ParameterEditor(message) => self.on_parameter_editor(message),
            Message::EnterPage(stops) => self.on_enter_page(stops),
            Message::EnterSearch(stops) => self.on_enter_search(stops),
            Message::EnterSetName(stops) => self.on_enter_set_name(stops),
            Message::ToolsChecked(result) => {
                self.tools_check = Some(result);
                Task::none()
            }
            Message::SavedSets(held) => {
                match held {
                    Ok(sets) => {
                        self.saved_sets = sets;
                        self.saved_sets_problem = None;
                    }
                    Err(problem) => self.saved_sets_problem = Some(problem),
                }
                Task::none()
            }
            Message::DevicesSurveyed(devices, saved) => {
                self.on_devices_surveyed(devices, saved);
                Task::none()
            }
            Message::AddFiles => self.dialog(pick_files, Message::FilesPicked),
            Message::AddFolders => self.dialog(pick_folders, Message::FilesPicked),
            Message::FilesPicked(paths) => {
                self.dialog_open = false;
                self.open_all(paths, Origin::Picked)
            }
            Message::Found(paths) => self.open_files(paths, false),
            Message::FoundNothing(folders) => self.dialog(
                move |parent| tell_of_nothing(parent, &folders, "video files"),
                |()| Message::ToldOfNothing,
            ),
            Message::ToldOfNothing => {
                self.dialog_open = false;
                Task::none()
            }
            Message::DragOver(over) => {
                self.drag_over = over;
                Task::none()
            }
            Message::FileDropped(path) => {
                self.drag_over = false;
                self.open_all(vec![path], Origin::Other)
            }
            Message::Probing(id) => {
                if let Some(file) = self.files.get_mut(id)
                    && matches!(file.probe, Probe::Waiting)
                {
                    file.probe = Probe::Pending;
                }

                Task::none()
            }
            Message::Probed(id, result) => {
                if let Some(file) = self.files.get_mut(id) {
                    file.probe = match result {
                        Ok(info) => Probe::ready(info, &file.path),
                        Err(e) => Probe::Failed(e),
                    };
                }
                if self.shown.file() == Some(id) {
                    return self.load_covers(id);
                }

                Task::none()
            }
            Message::RailRow(id) => self.on_rail_row(id),
            Message::SelectAll => self.select_all(),
            Message::BackToSelection => self.show_selection(),
            Message::Bulk(message) => self.on_bulk(message),
            Message::Modifiers(modifiers) => self.on_modifiers(modifiers),
            Message::Select(id) => {
                // what was typed for many files is older than what is typed
                // in this one
                self.end_name(false);
                let from_many = self.shown == Shown::Selection;
                self.shown = Shown::File(id);
                self.bulk.start_ranges_at(id);
                let closed = self.close_page();
                let focused = match from_many {
                    true => self.focus_new_view(),
                    false => Task::none(),
                };
                Task::batch([closed, focused, self.load_covers(id)])
            }
            Message::Remove(id) => {
                let running = self
                    .files
                    .get(id)
                    .is_some_and(|f| matches!(f.job, Some(JobState::Running { .. })));
                if running {
                    return Task::none();
                }

                self.end_name(false);
                let mut closed = Task::none();
                let alone = self.bulk.remove(id);
                if let Some(alone) = alone.filter(|_| self.shown == Shown::Selection) {
                    closed = self.handle(Message::Select(alone));
                } else if self.shown.file() == Some(id) {
                    // the details are of the file's tracks
                    if matches!(self.page, Some(Page::TrackDetails(_))) {
                        closed = self.close_page();
                    }
                    // the next file takes over, or the previous one at the end
                    let ids: Vec<FileId> = self.files.iter().map(|f| f.id).collect();
                    let at = ids.iter().position(|i| *i == id);
                    let next = at.and_then(|at| {
                        ids.get(at + 1)
                            .or_else(|| at.checked_sub(1).and_then(|p| ids.get(p)))
                    });
                    self.shown = next.map_or(Shown::Nothing, |next| Shown::File(*next));
                }
                self.queue.retain(|q| *q != id);
                self.files.remove(id);
                // the gone list's place in the rail is `Keybinds`, so the
                // focus goes to the card that adds files instead
                if self.files.iter().next().is_none() && self.focus.holds(&RAIL) {
                    self.focus = Focus {
                        at: ADD_FILES,
                        area: Area::Rail,
                        place: 0,
                        ..self.focus.clone()
                    };
                }

                closed
            }
            Message::PaneResized(pane_grid::ResizeEvent { split, ratio }) => {
                self.panes.resize(split, ratio);
                if Some(split) == self.queue_split {
                    self.queue_ratio = ratio;
                }
                self.clamp_panes();
                Task::none()
            }
            Message::WindowOpened(id, width) => {
                self.width = width;
                self.clamp_panes();
                Task::batch([file_drags(id), quit_requests(id)])
            }
            Message::WindowResized(width) => {
                self.width = width;
                self.clamp_panes();
                Task::none()
            }
            Message::Workbench(workbench::Message::Add(kind)) => {
                let Some(input) = self.active_file().map(|file| file.path.clone()) else {
                    return Task::none();
                };

                self.pick_for_active(
                    move |parent| pick_extra(parent, kind, input.clone()),
                    move |id, paths| Message::ExtraPicked(id, kind, paths),
                )
            }
            Message::Workbench(workbench::Message::Details(track)) => {
                // the cursor goes to the row, as a press on its other
                // controls takes it there
                let pointed = self.move_table_cursor(workbench::Message::Details(track));
                Task::batch([pointed, self.open_details(track)])
            }
            Message::Workbench(workbench::Message::OpenParameterEditor(track)) => {
                self.open_parameter_editor(track)
            }
            Message::Workbench(workbench::Message::AddAttachment) => self.pick_for_active(
                |parent| pick_attachments(parent, "Attach files"),
                Message::AttachmentsPicked,
            ),
            Message::Workbench(workbench::Message::ChooseExtract(subject)) => {
                let Some((id, current)) = self.active_file().and_then(|f| match &f.probe {
                    Probe::Ready(session) => session
                        .edits()
                        .spec
                        .extracts
                        .iter()
                        .find(|e| e.subject() == subject)
                        .map(|e| (f.id, e.path().to_owned())),
                    _ => None,
                }) else {
                    return Task::none();
                };

                self.dialog(
                    move |parent| pick_extract(parent, &current, subject),
                    move |path| Message::ExtractPathChosen(id, subject, path),
                )
            }
            Message::ExtractPathChosen(id, subject, path) => {
                self.dialog_open = false;
                if let Some(path) = path
                    && let Some(session) = editing(&mut self.files, Some(id))
                {
                    session.edit(|context, edits| {
                        let mut written = Vec::new();
                        for n in 0..edits.spec.extracts.len() {
                            if edits.spec.extracts[n].subject() == subject {
                                let mut chosen = edits.spec.extracts[n].clone();
                                *chosen.path_mut() = path.clone();
                                chosen.normalise_path(&edits.spec, &context.sources);
                                written.extend(chosen.files(&edits.spec, &context.sources));
                                edits.spec.extracts[n] = chosen;
                            }
                        }
                        // the dialog asked about the files of this extraction
                        // alone. A VobSub track writes two
                        let existing = written.into_iter().filter(|p| p.exists());
                        edits.spec.replace.extend(existing);
                    });
                }
                Task::none()
            }
            Message::Workbench(workbench::Message::PickFile(track, purpose)) => {
                if editing(&mut self.files, self.shown.file()).is_none() {
                    return Task::none();
                }
                let Some(id) = self.shown.file() else {
                    return Task::none();
                };

                self.dialog(
                    move |parent| pick_hdr_file(parent, purpose),
                    move |path| Message::HdrFilePicked(id, track, purpose, path),
                )
            }
            Message::HdrFilePicked(id, track, purpose, path) => {
                self.dialog_open = false;
                let Some(path) = path else {
                    return Task::none();
                };
                let Some(session) = editing(&mut self.files, Some(id)) else {
                    return Task::none();
                };

                let picked = session.edit(|context, edits| {
                    // a file picked again is read again
                    context.files.remove(&path);
                    let edit = workbench::VideoEdit::FilePicked(purpose, path.clone());
                    let message = workbench::Message::VideoEdit(track, edit);
                    workbench::update(&mut self.workbench, edits, context, message)
                });
                let read = Task::perform(read_hdr_file(purpose, path.clone()), move |read| {
                    Message::HdrFileRead(id, track, path.clone(), read)
                });

                Task::batch([picked.map(Message::Workbench), read])
            }
            Message::HdrFileRead(id, track, path, read) => {
                match editing(&mut self.files, Some(id)) {
                    Some(session) => session
                        .edit(|context, edits| {
                            context.files.insert(path.clone(), read);
                            let edit = workbench::VideoEdit::FileRead(path);
                            let message = workbench::Message::VideoEdit(track, edit);
                            workbench::update(&mut self.workbench, edits, context, message)
                        })
                        .map(Message::Workbench),
                    None => Task::none(),
                }
            }
            Message::Workbench(workbench::Message::ImportChapters) => {
                if editing(&mut self.files, self.shown.file()).is_none() {
                    return Task::none();
                }
                let Some(id) = self.shown.file() else {
                    return Task::none();
                };

                self.dialog(pick_chapter_file, move |path| {
                    Message::ChapterFilePicked(id, path)
                })
            }
            Message::ChapterFilePicked(id, path) => {
                self.dialog_open = false;
                let Some(path) = path else {
                    return Task::none();
                };

                Task::perform(read_chapter_file(path.clone()), move |read| {
                    Message::ChapterFileRead(id, path.clone(), read)
                })
            }
            Message::ChapterFileRead(id, path, read) => {
                let refused = match read {
                    Ok(file) => {
                        if let Some(session) = editing(&mut self.files, Some(id)) {
                            session.edit(|context, edits| {
                                workbench::import_chapters(edits, context, path, file);
                            });
                        }

                        None
                    }
                    Err(error) => Some((path, error.to_string())),
                };
                // the workbench shows the open file, which may be another
                // by now
                if self.shown.file() == Some(id) {
                    self.workbench.chapter_file_read(refused);
                }

                Task::none()
            }
            Message::Workbench(workbench::Message::PickDecodeOn(decode_on)) => {
                if self.tools.decode_on != decode_on {
                    self.tools.decode_on = decode_on.clone();
                    self.close_open_report();
                }

                self.keep_decode_on(decode_on)
            }
            Message::Workbench(workbench::Message::DetectCrop(track)) => self.detect_crop(track),
            Message::CropDetected(id, track, path, found) => {
                self.crop_detected(id, track, &path, found);
                Task::none()
            }
            Message::AttachmentsPicked(id, paths) => {
                self.dialog_open = false;
                if let Some(session) = editing(&mut self.files, Some(id)) {
                    session.edit(|context, edits| {
                        for path in paths {
                            workbench::attach(edits, &context.sources, path);
                        }
                    });
                }

                self.load_covers(id)
            }
            Message::CoverLoaded(key, cover) => {
                self.covers.insert(key, cover);
                Task::none()
            }
            Message::ExtraPicked(id, kind, paths) => {
                self.dialog_open = false;
                let Some(session) = editing(&mut self.files, Some(id)) else {
                    return Task::none();
                };

                // a file already among the sources reuses the probe
                let mut unknown = Vec::new();
                let mut refused = Vec::new();
                let mut input = Vec::new();
                let mut borrowed = Vec::new();
                session.edit(|context, edits| {
                    for path in paths {
                        let known = edits.spec.sources().position(|p| spec::same_path(p, &path));
                        match known {
                            Some(source) if workbench::offers(&context.sources[source], kind) => {
                                // its tracks are the table's own
                                if source == 0 {
                                    input.push(path);
                                    continue;
                                }

                                workbench::borrow(edits, &context.sources, kind, source);
                                borrowed.push(path);
                            }
                            Some(_) => refused.push(path),
                            None => unknown.push(path),
                        }
                    }
                });

                // picking a failed one again retries it; a borrow that
                // landed clears its old error strip
                let file = self.files.get_mut(id).expect("editing found it");
                file.picks.retain(|p| {
                    p.kind != kind
                        || !(unknown.contains(&p.path)
                            || refused.contains(&p.path)
                            || input.contains(&p.path)
                            || borrowed.contains(&p.path))
                });
                file.picks.extend(refused.into_iter().map(|path| Pick {
                    kind,
                    path,
                    failure: Some(PickFailure::NoTracks),
                }));
                file.picks.extend(input.into_iter().map(|path| Pick {
                    kind,
                    path,
                    failure: Some(PickFailure::IsInput),
                }));
                file.picks.extend(unknown.iter().map(|path| Pick {
                    kind,
                    path: path.clone(),
                    failure: None,
                }));

                Task::batch(unknown.into_iter().map(|path| {
                    self.probe(path.clone(), None, move |r| {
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

                let Some(session) = editing(&mut self.files, Some(id)) else {
                    // unreachable through the UI: Remux waits for
                    // pending picks, and `+` is refused under a job
                    return Task::none();
                };
                if session.edit(|context, edits| {
                    workbench::add(edits, &mut context.sources, kind, path.clone(), info)
                }) {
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
            // a hover edits nothing, so there is no replan. It is taken
            // while a job holds the file too
            Message::Workbench(workbench::Message::Hover(track, entered)) => {
                self.workbench.hover(track, entered);
                Task::none()
            }
            // typing in a language box edits nothing until a pick
            Message::Workbench(workbench::Message::LanguageTyped(typed)) => {
                self.workbench.rank_picker(&typed);
                Task::none()
            }
            Message::Workbench(workbench::Message::PointerLeftMap) => {
                self.workbench.clear_hover();
                Task::none()
            }
            Message::Workbench(workbench::Message::Dismiss(kind, path)) => {
                if let Some(file) = self.shown.file().and_then(|id| self.files.get_mut(id)) {
                    file.picks.retain(|p| !(p.kind == kind && p.path == path));
                }

                Task::none()
            }
            // a move of the cursor edits nothing, so it needs no new plan
            Message::Workbench(message) if workbench::only_moves_cursor(&message) => {
                self.move_table_cursor(message)
            }
            Message::Workbench(message) => {
                // a crop typed by hand and a switched encode are newer than
                // the track's last detection
                use workbench::VideoEdit::{CropSide, Encode};
                if let workbench::Message::VideoEdit(track, CropSide(..) | Encode(_)) = &message
                    && let Some(file) = self.shown.file().and_then(|id| self.files.get_mut(id))
                {
                    file.set_crop_detection(*track, None);
                }

                let kept = self.keep_pick(&message);
                let edited = match editing(&mut self.files, self.shown.file()) {
                    // after a look around, the last edit of many files can
                    // still be taken back
                    Some(session) => session
                        .edit_or_look(|context, edits| {
                            workbench::update(&mut self.workbench, edits, context, message)
                        })
                        .map(Message::Workbench),
                    None => match message {
                        workbench::Message::Scroll(dy) => {
                            workbench::scroll(dy).map(Message::Workbench)
                        }
                        _ => Task::none(),
                    },
                };

                Task::batch([kept, edited])
            }
            Message::Jobs(jobs::Message::ChooseOutput) => {
                let Some((target, current)) = self.active_file().and_then(|f| match &f.probe {
                    Probe::Ready(session) => {
                        Some((f.id, session.edits().spec.target().to_path_buf()))
                    }
                    _ => None,
                }) else {
                    return Task::none();
                };

                self.dialog(
                    move |parent| pick_output(parent, &current),
                    move |path| Message::Jobs(jobs::Message::OutputChosen(target, path)),
                )
            }
            Message::Jobs(jobs::Message::OutputChosen(id, path)) => {
                self.dialog_open = false;
                if let Some(path) = path
                    && let Some(session) = editing(&mut self.files, Some(id))
                {
                    session.edit(|_, edits| {
                        if path.exists() {
                            edits.spec.replace.push(path.clone());
                        }

                        edits.spec.destination = spec::Destination::new_file(path);
                        edits.in_place_with_others = false;
                    });
                }
                Task::none()
            }
            Message::Jobs(jobs::Message::Reset(change)) => {
                if let Some(session) = editing(&mut self.files, self.shown.file()) {
                    session.edit(|context, edits| {
                        workbench::reset(&mut self.workbench, edits, &context.sources, &change)
                    });
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::ResetAll) => {
                if let Some(session) = editing(&mut self.files, self.shown.file()) {
                    session.edit(|context, edits| {
                        workbench::reset_all(&mut self.workbench, edits, &mut context.sources)
                    });
                }
                if let Some(file) = self.shown.file().and_then(|id| self.files.get_mut(id)) {
                    file.picks.retain(|p| p.failure.is_none());
                    file.crop_detections.clear();
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::Overwrite(set)) => {
                if let Some(session) = editing(&mut self.files, self.shown.file()) {
                    session.edit(|_, edits| edits.spec.overwrite = set);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::InPlace(set)) => {
                if let Some(session) = editing(&mut self.files, self.shown.file()) {
                    session.edit(|_, edits| {
                        edits.set_in_place(set);
                        edits.in_place_with_others = false;
                    });
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::Remux) => {
                if let Some(id) = self.shown.file()
                    && self.clash_in_queue(id).is_none()
                {
                    self.enqueue(id);
                }

                self.pump()
            }
            Message::Jobs(jobs::Message::Dequeue) => {
                if let Some(id) = self.shown.file() {
                    self.dequeue(id);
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
                if let Some(id) = self.shown.file() {
                    self.cancel(id);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::OpenFolder) => {
                if let Some(file) = self.shown.file() {
                    self.open_folder(file);
                }

                Task::none()
            }
            Message::Jobs(jobs::Message::CloseReport) => {
                self.close_open_report();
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
                        JobUpdate::Event(
                            event @ (JobEvent::Step(_)
                            | JobEvent::Verifying
                            | JobEvent::Progress(_)
                            | JobEvent::Decoder(_)
                            | JobEvent::MeasuringDevice(_)
                            | JobEvent::Encoder(_)),
                        ) => {
                            if let Some(JobState::Running { run, .. }) = &mut file.job {
                                run.steps.event(&event, Instant::now());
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
                            let Some((run, took)) = end_run(file, Ok(&report)) else {
                                return Task::none();
                            };
                            // an in-place job rewrote the source: what the
                            // workbench shows is stale
                            let reprobe = run.spec.in_place();
                            file.job = Some(JobState::Done { run, report, took });
                            // a dialog's consent was to replace the files as
                            // they were then, before the run wrote over them
                            if let Probe::Ready(session) = &mut file.probe {
                                session.edit(|_, edits| edits.spec.replace.clear());
                            }

                            let settled = self.settle(id, reprobe);
                            return Task::batch([settled, self.request_attention()]);
                        }
                        JobUpdate::Failed(e) => {
                            let Some((run, took)) = end_run(file, Err(&e)) else {
                                return Task::none();
                            };
                            // a failed edit in place may have half-written the
                            // source: re-probe rather than trust stale metadata.
                            // On a new file it edits the output
                            let ran = matches!(
                                e.as_ref(),
                                Error::Job(
                                    JobError::Failed { .. }
                                        | JobError::Io(_)
                                        | JobError::EditInPlace { .. }
                                        | JobError::EditInPlaceIo(_)
                                )
                            );
                            let reprobe = ran
                                && run.spec.in_place()
                                && run
                                    .steps
                                    .failed()
                                    .is_none_or(|(_, s)| s.kind == plan::StepKind::EditInPlace);
                            let cancelled = matches!(e.as_ref(), Error::Job(JobError::Cancelled));
                            file.job = (!cancelled).then_some(JobState::Failed {
                                run,
                                error: e,
                                took,
                                lost: None,
                            });

                            let settled = self.settle(id, reprobe);
                            if cancelled {
                                return settled;
                            }
                            return Task::batch([settled, self.request_attention()]);
                        }
                    }
                }

                Task::none()
            }
            Message::LineStill(id, turn) => self.on_line_still(id, turn),
            Message::LinesTried(id, turn, tried) => {
                self.on_lines_tried(id, turn, tried);
                Task::none()
            }
            Message::Tick => Task::none(),
            // X11 keeps an attention request until it is taken back
            Message::Focused => {
                window::latest().and_then(|id| window::request_user_attention(id, None))
            }
            Message::CloseRequested => {
                if self.is_busy() {
                    return self.dialog(confirm_quit, Message::QuitConfirmed);
                }

                self.handle(Message::QuitConfirmed(true))
            }
            Message::QuitConfirmed(quit) => {
                self.dialog_open = false;
                if !quit {
                    return Task::none();
                }

                self.closing = true;
                self.queue.clear();
                for file in self.files.iter_mut() {
                    match file.job {
                        Some(JobState::Queued(_)) => file.job = None,
                        Some(JobState::Running { .. }) => cancel(file),
                        _ => {}
                    }
                }

                self.pump()
            }
        }
    }

    /// A file dialog parented to the window, one at a time; `done` carries
    /// the result back, the empty result when no window can own it
    pub(super) fn dialog<F, T>(
        &mut self,
        dialog: impl Fn(&dyn Window) -> F + Clone + Send + 'static,
        done: impl Fn(T) -> Message + Clone + Send + 'static,
    ) -> Task<Message>
    where
        F: Future<Output = T> + Send + 'static,
        T: Default + Send + 'static,
    {
        if self.dialog_open {
            return Task::none();
        }

        self.dialog_open = true;
        window::latest().then(move |window| match window {
            Some(window) => {
                let done = done.clone();
                window::run(window, dialog.clone())
                    .then(move |result| Task::perform(result, done.clone()))
            }
            None => Task::done(done(T::default())),
        })
    }

    /// Moves the table's cursor in the open file as `message` asks. The
    /// message edits nothing, so the file needs no new plan
    fn move_table_cursor(&mut self, message: workbench::Message) -> Task<Message> {
        let session = self.shown.file().and_then(|id| self.files.get(id));
        match session.map(|file| &file.probe) {
            Some(Probe::Ready(session)) => {
                let (edits, context) = (session.edits(), session.context());
                workbench::move_cursor(&mut self.workbench, edits, context, message)
                    .map(Message::Workbench)
            }
            _ => Task::none(),
        }
    }

    /// A section's `+` dialog, only while the active file takes edits;
    /// `picked` carries the paths back, none when the user cancels
    fn pick_for_active<F>(
        &mut self,
        dialog: impl Fn(&dyn Window) -> F + Clone + Send + 'static,
        picked: impl Fn(FileId, Vec<PathBuf>) -> Message + Clone + Send + 'static,
    ) -> Task<Message>
    where
        F: Future<Output = Vec<PathBuf>> + Send + 'static,
    {
        if editing(&mut self.files, self.shown.file()).is_none() {
            return Task::none();
        }
        let Some(id) = self.shown.file() else {
            return Task::none();
        };

        self.dialog(dialog, move |paths| picked(id, paths))
    }

    /// Decode the covers the file's rows show, those not claimed before.
    /// An input's is read from the file first, an attached image is read
    /// as picked
    pub(super) fn load_covers(&mut self, id: FileId) -> Task<Message> {
        let Some(file) = self.files.get(id) else {
            return Task::none();
        };
        let Probe::Ready(session) = &file.probe else {
            return Task::none();
        };
        let (sources, edits) = (&session.context().sources, session.edits());

        let mut tasks = Vec::new();
        let input = &edits.spec.input;
        for a in &sources[0].attachments {
            let Some(key) = covers::key_for(&sources[0], input, a) else {
                continue;
            };
            if !self.covers.claim(key.clone()) {
                continue;
            }

            let loading = covers::load_attached(&sources[0], input.clone(), a.id);
            tasks.push(Task::perform(loading, move |cover| {
                Message::CoverLoaded(key.clone(), cover)
            }));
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

    /// Flashes the taskbar button or bounces the dock icon once no job
    /// runs. A focused window ignores it
    fn request_attention(&self) -> Task<Message> {
        if self.job_running() {
            return Task::none();
        }

        window::latest().and_then(|id| {
            window::request_user_attention(id, Some(window::UserAttention::Informational))
        })
    }

    /// Takes the report of the open file's last job away. A picked GPU does
    /// so too: the next job runs on it, and the report is of one that did
    /// not
    pub(super) fn close_open_report(&mut self) {
        if let Some(id) = self.shown.file() {
            self.close_report(id);
        }
    }

    /// Takes the report of the file's last job away. A job that waits or
    /// runs has none yet, and stays
    pub(super) fn close_report(&mut self, id: FileId) {
        if let Some(file) = self.files.get_mut(id)
            && file.job.is_some()
            && !file.held_by_job()
        {
            file.job = None;
            refresh_plan(file);
        }
    }

    /// After a job: the source is probed afresh when the job may have
    /// rewritten it, else the plan is refreshed, since the output now
    /// exists; then the queue moves on
    fn settle(&mut self, id: FileId, reprobe: bool) -> Task<Message> {
        let Some(file) = self.files.get_mut(id) else {
            return self.pump();
        };

        if reprobe {
            let before = mem::replace(&mut file.probe, Probe::Waiting);
            if let (Some(JobState::Failed { lost, .. }), Probe::Ready(session)) =
                (&mut file.job, before)
            {
                *lost = Some(session);
            }
            let path = file.path.clone();
            let probe = self.probe(path, Some(Message::Probing(id)), move |r| {
                Message::Probed(id, r)
            });

            return Task::batch([probe, self.pump()]);
        }

        refresh_plan(file);
        self.pump()
    }

    /// Why the job of the file cannot join those that wait or run. The two
    /// would write the same file, or one would write over a file that the
    /// other reads
    pub(super) fn clash_in_queue(&self, id: FileId) -> Option<String> {
        let file = self.files.get(id).filter(|file| !file.held_by_job())?;

        bulk::clashes_in_queue(&[file.id], &self.files).remove(&id)
    }

    /// Puts the job of the file at the end of the queue, if the file is
    /// ready for it
    pub(super) fn enqueue(&mut self, id: FileId) {
        let ready = |file: &FileEntry| file.standing() == Standing::Ready;
        if !self.files.get(id).is_some_and(ready) {
            return;
        }

        if self.bulk.holds(id) {
            self.bulk.give_up_in_place(&mut self.files);
        }
        if let Some(file) = self.files.get_mut(id) {
            file.job = Some(JobState::Queued(self.tools.clone()));
            self.queue.push_back(id);
        }
    }

    /// Takes the file's job back out of the queue, if it still waits there
    pub(super) fn dequeue(&mut self, id: FileId) {
        if let Some(file) = self.files.get_mut(id)
            && matches!(file.job, Some(JobState::Queued(_)))
        {
            file.job = None;
            self.queue.retain(|q| *q != id);
        }
    }

    /// Shows what the file's job wrote in the file manager
    pub(super) fn open_folder(&self, id: FileId) {
        let job = self.files.get(id).and_then(|file| file.job.as_ref());
        if let Some(JobState::Done { run, .. } | JobState::Failed { run, .. }) = job {
            reveal(open_target(run));
        }
    }

    /// Stops the file's job, if it runs
    pub(super) fn cancel(&mut self, id: FileId) {
        if let Some(file) = self.files.get_mut(id) {
            cancel(file);
        }
    }

    /// Whether a job runs or waits, which quitting would stop
    pub(super) fn is_busy(&self) -> bool {
        self.files.iter().any(FileEntry::held_by_job)
    }

    /// Start the queue's head once the single job slot is free; with the
    /// window closed, a free slot means there is nothing left to wait for
    pub(super) fn pump(&mut self) -> Task<Message> {
        if self.job_running() {
            return Task::none();
        }

        if self.closing {
            return iced::exit();
        }

        if self.paused {
            return Task::none();
        }

        while let Some(id) = self.queue.pop_front() {
            // a file that was opened since is not written over. Without its
            // job, this one stands in the review with the reason
            let file = self.files.get(id);
            if file.is_some_and(|file| bulk::over_an_open_file(file, &self.files).is_some()) {
                self.dequeue(id);
                continue;
            }
            if let Some(file) = self.files.get_mut(id)
                && let Some(JobState::Queued(tools)) = &file.job
                && let Probe::Ready(session) = &file.probe
            {
                let tools = tools.clone();
                let spec = session.edits().spec.clone();
                let steps = plan::JobSteps::new(session.plan().steps.clone());
                file.job = Some(JobState::Running {
                    run: Run {
                        spec: spec.clone(),
                        warnings: Vec::new(),
                        steps,
                    },
                    started: Instant::now(),
                    canceller: None,
                    cancelling: false,
                });

                return run_job(tools, spec, id);
            }
        }

        Task::none()
    }

    /// Open user-given paths: files are opened, directories are walked in
    /// the background and stream back as [`Message::Found`] batches.
    /// The first of the given files is selected
    pub(super) fn open_all(&mut self, paths: Vec<PathBuf>, from: Origin) -> Task<Message> {
        let (dirs, files): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .map(files::under_own_names)
            .map(|p| std::path::absolute(&p).unwrap_or(p))
            .partition(|p| p.is_dir());

        let tells = from == Origin::Picked && files.is_empty();
        let mut tasks = vec![self.open_files(files, true)];
        if !dirs.is_empty() {
            tasks.push(walk(dirs, tells));
        }
        Task::batch(tasks)
    }

    /// `select_first` selects the first of `files`. Otherwise one is
    /// selected only when none was
    fn open_files(&mut self, files: Vec<PathBuf>, select_first: bool) -> Task<Message> {
        let mut tasks = Vec::new();
        for (i, path) in files.into_iter().enumerate() {
            let (id, needs_probe) = self.files.open(path.clone());
            // a selected file opens in a page's place
            if self.shown == Shown::Nothing || (select_first && i == 0) {
                self.end_name(false);
                self.shown = Shown::File(id);
                tasks.push(self.close_page());
                tasks.push(self.load_covers(id));
            }

            if needs_probe {
                tasks.push(self.probe(path, Some(Message::Probing(id)), move |r| {
                    Message::Probed(id, r)
                }));
            }
        }

        Task::batch(tasks)
    }

    /// Probe `path` once a slot is free, saying so with `started`.
    /// `started` is constructed by the caller so that the individual
    /// args don't have to be passed one-by-one
    fn probe(
        &self,
        path: PathBuf,
        started: Option<Message>,
        done: impl Fn(Result<MediaInfo, Arc<Error>>) -> Message + Send + 'static,
    ) -> Task<Message> {
        let tools = self.tools.clone();
        let limit = Arc::clone(&self.probe_limit);
        Task::stream(iced::stream::channel(2, async move |mut out| {
            let _permit = limit.acquire_owned().await.expect("never closed");
            if let Some(started) = started {
                let _ = out.send(started).await;
            }
            let result = probe::probe_with(&tools, &path).await;
            let _ = out.send(done(result.map_err(Arc::new))).await;
        }))
    }
}

/// Takes the job that just finished out of `file`, for its report.
/// `result` is how the job ended. The run's steps record it.
/// Returns the run and how long the job took. `None` when no job was
/// running in `file`
fn end_run(
    file: &mut FileEntry,
    result: Result<&job::JobReport, &Error>,
) -> Option<(Run, Duration)> {
    match file.job.take() {
        Some(JobState::Running {
            mut run, started, ..
        }) => {
            run.steps.end(result, Instant::now());
            Some((run, started.elapsed()))
        }
        other => {
            file.job = other;
            None
        }
    }
}

/// What the Open folder button of the job of `run` shows
fn open_target(run: &Run) -> &Path {
    if run.spec.destination.writes_container() {
        return run.spec.target();
    }

    run.spec
        .extracts
        .first()
        .map_or(run.spec.target(), spec::Extraction::path)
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

/// The active file's session, while no job holds it
pub(super) fn editing(files: &mut Files, active: Option<FileId>) -> Option<EditableSession<'_>> {
    files.get_mut(active?)?.editable()
}

/// Once the job finishes the output now exists so the plan's validation is stale
fn refresh_plan(file: &mut FileEntry) {
    if let Probe::Ready(session) = &mut file.probe {
        session.refresh();
    }
}

/// Drive one job as a stream of messages: the canceller first, events as
/// they come, then the report
fn run_job(tools: Tools, spec: spec::RemuxSpec, id: FileId) -> Task<Message> {
    Task::stream(iced::stream::channel(16, async move |mut out| {
        let mut job = job::run(&tools, &spec);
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

/// What the chapter file at `path` holds, read on a blocking thread
async fn read_chapter_file(path: PathBuf) -> Result<ChapterFile, ChapterFileError> {
    tokio::task::spawn_blocking(move || chapter_file::read(&path))
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e).into()))
}

/// What the file at `path` holds, read on a blocking thread: an RPU file,
/// or an HDR10+ JSON, by the `purpose` it was picked for
async fn read_hdr_file(
    purpose: workbench::HdrFilePurpose,
    path: PathBuf,
) -> Result<probe::HdrMetadataFile, probe::HdrMetadataFileError> {
    tokio::task::spawn_blocking(move || match purpose {
        workbench::HdrFilePurpose::Rpu => probe::rpu_file(&path),
        workbench::HdrFilePurpose::Generate | workbench::HdrFilePurpose::Hdr10Plus => {
            probe::hdr10plus_file(&path)
        }
    })
    .await
    .unwrap_or_else(|e| Err(probe::HdrMetadataFileError::Invalid(e.to_string())))
}

/// The drags of files at the window `id`, from this crate's own drop
/// target. It also reads a dropped path of more than 260 characters, which
/// winit's target on Windows does not
#[cfg(windows)]
fn file_drags(id: window::Id) -> Task<Message> {
    use crate::windows_drop::{FileDrag, replace_drop_target};

    let (drags, received) = iced::futures::channel::mpsc::unbounded();
    let replaced = window::run(id, move |window| replace_drop_target(window, drags));
    let messages = Task::run(received, |drag| match drag {
        FileDrag::Over => Message::DragOver(true),
        FileDrag::Left => Message::DragOver(false),
        FileDrag::Dropped(path) => Message::FileDropped(path),
    });

    Task::batch([replaced.discard(), messages])
}

/// winit's drop target reads every path on Linux and macOS, and its
/// events come with the window's others
#[cfg(not(windows))]
fn file_drags(_: window::Id) -> Task<Message> {
    Task::none()
}

/// The requests to end the process that come while a job runs or waits. The
/// window `id` is brought up for the question, which stands on it
#[cfg(target_os = "macos")]
fn quit_requests(id: window::Id) -> Task<Message> {
    let (asked, received) = iced::futures::channel::mpsc::unbounded();
    let asks = window::run(id, move |_| crate::macos_quit::ask_first(asked));
    let requests = Task::stream(received).then(move |()| {
        window::minimize(id, false)
            .chain(window::gain_focus(id))
            .chain(Task::done(Message::CloseRequested))
    });

    Task::batch([asks.discard(), requests])
}

/// Elsewhere the window is closed, which is asked about
#[cfg(not(target_os = "macos"))]
fn quit_requests(_: window::Id) -> Task<Message> {
    Task::none()
}

/// Walk `dirs` on a blocking thread, streaming each directory's videos as
/// they are found. Dropping the stream (e.g. the app exiting) ends the
/// walk at the next directory. `tells` has it say when it found none
fn walk(dirs: Vec<PathBuf>, tells: bool) -> Task<Message> {
    let (tx, rx) = mpsc::channel(8);
    tokio::task::spawn_blocking(move || {
        let send = |message| tx.blocking_send(message).is_ok();
        send_found(dirs, tells, send, || tx.is_closed());
    });

    Task::stream(stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|message| (message, rx))
    }))
}

/// Hands what [`walk`] finds in `dirs` to `send`, until that says no
fn send_found(
    dirs: Vec<PathBuf>,
    tells: bool,
    send: impl Fn(Message) -> bool,
    cancelled: impl Fn() -> bool,
) {
    let mut found = false;
    let emit = |batch| {
        found = true;
        send(Message::Found(batch))
    };
    files::find_videos(&dirs, emit, cancelled);

    if tells && !found {
        send(Message::FoundNothing(dirs));
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::changes;
    use remuxkit_core::job::JobOutcome;
    use remuxkit_core::testing::{
        audio, dolby_vision_7, hdr10, info, numbered_matroska_info, plan_context, png_header,
    };
    use remuxkit_core::tools::{DecodeOn, ToolProgram};

    use super::*;
    use crate::app::panes::Pane;
    use crate::covers::CoverKey;
    use crate::files::Session;

    #[test]
    fn an_encode_on_pick_sets_what_an_encode_starts_on_and_a_queued_job_keeps_its_picks() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        // a video track is encoded only from a Matroska or an MP4 file
        let probe = numbered_matroska_info(vec![hdr10(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.shown = Shown::File(id);
        // the queued job waits
        app.paused = true;
        let track = spec::TrackRef::input(0);
        let encode = |app: &App| {
            let Probe::Ready(session) = &app.files.get(id).unwrap().probe else {
                unreachable!()
            };
            let set = session.edits().spec.transform(track);
            set.and_then(spec::Intents::video_encode)
                .and_then(|encode| Some((encode.encoder, encode.settings.quality()?)))
        };
        // the GPU's start is not the encoder's own
        let nvenc_on = |gpu: &str| {
            let pick = workbench::EncodeOnPick {
                encoder: spec::VideoEncoder::Nvenc,
                gpu: Some(gpu.to_owned()),
                codecs: vec![(spec::VideoCodec::Hevc, 24)],
            };
            Message::Workbench(workbench::Message::PickEncodeOn(track, pick, None))
        };

        // with the encode off, a pick sets what the encode starts on
        let _ = app.handle(nvenc_on("GPU A"));
        assert_eq!(encode(&app), None);
        let switch_on = workbench::VideoEdit::Encode(true);
        let _ = app.handle(Message::Workbench(workbench::Message::VideoEdit(
            track, switch_on,
        )));
        assert_eq!(encode(&app), Some((spec::VideoEncoder::Nvenc, 24)));

        let _ = app.handle(Message::Jobs(jobs::Message::Remux));
        let _ = app.handle(nvenc_on("GPU B"));
        let cpu = workbench::Message::PickDecodeOn(DecodeOn::Cpu);
        let _ = app.handle(Message::Workbench(cpu));
        let Some(JobState::Queued(queued)) = &app.files.get(id).unwrap().job else {
            panic!("the job is queued")
        };
        fn nvenc_gpu(tools: &Tools) -> &str {
            &tools.encode_gpus[&spec::VideoEncoder::Nvenc]
        }
        assert_eq!(
            (nvenc_gpu(queued), &queued.decode_on),
            ("GPU A", &DecodeOn::Default)
        );
        assert_eq!(
            (nvenc_gpu(&app.tools), &app.tools.decode_on),
            ("GPU B", &DecodeOn::Cpu)
        );
    }

    #[test]
    fn a_session_drops_impossible_in_place_consent() {
        let probe = numbered_matroska_info(vec![audio(0), audio(1)]);
        let mut session = Session::new(probe, Path::new("in.mkv"));

        // consent with a qualifying edit stands
        session.edit(|_, edits| {
            edits
                .spec
                .track_mut(spec::TrackRef::input(1))
                .unwrap()
                .forced = Some(true);
            edits.set_in_place(true);
        });
        assert!(session.edits().spec.in_place());
        assert!(
            session.plan().errors.is_empty(),
            "got: {:?}",
            session.plan().errors
        );

        // dropping a track disqualifies: consent is withdrawn and the
        // plan falls back to a staged remux
        session.edit(|_, edits| {
            edits
                .spec
                .select_tracks(&[spec::TrackRef::input(0)])
                .unwrap();
        });
        assert!(!session.edits().spec.in_place());
        assert_eq!(session.edits().spec.target(), Path::new("in.remux.mkv"));
        assert!(
            session.plan().errors.is_empty(),
            "got: {:?}",
            session.plan().errors
        );

        // qualifying again does not silently re-enable consent
        session.edit(|context, edits| {
            edits.spec.tracks =
                spec::RemuxSpec::keeping_all(&context.sources[0], "in.mkv", "out.mkv").tracks;
            edits
                .spec
                .track_mut(spec::TrackRef::input(1))
                .unwrap()
                .forced = Some(true);
        });
        assert!(session.edits().spec.in_place_possible(session.context()));
        assert!(!session.edits().spec.in_place());
    }

    #[test]
    fn a_crop_detection_sets_the_crop_or_tells_how_it_ended() {
        use crate::files::CropDetection;

        fn detection(app: &App, id: FileId, track: spec::TrackRef) -> Option<&CropDetection> {
            app.files.get(id)?.crop_detections.get(&track)
        }

        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        let probe = info(vec![hdr10(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.shown = Shown::File(id);
        let track = spec::TrackRef::input(0);
        let crop = |app: &App| {
            let Probe::Ready(session) = &app.files.get(id).unwrap().probe else {
                unreachable!()
            };
            let encode = session.edits().spec.transform(track);
            let encode = encode.and_then(spec::Intents::video_encode);
            encode.and_then(|encode| encode.crop)
        };
        let encode_on = workbench::VideoEdit::Encode(true);
        let _ = app.update(Message::Workbench(workbench::Message::VideoEdit(
            track, encode_on,
        )));

        let detect = Message::Workbench(workbench::Message::DetectCrop(track));
        let detected = |found| Message::CropDetected(id, track, "m/in.mkv".into(), found);
        let _ = app.update(detect.clone());
        assert!(matches!(
            detection(&app, id, track),
            Some(CropDetection::Running)
        ));
        // Apply waits for the detection
        let _ = app.update(Message::Jobs(jobs::Message::Remux));
        assert!(app.files.get(id).unwrap().job.is_none());

        let letterbox = spec::PictureCrop {
            left: 0,
            right: 0,
            top: 276,
            bottom: 276,
        };
        // the result of a file that is no longer the track's is dropped
        let elsewhere = Message::CropDetected(id, track, "m/other.mkv".into(), Ok(None));
        let _ = app.update(elsewhere);
        assert!(matches!(
            detection(&app, id, track),
            Some(CropDetection::Running)
        ));
        let _ = app.update(detected(Ok(Some(letterbox))));
        assert_eq!(crop(&app), Some(letterbox));
        assert!(detection(&app, id, track).is_none());
        // a result nobody waits for changes nothing
        let _ = app.update(detected(Ok(None)));
        assert_eq!(crop(&app), Some(letterbox));

        // a failed detection leaves the crop
        let failed = Error::CropDetection {
            path: "m/in.mkv".into(),
            reason: "no frame was read".to_owned(),
        };
        let _ = app.update(detect.clone());
        let _ = app.update(detected(Err(Arc::new(failed))));
        assert_eq!(crop(&app), Some(letterbox));
        assert!(matches!(
            detection(&app, id, track),
            Some(CropDetection::Failed(_))
        ));

        // a picture without bars loses the crop it had
        let _ = app.update(detect.clone());
        let _ = app.update(detected(Ok(None)));
        assert_eq!(crop(&app), None);
        assert!(matches!(
            detection(&app, id, track),
            Some(CropDetection::NoBars)
        ));

        // a crop typed by hand is newer than that `none`
        let typed = workbench::VideoEdit::CropSide(workbench::Side::Top, 20);
        let typed = workbench::Message::VideoEdit(track, typed);
        let _ = app.update(Message::Workbench(typed));
        assert!(detection(&app, id, track).is_none());

        // Reset all forgets a running detection, and its result
        let _ = app.update(Message::Workbench(workbench::Message::VideoEdit(
            track,
            workbench::VideoEdit::Encode(true),
        )));
        let _ = app.update(detect);
        let _ = app.update(Message::Jobs(jobs::Message::ResetAll));
        assert!(detection(&app, id, track).is_none());
        let _ = app.update(detected(Ok(Some(letterbox))));
        assert_eq!(crop(&app), None);
    }

    /// `probe` as a Matroska file with AC-3 audio, so its tracks extract
    fn extractable(probe: MediaInfo) -> MediaInfo {
        let mut probe = numbered_matroska_info(probe.tracks);
        for t in &mut probe.tracks {
            if let remuxkit_core::probe::Track::Audio(a) = t {
                a.common.codec_id = Some("A_AC3".to_owned());
            }
        }
        probe
    }

    #[test]
    fn a_session_parks_the_container_destination_while_it_only_extracts() {
        let probe = extractable(info(vec![audio(0), audio(1)]));
        let mut session = Session::new(probe, Path::new("in.mkv"));
        let track = spec::TrackRef::input(1);
        let extraction = || spec::Extraction::track(track, "in.ac3");

        // an extraction alone: the new-file destination waits in its slot
        session.edit(|_, edits| edits.spec.extracts.push(extraction()));
        assert_eq!(
            session.edits().spec.destination,
            spec::Destination::Untouched
        );
        assert!(
            session.plan().errors.is_empty(),
            "got: {:?}",
            session.plan().errors
        );
        assert_eq!(session.plan().steps.len(), 1);

        // a container edit brings it back; its end parks it again, and so
        // does the last extraction going
        session.edit(|_, edits| edits.spec.title = spec::Edit::Set("Mile".to_owned()));
        assert_eq!(session.edits().spec.target(), Path::new("in.remux.mkv"));
        assert_eq!(session.plan().steps.len(), 2);
        session.edit(|_, edits| edits.spec.title = spec::Edit::Keep);
        assert_eq!(
            session.edits().spec.destination,
            spec::Destination::Untouched
        );
        session.edit(|_, edits| edits.spec.extracts.clear());
        assert_eq!(session.edits().spec.target(), Path::new("in.remux.mkv"));

        // in-place consent waits in the slot too, and is checked again on
        // its way back
        session.edit(|_, edits| {
            edits.spec.track_mut(track).unwrap().forced = Some(true);
            edits.set_in_place(true);
            edits.spec.extracts.push(extraction());
        });
        assert!(
            session.edits().spec.in_place(),
            "an edit beside the extraction"
        );
        session.edit(|_, edits| edits.spec.track_mut(track).unwrap().forced = None);
        assert_eq!(
            session.edits().spec.destination,
            spec::Destination::Untouched
        );
        session.edit(|_, edits| edits.spec.track_mut(track).unwrap().forced = Some(true));
        assert!(
            session.edits().spec.in_place(),
            "consent survived the parking"
        );
        session.edit(|_, edits| edits.spec.select_tracks(&[track]).unwrap());
        assert_eq!(
            session.edits().spec.target(),
            Path::new("in.remux.mkv"),
            "a drop needs a remux: consent is withdrawn on the way back"
        );
    }

    #[test]
    fn a_chosen_extraction_path_is_kept_as_it_came() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        let probe = extractable(info(vec![audio(0), audio(1)]));
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.shown = Shown::File(id);
        let spec = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready(session) => session.edits().spec.clone(),
            _ => unreachable!(),
        };
        let paths = |app: &App| -> Vec<PathBuf> {
            spec(app)
                .extracts
                .iter()
                .map(|e| e.path().to_owned())
                .collect()
        };
        let track = |id| spec::ExtractRef::Track(spec::TrackRef::input(id));

        for i in 0..2 {
            let _ = app.handle(Message::Workbench(workbench::Message::Extract(
                spec::TrackRef::input(i),
            )));
        }
        let derived = paths(&app);
        assert_eq!(derived.len(), 2);

        // the chip's dialog stores what it returns, for its row alone
        app.dialog_open = true;
        let elsewhere = PathBuf::from("s/track.ac3");
        let chosen = Message::ExtractPathChosen(id, track(1), Some(elsewhere.clone()));
        let _ = app.handle(chosen);
        assert!(!app.dialog_open);
        assert_eq!(paths(&app), [derived[0].clone(), elsewhere]);
        assert!(!spec(&app).overwrite, "a new path needs no consent");

        // a cancelled dialog changes nothing
        let _ = app.handle(Message::ExtractPathChosen(id, track(0), None));
        assert_eq!(paths(&app)[0], derived[0]);

        // a path confirmed over an existing file consents to replacing it
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("track.ac3");
        std::fs::write(&existing, b"").unwrap();
        let _ = app.handle(Message::ExtractPathChosen(
            id,
            track(7),
            Some(existing.clone()),
        ));
        assert!(!spec(&app).may_replace(&existing));
        let _ = app.handle(Message::ExtractPathChosen(
            id,
            track(1),
            Some(existing.clone()),
        ));
        assert!(spec(&app).may_replace(&existing));
        assert!(!spec(&app).overwrite, "for that file alone");
        assert!(!spec(&app).may_replace(Path::new("m/in.remux.mkv")));

        // a fresh container path leaves that consent standing
        let _ = app.handle(Message::Jobs(jobs::Message::OutputChosen(
            id,
            Some("m/new.mkv".into()),
        )));
        assert!(spec(&app).may_replace(&existing));

        // a file with a job takes none
        let held = paths(&app);
        app.files.get_mut(id).unwrap().job = Some(JobState::Queued(Tools::default()));
        let _ = app.handle(Message::ExtractPathChosen(
            id,
            track(0),
            Some("x/a.ac3".into()),
        ));
        assert_eq!(paths(&app), held);
    }

    #[test]
    fn an_attachment_extraction_takes_a_chosen_path_too() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        let mut probe = extractable(info(vec![audio(0)]));
        let mut cover = remuxkit_core::testing::attachment(1);
        cover.filename = Some("cover.jpg".to_owned());
        probe.attachments.push(cover);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.shown = Shown::File(id);
        let extracts = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready(session) => session.edits().spec.extracts.clone(),
            _ => unreachable!(),
        };

        let _ = app.handle(Message::Workbench(workbench::Message::ExtractAttachment(1)));
        assert_eq!(
            extracts(&app),
            [spec::Extraction::attachment(1, "m/cover.jpg")]
        );
        let _ = app.handle(Message::ExtractPathChosen(
            id,
            spec::ExtractRef::Attachment(1),
            Some("art/front.jpg".into()),
        ));
        assert_eq!(
            extracts(&app),
            [spec::Extraction::attachment(1, "art/front.jpg")]
        );
    }

    #[test]
    fn the_lineup_leads_with_the_running_job() {
        let mut app = App::new(Tools::default());
        let probe = info(Vec::new());
        let (second, _) = app.files.open("b.mkv".into());
        let (running, _) = app.files.open("a.mkv".into());
        let (first, _) = app.files.open("c.mkv".into());
        app.files.get_mut(running).unwrap().job = Some(JobState::Running {
            run: Run {
                spec: spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv"),
                warnings: Vec::new(),
                steps: plan::JobSteps::new(Vec::new()),
            },
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });
        for id in [first, second] {
            app.files.get_mut(id).unwrap().job = Some(JobState::Queued(Tools::default()));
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
        app.files.get_mut(b).unwrap().job = Some(JobState::Queued(Tools::default()));
        app.queue.push_back(b);
        app.shown = Shown::File(b);

        let _ = app.handle(Message::Remove(b));
        assert!(app.files.get(b).is_none());
        assert!(app.queue.is_empty());
        assert_eq!(app.shown.file(), Some(c), "the next file takes over");

        let _ = app.handle(Message::Remove(c));
        assert_eq!(app.shown.file(), Some(a), "at the end, the previous one");
        assert!(app.files.open("b.mkv".into()).1, "the path is free again");
    }

    #[test]
    fn a_running_file_stays_on_the_rail() {
        let mut app = App::new(Tools::default());
        let probe = info(Vec::new());
        let (id, _) = app.files.open("a.mkv".into());
        app.files.get_mut(id).unwrap().job = Some(JobState::Running {
            run: Run {
                spec: spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv"),
                warnings: Vec::new(),
                steps: plan::JobSteps::new(Vec::new()),
            },
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });

        let _ = app.handle(Message::Remove(id));
        assert!(app.files.get(id).is_some());
    }

    #[test]
    fn the_running_view_follows_the_driver_from_step_to_step() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let probe = info(vec![audio(0)]);
        let step = |title: &str, verb, kind, interruptible| plan::StepInfo {
            title: title.to_owned(),
            verb,
            kind,
            interruptible,
        };
        app.files.get_mut(id).unwrap().job = Some(JobState::Running {
            run: Run {
                spec: spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv"),
                warnings: Vec::new(),
                steps: plan::JobSteps::new(vec![
                    step("extract", "extracting", plan::StepKind::Extract, true),
                    step("edit", "editing", plan::StepKind::EditInPlace, false),
                ]),
            },
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });
        let status = |app: &App| {
            let job = app.files.get(id).unwrap().job.as_ref().unwrap();
            crate::app::rail::job_status(job).0
        };
        let event = |e| Message::Job(id, JobUpdate::Event(e));

        // no step runs while the sources are validated
        assert_eq!(status(&app), "starting…");
        let _ = app.handle(event(JobEvent::Step(0)));
        let _ = app.handle(event(JobEvent::Progress(0.5)));
        assert_eq!(status(&app), "1/2 · extracting · 50%");

        // the next step starts over, and the edit has reported no progress
        let _ = app.handle(event(JobEvent::Step(1)));
        assert_eq!(status(&app), "2/2 · editing…");
        let steps = |app: &App| match &app.files.get(id).unwrap().job {
            Some(JobState::Running { run, .. }) => run.steps.clone(),
            _ => unreachable!(),
        };
        let now = steps(&app);
        assert!(now.took(0).is_some(), "the extract step took its time");
        let (at, running) = now.running().unwrap();
        assert_eq!((at, now.progress()), (1, None));
        assert!(!running.interruptible, "no cancel once the edit runs");

        let _ = app.handle(event(JobEvent::Verifying));
        assert!(
            steps(&app).took(1).is_some(),
            "the verify ends the last step"
        );
        assert_eq!(status(&app), "verifying…");
    }

    #[test]
    fn a_conversion_step_reads_converting_and_keeps_cancel() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let probe = extractable(info(vec![dolby_vision_7(0)]));
        let mut spec = spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv");
        spec.transforms.push(spec::TrackTransform {
            track: spec::TrackRef::input(0),
            intents: spec::Intents::Video(spec::VideoIntents {
                dolby_vision: Some(spec::DolbyVision {
                    target: spec::DvTarget::Profile81,
                    ..spec::DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });
        let plan = plan::plan(&spec, &plan_context(&probe));
        assert!(plan.errors.is_empty(), "got: {:?}", plan.errors);
        // remuxkit's muxer converts the track as it writes it
        let steps: Vec<&str> = plan.steps.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(steps, ["convert"]);

        app.files.get_mut(id).unwrap().job = Some(JobState::Running {
            run: Run {
                spec,
                warnings: Vec::new(),
                steps: plan::JobSteps::new(plan.steps),
            },
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });
        let event = |e| Message::Job(id, JobUpdate::Event(e));
        let _ = app.handle(event(JobEvent::Step(0)));
        let _ = app.handle(event(JobEvent::Progress(0.45)));

        let job = app.files.get(id).unwrap().job.as_ref().unwrap();
        assert_eq!(crate::app::rail::job_status(job).0, "converting · 45%");
        let JobState::Running { run, .. } = job else {
            unreachable!()
        };
        let (_, current) = run.steps.running().unwrap();
        assert_eq!(
            current.kind,
            plan::StepKind::Transform,
            "the heading reads CONVERTING off the kind"
        );
        assert!(
            current.interruptible,
            "the pass reads its cancel flag, so Cancel stays"
        );
    }

    #[test]
    fn a_failure_before_the_in_place_step_keeps_the_edits() {
        let step = |title: &str, verb, kind, interruptible| plan::StepInfo {
            title: title.to_owned(),
            verb,
            kind,
            interruptible,
        };
        let failed = |id| {
            Message::Job(
                id,
                JobUpdate::Failed(Arc::new(Error::Job(JobError::Failed {
                    code: Some(2),
                    errors: Vec::new(),
                }))),
            )
        };
        let running = |app: &mut App, at: Option<usize>| {
            let (id, _) = app.files.open("a.mkv".into());
            let probe = info(vec![audio(0)]);
            let mut spec = spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv");
            spec.destination = spec::Destination::InPlace;
            let file = app.files.get_mut(id).unwrap();
            file.probe = Probe::ready(probe, Path::new("a.mkv"));
            let mut steps = plan::JobSteps::new(vec![
                step("extract", "extracting", plan::StepKind::Extract, true),
                step("edit", "editing", plan::StepKind::EditInPlace, false),
            ]);
            if let Some(at) = at {
                steps.event(&JobEvent::Step(at), Instant::now());
            }
            file.job = Some(JobState::Running {
                run: Run {
                    spec,
                    warnings: Vec::new(),
                    steps,
                },
                started: Instant::now(),
                canceller: None,
                cancelling: false,
            });
            id
        };

        // the extraction failed: the source was never opened for writing
        let mut app = App::new(Tools::default());
        let id = running(&mut app, Some(0));
        let _ = app.handle(failed(id));
        let file = app.files.get(id).unwrap();
        assert!(matches!(file.probe, Probe::Ready(_)), "the session stays");
        assert!(matches!(file.job, Some(JobState::Failed { .. })));

        // the edit in place failed: the source may be half-written
        let mut app = App::new(Tools::default());
        let id = running(&mut app, Some(1));
        let _ = app.handle(failed(id));
        assert!(matches!(app.files.get(id).unwrap().probe, Probe::Waiting));
        assert!(
            matches!(
                app.files.get(id).unwrap().job,
                Some(JobState::Failed { lost: Some(_), .. })
            ),
            "its edits are kept for a retry"
        );

        // the edit failed on the copy it edits: the source is untouched
        let mut app = App::new(Tools::default());
        let id = running(&mut app, Some(1));
        if let Some(JobState::Running { run, .. }) = &mut app.files.get_mut(id).unwrap().job {
            run.spec.destination = spec::Destination::new_file("out.mkv");
        }
        let _ = app.handle(failed(id));
        assert!(matches!(app.files.get(id).unwrap().probe, Probe::Ready(_)));
    }

    #[test]
    fn open_folder_falls_back_to_the_extractions() {
        let probe = info(vec![audio(0)]);
        let mut spec = spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv");
        let run = |spec: &spec::RemuxSpec| Run {
            spec: spec.clone(),
            warnings: Vec::new(),
            steps: plan::JobSteps::new(Vec::new()),
        };
        assert_eq!(open_target(&run(&spec)), Path::new("out.mkv"));

        spec.destination = spec::Destination::Untouched;
        spec.extracts
            .push(spec::Extraction::track(spec::TrackRef::input(0), "s/a.ac3"));
        assert_eq!(open_target(&run(&spec)), Path::new("s/a.ac3"));
    }

    #[test]
    fn a_dragged_queue_row_takes_its_new_place() {
        let mut app = App::new(Tools::default());
        let ids: Vec<FileId> = ["a.mkv", "b.mkv", "c.mkv"]
            .map(|name| app.files.open(name.into()).0)
            .to_vec();
        for id in &ids {
            app.files.get_mut(*id).unwrap().job = Some(JobState::Queued(Tools::default()));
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
        let probe = info(Vec::new());
        let (id, _) = app.files.open("a.mkv".into());
        let file = app.files.get_mut(id).unwrap();
        file.probe = Probe::ready(probe, Path::new("a.mkv"));
        file.job = Some(JobState::Queued(Tools::default()));
        app.queue.push_back(id);

        app.paused = true;
        let _ = app.pump();
        assert!(matches!(
            app.files.get(id).unwrap().job,
            Some(JobState::Queued(_))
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
        app.shown = Shown::File(id);
        assert!(app.pane_of(Pane::Queue).is_none());

        app.files.get_mut(id).unwrap().job = Some(JobState::Queued(Tools::default()));
        app.queue.push_back(id);
        let _ = app.update(Message::Tick);
        assert!(app.pane_of(Pane::Queue).is_some());

        let _ = app.update(Message::Jobs(jobs::Message::Dequeue));
        assert!(app.pane_of(Pane::Queue).is_none());
        assert!(app.pane_of(Pane::Jobs).is_some());
    }

    #[test]
    fn only_picked_folders_without_a_video_are_told_of() {
        let root = tempfile::tempdir().unwrap();
        let (season, songs) = (root.path().join("season"), root.path().join("songs"));
        for dir in [&season, &songs] {
            std::fs::create_dir(dir).unwrap();
        }
        let episode = season.join("e01.mkv");
        std::fs::write(&episode, b"").unwrap();
        std::fs::write(songs.join("a.flac"), b"").unwrap();

        let sent = |dirs: &[&PathBuf], tells: bool| {
            let sent = std::cell::RefCell::new(Vec::new());
            let send = |message| {
                sent.borrow_mut().push(match message {
                    Message::Found(files) => ("found", files),
                    Message::FoundNothing(folders) => ("nothing in", folders),
                    other => panic!("{other:?}"),
                });
                true
            };
            send_found(dirs.iter().copied().cloned().collect(), tells, send, || {
                false
            });
            sent.into_inner()
        };
        let found = [("found", vec![episode])];
        assert_eq!(sent(&[&songs, &season], true), found, "one has a video");
        assert_eq!(sent(&[&songs], true), [("nothing in", vec![songs.clone()])]);
        assert_eq!(sent(&[&songs], false), []);
    }

    #[test]
    fn closing_stops_the_running_job_and_drops_the_queue() {
        let bogus = Tools {
            ffprobe: ToolProgram::External("definitely-not-a-real-ffprobe".into()),
            ..Default::default()
        };
        let mut app = App::new(bogus.clone());
        let probe = info(Vec::new());
        let spec = spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv");
        let (running, _) = app.files.open("a.mkv".into());
        let (queued, _) = app.files.open("b.mkv".into());
        app.files.get_mut(running).unwrap().job = Some(JobState::Running {
            run: Run {
                spec: spec.clone(),
                warnings: Vec::new(),
                steps: plan::JobSteps::new(Vec::new()),
            },
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });
        app.files.get_mut(queued).unwrap().job = Some(JobState::Queued(Tools::default()));
        app.queue.push_back(queued);

        // a busy window asks first, and a no keeps everything
        let _ = app.handle(Message::CloseRequested);
        assert!(!app.closing);
        assert!(app.dialog_open);
        let _ = app.handle(Message::QuitConfirmed(false));
        assert!(!app.closing && !app.dialog_open);
        assert_eq!(app.queue.len(), 1);

        let _ = app.handle(Message::CloseRequested);
        let _ = app.handle(Message::QuitConfirmed(true));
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
            job::run(&bogus, &spec)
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
        let probe = info(Vec::new());
        let mut spec = spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv");
        spec.destination = spec::Destination::InPlace;
        let file = app.files.get_mut(id).unwrap();
        file.probe = Probe::ready(probe, Path::new("a.mkv"));
        file.job = Some(JobState::Running {
            run: Run {
                spec,
                warnings: vec!["boo".to_owned()],
                steps: plan::JobSteps::new(Vec::new()),
            },
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });

        let report = Arc::new(job::JobReport {
            outcome: JobOutcome::Success,
            verification: job::Verification::Clean,
            output: None,
            extracted: Vec::new(),
        });
        let _ = app.handle(Message::Job(id, JobUpdate::Finished(report)));

        let file = app.files.get(id).unwrap();
        assert!(
            matches!(file.probe, Probe::Waiting),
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

        let _ = app.handle(Message::Jobs(jobs::Message::CloseReport));
        assert!(
            app.files.get(id).unwrap().job.is_some(),
            "only the active file leaves its report"
        );
        app.shown = Shown::File(id);
        let _ = app.handle(Message::Jobs(jobs::Message::CloseReport));
        assert!(app.files.get(id).unwrap().job.is_none());
    }

    #[test]
    fn a_report_stays_until_the_first_edit() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        app.shown = Shown::File(id);
        let probe = info(vec![audio(0), audio(1)]);
        let mut spec = spec::RemuxSpec::keeping_all(&probe, "a.mkv", "out.mkv");
        spec.replace.push("out.mkv".into());
        let file = app.files.get_mut(id).unwrap();
        file.probe = Probe::ready(probe, Path::new("a.mkv"));
        if let Some(session) = file.editable() {
            session.edit(|_, edits| edits.spec = spec.clone());
        }
        file.job = Some(JobState::Running {
            run: Run {
                spec,
                warnings: Vec::new(),
                steps: plan::JobSteps::new(Vec::new()),
            },
            started: Instant::now(),
            canceller: None,
            cancelling: false,
        });
        let first = spec::TrackRef::input(0);
        let toggle = Message::Workbench(workbench::Message::Toggle(first));
        let edited = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready(session) => session.edits().spec.clone(),
            _ => unreachable!(),
        };

        let _ = app.update(toggle.clone());
        assert_eq!(edited(&app).tracks.len(), 2, "running: it takes no edits");

        let report = Arc::new(job::JobReport {
            outcome: JobOutcome::Success,
            verification: job::Verification::Clean,
            output: None,
            extracted: Vec::new(),
        });
        let _ = app.update(Message::Job(id, JobUpdate::Finished(report)));
        assert_eq!(
            edited(&app).replace,
            Vec::<PathBuf>::new(),
            "the consent was to replace the file as it was before the run"
        );

        // PROCESSING opens over the report, and looking edits nothing
        let pane = workbench::Scope::Track(first);
        let _ = app.update(Message::Workbench(workbench::Message::Processing(Some(
            pane,
        ))));
        assert_eq!(app.workbench.processing(), Some(pane));
        let reported = |app: &App| {
            let job = &app.files.get(id).unwrap().job;
            matches!(job, Some(JobState::Done { .. }))
        };
        assert!(reported(&app));
        let _ = app.update(Message::Workbench(workbench::Message::Processing(None)));
        assert!(reported(&app), "back on the report");

        let _ = app.update(toggle);
        assert_eq!(edited(&app).tracks.len(), 1);
        assert!(app.files.get(id).unwrap().job.is_none());
    }

    #[test]
    fn another_device_takes_the_report_away_and_the_same_one_does_not() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        app.shown = Shown::File(id);
        let probe = info(vec![audio(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("a.mkv"));
        let pick = |decode_on| Message::Workbench(workbench::Message::PickDecodeOn(decode_on));

        app.files.get_mut(id).unwrap().job = Some(crate::files::failed_job());
        let _ = app.update(pick(DecodeOn::Default));
        assert!(app.files.get(id).unwrap().job.is_some(), "the one in use");
        let _ = app.update(pick(DecodeOn::Cpu));
        assert!(app.files.get(id).unwrap().job.is_none());

        app.files.get_mut(id).unwrap().job = Some(JobState::Queued(Tools::default()));
        let _ = app.update(pick(DecodeOn::Default));
        assert!(
            app.files.get(id).unwrap().job.is_some(),
            "a queued job stays"
        );
    }

    #[test]
    fn a_file_with_a_job_takes_no_edits() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        app.shown = Shown::File(id);
        let probe = info(vec![audio(0), audio(1)]);
        let file = app.files.get_mut(id).unwrap();
        file.probe = Probe::ready(probe, Path::new("a.mkv"));
        file.job = Some(JobState::Queued(Tools::default()));

        let kept = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready(session) => session.edits().spec.tracks.len(),
            _ => unreachable!(),
        };
        let exclude = Message::Workbench(workbench::Message::ExcludeAll(probe::TrackKind::Audio));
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
        let probe = numbered_matroska_info(vec![audio(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("a.mkv"));
        app.shown = Shown::File(id);
        let kind = probe::TrackKind::Audio;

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
            Some(JobState::Queued(_) | JobState::Running { .. })
        ));
    }

    #[test]
    fn a_probe_landing_after_the_job_starts_changes_nothing() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let probe = info(vec![audio(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe.clone(), Path::new("a.mkv"));
        app.files.get_mut(id).unwrap().job = Some(JobState::Queued(Tools::default()));

        let _ = app.handle(Message::ExtraProbed(
            id,
            probe::TrackKind::Audio,
            "x.ac3".into(),
            Ok(probe),
        ));
        let file = app.files.get(id).unwrap();
        assert!(file.picks.is_empty());
        let Probe::Ready(session) = &file.probe else {
            unreachable!()
        };
        assert_eq!(
            (
                session.context().sources.len(),
                session.edits().spec.extras.len()
            ),
            (1, 0),
            "nothing changed under the job"
        );
    }

    #[test]
    fn a_successful_repick_clears_the_old_strip() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let probe = info(vec![audio(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("a.mkv"));
        let kind = probe::TrackKind::Audio;

        // x.ac3 became a source through an earlier probe…
        let extra = info(vec![audio(0)]);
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
        let probe = info(vec![audio(0), audio(1)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("a.mkv"));
        let extra = info(vec![audio(0)]);
        let probed = |r| Message::ExtraProbed(id, probe::TrackKind::Audio, "x.ac3".into(), r);
        let borrowed = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready(session) => (
                session.context().sources.len(),
                session.edits().spec.extras.len(),
                session
                    .plan()
                    .changes
                    .iter()
                    .filter(|c| matches!(c, changes::Change::Add { .. }))
                    .count(),
            ),
            _ => unreachable!(),
        };

        let _ = app.handle(probed(Ok(extra.clone())));
        assert_eq!(borrowed(&app), (2, 1, 1));

        app.files.get_mut(id).unwrap().job = Some(JobState::Queued(Tools::default()));
        let _ = app.handle(probed(Ok(extra)));
        assert_eq!(
            borrowed(&app),
            (2, 1, 1),
            "a file with a job takes no extras"
        );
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
        let with_cover = |uid| MediaInfo {
            chapters: probe::SourceChapters::None,
            attachments: vec![cover(uid)],
            container: remuxkit_core::probe::ContainerInfo {
                format: Some("matroska,webm".to_owned()),
                ..Default::default()
            },
            tracks: vec![audio(0)],
        };

        // the active file's probe starts the load
        app.shown = Shown::File(a);
        let _ = app.handle(Message::Probed(a, Ok(with_cover(10))));
        assert!(!app.covers.claim(CoverKey::Uid(10)));

        // a file probed in the background waits for its turn
        let _ = app.handle(Message::Probed(b, Ok(with_cover(20))));
        assert!(app.covers.claim(CoverKey::Uid(20)), "not yet");
        app.covers.insert(CoverKey::Uid(20), None);

        let _ = app.handle(Message::Select(b));
        assert!(!app.covers.claim(CoverKey::Uid(20)));
    }

    #[test]
    fn picked_attachments_join_the_active_file() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let probe = info(vec![audio(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("a.mkv"));
        app.dialog_open = true;
        let attached = |app: &App| match &app.files.get(id).unwrap().probe {
            Probe::Ready(session) => (
                session.edits().spec.attached_files().count(),
                session
                    .plan()
                    .changes
                    .iter()
                    .filter(|c| matches!(c, changes::Change::Attach { .. }))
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

        app.files.get_mut(id).unwrap().job = Some(JobState::Queued(Tools::default()));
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
        let probe = info(vec![audio(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("a.mkv"));
        app.shown = Shown::File(id);
        let kind = probe::TrackKind::Subtitle;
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
    fn an_encode_switched_off_takes_away_the_dolby_vision_set_it_made() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        let mut probe = info(vec![dolby_vision_7(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.shown = Shown::File(id);
        let track = spec::TrackRef::input(0);
        let dolby_vision = |app: &App| {
            let Probe::Ready(session) = &app.files.get(id).unwrap().probe else {
                unreachable!()
            };
            let video = session.edits().spec.transform(track);
            video
                .and_then(spec::Intents::video)
                .and_then(|video| video.dolby_vision.clone())
        };
        let send = |app: &mut App, edit| {
            let _ = app.handle(Message::Workbench(workbench::Message::VideoEdit(
                track, edit,
            )));
        };

        send(&mut app, workbench::VideoEdit::Encode(true));
        assert!(
            dolby_vision(&app).is_some(),
            "an encode cannot keep profile 7"
        );
        send(&mut app, workbench::VideoEdit::Encode(false));
        assert_eq!(dolby_vision(&app), None);

        // so does the set an encode made when it moved to AV1, and then to
        // a GPU without AV1, which took it back to HEVC
        send(&mut app, workbench::VideoEdit::Encode(true));
        let av1 = workbench::VideoEdit::Codec(spec::VideoCodec::Av1, None);
        send(&mut app, av1);
        assert!(dolby_vision(&app).is_some(), "AV1 cannot keep profile 7");
        let vulkan = workbench::EncodeOnPick {
            encoder: spec::VideoEncoder::Vulkan,
            gpu: Some("GPU".to_owned()),
            codecs: vec![(spec::VideoCodec::Hevc, 16)],
        };
        send(&mut app, workbench::VideoEdit::EncodeOn(vulkan, None));
        assert!(dolby_vision(&app).is_some());
        send(&mut app, workbench::VideoEdit::Encode(false));
        assert_eq!(dolby_vision(&app), None);

        // a set the user edited stays theirs
        send(&mut app, workbench::VideoEdit::Encode(true));
        let target = workbench::VideoEdit::Target(spec::DvTarget::Profile81);
        send(&mut app, target);
        send(&mut app, workbench::VideoEdit::Encode(false));
        assert!(dolby_vision(&app).is_some());
    }

    #[test]
    fn the_open_file_is_refused_as_its_own_extra() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let probe = info(vec![audio(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("a.mkv"));

        let kind = probe::TrackKind::Audio;
        let _ = app.handle(Message::ExtraPicked(id, kind, vec!["a.mkv".into()]));
        let file = app.files.get(id).unwrap();
        let reasons: Vec<String> = (file.picks.iter())
            .filter_map(|p| Some(p.failure.as_ref()?.reason(p.kind, &p.path)))
            .collect();
        assert_eq!(reasons, ["the open file itself"]);
    }

    #[test]
    fn a_file_without_the_class_is_refused_with_a_reason() {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("a.mkv".into());
        let probe = info(vec![audio(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe.clone(), Path::new("a.mkv"));
        let kind = probe::TrackKind::Subtitle;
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
        let _ = app.handle(Message::ExtraProbed(id, kind, "x.mkv".into(), Ok(probe)));
        assert_eq!(
            strips(&app),
            ["a.mkv · no subtitle tracks", "x.mkv · no subtitle tracks"]
        );
        let Probe::Ready(session) = &app.files.get(id).unwrap().probe else {
            unreachable!()
        };
        assert_eq!(
            (
                session.context().sources.len(),
                session.edits().spec.extras.len()
            ),
            (1, 0),
            "never became a source"
        );
    }
}
