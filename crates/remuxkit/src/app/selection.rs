use std::path::{Path, PathBuf};

use iced::keyboard::Modifiers;
use iced::widget::text::Wrapping;
use iced::widget::{Id, button, container, row, text};
use iced::{Center, Fill, Task};
use remuxkit_core::plan::PlanContext;

use super::dialogs::{pick_attachments, pick_folder};
use super::{App, Message, Shown};
use crate::bulk::{self, FileEdit, RowEdit, TypedIn};
use crate::files::{Edits, FileEntry, FileId, Probe};
use crate::focus::{Area, QUEUE, RAIL};
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::{self, SIDE, TableKey};

/// The stop of the button that selects every file
const SELECT_ALL: Id = Id::new("rail.select_all");
/// The stop of `‹ Back to 10 files`
const BACK: Id = Id::new("selection.back");

impl App {
    /// A press on the rail's row of `file`. It opens the file alone. With
    /// Ctrl held, or Cmd on macOS, it adds the file to the selected ones or
    /// takes it out of them. With Shift held, it selects every file from
    /// the one pressed before
    pub(super) fn on_rail_row(&mut self, file: FileId) -> Task<Message> {
        if self.modifiers.shift() {
            return self.select(self.bulk.range_to(file, &self.files));
        }
        if !self.modifiers.command() {
            return self.handle(Message::Select(file));
        }

        let mut selected = match self.shown {
            Shown::Nothing => Vec::new(),
            // the selection behind an open file is another one
            Shown::File(open) => vec![open],
            Shown::Selection => self.bulk.files(&self.files),
        };
        match selected.iter().position(|of| *of == file) {
            // the file that is open alone stays open
            Some(_) if self.shown != Shown::Selection => return Task::none(),
            Some(at) => {
                selected.remove(at);
            }
            None => selected.push(file),
        }
        self.bulk.start_ranges_at(file);

        self.select(selected)
    }

    /// Selects `files` and shows them together. A single file opens alone
    pub(super) fn select(&mut self, files: Vec<FileId>) -> Task<Message> {
        self.end_name(false);
        let several = files.len() > 1;
        match self.bulk.select(files) {
            Some(alone) => self.handle(Message::Select(alone)),
            None if several => self.show_selection(),
            None => Task::none(),
        }
    }

    /// Shows the selected files in place of the open one
    pub(super) fn show_selection(&mut self) -> Task<Message> {
        if self.selected_files().is_empty() {
            return Task::none();
        }
        self.shown = Shown::Selection;
        // the files compared are others, or were edited alone
        let selected = self.bulk.files(&self.files);
        bulk::settle(&mut self.files, &selected);

        Task::batch([self.close_page(), self.focus_new_view()])
    }

    /// Gives the focus to the table of the view that takes the place of
    /// another one, as the control that was pressed for it goes. The lists of
    /// files keep it
    pub(super) fn focus_new_view(&mut self) -> Task<Message> {
        if self.focus.holds(&RAIL) || self.focus.holds(&QUEUE) {
            return Task::none();
        }

        self.focus_table(self.focus.seen)
    }

    /// Closes the pane of the selected files once nothing is left that it
    /// edits, and gives its focus to the table
    pub(super) fn close_empty_pane(&mut self) -> Task<Message> {
        if !self.bulk.close_empty_pane(&self.files) || self.focus.area != Area::Right {
            return Task::none();
        }

        self.focus_table(self.focus.seen)
    }

    /// A message of the panes of the selected files
    pub(super) fn on_bulk(&mut self, message: bulk::Message) -> Task<Message> {
        // the pointer passes over rows while a name is typed
        match message {
            bulk::Message::Hover(row, over) => {
                self.bulk.hover(row, over);
                return Task::none();
            }
            bulk::Message::PointerLeftMap => {
                self.bulk.leave_map();
                return Task::none();
            }
            _ => {}
        }
        // what is typed or waits is not made yet, so it goes first
        if matches!(message, bulk::Message::Undo) && self.bulk.give_up_unmade() {
            return self.leave_field();
        }
        let types = matches!(
            message,
            bulk::Message::NameTyped(..)
                | bulk::Message::NameDone(_)
                | bulk::Message::LanguageTyped(_)
        );
        if !types {
            self.end_name(false);
        }
        // the press left the field of a name that has to be asked about first
        let is_edit_of_rows = match &message {
            bulk::Message::Edit(..) | bulk::Message::EditAll(..) => true,
            bulk::Message::Pane(message) => {
                !matches!(message, workbench::Message::Processing(None))
            }
            _ => false,
        };
        if is_edit_of_rows && self.bulk.name_waits() {
            return Task::none();
        }
        if !message.is_edit() {
            return self.on_bulk_message(message);
        }

        let selected = match &message {
            bulk::Message::Picked(files, _) => files.clone(),
            _ => self.bulk.files(&self.files),
        };
        let takes_sources = matches!(message, bulk::Message::ResetAll);
        let before = self.bulk.before(&self.files, &selected, takes_sources);
        let typed = TypedIn::of(&message);
        let task = self.on_bulk_message(message);
        match typed {
            Some(field) => self.bulk.undo.note_typed(&mut self.files, before, field),
            None => self.bulk.undo.note(&mut self.files, before),
        }

        task
    }

    /// Ends the typing of a name in a row
    /// (`bulk::State::end_name`). It is an edit of its own
    pub(super) fn end_name(&mut self, entered: bool) {
        let selected = self.bulk.files(&self.files);
        let before = self.bulk.before(&self.files, &selected, false);
        self.bulk.end_name(&mut self.files, entered);
        self.bulk.undo.note(&mut self.files, before);
    }

    fn on_bulk_message(&mut self, message: bulk::Message) -> Task<Message> {
        match message {
            bulk::Message::Open(file) => self.handle(Message::Select(file)),
            bulk::Message::Unfold(track, open) => {
                self.bulk.unfold(track, open);
                Task::none()
            }
            bulk::Message::UnfoldAttachment(key, open) => {
                self.bulk.unfold_attachment(key, open);
                Task::none()
            }
            bulk::Message::EditName(row) => {
                let field = self.bulk.edit_name(row);
                self.enter_field(field)
            }
            bulk::Message::Flags(row) => {
                self.bulk.toggle_flags(row);
                Task::none()
            }
            bulk::Message::NotTaken | bulk::Message::Hover(..) | bulk::Message::PointerLeftMap => {
                Task::none()
            }
            bulk::Message::NameTyped(row, name) => {
                self.bulk.type_name(row, name);
                Task::none()
            }
            bulk::Message::NameDone(_) => {
                self.bulk.end_name(&mut self.files, true);
                self.leave_field()
            }
            bulk::Message::Undo => {
                self.bulk.take_back(&mut self.files);
                Task::none()
            }
            bulk::Message::ResetAll => {
                self.bulk.give_up_waiting();
                self.bulk.close_unset_sections();
                self.bulk.forget_orders();
                self.edit_selection(|context, edits| {
                    let mut state = workbench::State::default();
                    bulk::reset_container(edits);
                    workbench::reset_all(&mut state, edits, &mut context.sources);
                });
                for file in self.bulk.files(&self.files) {
                    if let Some(file) = self.files.get_mut(file) {
                        file.crop_detections.clear();
                    }
                }
                Task::none()
            }
            bulk::Message::LanguageTyped(typed) => {
                self.bulk.search_languages(&typed);
                Task::none()
            }
            bulk::Message::LanguageClosed => {
                self.bulk.end_language_search();
                // the keys act on the row again, unless they went elsewhere
                let of_row = self.bulk.field_of(&self.files, TableKey::Language);
                match of_row.is_some_and(|field| self.focus.holds(&field)) {
                    true => self.leave_field(),
                    false => Task::none(),
                }
            }
            bulk::Message::Edit(row, edit @ RowEdit::Language(_)) => {
                self.bulk.edit_row(&mut self.files, row, edit);
                // the box does not say that it closed when one was picked
                self.bulk.end_language_search();
                self.leave_field()
            }
            bulk::Message::Edit(row, edit) => {
                self.bulk.edit_row(&mut self.files, row, edit);
                Task::none()
            }
            bulk::Message::EditFiles(edit) => {
                let selected = self.bulk.files(&self.files);
                bulk::edit_files(&mut self.files, &selected, &edit);
                Task::none()
            }
            bulk::Message::ChooseFolder => self.choose_folder(),
            bulk::Message::ChooseAttachments => self.choose_attachments(),
            bulk::Message::Picked(files, edit) => {
                self.dialog_open = false;
                if let Some(edit) = edit {
                    bulk::edit_files(&mut self.files, &files, &edit);
                }

                // a file that was opened meanwhile shows its covers
                match self.shown.file() {
                    Some(open) => self.load_covers(open),
                    None => Task::none(),
                }
            }
            bulk::Message::Processing(scope) => {
                self.bulk.open_pane(scope);
                Task::none()
            }
            bulk::Message::Pane(message @ workbench::Message::PickDecodeOn(_)) => {
                self.handle(Message::Workbench(message))
            }
            bulk::Message::Pane(message @ workbench::Message::OpenParameterEditor(_)) => {
                match self.bulk.asks_of_videos(&self.files, &message) {
                    true => Task::none(),
                    false => self.open_shared_parameter_editor(),
                }
            }
            bulk::Message::Pane(message) => {
                let kept = self.keep_pick(&message);
                if let workbench::Message::PickEncodeOn(_, pick, _) = &message {
                    self.workbench.start_encodes_on(pick.clone());
                }
                let start = self.workbench.encode_start();
                self.bulk.edit_in_pane(&mut self.files, start, message);
                kept
            }
            bulk::Message::PutBack(tracks) => {
                let selected = self.bulk.files(&self.files);
                bulk::put_back(&mut self.files, &selected, &tracks);
                for (file, track) in tracks {
                    if let Some(file) = self.files.get_mut(file) {
                        file.set_crop_detection(track, None);
                    }
                }
                Task::none()
            }
            bulk::Message::Ignore(tracks, on) => {
                bulk::ignore(&mut self.files, &tracks, on);
                Task::none()
            }
            bulk::Message::Order(answer) => {
                let opens_page = answer != bulk::OrderAnswer::Cancel && self.bulk.page_waits();
                let start = self.workbench.encode_start();
                self.bulk.answer_order(&mut self.files, start, answer);
                match opens_page && !self.bulk.waits() {
                    true => self.open_shared_parameter_editor(),
                    false => self.leave_field(),
                }
            }
            bulk::Message::EditAll(kind, edit) => {
                self.bulk.give_up_waiting();
                let selected = self.bulk.files(&self.files);
                let reach = bulk::class_reach(&self.files, &selected, kind, &edit);
                bulk::make(&mut self.files, &selected, &reach, &edit);
                Task::none()
            }
            bulk::Message::Answer(files, (about, edit), yes) => {
                let selected = self.bulk.files(&self.files);
                let about = (about.as_str(), &edit);
                bulk::answer(&mut self.files, &selected, &files, about, yes);
                Task::none()
            }
            bulk::Message::Apply => self.apply_to_selection(),
            bulk::Message::RemuxUnchanged(files, set) => {
                for file in files {
                    let session = self.files.get_mut(file).and_then(FileEntry::editable);
                    if let Some(session) = session {
                        session.edit(|_, edits| edits.remux_unchanged = set);
                    }
                }
                Task::none()
            }
            bulk::Message::Dequeue(files) => {
                files.into_iter().for_each(|file| self.dequeue(file));
                Task::none()
            }
            bulk::Message::Retry(files) => {
                self.retry(files);
                self.pump()
            }
            bulk::Message::EditAgain(files) => {
                for file in files {
                    // a failed edit in place comes back with its edits
                    if let Some(entry) = self.files.get_mut(file) {
                        entry.bring_back_lost_edits();
                    }
                    self.close_report(file);
                }
                Task::none()
            }
            bulk::Message::OpenFolder(file) => {
                self.open_folder(file);
                Task::none()
            }
            bulk::Message::Cancel(files) => {
                files.into_iter().for_each(|file| self.cancel(file));
                Task::none()
            }
        }
    }

    /// Asks for the folder that the outputs of the selected files go to. The
    /// answer is for the files of now, whatever is selected by then
    fn choose_folder(&mut self) -> Task<Message> {
        let selected = self.selected_files();
        let files = bulk::reached(&selected);
        let output = selected.iter().find_map(|file| match &file.probe {
            Probe::Ready(session) if files.contains(&file.id) => {
                Some(session.edits().output_path())
            }
            _ => None,
        });
        let Some(folder) = output.as_deref().and_then(Path::parent) else {
            return Task::none();
        };

        let folder = folder.to_owned();
        self.dialog(
            move |parent| pick_folder(parent, &folder),
            move |picked: Option<PathBuf>| {
                let edit = picked.map(FileEdit::Folder);
                Message::Bulk(bulk::Message::Picked(files.clone(), edit))
            },
        )
    }

    /// Asks for files to attach to the files that are selected now
    fn choose_attachments(&mut self) -> Task<Message> {
        let files = bulk::reached(&self.selected_files());

        self.dialog(
            |parent| pick_attachments(parent, "Attach files to every selected file"),
            move |picked: Vec<PathBuf>| {
                let edit = (!picked.is_empty()).then_some(FileEdit::Attach(picked));
                Message::Bulk(bulk::Message::Picked(files.clone(), edit))
            },
        )
    }

    /// Does `edit` to every selected file that edits reach
    fn edit_selection(&mut self, edit: impl Fn(&mut PlanContext, &mut Edits)) {
        for file in bulk::reached(&self.selected_files()) {
            let session = self.files.get_mut(file).and_then(FileEntry::editable);
            if let Some(session) = session {
                session.edit(&edit);
            }
        }
    }

    /// Queues the failed jobs of `files` again as they were. One that would
    /// now write over a file of another job goes back to the edits instead,
    /// and the review then says why it cannot run
    fn retry(&mut self, mut files: Vec<FileId>) {
        files.retain(|file| {
            let file = self.files.get_mut(*file).filter(|file| file.can_retry());
            file.map(FileEntry::bring_back_lost_edits).is_some()
        });
        let clashes = bulk::clashes_in_queue(&files, &self.files);
        for file in files {
            match clashes.contains_key(&file) {
                true => self.close_report(file),
                false => self.enqueue(file),
            }
        }
    }

    /// Queues the jobs of the selected files that will change, in the order
    /// of the rail. None while an edit of them waits for an answer, since
    /// the jobs would go without it
    pub(super) fn apply_to_selection(&mut self) -> Task<Message> {
        self.end_name(false);
        if self.bulk.waits() {
            return Task::none();
        }
        // what was typed is in the files only now
        self.bulk.settle_in_place(&mut self.files);
        let changing = bulk::changing(&self.selected_files(), &self.files);
        if !changing.is_empty() {
            self.bulk.undo.clear();
        }
        for file in changing {
            self.enqueue(file);
        }

        self.pump()
    }

    /// The selected files in the order of the rail, also while one of them
    /// is open alone
    pub(super) fn selected_files(&self) -> Vec<&FileEntry> {
        let files = self.files.iter();

        files.filter(|file| self.bulk.holds(file.id)).collect()
    }

    /// Over the rail's list: how many files it has or how many of them are
    /// selected, and the button that selects them all
    pub(super) fn selection_head(&self) -> Option<Element<'_, Message>> {
        let files = self.files.iter().count();
        if files < 2 {
            return None;
        }

        let (count, all) = match self.shown {
            Shown::Selection => match (self.selected_files().len(), files) {
                (selected, all) if selected == all => (format!("All {all} files selected"), None),
                (selected, all) => (
                    format!("{selected} of {all} files selected"),
                    Some(format!("Add {} more", all - selected)),
                ),
            },
            _ => (format!("{files} files"), Some("Bulk edit".to_owned())),
        };
        let count = text(count)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::dim)
            .width(Fill);
        let all = all.map(|label| {
            let all = widgets::small_button(label)
                .on_press(Message::SelectAll)
                .style(theme::button::secondary);
            self.focus.control(Area::Rail, SELECT_ALL, all)
        });

        // as high with the button as without it
        let head = row![count]
            .extend(all)
            .height(theme::CONTROL_HEIGHT)
            .spacing(8)
            .align_y(Center);

        Some(head.into())
    }

    /// `‹ Back to 10 files`, over a file opened while files are selected
    pub(super) fn back_to_selection(&self) -> Option<Element<'_, Message>> {
        let selected = self.selected_files().len();
        if selected == 0 {
            return None;
        }

        let label = text(format!("Back to {selected} files"))
            .size(theme::text::SMALL)
            .font(theme::font::UI_MEDIUM);
        let chevron = theme::icon::glyph(theme::icon::CHEVRON_LEFT).size(theme::text::SMALL);
        let back = button(row![chevron, label].spacing(2).align_y(Center))
            .on_press(Message::BackToSelection)
            .padding([2, 4])
            .style(theme::button::link);
        let back = self.focus.control(Area::Workbench, BACK, back);

        Some(container(back).padding([0.0, SIDE]).into())
    }

    /// Selects every file on the rail
    pub(super) fn select_all(&mut self) -> Task<Message> {
        self.select(self.files.iter().map(|file| file.id).collect())
    }

    /// The file the keys go on from: the open one, or the first of the
    /// selected ones while those are shown
    pub(super) fn first_shown(&self) -> Option<FileId> {
        match self.shown {
            Shown::Selection => self.bulk.files(&self.files).first().copied(),
            _ => self.shown.file(),
        }
    }

    /// The keys held with a press of the pointer
    pub(super) fn on_modifiers(&mut self, modifiers: Modifiers) -> Task<Message> {
        self.modifiers = modifiers;

        Task::none()
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::testing::{audio, matroska_info};
    use remuxkit_core::tools::Tools;

    use super::*;
    use crate::files::{JobState, Probe, failed_job};

    /// An app with `count` probed files on the rail, the first of them open
    fn with_files(count: usize) -> (App, Vec<FileId>) {
        let mut app = App::new(Tools::default());
        let mut ids = Vec::new();
        for at in 0..count {
            let path = std::path::PathBuf::from(format!("m/{at}.mkv"));
            let (id, _) = app.files.open(path.clone());
            let probe = Probe::ready(matroska_info(vec![audio(1)]), &path);
            app.files.get_mut(id).unwrap().probe = probe;
            ids.push(id);
        }
        let _ = app.update(Message::Select(ids[0]));

        (app, ids)
    }

    fn press(app: &mut App, file: FileId, held: Modifiers) {
        let _ = app.update(Message::Modifiers(held));
        let _ = app.update(Message::RailRow(file));
        let _ = app.update(Message::Modifiers(Modifiers::empty()));
    }

    /// The files edited together. None while a file is open alone
    fn together(app: &App) -> Vec<FileId> {
        match app.shown {
            Shown::Selection => app.bulk.files(&app.files),
            _ => Vec::new(),
        }
    }

    #[test]
    fn command_adds_a_file_to_the_open_one_and_takes_it_out_again() {
        let (mut app, ids) = with_files(4);
        press(&mut app, ids[2], Modifiers::COMMAND);
        assert_eq!(together(&app), [ids[0], ids[2]]);
        assert_eq!(app.shown.file(), None, "no file is open alone");

        press(&mut app, ids[1], Modifiers::COMMAND);
        assert_eq!(together(&app), ids[..3], "in the order of the rail");

        press(&mut app, ids[0], Modifiers::COMMAND);
        press(&mut app, ids[1], Modifiers::COMMAND);
        assert_eq!(app.shown, Shown::File(ids[2]), "one file is no selection");
    }

    #[test]
    fn command_on_the_open_file_leaves_it_open() {
        let (mut app, ids) = with_files(2);
        press(&mut app, ids[0], Modifiers::COMMAND);
        assert_eq!(app.shown, Shown::File(ids[0]));
    }

    #[test]
    fn command_while_a_file_is_open_leaves_out_the_selection_behind_it() {
        let (mut app, ids) = with_files(5);
        press(&mut app, ids[2], Modifiers::SHIFT);
        press(&mut app, ids[3], Modifiers::empty());
        assert_eq!(app.shown, Shown::File(ids[3]));

        press(&mut app, ids[4], Modifiers::COMMAND);
        assert_eq!(together(&app), [ids[3], ids[4]]);
    }

    #[test]
    fn shift_selects_from_the_file_pressed_before_in_either_direction() {
        let (mut app, ids) = with_files(5);
        press(&mut app, ids[2], Modifiers::empty());
        press(&mut app, ids[4], Modifiers::SHIFT);
        assert_eq!(together(&app), ids[2..]);

        press(&mut app, ids[1], Modifiers::SHIFT);
        assert_eq!(together(&app), ids[1..3], "from the same file again");
    }

    #[test]
    fn a_selected_file_opens_alone_and_the_selection_is_still_there() {
        let (mut app, ids) = with_files(3);
        assert!(app.back_to_selection().is_none());
        let _ = app.update(Message::SelectAll);
        assert_eq!(together(&app), ids);

        press(&mut app, ids[1], Modifiers::empty());
        assert_eq!(app.shown, Shown::File(ids[1]));
        assert!(app.back_to_selection().is_some());

        let _ = app.update(Message::BackToSelection);
        assert_eq!(together(&app), ids);
    }

    #[test]
    fn a_removed_file_leaves_the_selection_and_the_last_one_left_opens() {
        let (mut app, ids) = with_files(3);
        let _ = app.select_all();
        let _ = app.update(Message::Remove(ids[0]));
        assert_eq!(together(&app), ids[1..]);

        let _ = app.update(Message::Remove(ids[1]));
        assert_eq!(app.shown, Shown::File(ids[2]));
    }

    #[test]
    fn a_folders_files_join_the_rail_beside_a_selection_and_a_dropped_file_opens() {
        let (mut app, ids) = with_files(2);
        let _ = app.select_all();
        let _ = app.update(Message::Found(vec!["m/found.mkv".into()]));
        assert_eq!(together(&app), ids);
        assert_eq!(app.files.iter().count(), 3);

        let _ = app.update(Message::FileDropped("m/dropped.mkv".into()));
        assert!(matches!(app.shown, Shown::File(_)));
    }

    #[test]
    fn an_edit_of_a_single_file_reaches_none_of_the_selected_ones() {
        let (mut app, ids) = with_files(2);
        let _ = app.select_all();
        let track = remuxkit_core::spec::TrackRef::input(1);
        let toggle = crate::workbench::Message::Toggle(track);
        let _ = app.update(Message::Workbench(toggle));
        for id in ids {
            let Probe::Ready(session) = &app.files.get(id).unwrap().probe else {
                unreachable!()
            };
            assert_eq!(session.edits().spec.tracks.len(), 1);
        }
    }

    /// Gives the file a new title, so that its job has a change to make
    fn retitle(app: &mut App, file: FileId) {
        let Probe::Ready(session) = &mut app.files.get_mut(file).unwrap().probe else {
            unreachable!()
        };
        let title = remuxkit_core::spec::Edit::Set("New".to_owned());
        session.edit(|_, edits| edits.spec.title = title);
    }

    #[test]
    fn apply_queues_the_files_that_will_change_and_no_others() {
        let (mut app, ids) = with_files(4);
        app.paused = true;
        retitle(&mut app, ids[1]);
        retitle(&mut app, ids[3]);
        let _ = app.update(Message::Bulk(bulk::Message::Apply));
        assert!(app.queue.is_empty(), "nothing is selected");

        let _ = app.update(Message::SelectAll);
        let _ = app.update(Message::Bulk(bulk::Message::Apply));
        assert_eq!(app.queue, [ids[1], ids[3]]);

        let _ = app.update(Message::Bulk(bulk::Message::Apply));
        assert_eq!(app.queue.len(), 2, "a queued file is not queued again");

        // both jobs are taken back, and the file that has none stays as it is
        let all = Message::Bulk(bulk::Message::Dequeue(ids.clone()));
        let _ = app.update(all);
        assert!(app.queue.is_empty());
        assert!(app.files.iter().all(|file| file.job.is_none()));
        assert_eq!(
            bulk::changing(&app.selected_files(), &app.files),
            [ids[1], ids[3]]
        );
    }

    #[test]
    fn edit_again_takes_reports_away_and_leaves_jobs_that_wait() {
        let (mut app, ids) = with_files(3);
        app.files.get_mut(ids[0]).unwrap().job = Some(failed_job());
        app.files.get_mut(ids[1]).unwrap().job = Some(JobState::Queued(Tools::default()));

        let _ = app.update(Message::Bulk(bulk::Message::EditAgain(ids.clone())));
        let job_of = |id| &app.files.get(id).unwrap().job;
        assert!(job_of(ids[0]).is_none());
        assert!(matches!(job_of(ids[1]), Some(JobState::Queued(_))));
    }

    #[test]
    fn retry_queues_only_failed_jobs_that_can_run_again() {
        let (mut app, ids) = with_files(3);
        app.paused = true;
        for id in &ids[..2] {
            retitle(&mut app, *id);
            app.files.get_mut(*id).unwrap().job = Some(failed_job());
        }
        app.files.get_mut(ids[1]).unwrap().probe = Probe::Waiting;

        let _ = app.update(Message::Bulk(bulk::Message::Retry(ids.clone())));
        assert_eq!(app.queue, [ids[0]]);
        let read_again = &app.files.get(ids[1]).unwrap().job;
        assert!(matches!(read_again, Some(JobState::Failed { .. })));
    }

    #[test]
    fn undo_takes_back_an_edit_of_many_files_until_they_are_queued() {
        let (mut app, ids) = with_files(2);
        app.paused = true;
        let _ = app.update(Message::SelectAll);
        let changed = |app: &App| {
            let sessions = ids
                .iter()
                .filter_map(|id| match &app.files.get(*id)?.probe {
                    Probe::Ready(session) => Some(!session.plan().changes.is_empty()),
                    _ => None,
                });
            sessions.collect::<Vec<_>>()
        };
        let set_forced = || {
            let kind = remuxkit_core::probe::TrackKind::Audio;
            let forced = remuxkit_core::spec::TrackFlag::Forced;
            Message::Bulk(bulk::Message::EditAll(kind, RowEdit::Flag(forced, true)))
        };
        let undo = || Message::Bulk(bulk::Message::Undo);

        let _ = app.update(set_forced());
        assert_eq!(changed(&app), [true, true]);
        let _ = app.update(undo());
        assert_eq!(changed(&app), [false, false]);

        let _ = app.update(set_forced());
        let _ = app.update(Message::Bulk(bulk::Message::Apply));
        assert_eq!(app.queue, ids);
        let _ = app.update(undo());
        assert_eq!(changed(&app), [true, true], "the jobs run with the edit");
    }
}
