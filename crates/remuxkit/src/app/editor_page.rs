use iced::Task;
use remuxkit_core::spec::TrackRef;

use super::update::editing;
use super::{App, Message, Page};
use crate::files::Probe;
use crate::focus::Area;
use crate::parameter_editor;
use crate::workbench::{self, Scope};

impl App {
    /// Opens the page of every parameter of the encoder of `track`, a
    /// track of the open file whose encode is in expert mode. The file
    /// must take edits
    pub(super) fn open_parameter_editor(&mut self, track: TrackRef) -> Task<Message> {
        let Some(file) = self.active else {
            return Task::none();
        };
        let Some(session) = editing(&mut self.files, self.active) else {
            return Task::none();
        };
        let Some(page) = parameter_editor::Page::new(file, track, session.edits()) else {
            return Task::none();
        };

        self.open_page(Page::Parameters(page))
    }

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
        let Some(session) = editing(&mut self.files, self.active) else {
            return Task::none();
        };

        session
            .edit(|_, edits| page.update(message, edits))
            .map(Message::ParameterEditor)
    }

    /// Closes the page of an encode's parameters, and opens PROCESSING of
    /// its track again. A focus in the page goes to the table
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
        let pane = Some(Scope::Track(page.track()));

        self.handle(Message::Workbench(workbench::Message::Processing(pane)))
    }

    /// Makes the page of an encode's parameters follow the edits of its
    /// file. The page closes once the file is no longer the open one,
    /// takes no edits, or holds no encode in expert mode for the track
    pub(super) fn sync_parameter_editor(&mut self) -> Task<Message> {
        let is_the_editor = |page: &mut Page| matches!(page, Page::Parameters(_));
        let Some(Page::Parameters(page)) = self.page.take_if(is_the_editor) else {
            return Task::none();
        };

        let file = (self.active_file()).filter(|file| file.id == page.file() && file.job.is_none());
        let edits = file.and_then(|file| match &file.probe {
            Probe::Ready(session) => Some(session.edits()),
            _ => None,
        });
        match edits.and_then(|edits| page.following(edits)) {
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
            Area::Workbench => self.focus_table(self.focus.seen),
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
    use remuxkit_core::ops::{ParameterTrial, TriedTrack};
    use remuxkit_core::spec::{EncoderSettings, Intents, VideoEncode};
    use remuxkit_core::testing::{hdr10, numbered_matroska_info};
    use remuxkit_core::tools::Tools;

    use super::super::KeyPress;
    use super::*;
    use crate::files::FileId;
    use crate::jobs;
    use crate::workbench::VideoEdit;

    const TRACK: TrackRef = TrackRef::input(0);

    /// An app whose one file has a video track. Its PROCESSING pane is
    /// open on the track, whose encode is in expert mode
    fn app_with_a_line() -> (App, FileId) {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        let probe = numbered_matroska_info(vec![hdr10(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.active = Some(id);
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
            EncoderSettings::Expert(parameters) => parameters.value_of(name).map(str::to_owned),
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
