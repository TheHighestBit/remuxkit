use iced::Task;
use remuxkit_core::spec::TrackRef;

use super::keys::enter_set_name;
use super::update::editing;
use super::{App, Message, Page, Shown};
use crate::bulk::{self, Before, TypedIn};
use crate::files::{Edits, FileEntry, Probe};
use crate::focus::Area;
use crate::parameter_editor;
use crate::saved_sets;
use crate::workbench::{self, Scope};

fn edits(file: &FileEntry) -> Option<&Edits> {
    match &file.probe {
        Probe::Ready(session) => Some(session.edits()),
        _ => None,
    }
}

impl App {
    /// Opens the page of every parameter of the encoder of `track`, a
    /// track of the open file whose encode is in expert mode. The file
    /// must take edits
    pub(super) fn open_parameter_editor(&mut self, track: TrackRef) -> Task<Message> {
        let Some(file) = self.shown.file() else {
            return Task::none();
        };
        let Some(session) = editing(&mut self.files, self.shown.file()) else {
            return Task::none();
        };
        let Some(page) = parameter_editor::Page::new(file, track, session.edits()) else {
            return Task::none();
        };

        self.open_page(Page::Parameters(page))
    }

    /// Opens the page of every parameter for the line that the video tracks
    /// of the selected files share
    pub(super) fn open_shared_parameter_editor(&mut self) -> Task<Message> {
        let Some((id, track)) = self.bulk.sharer_of_line(&self.files) else {
            return Task::none();
        };
        let edits = self.files.get(id).and_then(edits);
        let page = edits.and_then(|edits| parameter_editor::Page::new(id, track, edits));
        let Some(page) = page else {
            return Task::none();
        };

        self.bulk.close_pane();
        self.open_page(Page::Parameters(page))
    }

    /// Acts on the page. What it does to the line of its track it does to
    /// the line of the others, while it is of the selected files
    pub(super) fn on_parameter_editor(
        &mut self,
        message: parameter_editor::Message,
    ) -> Task<Message> {
        if matches!(message, parameter_editor::Message::Close) {
            return self.close_parameter_editor();
        }

        let Some(Page::Parameters(page)) = &mut self.page else {
            return Task::none();
        };
        let together = (self.shown == Shown::Selection).then(|| {
            let selected = self.bulk.files(&self.files);
            let before = Before::of(&self.files, &selected, false);

            (selected, before)
        });
        let typed = match &message {
            parameter_editor::Message::Line(_) => Some(TypedIn::Line),
            parameter_editor::Message::Typed(name, _) => Some(TypedIn::Parameter(name)),
            _ => None,
        };
        let line = page.line().text();
        let Some(session) = editing(&mut self.files, Some(page.file())) else {
            return Task::none();
        };

        // the stop that held the focus stood one place after the stop it
        // goes to
        if let Some(to) = parameter_editor::stop_after(&message, &self.focus.at) {
            self.focus.at = to;
            self.focus.place = self.focus.place.saturating_sub(1);
        }

        let leaves_sets = matches!(message, parameter_editor::Message::LeaveSets);
        // the page names the set, and the store keeps it or lets it go
        let held = &self.saved_sets;
        let used = match &message {
            parameter_editor::Message::TakeSet(set) => Some(set.clone()),
            parameter_editor::Message::SaveSet => page.set_to_save(held),
            _ => None,
        };
        let stored = match &message {
            parameter_editor::Message::SaveSet => {
                (used.clone()).map(|set| Task::perform(saved_sets::save(set), Message::SavedSets))
            }
            parameter_editor::Message::RemoveSet => page.set_to_remove().map(|name| {
                let (codec, encoder) = page.encoder();
                let removed = saved_sets::remove(codec, encoder, name.to_owned());

                Task::perform(removed, Message::SavedSets)
            }),
            _ => None,
        };
        let shown = session
            .edit(|_, edits| page.update(message, edits, held))
            .map(Message::ParameterEditor);
        if let Some((selected, before)) = together {
            let now = page.line().text();
            if now != line || used.is_some() {
                bulk::share_line(&mut self.files, &selected, &now, used.as_ref());
            }
            match typed {
                Some(field) => self.bulk.undo.note_typed(&mut self.files, before, field),
                None => self.bulk.undo.note(&mut self.files, before),
            }
        }
        // the button stands one place after the field of the name
        if let Some(to) = page.stop_once_asked(&self.focus.at) {
            self.focus.at = to;
            self.focus.place += 1;
        }
        // a question taken back gave way to the field of the name, which
        // took the typing
        let to_the_name = (leaves_sets && page.asks_for_a_name()).then(enter_set_name);
        let kept = used.map(|set| self.keep_set(&set));

        Task::batch(
            [shown]
                .into_iter()
                .chain(stored)
                .chain(kept)
                .chain(to_the_name),
        )
    }

    /// Closes the page of an encode's parameters, and opens PROCESSING of
    /// its track, or of its tracks, again. A focus in the page goes to the table
    fn close_parameter_editor(&mut self) -> Task<Message> {
        let is_the_editor = |page: &mut Page| matches!(page, Page::Parameters(_));
        let Some(page) = self.page.take_if(is_the_editor) else {
            return Task::none();
        };

        Task::batch([self.reopen_pane_of(&page), self.leave_closed_page()])
    }

    /// Opens PROCESSING of the track whose parameters `page` showed.
    /// Another page has no pane to go back to
    pub(super) fn reopen_pane_of(&mut self, page: &Page) -> Task<Message> {
        let Page::Parameters(page) = page else {
            return Task::none();
        };
        if self.shown == Shown::Selection {
            self.bulk.open_video_pane();
            return Task::none();
        }
        let pane = Some(Scope::Track(page.track()));

        self.handle(Message::Workbench(workbench::Message::Processing(pane)))
    }

    /// Brings the names of saved sets in each file's encodes in step with
    /// the lines of the encodes and the sets the app holds
    /// (`Edits::name_saved_sets`). A file with a job keeps the names its
    /// job was queued with
    pub(super) fn sync_saved_set_names(&mut self) {
        let sets = &self.saved_sets;
        for file in self.files.iter_mut() {
            if file.job.is_some() {
                continue;
            }
            if let Probe::Ready(session) = &mut file.probe {
                session.name_saved_sets(sets);
            }
        }
    }

    /// Makes the page of an encode's parameters follow the edits of its
    /// file. The page closes once the file is no longer the open one,
    /// takes no edits, or holds no encode in expert mode for the track. That
    /// of the selected files closes once they no longer share a line, or
    /// its file is not the first of them
    pub(super) fn sync_parameter_editor(&mut self) -> Task<Message> {
        let is_the_editor = |page: &mut Page| matches!(page, Page::Parameters(_));
        let Some(Page::Parameters(page)) = self.page.take_if(is_the_editor) else {
            return Task::none();
        };

        let file = match self.shown {
            Shown::Selection => {
                let sharer = self.bulk.sharer_of_line(&self.files);
                let is_of_page = sharer == Some((page.file(), page.track()));

                self.files.get(page.file()).filter(|_| is_of_page)
            }
            _ => (self.active_file()).filter(|file| file.id == page.file() && !file.held_by_job()),
        };
        match file.and_then(edits).and_then(|edits| page.following(edits)) {
            Some(page) => {
                self.page = Some(Page::Parameters(page));
                Task::none()
            }
            None => self.leave_closed_page(),
        }
    }

    /// Gives the focus to the table when it was in a page that closed
    fn leave_closed_page(&mut self) -> Task<Message> {
        match self.focus.area {
            Area::Workbench | Area::PageList => self.focus_table(self.focus.seen),
            _ => Task::none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use iced::keyboard::key::Named;
    use iced::keyboard::{Key, Modifiers};
    use iced::widget::text_editor::{Action, Edit};
    use remuxkit_core::encoder_parameters::{SavedSet, SavedSets, read_line, table_of};
    use remuxkit_core::ops::{ParameterTrial, TriedTrack};
    use remuxkit_core::spec::{EncoderSettings, Intents, VideoCodec, VideoEncode, VideoEncoder};
    use remuxkit_core::testing::{hdr10, numbered_matroska_info};
    use remuxkit_core::tools::Tools;

    use super::super::KeyPress;
    use super::*;
    use crate::files::FileId;
    use crate::focus::{Focus, Seen};
    use crate::jobs;
    use crate::widgets::stop::{DrawnStop, StopKind, StopWalk};
    use crate::workbench::VideoEdit;

    const TRACK: TrackRef = TrackRef::input(0);

    /// An app whose one file has a video track. Its PROCESSING pane is
    /// open on the track, whose encode is in expert mode
    fn app_with_a_line() -> (App, FileId) {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        let probe = numbered_matroska_info(vec![hdr10(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.shown = Shown::File(id);
        app.paused = true;
        // the workbench takes the file with the first message, which
        // closes a pane opened before
        let _ = app.update(Message::Tick);
        send(
            &mut app,
            workbench::Message::Processing(Some(Scope::Track(TRACK))),
        );
        send(
            &mut app,
            workbench::Message::VideoEdit(TRACK, VideoEdit::Encode(true)),
        );
        let expert = VideoEdit::Expert(true, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, expert));

        (app, id)
    }

    fn send(app: &mut App, message: workbench::Message) {
        let _ = app.update(Message::Workbench(message));
    }

    fn open_editor(app: &mut App) {
        send(app, workbench::Message::OpenParameterEditor(TRACK));
    }

    fn in_editor(app: &mut App, message: parameter_editor::Message) {
        let _ = app.update(Message::ParameterEditor(message));
    }

    /// Types `text` over the whole line in the page's field
    fn type_line(app: &mut App, text: &str) {
        let paste = Edit::Paste(Arc::new(text.to_owned()));
        in_editor(app, parameter_editor::Message::Line(Action::SelectAll));
        in_editor(app, parameter_editor::Message::Line(Action::Edit(paste)));
    }

    /// Presses the row of the parameter `name` in the page
    fn press_row(app: &mut App, name: &'static str) {
        in_editor(app, parameter_editor::Message::Add(name));
    }

    /// Gives the parameter `name` the value `value` on its row in the page
    fn set_on_row(app: &mut App, name: &'static str, value: &str) {
        let set = parameter_editor::Message::Set(name, value.to_owned());
        in_editor(app, set);
    }

    /// Leaves `text` in the field on the row of the parameter `name`, as
    /// a key in the field does
    fn type_on_row(app: &mut App, name: &'static str, text: &str) {
        let typed = parameter_editor::Message::Typed(name, text.to_owned());
        in_editor(app, typed);
    }

    /// A set of `line` for the CPU's encoder of `codec`, under `name`
    fn set(name: &str, codec: VideoCodec, line: &str) -> SavedSet {
        let table = table_of(codec, VideoEncoder::Cpu).unwrap();
        let parameters = read_line(table, line).unwrap();

        SavedSet::new(name, table, parameters).unwrap()
    }

    /// Makes `sets` the app's saved sets, as a read of the store does
    fn hold(app: &mut App, sets: Vec<SavedSet>) {
        let mut held = SavedSets::default();
        for set in sets {
            held.save(set);
        }
        let _ = app.update(Message::SavedSets(Ok(held)));
    }

    /// The name that the page's field of a set's name holds
    fn typed_set_name(app: &App) -> Option<&str> {
        editor(app).expect("the page is open").typed_set_name()
    }

    /// Types `typed` where the cursor of the page's field is
    fn type_in(app: &mut App, typed: &str) {
        for typed in typed.chars() {
            let insert = Action::Edit(Edit::Insert(typed));
            in_editor(app, parameter_editor::Message::Line(insert));
        }
    }

    /// The text in the page's field
    fn line(app: &App) -> String {
        editor(app).expect("the page is open").line_text()
    }

    fn editor(app: &App) -> Option<&parameter_editor::Page> {
        match &app.page {
            Some(Page::Parameters(page)) => Some(page),
            _ => None,
        }
    }

    fn encode(app: &App, id: FileId) -> Option<VideoEncode> {
        let Probe::Ready(session) = &app.files.get(id)?.probe else {
            return None;
        };
        let spec = &session.edits().spec;

        spec.transform(TRACK).and_then(Intents::video_encode)
    }

    /// The value the encode's line gives the parameter `name`
    fn given(app: &App, id: FileId, name: &str) -> Option<String> {
        match encode(app, id)?.settings {
            EncoderSettings::Expert { parameters, .. } => {
                parameters.value_of(name).map(str::to_owned)
            }
            EncoderSettings::Simple { .. } => None,
        }
    }

    #[test]
    fn the_editor_opens_on_the_line_of_the_pane_and_closes_back_to_the_pane() {
        let (mut app, _) = app_with_a_line();
        send(
            &mut app,
            workbench::Message::EncoderLine(TRACK, Action::SelectAll),
        );
        let paste = Edit::Paste(Arc::new("--preset slow   --crf 17".to_owned()));
        send(
            &mut app,
            workbench::Message::EncoderLine(TRACK, Action::Edit(paste)),
        );

        open_editor(&mut app);
        let page = editor(&app).expect("the page of the track's parameters");
        assert_eq!(page.line_text(), "--preset slow   --crf 17", "as typed");
        assert_eq!(page.open_group(), Some("Rate control"));
        assert_eq!(app.workbench.processing(), None, "a page closes the pane");

        in_editor(&mut app, parameter_editor::Message::Close);
        assert!(app.page.is_none());
        assert_eq!(app.workbench.processing(), Some(Scope::Track(TRACK)));
    }

    #[test]
    fn escape_closes_the_editor_back_to_the_pane() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);

        let escape = KeyPress {
            key: Key::Named(Named::Escape),
            modifiers: Modifiers::empty(),
            repeat: false,
        };
        let _ = app.on_key(escape, false);
        assert!(app.page.is_none());
        assert_eq!(app.workbench.processing(), Some(Scope::Track(TRACK)));
    }

    #[test]
    fn a_line_typed_in_the_editor_becomes_the_encodes_parameters() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);

        type_line(&mut app, "--preset slow --crf 17 --aq-mode 3");
        assert_eq!(given(&app, id, "aq-mode").as_deref(), Some("3"));
        assert_eq!(given(&app, id, "crf").as_deref(), Some("17"));
        let page = editor(&app).expect("the page stays open");
        assert_eq!(page.line_text(), "--preset slow --crf 17 --aq-mode 3");

        // the pane's field holds what the page's field held
        in_editor(&mut app, parameter_editor::Message::Close);
        open_editor(&mut app);
        let page = editor(&app).expect("the page opens again");
        assert_eq!(page.line_text(), "--preset slow --crf 17 --aq-mode 3");
    }

    #[test]
    fn a_press_on_a_parameter_adds_it_to_the_line_at_its_default() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        let before = line(&app);

        press_row(&mut app, "aq-mode");
        assert_eq!(line(&app), format!("{before} --aq-mode 2"));
        assert_eq!(given(&app, id, "aq-mode").as_deref(), Some("2"));

        // the default is selected, so what is typed takes its place
        type_in(&mut app, "3");
        assert_eq!(line(&app), format!("{before} --aq-mode 3"));
        assert_eq!(given(&app, id, "aq-mode").as_deref(), Some("3"));
    }

    #[test]
    fn a_press_on_a_switch_adds_it_turned_the_other_way_than_its_default() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        let before = line(&app);

        // off by default, then on by default
        press_row(&mut app, "strict-cbr");
        press_row(&mut app, "cutree");
        assert_eq!(line(&app), format!("{before} --strict-cbr --no-cutree"));
        assert_eq!(given(&app, id, "strict-cbr").as_deref(), Some("1"));
        assert_eq!(given(&app, id, "cutree").as_deref(), Some("0"));
    }

    #[test]
    fn a_parameter_without_a_default_a_line_may_give_is_added_by_its_name_alone() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        let before = line(&app);

        // the table has no default for it
        press_row(&mut app, "bitrate");
        assert_eq!(line(&app), format!("{before} --bitrate "));
        assert_eq!(
            given(&app, id, "bitrate"),
            None,
            "the line waits for a value"
        );

        type_in(&mut app, "8000");
        assert_eq!(given(&app, id, "bitrate").as_deref(), Some("8000"));

        // its default is `auto`, which only the encoder picks
        press_row(&mut app, "min-keyint");
        assert_eq!(line(&app), format!("{before} --bitrate 8000 --min-keyint "));
    }

    #[test]
    fn a_press_on_a_row_writes_a_line_of_recorded_settings_as_options_first() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "crf=18 / no-sao");

        press_row(&mut app, "aq-mode");
        assert_eq!(line(&app), "--crf 18 --no-sao --aq-mode 2");
        assert_eq!(given(&app, id, "sao").as_deref(), Some("0"));
        assert_eq!(given(&app, id, "aq-mode").as_deref(), Some("2"));

        // options stay as they were typed
        type_line(&mut app, "--crf=18");
        press_row(&mut app, "aq-mode");
        assert_eq!(line(&app), "--crf=18 --aq-mode 2");
    }

    #[test]
    fn a_press_adds_nothing_the_line_gives_and_nothing_to_a_line_that_does_not_read() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let before = line(&app);

        press_row(&mut app, "crf");
        assert_eq!(line(&app), before, "the line gives it");

        type_line(&mut app, "--preset slow --crf");
        press_row(&mut app, "aq-mode");
        assert_eq!(line(&app), "--preset slow --crf");
    }

    #[test]
    fn a_press_adds_nothing_the_line_gives_under_another_of_its_names() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18 --ip-factor 1.2");

        press_row(&mut app, "ipratio");
        assert_eq!(line(&app), "--crf 18 --ip-factor 1.2");
    }

    #[test]
    fn a_value_set_on_a_row_goes_where_the_line_has_the_parameter() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18 --preset slow");

        set_on_row(&mut app, "crf", "21.5");
        assert_eq!(line(&app), "--crf 21.5 --preset slow");
        assert_eq!(given(&app, id, "crf").as_deref(), Some("21.5"));
    }

    #[test]
    fn a_value_set_on_the_row_of_a_parameter_the_line_leaves_out_goes_to_the_lines_end() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18 --preset slow");

        set_on_row(&mut app, "aq-mode", "3");
        assert_eq!(line(&app), "--crf 18 --preset slow --aq-mode 3");
        assert_eq!(given(&app, id, "aq-mode").as_deref(), Some("3"));
    }

    #[test]
    fn a_value_set_on_a_row_writes_the_whole_line_as_the_encoders_own_program_takes_it() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf=18   --preset slow");

        set_on_row(&mut app, "aq-mode", "3");
        assert_eq!(line(&app), "--crf 18 --preset slow --aq-mode 3");
    }

    #[test]
    fn a_switch_set_on_a_row_is_written_as_x265_takes_a_switch() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18");

        set_on_row(&mut app, "cutree", "0");
        assert_eq!(line(&app), "--crf 18 --no-cutree");
        assert_eq!(given(&app, id, "cutree").as_deref(), Some("0"));

        set_on_row(&mut app, "cutree", "1");
        assert_eq!(line(&app), "--crf 18 --cutree");
        assert_eq!(given(&app, id, "cutree").as_deref(), Some("1"));
    }

    #[test]
    fn an_empty_value_set_on_a_row_takes_the_parameter_out_of_the_line() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18 --preset slow");

        set_on_row(&mut app, "crf", "");
        assert_eq!(line(&app), "--preset slow");
        assert_eq!(given(&app, id, "crf"), None);

        set_on_row(&mut app, "preset", "");
        assert_eq!(line(&app), "", "the last parameter leaves an empty line");
        assert_eq!(given(&app, id, "preset"), None);
    }

    #[test]
    fn a_field_that_is_emptied_keeps_its_row_and_puts_what_is_typed_next_back_in_its_place() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--ip-factor 1.3 --bframes 8");
        in_editor(&mut app, parameter_editor::Message::ShowChanged);

        type_on_row(&mut app, "ipratio", "1");
        type_on_row(&mut app, "ipratio", "");
        assert_eq!(line(&app), "--bframes 8", "the line is without it");
        assert_eq!(given(&app, id, "ip-factor"), None);
        assert_eq!(listed(&app), ["ipratio", "bframes"], "its row stays");

        type_on_row(&mut app, "ipratio", "2");
        assert_eq!(line(&app), "--ip-factor 2 --bframes 8");
        assert_eq!(listed(&app), ["ipratio", "bframes"]);

        // the last parameter of a line goes back to its end
        type_on_row(&mut app, "bframes", "");
        assert_eq!(listed(&app), ["ipratio", "bframes"]);
        type_on_row(&mut app, "bframes", "4");
        assert_eq!(line(&app), "--ip-factor 2 --bframes 4");
    }

    #[test]
    fn the_row_of_an_emptied_field_goes_with_the_next_thing_done_elsewhere() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18 --bframes 8");
        in_editor(&mut app, parameter_editor::Message::ShowChanged);

        type_on_row(&mut app, "crf", "");
        assert_eq!(listed(&app), ["crf", "bframes"]);
        set_on_row(&mut app, "bframes", "4");
        assert_eq!(listed(&app), ["bframes"]);

        // what is typed then goes to the line's end, as for any parameter
        // the line leaves out
        type_on_row(&mut app, "crf", "20");
        assert_eq!(line(&app), "--bframes 4 --crf 20");
    }

    #[test]
    fn a_picker_shows_the_value_of_a_name_before_the_value_of_that_number() {
        let (mut app, _) = app_with_a_line();
        let av1 = VideoEdit::Codec(VideoCodec::Av1, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, av1));
        let nvenc = workbench::EncodeOnPick {
            encoder: VideoEncoder::Nvenc,
            gpu: Some("GPU".to_owned()),
            codecs: vec![(VideoCodec::Hevc, 22), (VideoCodec::Av1, 30)],
        };
        let on_nvenc = VideoEdit::EncodeOn(nvenc, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, on_nvenc));
        let expert = VideoEdit::Expert(true, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, expert));
        open_editor(&mut app);
        let picked = |app: &App| editor(app).unwrap().value_picked_for("level");

        // NVENC's AV1 level `3` has the number 4, and its level `4` the
        // number 8
        type_line(&mut app, "-level 4");
        assert_eq!(picked(&app), Some("4"));
        type_line(&mut app, "-level 9");
        assert_eq!(picked(&app), Some("4.1"), "a number that is no name");
        type_line(&mut app, "-level 24");
        assert_eq!(picked(&app), Some("auto"));
    }

    #[test]
    fn a_row_sets_a_parameter_under_the_name_the_line_calls_it() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18 --ip-factor 1.2");

        set_on_row(&mut app, "ipratio", "1.5");
        assert_eq!(line(&app), "--crf 18 --ip-factor 1.5");
        assert_eq!(given(&app, id, "ip-factor").as_deref(), Some("1.5"));

        set_on_row(&mut app, "ipratio", "");
        assert_eq!(line(&app), "--crf 18");
    }

    #[test]
    fn a_value_set_on_a_row_leaves_the_parameter_in_the_line_once() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18 --preset slow --crf 20");

        set_on_row(&mut app, "crf", "22");
        assert_eq!(line(&app), "--crf 22 --preset slow");
    }

    #[test]
    fn a_value_the_table_refuses_goes_from_a_row_into_the_line_all_the_same() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18");

        set_on_row(&mut app, "aq-mode", "9");
        assert_eq!(line(&app), "--crf 18 --aq-mode 9");
        assert_eq!(given(&app, id, "aq-mode").as_deref(), Some("9"));
    }

    #[test]
    fn a_row_sets_nothing_in_a_line_that_does_not_read() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18");
        type_line(&mut app, "--crf 18 --preset");

        set_on_row(&mut app, "aq-mode", "3");
        assert_eq!(line(&app), "--crf 18 --preset");
        assert_eq!(given(&app, id, "aq-mode"), None);

        set_on_row(&mut app, "crf", "");
        assert_eq!(line(&app), "--crf 18 --preset");
        assert_eq!(given(&app, id, "crf").as_deref(), Some("18"));
    }

    #[test]
    fn a_picked_set_becomes_the_line() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        let grain = set(
            "grain",
            VideoCodec::Hevc,
            "--preset slower --crf 17 --no-sao",
        );

        in_editor(&mut app, parameter_editor::Message::TakeSet(grain));

        assert_eq!(line(&app), "--preset slower --crf 17 --no-sao");
        assert_eq!(given(&app, id, "crf").as_deref(), Some("17"));
        assert_eq!(given(&app, id, "sao").as_deref(), Some("0"));
    }

    /// The name of the saved set the file's encode holds, and the line of
    /// the encode in the list of the file's changes
    fn named_in_the_changes(app: &App, id: FileId) -> (Option<String>, String) {
        let Probe::Ready(session) = &app.files.get(id).unwrap().probe else {
            panic!("the file is probed");
        };
        let name = encode(app, id)
            .unwrap()
            .settings
            .saved_set()
            .map(str::to_owned);
        let changes = &session.plan().changes;
        let of_the_encode = changes
            .iter()
            .find(|change| change.to_string().contains("encode"));

        (name, of_the_encode.unwrap().to_string())
    }

    #[test]
    fn the_changes_name_the_saved_set_while_the_line_is_that_set() {
        let (mut app, id) = app_with_a_line();
        let grain = set("grain, level 5.1", VideoCodec::Hevc, "--crf 17 --no-sao");
        hold(&mut app, vec![grain.clone()]);
        open_editor(&mut app);
        let in_quotes = "video #0 encode: hevc → hevc · \"grain, level 5.1\"";
        let as_a_line = |line: &str| format!("video #0 encode: hevc → hevc · {line}");

        in_editor(&mut app, parameter_editor::Message::TakeSet(grain));
        let named = Some("grain, level 5.1".to_owned());
        assert_eq!(
            named_in_the_changes(&app, id),
            (named.clone(), in_quotes.to_owned())
        );

        // another line is the user's own
        type_line(&mut app, "--crf 18 --no-sao");
        let own = (None, as_a_line("--crf 18 --no-sao"));
        assert_eq!(named_in_the_changes(&app, id), own);

        // the set's parameters typed again are the set
        type_line(&mut app, "--crf   17 --no-sao");
        assert_eq!(named_in_the_changes(&app, id).0, named);

        // a line that does not read is no set, though the encode still
        // holds the parameters that read last
        type_line(&mut app, "--crf 17 --no-sao --aq-mode");
        assert_eq!(named_in_the_changes(&app, id).0, None);
    }

    #[test]
    fn a_line_that_two_sets_hold_is_the_set_it_last_came_from_or_was_saved_as() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        let same = "--crf 17 --no-sao";
        let hevc = VideoCodec::Hevc;
        let (first, second) = (set("first", hevc, same), set("second", hevc, same));
        hold(&mut app, vec![first.clone(), second.clone()]);
        let named = |app: &App| {
            let shown = editor(app).unwrap().set_shown(&app.saved_sets);
            let in_the_changes = named_in_the_changes(app, id).0;

            (shown.map(str::to_owned), in_the_changes)
        };
        let both = |name: &str| (Some(name.to_owned()), Some(name.to_owned()));

        // a line that was typed is the first of them
        type_line(&mut app, same);
        assert_eq!(named(&app), both("first"));

        in_editor(&mut app, parameter_editor::Message::TakeSet(second));
        assert_eq!(named(&app), both("second"));
        in_editor(&mut app, parameter_editor::Message::TakeSet(first.clone()));
        assert_eq!(named(&app), both("first"));

        // the store answers a save with the sets it holds now
        in_editor(&mut app, parameter_editor::Message::NameSet);
        let typed = parameter_editor::Message::SetNameTyped("third".to_owned());
        in_editor(&mut app, typed);
        in_editor(&mut app, parameter_editor::Message::SaveSet);
        let third = set("third", hevc, same);
        let second = set("second", hevc, same);
        hold(&mut app, vec![first.clone(), second.clone(), third]);
        assert_eq!(named(&app), both("third"));

        // a set that is gone leaves the line to the first that holds it
        hold(&mut app, vec![first, second]);
        assert_eq!(named(&app), both("first"));
    }

    #[test]
    fn the_changes_follow_the_sets_the_app_holds() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 17 --no-sao");
        assert_eq!(named_in_the_changes(&app, id).0, None);

        // the line was saved under a name
        hold(
            &mut app,
            vec![set("grain", VideoCodec::Hevc, "--crf 17 --no-sao")],
        );
        assert_eq!(named_in_the_changes(&app, id).0.as_deref(), Some("grain"));

        // the set was saved over with another line
        hold(&mut app, vec![set("grain", VideoCodec::Hevc, "--crf 19")]);
        let own = "video #0 encode: hevc → hevc · --crf 17 --no-sao";
        assert_eq!(named_in_the_changes(&app, id), (None, own.to_owned()));

        // SVT-AV1's set of the same parameters is not x265's
        hold(&mut app, vec![set("other", VideoCodec::Av1, "--crf 17")]);
        type_line(&mut app, "--crf 17");
        assert_eq!(named_in_the_changes(&app, id).0, None);
    }

    #[test]
    fn a_file_with_a_job_keeps_the_name_it_was_queued_with() {
        let (mut app, id) = app_with_a_line();
        let grain = set("grain", VideoCodec::Hevc, "--crf 17 --no-sao");
        hold(&mut app, vec![grain.clone()]);
        send(&mut app, workbench::Message::TakeSet(TRACK, grain));
        assert_eq!(named_in_the_changes(&app, id).0.as_deref(), Some("grain"));

        let queued = crate::files::JobState::Queued(Tools::default());
        app.files.get_mut(id).unwrap().job = Some(queued);
        hold(&mut app, Vec::new());

        assert_eq!(named_in_the_changes(&app, id).0.as_deref(), Some("grain"));
    }

    #[test]
    fn a_set_of_another_encoder_changes_no_line() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 18");
        let of_svt_av1 = set("film", VideoCodec::Av1, "--crf 30");

        in_editor(&mut app, parameter_editor::Message::TakeSet(of_svt_av1));
        assert_eq!(line(&app), "--crf 18");
    }

    #[test]
    fn a_set_taken_or_saved_on_the_page_is_what_the_next_encode_starts_at() {
        let started_at = |app: &mut App, id: FileId| {
            // a track of another file has no line to come back to
            let (other, _) = app.files.open("m/other.mkv".into());
            let probe = numbered_matroska_info(vec![hdr10(0)]);
            app.files.get_mut(other).unwrap().probe = Probe::ready(probe, Path::new("m/other.mkv"));
            let _ = app.update(Message::Select(other));
            send(
                app,
                workbench::Message::VideoEdit(TRACK, VideoEdit::Encode(true)),
            );
            let line = encode(app, other).unwrap().expert_line();
            let _ = app.update(Message::Remove(other));
            let _ = app.update(Message::Select(id));
            line
        };
        let (mut app, id) = app_with_a_line();
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        hold(&mut app, vec![grain.clone()]);
        open_editor(&mut app);
        let taken = parameter_editor::Message::TakeSet(grain.clone());
        in_editor(&mut app, taken.clone());
        // the line is the set already, so no trial of a new line starts
        let task = app.update(Message::ParameterEditor(taken));
        assert_eq!(task.units(), 1, "the save of the pick");
        assert_eq!(started_at(&mut app, id).as_deref(), Some("--crf 17"));

        open_editor(&mut app);
        type_line(&mut app, "--crf 21");
        in_editor(&mut app, parameter_editor::Message::NameSet);
        let name = parameter_editor::Message::SetNameTyped("fast".to_owned());
        in_editor(&mut app, name);
        in_editor(&mut app, parameter_editor::Message::SaveSet);
        // the store kept it
        hold(
            &mut app,
            vec![grain, set("fast", VideoCodec::Hevc, "--crf 21")],
        );
        assert_eq!(started_at(&mut app, id).as_deref(), Some("--crf 21"));
    }

    #[test]
    fn the_line_is_saved_under_the_name_that_was_typed() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 17 --no-sao");
        assert_eq!(typed_set_name(&app), None);

        in_editor(&mut app, parameter_editor::Message::NameSet);
        assert_eq!(typed_set_name(&app), Some(""));
        let name = parameter_editor::Message::SetNameTyped(" grain ".to_owned());
        in_editor(&mut app, name);

        let named = editor(&app).unwrap().set_to_save(&app.saved_sets);
        assert_eq!(
            named,
            Some(set("grain", VideoCodec::Hevc, "--crf 17 --no-sao"))
        );

        in_editor(&mut app, parameter_editor::Message::SaveSet);
        assert_eq!(typed_set_name(&app), None, "a saved line asks no name");
    }

    #[test]
    fn nothing_is_saved_without_a_name_nor_from_a_line_that_does_not_read() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 17");

        in_editor(&mut app, parameter_editor::Message::NameSet);
        let spaces = parameter_editor::Message::SetNameTyped("  ".to_owned());
        in_editor(&mut app, spaces);
        assert_eq!(editor(&app).unwrap().set_to_save(&app.saved_sets), None);
        in_editor(&mut app, parameter_editor::Message::SaveSet);
        assert_eq!(typed_set_name(&app), Some("  "), "the name is still asked");

        let name = parameter_editor::Message::SetNameTyped("grain".to_owned());
        in_editor(&mut app, name);
        type_line(&mut app, "--crf 17 --preset");
        assert_eq!(editor(&app).unwrap().set_to_save(&app.saved_sets), None);
    }

    #[test]
    fn a_save_under_a_name_in_use_asks_before_it_replaces_the_set() {
        let (mut app, _) = app_with_a_line();
        hold(&mut app, vec![set("grain", VideoCodec::Hevc, "--crf 17")]);
        open_editor(&mut app);
        type_line(&mut app, "--crf 19");
        let to_save = |app: &App| editor(app).unwrap().set_to_save(&app.saved_sets);
        let to_replace = |app: &App| editor(app).unwrap().set_to_replace().map(str::to_owned);

        in_editor(&mut app, parameter_editor::Message::NameSet);
        let name = parameter_editor::Message::SetNameTyped("grain".to_owned());
        in_editor(&mut app, name);
        assert_eq!(to_save(&app), None, "nothing is saved over a set unasked");

        in_editor(&mut app, parameter_editor::Message::SaveSet);
        assert_eq!(to_replace(&app).as_deref(), Some("grain"));
        assert_eq!(
            to_save(&app),
            Some(set("grain", VideoCodec::Hevc, "--crf 19"))
        );

        in_editor(&mut app, parameter_editor::Message::LeaveSets);
        assert_eq!(to_replace(&app), None);
        assert_eq!(typed_set_name(&app), Some("grain"), "back at the name");
        assert_eq!(to_save(&app), None);

        in_editor(&mut app, parameter_editor::Message::SaveSet);
        in_editor(&mut app, parameter_editor::Message::SaveSet);
        assert_eq!(to_replace(&app), None, "the second press saved");
        assert_eq!(typed_set_name(&app), None);
    }

    #[test]
    fn a_name_in_use_by_another_encoders_set_is_saved_without_a_question() {
        let (mut app, _) = app_with_a_line();
        hold(&mut app, vec![set("grain", VideoCodec::Av1, "--crf 30")]);
        open_editor(&mut app);
        type_line(&mut app, "--crf 19");

        in_editor(&mut app, parameter_editor::Message::NameSet);
        let name = parameter_editor::Message::SetNameTyped("grain".to_owned());
        in_editor(&mut app, name);

        let named = editor(&app).unwrap().set_to_save(&app.saved_sets);
        assert_eq!(named, Some(set("grain", VideoCodec::Hevc, "--crf 19")));
    }

    #[test]
    fn a_name_is_asked_starting_at_the_set_the_line_came_from() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        in_editor(&mut app, parameter_editor::Message::TakeSet(grain));
        set_on_row(&mut app, "crf", "19");

        in_editor(&mut app, parameter_editor::Message::NameSet);
        assert_eq!(typed_set_name(&app), Some("grain"));

        in_editor(&mut app, parameter_editor::Message::LeaveSets);
        assert_eq!(typed_set_name(&app), None);
    }

    #[test]
    fn a_name_is_asked_empty_once_the_set_the_line_came_from_is_removed() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        in_editor(&mut app, parameter_editor::Message::TakeSet(grain));

        let ask = parameter_editor::Message::AskToRemoveSet("grain".to_owned());
        in_editor(&mut app, ask);
        in_editor(&mut app, parameter_editor::Message::RemoveSet);
        in_editor(&mut app, parameter_editor::Message::NameSet);
        assert_eq!(typed_set_name(&app), Some(""));
    }

    #[test]
    fn a_set_is_removed_only_after_the_page_asked_and_was_told_to() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let to_remove = |app: &App| editor(app).unwrap().set_to_remove().map(str::to_owned);
        assert_eq!(to_remove(&app), None);

        in_editor(&mut app, parameter_editor::Message::RemoveSet);
        assert_eq!(to_remove(&app), None, "nothing was asked about");

        let ask = parameter_editor::Message::AskToRemoveSet("grain".to_owned());
        in_editor(&mut app, ask.clone());
        assert_eq!(to_remove(&app).as_deref(), Some("grain"));

        in_editor(&mut app, parameter_editor::Message::LeaveSets);
        assert_eq!(to_remove(&app), None, "the question was taken back");

        in_editor(&mut app, ask);
        in_editor(&mut app, parameter_editor::Message::RemoveSet);
        assert_eq!(to_remove(&app), None, "the page asks once for a removal");
    }

    #[test]
    fn another_encoder_asks_a_name_from_nothing() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        in_editor(&mut app, parameter_editor::Message::TakeSet(grain));
        in_editor(&mut app, parameter_editor::Message::NameSet);

        let av1 = VideoEdit::Codec(VideoCodec::Av1, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, av1));
        assert_eq!(typed_set_name(&app), None, "x265's set is not SVT-AV1's");

        in_editor(&mut app, parameter_editor::Message::NameSet);
        assert_eq!(typed_set_name(&app), Some(""));
    }

    #[test]
    fn another_encoder_is_searched_for_nothing() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        search(&mut app, "crf");
        in_editor(&mut app, parameter_editor::Message::ShowChanged);
        search(&mut app, "sao");

        let av1 = VideoEdit::Codec(VideoCodec::Av1, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, av1));

        let page = editor(&app).expect("the page stays open");
        assert_eq!(page.searched(), "");
        assert!(page.open_group().is_some(), "a group's rows show");
    }

    #[test]
    fn escape_takes_back_what_the_page_asks_of_a_set_before_it_closes_the_editor() {
        let (mut app, _) = app_with_a_line();
        hold(&mut app, vec![set("grain", VideoCodec::Hevc, "--crf 17")]);
        open_editor(&mut app);
        in_editor(&mut app, parameter_editor::Message::NameSet);
        let name = parameter_editor::Message::SetNameTyped("grain".to_owned());
        in_editor(&mut app, name);
        in_editor(&mut app, parameter_editor::Message::SaveSet);
        assert_eq!(editor(&app).unwrap().set_to_replace(), Some("grain"));
        let escape = || KeyPress {
            key: Key::Named(Named::Escape),
            modifiers: Modifiers::empty(),
            repeat: false,
        };

        let _ = app.on_key(escape(), false);
        assert_eq!(typed_set_name(&app), Some("grain"), "back at the name");

        let _ = app.on_key(escape(), false);
        assert_eq!(typed_set_name(&app), None);

        let ask = parameter_editor::Message::AskToRemoveSet("grain".to_owned());
        in_editor(&mut app, ask);
        let _ = app.on_key(escape(), false);
        assert_eq!(editor(&app).unwrap().set_to_remove(), None);

        let _ = app.on_key(escape(), false);
        assert!(app.page.is_none());
    }

    #[test]
    fn the_app_holds_the_sets_the_store_gave_and_why_it_gave_none() {
        let (mut app, _) = app_with_a_line();
        let grain = set("grain", VideoCodec::Hevc, "--crf 17");
        hold(&mut app, vec![grain.clone()]);
        assert_eq!(app.saved_sets.iter().collect::<Vec<_>>(), [&grain]);
        assert_eq!(app.saved_sets_problem, None);

        let _ = app.update(Message::SavedSets(Err("the file does not read".to_owned())));
        assert_eq!(app.saved_sets.iter().collect::<Vec<_>>(), [&grain]);
        assert_eq!(
            app.saved_sets_problem.as_deref(),
            Some("the file does not read")
        );

        hold(&mut app, Vec::new());
        assert_eq!(app.saved_sets_problem, None, "a read that worked clears it");
    }

    /// Searches the page's parameters for `text`
    fn search(app: &mut App, text: &str) {
        in_editor(app, parameter_editor::Message::Search(text.to_owned()));
    }

    /// The names of the parameters the page's rows are of
    fn listed(app: &App) -> Vec<&'static str> {
        editor(app).expect("the page is open").listed_names()
    }

    #[test]
    fn a_search_lists_what_it_matches_by_name_before_what_it_matches_by_description() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);

        search(&mut app, "crf");

        let names = listed(&app);
        let by_name = names.iter().take_while(|name| name.contains("crf")).count();
        assert_eq!(names[..by_name], ["crf", "crf-max", "crf-min"]);
        let described = &names[by_name..];
        assert!(described.contains(&"vbv-maxrate"), "{described:?}");
        assert!(!described.iter().any(|name| name.contains("crf")));
        let page = editor(&app).unwrap();
        assert_eq!(page.open_group(), Some("Rate control"), "kept for later");
    }

    #[test]
    fn a_search_lists_the_closest_name_first() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);

        // x265's table has `bframes` before `me`, and `me` before `subme`
        search(&mut app, "me");

        let names = listed(&app);
        let at = |name: &str| names.iter().position(|listed| *listed == name).unwrap();
        assert_eq!(at("me"), 0, "the name itself");
        assert!(at("merange") < at("bframes"), "then a name it starts");
        assert!(at("bframes") < at("subme"), "the rest in the table's order");

        // no part of `constrained-intra` is `cip`, its second name
        search(&mut app, "cip");
        assert_eq!(
            listed(&app)[0],
            "constrained-intra",
            "a second name counts alike"
        );

        search(&mut app, "no-sao");
        assert_eq!(listed(&app)[0], "sao", "a switch by its name after `no-`");
    }

    #[test]
    fn a_search_finds_a_parameter_as_a_line_writes_it_and_by_its_second_name() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);

        search(&mut app, "--no-sao");
        assert!(listed(&app).starts_with(&["sao"]), "{:?}", listed(&app));

        search(&mut app, "  --AQ_Mode ");
        assert_eq!(listed(&app)[0], "aq-mode");

        // x265 takes `ip-factor` for `ipratio`
        search(&mut app, "--ip-factor");
        assert_eq!(listed(&app), ["ipratio"]);

        search(&mut app, "no parameter is called this");
        assert_eq!(listed(&app), [""; 0]);

        // spaces alone search for nothing
        search(&mut app, "   ");
        assert_eq!(listed(&app)[0], "crf", "the open group's rows");
    }

    #[test]
    fn a_press_on_a_group_ends_the_search() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        in_editor(&mut app, parameter_editor::Message::ShowGroup(2));
        let of_the_group = listed(&app);

        search(&mut app, "crf");
        assert_ne!(listed(&app), of_the_group);
        in_editor(&mut app, parameter_editor::Message::ShowGroup(2));

        let page = editor(&app).unwrap();
        assert_eq!((page.searched(), listed(&app)), ("", of_the_group));
    }

    #[test]
    fn changed_lists_the_parameters_the_line_gives() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--no-sao --crf 17 --preset slower");
        search(&mut app, "crf");

        in_editor(&mut app, parameter_editor::Message::ShowChanged);
        let page = editor(&app).unwrap();
        assert_eq!((page.searched(), page.open_group()), ("", None));
        assert_eq!(listed(&app), ["sao", "crf", "preset"], "as the line");

        // the list follows the line. A parameter given twice has one row
        type_line(&mut app, "--crf 17 --crf 19");
        assert_eq!(listed(&app), ["crf"]);
        set_on_row(&mut app, "crf", "");
        assert_eq!(listed(&app), [""; 0]);
    }

    /// Shows the rows of the group of x265's table with this title
    fn show_group(app: &mut App, title: &str) {
        let table = table_of(VideoCodec::Hevc, VideoEncoder::Cpu).unwrap();
        let group = table.groups.iter().position(|group| group.title == title);
        let shown = parameter_editor::Message::ShowGroup(group.expect("x265 has the group"));
        in_editor(app, shown);
    }

    /// Whether a line of x265 cannot set the parameter `name`
    fn is_closed(name: &str) -> bool {
        let table = table_of(VideoCodec::Hevc, VideoEncoder::Cpu).unwrap();

        table.entry(name).unwrap().closed_because().is_some()
    }

    #[test]
    fn a_row_says_the_default_under_the_lines_preset() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let shown = |app: &App, name: &str| editor(app).unwrap().default_shown_for(name);

        type_line(&mut app, "--crf 17");
        assert_eq!(shown(&app, "bframes").as_deref(), Some("Default `4`"));

        type_line(&mut app, "--preset slower --crf 17");
        let of_the_preset = Some("Default `8` · preset `slower`");
        assert_eq!(shown(&app, "bframes").as_deref(), of_the_preset);
        assert_eq!(shown(&app, "crf").as_deref(), Some("Default `28`"));

        // x265 takes 7 for `slower`
        type_line(&mut app, "--preset 7");
        assert_eq!(shown(&app, "bframes").as_deref(), of_the_preset);

        // `medium` leaves the default as it is
        type_line(&mut app, "--preset medium");
        assert_eq!(shown(&app, "bframes").as_deref(), Some("Default `4`"));
    }

    #[test]
    fn a_press_adds_a_parameter_at_its_default_under_the_lines_preset() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);

        type_line(&mut app, "--preset slower");
        press_row(&mut app, "bframes");
        assert_eq!(line(&app), "--preset slower --bframes 8");

        // `b-adapt` is 2 unless the preset is a fast one
        type_line(&mut app, "--preset ultrafast");
        press_row(&mut app, "b-adapt");
        assert_eq!(line(&app), "--preset ultrafast --b-adapt 0");
    }

    #[test]
    fn a_group_lists_the_parameters_a_line_cannot_set_after_those_it_can() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);

        show_group(&mut app, "Colour and HDR");

        let names = listed(&app);
        let closed: Vec<bool> = names.iter().map(|name| is_closed(name)).collect();
        assert!(names.contains(&"master-display"), "{names:?}");
        assert!(closed.contains(&false), "{names:?}");
        assert!(closed.is_sorted(), "{names:?}");
    }

    #[test]
    fn a_search_finds_a_parameter_a_line_cannot_set_and_a_press_adds_none() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let before = line(&app);

        search(&mut app, "master-display");
        assert_eq!(listed(&app)[0], "master-display");
        press_row(&mut app, "master-display");
        assert_eq!(line(&app), before);

        // x265's table has `analysis-save`, which a line cannot set, before
        // `analysis-reuse-mode`. Of names that match alike, those a line
        // may set come first
        search(&mut app, "analysis");
        let names = listed(&app);
        let starting: Vec<&str> = (names.iter().copied())
            .take_while(|name| name.starts_with("analysis"))
            .collect();
        let closed: Vec<bool> = starting.iter().map(|name| is_closed(name)).collect();
        assert!(closed.contains(&true) && closed.contains(&false));
        assert!(closed.is_sorted(), "{starting:?}");
    }

    #[test]
    fn changed_lists_a_parameter_the_line_cannot_set_and_its_row_takes_it_out() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        type_line(&mut app, "--crf 17 --repeat-headers");
        assert!(is_closed("repeat-headers"));

        in_editor(&mut app, parameter_editor::Message::ShowChanged);
        assert_eq!(listed(&app), ["crf", "repeat-headers"]);

        // the row sets no value
        set_on_row(&mut app, "repeat-headers", "0");
        assert_eq!(line(&app), "--crf 17 --repeat-headers");
        set_on_row(&mut app, "repeat-headers", "");
        assert_eq!(line(&app), "--crf 17");
        assert_eq!(listed(&app), ["crf"]);
    }

    #[test]
    fn escape_ends_a_search_before_it_closes_the_editor() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        search(&mut app, "crf");
        let escape = || KeyPress {
            key: Key::Named(Named::Escape),
            modifiers: Modifiers::empty(),
            repeat: false,
        };

        let _ = app.on_key(escape(), false);
        let page = editor(&app).expect("the page stays open");
        assert_eq!(page.searched(), "");

        let _ = app.on_key(escape(), false);
        assert!(app.page.is_none());
    }

    /// The page's stops as the keys of these tests meet them: the field
    /// that searches, the list of groups, and the control and the take-out
    /// of the row of `crf`
    fn stops_of_the_page() -> StopWalk {
        let drawn = |id, area, kind, place| DrawnStop {
            id,
            area,
            kind,
            place,
            passed: false,
        };
        let search = parameter_editor::SEARCH;

        StopWalk {
            stops: vec![
                drawn(search, Area::Workbench, StopKind::Field, 0),
                drawn(
                    parameter_editor::GROUPS,
                    Area::PageList,
                    StopKind::Region,
                    0,
                ),
                drawn(
                    parameter_editor::control_stop_of("crf"),
                    Area::Workbench,
                    StopKind::Field,
                    1,
                ),
                drawn(
                    parameter_editor::take_out_stop("crf"),
                    Area::Workbench,
                    StopKind::Control,
                    2,
                ),
            ],
            typing: false,
        }
    }

    /// Puts the focus of the keys on the stop at `place` of
    /// `stops_of_the_page`, and shows it
    fn focus_on(app: &mut App, place: usize) {
        app.focus = Focus::on(&stops_of_the_page().stops[place], Seen::Shown);
    }

    fn press(app: &mut App, key: Named) {
        let _ = app.on_key_among_stops(Key::Named(key), Modifiers::empty(), stops_of_the_page());
    }

    #[test]
    fn the_arrows_show_another_group_while_the_keys_are_on_the_list_of_groups() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        focus_on(&mut app, 1);
        let open = |app: &App| editor(app).expect("the page stays open").open_group();
        assert_eq!(open(&app), Some("Rate control"));

        press(&mut app, Named::ArrowDown);
        assert_eq!(open(&app), Some("Frame types"));
        assert_eq!(app.focus.at, parameter_editor::GROUPS, "the focus stays");

        press(&mut app, Named::End);
        assert_eq!(open(&app), Some("Logging"));
        press(&mut app, Named::ArrowDown);
        assert_eq!(open(&app), Some("Logging"), "the list's end holds");

        // `Changed` is the first entry, and lists what the line gives
        press(&mut app, Named::Home);
        assert_eq!(open(&app), None);
        assert_eq!(listed(&app), ["preset", "crf"]);
        press(&mut app, Named::ArrowUp);
        assert_eq!(listed(&app), ["preset", "crf"]);
        press(&mut app, Named::ArrowDown);
        assert_eq!(open(&app), Some("Rate control"));
    }

    #[test]
    fn a_key_on_the_list_of_groups_ends_a_search_at_the_group_open_before_it() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        in_editor(&mut app, parameter_editor::Message::ShowGroup(2));
        search(&mut app, "crf");
        focus_on(&mut app, 1);

        press(&mut app, Named::ArrowDown);
        let page = editor(&app).expect("the page stays open");
        assert_eq!(page.searched(), "");
        assert_eq!(page.open_group(), Some("Analysis"));

        press(&mut app, Named::ArrowDown);
        let page = editor(&app).expect("the page stays open");
        assert_eq!(page.open_group(), Some("Motion search"));
    }

    #[test]
    fn a_hidden_focus_on_the_list_of_groups_only_shows_at_the_first_key() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        focus_on(&mut app, 1);
        app.focus.seen = Seen::Hidden;

        press(&mut app, Named::ArrowDown);
        let page = editor(&app).expect("the page stays open");
        assert_eq!(page.open_group(), Some("Rate control"));
        assert_eq!(app.focus.seen, Seen::Shown);
    }

    #[test]
    fn the_arrows_of_the_pages_controls_pass_the_list_of_groups_by() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let stops = stops_of_the_page().stops;

        focus_on(&mut app, 0);
        press(&mut app, Named::ArrowDown);
        assert_eq!(
            app.focus.at, stops[2].id,
            "from the search to the first row"
        );

        press(&mut app, Named::ArrowDown);
        assert_eq!(app.focus.at, stops[3].id, "a button takes the arrows too");
        press(&mut app, Named::ArrowUp);
        press(&mut app, Named::ArrowUp);
        assert_eq!(app.focus.at, stops[0].id);

        // Tab stops at the list
        press(&mut app, Named::Tab);
        assert_eq!(app.focus.at, parameter_editor::GROUPS);
    }

    #[test]
    fn the_keys_that_ask_for_the_search_get_its_field() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        focus_on(&mut app, 3);
        app.focus.seen = Seen::Hidden;

        let _ = app.on_enter_search(stops_of_the_page());
        assert_eq!(app.focus.at, parameter_editor::SEARCH);
        assert_eq!(app.focus.seen, Seen::Shown);
    }

    #[test]
    fn a_save_from_the_field_of_a_name_in_use_asks_with_the_focus_on_the_way_back() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        hold(&mut app, vec![set("grain", VideoCodec::Hevc, "--crf 17")]);
        let field_of_the_name = DrawnStop {
            id: parameter_editor::SET_NAME,
            area: Area::Workbench,
            kind: StopKind::Field,
            place: 3,
            passed: false,
        };

        // a name no set has is saved, and the focus stays
        in_editor(&mut app, parameter_editor::Message::NameSet);
        app.focus = Focus::on(&field_of_the_name, Seen::Shown);
        let typed = parameter_editor::Message::SetNameTyped("film".to_owned());
        in_editor(&mut app, typed);
        in_editor(&mut app, parameter_editor::Message::SaveSet);
        assert_eq!(app.focus.at, parameter_editor::SET_NAME);

        in_editor(&mut app, parameter_editor::Message::NameSet);
        let typed = parameter_editor::Message::SetNameTyped("grain".to_owned());
        in_editor(&mut app, typed);
        in_editor(&mut app, parameter_editor::Message::SaveSet);
        let page = editor(&app).unwrap();
        assert_eq!(page.set_to_replace(), Some("grain"));
        assert_eq!(
            (&app.focus.at, app.focus.place),
            (&parameter_editor::LEAVE_SETS, 4),
            "the next Enter takes the question back"
        );
    }

    #[test]
    fn the_focus_follows_the_typing_to_the_field_of_a_sets_name() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let drawn = |id, kind, place| DrawnStop {
            id,
            area: Area::Workbench,
            kind,
            place,
            passed: false,
        };
        let field = drawn(parameter_editor::SET_NAME, StopKind::Field, 3);
        let leave = drawn(parameter_editor::LEAVE_SETS, StopKind::Control, 5);
        let walk = |stops| StopWalk {
            stops,
            typing: true,
        };
        let focus = |app: &App| (app.focus.at.clone(), app.focus.place, app.focus.seen);

        // a press of the pointer left the focus on the button that took
        // the question back
        app.focus = Focus::on(&leave, Seen::Placed);
        let _ = app.on_enter_set_name(walk(vec![field.clone(), leave.clone()]));
        assert_eq!(focus(&app), (parameter_editor::SET_NAME, 3, Seen::Placed));

        // a focus that hid stays hidden
        app.focus = Focus::table(Seen::Hidden);
        let _ = app.on_enter_set_name(walk(vec![field, leave.clone()]));
        assert_eq!(focus(&app), (parameter_editor::SET_NAME, 3, Seen::Hidden));

        // without the field the focus stays
        app.focus = Focus::on(&leave, Seen::Shown);
        let _ = app.on_enter_set_name(walk(vec![leave]));
        assert_eq!(app.focus.at, parameter_editor::LEAVE_SETS);
    }

    #[test]
    fn the_focus_goes_to_a_rows_control_once_its_take_out_is_pressed() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        focus_on(&mut app, 3);

        set_on_row(&mut app, "crf", "");
        assert_eq!(given(&app, id, "crf"), None);
        let control = &stops_of_the_page().stops[2];
        assert_eq!(
            (&app.focus.at, app.focus.place),
            (&control.id, control.place)
        );

        // a field that is cleared keeps the focus
        set_on_row(&mut app, "crf", "20");
        set_on_row(&mut app, "crf", "");
        assert_eq!(app.focus.at, control.id);
    }

    #[test]
    fn the_editor_shows_the_group_that_was_picked() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);

        in_editor(&mut app, parameter_editor::Message::ShowGroup(2));
        let page = editor(&app).expect("the page stays open");
        assert_eq!(page.open_group(), Some("Analysis"));
    }

    #[test]
    fn no_editor_opens_for_an_encode_in_simple_mode() {
        let (mut app, _) = app_with_a_line();
        let simple = VideoEdit::Expert(false, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, simple));

        open_editor(&mut app);
        assert!(app.page.is_none());
        assert_eq!(app.workbench.processing(), Some(Scope::Track(TRACK)));
    }

    #[test]
    fn the_editor_closes_once_its_file_takes_no_edits() {
        let (mut app, id) = app_with_a_line();
        open_editor(&mut app);
        assert!(editor(&app).is_some());

        // Apply waits for the trial of the line
        let turn = app.files.get(id).unwrap().line_trial.as_ref().unwrap().turn;
        let tried = TriedTrack {
            track: TRACK,
            encoder: "x265",
            trial: ParameterTrial::Passed { notes: Vec::new() },
        };
        let _ = app.update(Message::LineStill(id, turn));
        let _ = app.update(Message::LinesTried(id, turn, Ok(vec![tried])));
        assert!(editor(&app).is_some(), "a trial leaves the page open");

        // the queue is paused, so the job waits and holds the file
        let _ = app.update(Message::Jobs(jobs::Message::Remux));
        assert!(app.page.is_none(), "a file with a job takes no edits");
    }

    #[test]
    fn the_editor_closes_once_another_file_is_the_open_one() {
        let (mut app, _) = app_with_a_line();
        open_editor(&mut app);
        let (other, _) = app.files.open("m/other.mkv".into());

        let _ = app.update(Message::Select(other));
        assert!(app.page.is_none());
    }
}
