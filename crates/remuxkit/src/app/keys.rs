use std::mem;

use iced::Task;
use iced::advanced::widget::operate;
use iced::advanced::widget::operation::focusable;
use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use iced::widget::operation;

use remuxkit_core::probe::Track;
use remuxkit_core::probe::details::TrackDetails;
use remuxkit_core::spec::TrackRef;

use super::{App, Message, Page, Shown, rail_row_id};
use crate::bulk;
use crate::files::{FileEntry, FileId, Probe};
use crate::focus::{
    Area, DETAILS_TEXT, Focus, FocusMove, KEYBINDS_TEXT, LICENCES_TEXT, QUEUE, RAIL, Seen, TABLE,
    focus_move, next_stop, stand_in, text_key,
};
use crate::jobs;
use crate::keybinds;
use crate::licences;
use crate::parameter_editor;
use crate::track_details;
use crate::widgets::reveal;
use crate::widgets::stop::{DrawnStop, StopKind, StopWalk, pressed, stops};
use crate::workbench::{self, TableKey, table_key};

/// What the open pane of PROCESSING edits
#[derive(Debug, PartialEq, Eq)]
pub(super) enum InProcessing {
    /// This of the open file
    One(workbench::Scope),
    /// This of the selected files
    Many(bulk::Scope),
}

/// A key that acts from anywhere in the window
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shortcut {
    /// Ctrl+Enter: Apply
    Apply,
    /// Ctrl+O: the dialog that adds files
    AddFiles,
    /// Ctrl+Tab and Ctrl+PageDown: the next file in the rail
    NextFile,
    /// Ctrl+Shift+Tab and Ctrl+PageUp: the file before
    PreviousFile,
    /// Ctrl+F: the field that searches an encoder's parameters
    Search,
    /// Ctrl+Z: the last edit of the selected files
    Undo,
}

/// A list of files the keys reach
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileList {
    Rail,
    Queue,
}

/// A key of a list of files
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileListKey {
    Up,
    Down,
    /// Home
    First,
    /// End
    Last,
    /// Alt+↑: the queued file one place earlier
    MoveUp,
    /// Alt+↓: the queued file one place later
    MoveDown,
    /// Delete: the file off the rail, as its × takes it
    Remove,
    /// Ctrl+A: every file, to edit them together
    All,
}

fn file_list_key(key: &Key, modifiers: Modifiers) -> Option<FileListKey> {
    if let Key::Character(c) = key.as_ref()
        && modifiers == Modifiers::COMMAND
        && c.eq_ignore_ascii_case("a")
    {
        return Some(FileListKey::All);
    }
    if modifiers.control() || modifiers.logo() {
        return None;
    }

    match (key.as_ref(), modifiers.alt()) {
        (Key::Named(Named::ArrowUp), true) => Some(FileListKey::MoveUp),
        (Key::Named(Named::ArrowDown), true) => Some(FileListKey::MoveDown),
        (_, true) => None,
        (Key::Named(Named::ArrowUp), false) => Some(FileListKey::Up),
        (Key::Named(Named::ArrowDown), false) => Some(FileListKey::Down),
        (Key::Named(Named::Home), false) => Some(FileListKey::First),
        (Key::Named(Named::End), false) => Some(FileListKey::Last),
        // a Mac's delete key sends Backspace
        (Key::Named(Named::Delete | Named::Backspace), false) => Some(FileListKey::Remove),
        _ => None,
    }
}

/// A key that went down
#[derive(Debug, Clone)]
pub struct KeyPress {
    pub key: Key,
    pub modifiers: Modifiers,
    /// The key is held, and the system repeats it
    pub repeat: bool,
}

/// The shortcut `key` is. Apply, Add files, Search and Undo take Cmd on
/// macOS.
/// The file keys take Ctrl everywhere, since macOS keeps Cmd+Tab for itself
fn shortcut_for_key(key: &Key, modifiers: Modifiers) -> Option<Shortcut> {
    if modifiers.alt() {
        return None;
    }

    let (command, control, shift) = (modifiers.command(), modifiers.control(), modifiers.shift());
    match key.as_ref() {
        Key::Named(Named::Enter) if command && !shift => Some(Shortcut::Apply),
        Key::Character(c) if command && !shift && c.eq_ignore_ascii_case("o") => {
            Some(Shortcut::AddFiles)
        }
        Key::Character(c) if command && !shift && c.eq_ignore_ascii_case("f") => {
            Some(Shortcut::Search)
        }
        Key::Character(c) if command && !shift && c.eq_ignore_ascii_case("z") => {
            Some(Shortcut::Undo)
        }
        Key::Named(Named::Tab) if control && shift => Some(Shortcut::PreviousFile),
        Key::Named(Named::Tab) if control => Some(Shortcut::NextFile),
        Key::Named(Named::PageDown) if control && !shift => Some(Shortcut::NextFile),
        Key::Named(Named::PageUp) if control && !shift => Some(Shortcut::PreviousFile),
        _ => None,
    }
}

/// Whether the focus answers `key`. A modifier on its own goes nowhere
fn concerns_focus(key: &Key) -> bool {
    matches!(
        key.as_ref(),
        Key::Named(
            Named::Tab
                | Named::ArrowUp
                | Named::ArrowDown
                | Named::ArrowLeft
                | Named::ArrowRight
                | Named::Home
                | Named::End
                | Named::PageUp
                | Named::PageDown
                | Named::Enter
                | Named::Space
                | Named::F2
                | Named::Delete
                | Named::Backspace
        ) | Key::Character(_)
    )
}

/// Whether `key` keeps acting while it is held. A held key moves the
/// focus or the cursor, and acts on nothing. Alt with an arrow moves a
/// track or a queued file, which is an edit
fn repeats(key: &Key, modifiers: Modifiers) -> bool {
    !modifiers.alt()
        && matches!(
            key.as_ref(),
            Key::Named(
                Named::Tab
                    | Named::ArrowUp
                    | Named::ArrowDown
                    | Named::ArrowLeft
                    | Named::ArrowRight
                    | Named::PageUp
                    | Named::PageDown
            )
        )
}

/// Whether `key` shows a hidden focus, or acts where the focus shows. A
/// key held with Ctrl, Alt or the logo key does neither
fn shows_or_acts(key: &Key, modifiers: Modifiers) -> bool {
    !(modifiers.control() || modifiers.alt() || modifiers.logo()) && concerns_focus(key)
}

/// Whether a stop that holds the focus takes `key` as its own: Enter,
/// Space and the arrows, which press a control and pick in a list
fn stop_key(key: &Key, modifiers: Modifiers) -> bool {
    let plain = !(modifiers.control() || modifiers.logo());
    plain
        && matches!(
            key.as_ref(),
            Key::Named(
                Named::Enter
                    | Named::Space
                    | Named::ArrowUp
                    | Named::ArrowDown
                    | Named::ArrowLeft
                    | Named::ArrowRight
            )
        )
}

/// Asks for the window's stops, to give the focus to the field of a saved
/// set's name (`App::on_enter_set_name`)
pub(super) fn enter_set_name() -> Task<Message> {
    operate(stops()).map(Message::EnterSetName)
}

impl App {
    /// A key the window got. `captured` is set when a widget took it, as
    /// a stop takes Enter and a field its typing
    pub(super) fn on_key(&mut self, press: KeyPress, captured: bool) -> Task<Message> {
        let KeyPress {
            key,
            modifiers,
            repeat,
        } = press;
        if captured {
            // a placed focus showed nothing yet, and its stop took the key
            if self.focus.seen == Seen::Placed
                && !self.focus.on_table()
                && stop_key(&key, modifiers)
            {
                self.focus.seen = Seen::Shown;
            }

            // a name field took Escape, and the typing of the name ends
            if key.as_ref() == Key::Named(Named::Escape) {
                self.workbench.end_typing();
                if self.bulk.drop_name() {
                    self.focus = Focus::table(self.focus.seen);
                }
            }

            return Task::none();
        }

        if repeat && !repeats(&key, modifiers) {
            return Task::none();
        }

        if let Some(shortcut) = shortcut_for_key(&key, modifiers) {
            return self.run_shortcut(shortcut);
        }

        if key.as_ref() == Key::Named(Named::Escape) && !modifiers.command() {
            return self.escape();
        }

        if !concerns_focus(&key) {
            return Task::none();
        }

        // where the focus can go depends on the stops the window shows
        operate(stops()).map(move |walk| Message::KeyAmongStops(key.clone(), modifiers, walk))
    }

    pub(super) fn on_key_among_stops(
        &mut self,
        key: Key,
        modifiers: Modifiers,
        walk: StopWalk,
    ) -> Task<Message> {
        let drawn = &walk.stops;
        let here = drawn.iter().position(|s| self.focus.holds(&s.id));
        if let Some(here) = here {
            self.focus.place = drawn[here].place;
        }

        // the arrows move among the controls of an encode's parameters
        let in_page = matches!(self.page, Some(Page::Parameters(_)));
        let step = focus_move(&key, modifiers, here.map(|i| &drawn[i]), in_page);
        // a field that takes the typing lets Tab leave it, and the arrows
        // too when it is a stop of its own
        let in_field = here.is_some_and(|i| drawn[i].kind == StopKind::Field);
        let leaves = match step {
            Some(focus_move) if walk.typing => {
                in_field || matches!(focus_move, FocusMove::Window { .. })
            }
            Some(_) => true,
            None => false,
        };
        if walk.typing && !leaves {
            return Task::none();
        }

        if let Some(step) = step {
            let Some(here) = here.filter(|_| self.focus.seen != Seen::Hidden) else {
                return self.show_focus(drawn);
            };

            return match next_stop(drawn, here, step) {
                Some(to) => self.move_to(to.clone()),
                None => Task::none(),
            };
        }

        // a focus whose stop is gone shows where the stop stood
        if here.is_none() {
            return match shows_or_acts(&key, modifiers) {
                true => self.show_focus(drawn),
                false => Task::none(),
            };
        }

        let list = match &self.focus.at {
            at if *at == RAIL => Some(FileList::Rail),
            at if *at == QUEUE => Some(FileList::Queue),
            _ => None,
        };
        if let Some(list) = list {
            let Some(key) = file_list_key(&key, modifiers) else {
                return Task::none();
            };
            if self.focus.seen == Seen::Hidden {
                return self.show_focus(drawn);
            }

            self.focus.seen = Seen::Shown;
            return self.on_file_list_key(list, key);
        }

        let page_text = ([LICENCES_TEXT, KEYBINDS_TEXT, DETAILS_TEXT].into_iter())
            .find(|text| self.focus.holds(text));
        if let Some(page_text) = page_text {
            let Some(key) = text_key(&key, modifiers) else {
                return Task::none();
            };
            if self.focus.seen == Seen::Hidden {
                return self.show_focus(drawn);
            }

            self.focus.seen = Seen::Shown;
            return match page_text {
                text if text == LICENCES_TEXT => {
                    self.handle(Message::Licences(licences::Message::TextKey(key)))
                }
                text if text == KEYBINDS_TEXT => keybinds::scroll(key),
                _ => track_details::scroll(key),
            };
        }

        if self.focus.holds(&parameter_editor::GROUPS) {
            let Some(key) = parameter_editor::groups_key(&key, modifiers) else {
                return Task::none();
            };
            if self.focus.seen == Seen::Hidden {
                return self.show_focus(drawn);
            }

            self.focus.seen = Seen::Shown;
            let key = parameter_editor::Message::GroupsKey(key);

            return self.handle(Message::ParameterEditor(key));
        }

        if self.focus.on_table() && self.shown == Shown::Selection {
            let Some(key) = bulk::bulk_key(&key, modifiers) else {
                return Task::none();
            };
            if self.focus.seen == Seen::Hidden {
                return self.show_focus(drawn);
            }

            self.focus.seen = Seen::Shown;
            return self.on_key_of_many(key);
        }

        if self.focus.on_table() {
            let Some(key) = table_key(&key, modifiers) else {
                return Task::none();
            };
            if !self.workbench.takes_keys() {
                return Task::none();
            }

            if self.focus.seen == Seen::Hidden {
                return self.show_focus(drawn);
            }

            self.focus.seen = Seen::Shown;
            if key == TableKey::Details
                && let Some(track) = workbench::details_for_cursor(&self.workbench)
            {
                return self.open_details(track);
            }

            // the app opens the dialog that adds files
            if key == TableKey::Add {
                let session = self.active_file().and_then(|file| match &file.probe {
                    Probe::Ready(session) => Some(session),
                    _ => None,
                });
                let add =
                    session.and_then(|s| workbench::add_for_cursor(&self.workbench, s.edits()));
                // with the cursor on no row, the key places it
                if let Some(add) = add {
                    return self.handle(Message::Workbench(add));
                }
            }

            let before = self.workbench.processing();
            let task = self.handle(Message::Workbench(workbench::Message::TableKey(key)));
            // Enter opened PROCESSING, and the focus goes in once it is drawn
            let now = self.workbench.processing();
            if key == TableKey::Processing && now.is_some() && now != before {
                return Task::batch([task, operate(stops()).map(Message::EnterProcessing)]);
            }

            return task;
        }

        // a stop takes its own keys while they reach it, so this one has
        // none
        if shows_or_acts(&key, modifiers) && self.focus.seen == Seen::Hidden {
            return self.show_focus(drawn);
        }

        Task::none()
    }

    /// Shows the focus where it is. A focus on a stop that is gone goes to
    /// the stop at its place, as `stand_in` finds it
    fn show_focus(&mut self, stops: &[DrawnStop]) -> Task<Message> {
        let here = stops.iter().find(|s| self.focus.holds(&s.id));
        let to = here.or_else(|| stand_in(stops, &self.focus)).cloned();

        match to {
            Some(to) => self.move_to(to),
            None => Task::none(),
        }
    }

    /// Puts the focus on `to` and shows it there
    fn move_to(&mut self, to: DrawnStop) -> Task<Message> {
        if to.id != TABLE {
            self.workbench.end_typing();
        }
        self.end_name(false);

        self.focus = Focus::on(&to, Seen::Shown);
        let focused = match to.kind {
            StopKind::Field => operation::focus(to.id.clone()),
            // a box that opened as Tab got there would keep the next Tab
            StopKind::Control | StopKind::Search | StopKind::Picker | StopKind::Region => {
                operate(focusable::unfocus())
            }
        };
        // a list shows its open file
        let shown = match (&to.id, self.shown.file()) {
            (id, _) if *id == TABLE => self.place_cursor(),
            (id, Some(file)) if *id == RAIL => reveal(rail_row_id(file)),
            (id, Some(file)) if *id == QUEUE => reveal(jobs::queue_row_id(file)),
            _ => reveal(to.id),
        };

        Task::batch([focused, shown])
    }

    /// Escape closes a page or PROCESSING and gives the focus to the table.
    /// Without either it gives the focus to the table too. On the table it
    /// hides the focus
    fn escape(&mut self) -> Task<Message> {
        let seen_after = match self.focus.seen {
            Seen::Hidden => Seen::Hidden,
            Seen::Shown | Seen::Placed => Seen::Shown,
        };
        // the first Escape takes back what the page asks about a saved
        // set, and leaves the page open
        if let Some(Page::Parameters(page)) = &mut self.page
            && let Some(left) = page.leave_sets()
        {
            let left = left.map(Message::ParameterEditor);
            // the field of the name took the typing
            let to_the_name = page.asks_for_a_name().then(enter_set_name);

            return Task::batch([left].into_iter().chain(to_the_name));
        }

        // the next takes back a search
        if let Some(Page::Parameters(page)) = &mut self.page
            && page.leave_search()
        {
            return Task::none();
        }

        if let Some(page) = self.page.take() {
            let pane = self.reopen_pane_of(&page);

            return Task::batch([pane, self.focus_table(seen_after)]);
        }

        if self.workbench.pane().is_some() {
            self.focus = Focus::table(seen_after);
            return self.handle(Message::Workbench(workbench::Message::Processing(None)));
        }

        if self.shown == Shown::Selection && self.bulk.has_pane() {
            let back = bulk::Message::Pane(workbench::Message::Processing(None));
            let closed = self.handle(Message::Bulk(back));
            return Task::batch([closed, self.focus_table(seen_after)]);
        }

        if !self.focus.on_table() {
            return self.focus_table(seen_after);
        }

        self.focus.seen = Seen::Hidden;

        Task::none()
    }

    /// A press of the pointer hides the focus. The stop it landed on takes
    /// the focus
    pub(super) fn on_press(&mut self) -> Task<Message> {
        self.focus.seen = Seen::Hidden;
        self.entered = false;
        operate(pressed()).map(Message::Placed)
    }

    /// The press landed on `drawn`. On a control, keys act there at once.
    /// On a region, they act at once only where the press moved its cursor. A
    /// short press can be over and have opened a field before this is known,
    /// and then the field keeps the keys
    pub(super) fn on_placed(&mut self, drawn: Option<DrawnStop>) -> Task<Message> {
        if self.entered {
            return Task::none();
        }
        if !(drawn.as_ref()).is_some_and(|drawn| self.bulk.types_in(&drawn.id)) {
            self.end_name(false);
        }
        match drawn {
            Some(drawn) if drawn.kind == StopKind::Region => {
                self.focus = Focus::on(&drawn, self.focus.seen);
            }
            Some(drawn) => self.focus = Focus::on(&drawn, Seen::Placed),
            None => {}
        }

        Task::none()
    }

    /// Moves the focus for a pointer press that `message` came from. It
    /// runs before the message is handled. A press hid the focus, so a
    /// message with a focus that shows came from the keys, and the focus
    /// stays.
    ///
    /// A press on a row of the table, of the rail or of the queue puts the
    /// focus on its list, and the keys act there at once. A press that
    /// undoes a change leaves no keys armed, since the next change takes
    /// its place
    pub(super) fn before_message(&mut self, message: &Message) {
        let pressed = self.focus.seen == Seen::Hidden;
        match message {
            Message::Workbench(message) if pressed && workbench::pressed_row(message).is_some() => {
                self.focus = Focus::table(Seen::Placed);
            }
            Message::Bulk(message) => self.point_cursor(message),
            Message::Select(_) | Message::RailRow(_) if pressed => {
                self.focus = Focus::list(RAIL, Area::Rail, Seen::Placed);
            }
            Message::Jobs(jobs::Message::Select(_)) if pressed => {
                self.focus = Focus::list(QUEUE, Area::Queue, Seen::Placed);
            }
            Message::Jobs(jobs::Message::Reset(_) | jobs::Message::ResetAll)
                if self.focus.seen == Seen::Placed =>
            {
                self.focus.seen = Seen::Hidden;
            }
            _ => {}
        }
    }

    /// Opens `page`, which closes PROCESSING. A page that is open already
    /// stays as it was scrolled. A track's details take the place of the
    /// details open, which may be another track's, and so do an encode's
    /// parameters. Opened from the keys, the page takes the focus to its
    /// text, or to the field of its line
    pub(super) fn open_page(&mut self, page: Page) -> Task<Message> {
        let kind = mem::discriminant(&page);
        let replaces = matches!(page, Page::TrackDetails(_) | Page::Parameters(_));
        if replaces || self.page.as_ref().map(mem::discriminant) != Some(kind) {
            self.page = Some(page);
        }

        let closed = match self.workbench.pane() {
            Some(_) => self.handle(Message::Workbench(workbench::Message::Processing(None))),
            None => Task::none(),
        };

        match self.focus.seen {
            Seen::Shown => Task::batch([closed, operate(stops()).map(Message::EnterPage)]),
            Seen::Placed | Seen::Hidden => closed,
        }
    }

    /// Opens the page of what the probe knows of `track`, a track of the
    /// open file
    pub(super) fn open_details(&mut self, track: TrackRef) -> Task<Message> {
        let Some(FileEntry {
            probe: Probe::Ready(session),
            ..
        }) = self.active_file()
        else {
            return Task::none();
        };
        let sources = &session.context().sources;
        let found = workbench::probed_track(sources, track);
        let path = session.edits().spec.source_path(track.source);
        let (Some(found), Some(kind), Some(path)) = (found, found.and_then(Track::kind), path)
        else {
            return Task::none();
        };

        let details = TrackDetails::of(found, &sources[track.source].container);
        let page = track_details::Page::new(track, kind, path, details);
        self.open_page(Page::TrackDetails(page))
    }

    /// A page opened from the keys. The focus goes to its text, or to the
    /// field of its line
    pub(super) fn on_enter_page(&mut self, walk: StopWalk) -> Task<Message> {
        let texts = [
            LICENCES_TEXT,
            KEYBINDS_TEXT,
            DETAILS_TEXT,
            parameter_editor::LINE,
        ];
        let text = (walk.stops.iter()).find(|s| texts.contains(&s.id));
        match text {
            Some(text) => self.move_to(text.clone()),
            None => Task::none(),
        }
    }

    /// Closes the page. A focus in it goes to the table
    pub(super) fn close_page(&mut self) -> Task<Message> {
        let in_page = matches!(self.focus.area, Area::Workbench | Area::PageList);
        if self.page.take().is_none() || !in_page {
            return Task::none();
        }

        self.focus_table(self.focus.seen)
    }

    /// Gives the focus to the table. A focus that shows shows on the
    /// table's cursor
    pub(super) fn focus_table(&mut self, seen: Seen) -> Task<Message> {
        self.focus = Focus::table(seen);
        match seen {
            Seen::Shown => self.place_cursor(),
            Seen::Placed | Seen::Hidden => Task::none(),
        }
    }

    /// The keys asked for the field that searches an encoder's
    /// parameters. The focus goes to it, and what it holds is selected, so
    /// typing replaces it
    pub(super) fn on_enter_search(&mut self, walk: StopWalk) -> Task<Message> {
        let search = (walk.stops.iter()).find(|s| s.id == parameter_editor::SEARCH);
        match search {
            Some(search) => self
                .move_to(search.clone())
                .chain(operation::select_all(parameter_editor::SEARCH)),
            None => Task::none(),
        }
    }

    /// A question whether to save over a set gave way to the field of the
    /// set's name, which took the typing. The focus goes to that field,
    /// and shows as it did. A button that kept the focus would take Enter
    /// and Space along with the field
    pub(super) fn on_enter_set_name(&mut self, walk: StopWalk) -> Task<Message> {
        let field = (walk.stops.iter()).find(|s| s.id == parameter_editor::SET_NAME);
        if let Some(field) = field {
            self.focus = Focus::on(field, self.focus.seen);
        }

        Task::none()
    }

    /// PROCESSING opened from the keys. The focus goes to its first
    /// control after `back`
    pub(super) fn on_enter_processing(&mut self, walk: StopWalk) -> Task<Message> {
        let mut stops = walk.stops.iter();
        // a pane that is not drawn has no `back`
        let back = stops.find(|s| s.id == workbench::BACK);
        let first = back.and_then(|_| stops.find(|s| s.area == Area::Right));
        match first {
            Some(first) => self.move_to(first.clone()),
            None => Task::none(),
        }
    }

    /// What PROCESSING edits. `None` while it is closed
    pub(super) fn in_processing(&self) -> Option<InProcessing> {
        match self.shown {
            Shown::Selection => self.bulk.in_pane().cloned().map(InProcessing::Many),
            _ => self.workbench.processing().map(InProcessing::One),
        }
    }

    /// Moves the focus after a message closed or switched PROCESSING.
    /// `before` is what PROCESSING edited before the message, and `task` is
    /// what the message returned. A pane that closed with the focus in it
    /// gives the focus to the table. A pane that switched to another track
    /// with the focus in it gives the focus to its first control
    pub(super) fn after_processing_changed(
        &mut self,
        before: Option<InProcessing>,
        task: Task<Message>,
    ) -> Task<Message> {
        let now = self.in_processing();
        if now == before || before.is_none() || self.focus.area != Area::Right {
            return task;
        }

        if now.is_some() {
            return Task::batch([task, operate(stops()).map(Message::EnterProcessing)]);
        }

        let placed = self.focus_table(self.focus.seen);

        Task::batch([task, placed])
    }

    /// Acts on a key of the rail's list or the queue's. Moving in a list
    /// opens the file moved to
    fn on_file_list_key(&mut self, list: FileList, key: FileListKey) -> Task<Message> {
        let files: Vec<FileId> = match list {
            FileList::Rail => self.files.iter().map(|f| f.id).collect(),
            FileList::Queue => self.lineup().iter().map(|f| f.id).collect(),
        };
        let at = self
            .first_shown()
            .and_then(|active| files.iter().position(|f| *f == active));
        // the first key opens the first of the selected files
        let selection = self.shown == Shown::Selection;
        let last = files.len().saturating_sub(1);
        let to = match (key, at) {
            (FileListKey::Up | FileListKey::Down, None) | (FileListKey::First, _) => Some(0),
            (FileListKey::Up | FileListKey::Down, Some(at)) if selection => Some(at),
            (FileListKey::Up, Some(at)) => Some(at.saturating_sub(1)),
            (FileListKey::Down, Some(at)) => Some((at + 1).min(last)),
            (FileListKey::Last, _) => Some(last),
            _ => None,
        };
        if let Some(&file) = to.and_then(|to| files.get(to)) {
            let row = match list {
                FileList::Rail => rail_row_id(file),
                FileList::Queue => jobs::queue_row_id(file),
            };
            return Task::batch([self.handle(Message::Select(file)), reveal(row)]);
        }

        if (list, key) == (FileList::Rail, FileListKey::All) {
            return self.select_all();
        }

        let Some(active) = self.shown.file() else {
            return Task::none();
        };

        match (list, key) {
            // the file that takes its place comes into view
            (FileList::Rail, FileListKey::Remove) => {
                let removed = self.handle(Message::Remove(active));
                match self.shown.file() {
                    Some(file) => Task::batch([removed, reveal(rail_row_id(file))]),
                    None => removed,
                }
            }
            (FileList::Queue, FileListKey::MoveUp | FileListKey::MoveDown) => {
                let Some(at) = self.queue.iter().position(|f| *f == active) else {
                    return Task::none();
                };
                let to = match key {
                    FileListKey::MoveUp => at.saturating_sub(1),
                    _ => at + 1,
                };

                self.handle(Message::Jobs(jobs::Message::Move(active, to)))
            }
            _ => Task::none(),
        }
    }

    fn run_shortcut(&mut self, shortcut: Shortcut) -> Task<Message> {
        match shortcut {
            // only a preview applies; a finished job retries with its button
            Shortcut::Apply if self.shown == Shown::Selection => self.apply_to_selection(),
            Shortcut::Apply => match self.active_file() {
                Some(file) if file.job.is_none() && matches!(file.probe, Probe::Ready(_)) => {
                    self.handle(Message::Jobs(jobs::Message::Remux))
                }
                Some(_) | None => Task::none(),
            },
            // a file that is open alone has a ↺ for each change instead
            Shortcut::Undo if self.shown == Shown::Selection => {
                self.handle(Message::Bulk(bulk::Message::Undo))
            }
            Shortcut::Undo => Task::none(),
            Shortcut::AddFiles => self.handle(Message::AddFiles),
            // only the page of an encode's parameters has the field
            Shortcut::Search => match self.page {
                Some(Page::Parameters(_)) => operate(stops()).map(Message::EnterSearch),
                _ => Task::none(),
            },
            Shortcut::NextFile | Shortcut::PreviousFile => {
                let files: Vec<FileId> = self.files.iter().map(|f| f.id).collect();
                let n = files.len();
                let at = self
                    .first_shown()
                    .and_then(|active| files.iter().position(|f| *f == active));
                // round the rail
                let to = match (shortcut, at) {
                    (_, None) => 0,
                    // the first of the selected files
                    (_, Some(at)) if self.shown == Shown::Selection => at,
                    (Shortcut::NextFile, Some(at)) => (at + 1) % n,
                    (_, Some(at)) => (at + n - 1) % n,
                };

                match files.get(to) {
                    Some(&file) => {
                        let select = self.handle(Message::Select(file));
                        Task::batch([select, reveal(rail_row_id(file))])
                    }
                    None => Task::none(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use iced::widget::Id;
    use remuxkit_core::testing::{audio, info};
    use remuxkit_core::tools::Tools;

    use super::*;
    use crate::files::JobState;

    const APPLY: Id = Id::new("apply");
    const CHOOSE: Id = Id::new("choose");

    fn walk() -> StopWalk {
        let drawn = |id, area, kind, place| DrawnStop {
            id,
            area,
            kind,
            place,
            passed: false,
        };
        StopWalk {
            stops: vec![
                drawn(TABLE, Area::Workbench, StopKind::Region, 0),
                drawn(CHOOSE, Area::Right, StopKind::Control, 0),
                drawn(APPLY, Area::Right, StopKind::Control, 1),
            ],
            typing: false,
        }
    }

    fn press(app: &mut App, key: Named) {
        let key = Key::Named(key);
        if key.as_ref() == Key::Named(Named::Escape) {
            let press = KeyPress {
                key,
                modifiers: Modifiers::empty(),
                repeat: false,
            };
            let _ = app.on_key(press, false);
            return;
        }

        let _ = app.on_key_among_stops(key, Modifiers::empty(), walk());
    }

    fn at(app: &App) -> (Id, Seen) {
        (app.focus.at.clone(), app.focus.seen)
    }

    /// An app with one file of three audio tracks open
    fn with_file() -> App {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        let probe = info(vec![audio(1), audio(2), audio(3)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.shown = Shown::File(id);
        app.workbench.set_file(Some(id), true, Vec::new());
        app
    }

    #[test]
    fn the_first_key_only_shows_the_focus_and_escape_goes_home() {
        let mut app = App::new(Tools::default());
        press(&mut app, Named::Tab);
        assert_eq!(at(&app), (TABLE, Seen::Shown), "only shown");

        press(&mut app, Named::Tab);
        assert_eq!(app.focus.at, CHOOSE);
        press(&mut app, Named::ArrowDown);
        assert_eq!(app.focus.at, APPLY, "the arrows move in the right pane");
        press(&mut app, Named::ArrowDown);
        assert_eq!(app.focus.at, APPLY, "and stop at its end");

        press(&mut app, Named::Escape);
        assert_eq!(at(&app), (TABLE, Seen::Shown));
        press(&mut app, Named::Escape);
        assert_eq!(at(&app), (TABLE, Seen::Hidden));
    }

    #[test]
    fn a_press_places_the_focus_and_a_key_there_shows_it() {
        let mut app = App::new(Tools::default());
        let _ = app.on_press();
        let _ = app.on_placed(Some(walk().stops.remove(2)));
        assert_eq!(at(&app), (APPLY, Seen::Placed));

        // the stop took Enter itself
        let enter = KeyPress {
            key: Key::Named(Named::Enter),
            modifiers: Modifiers::empty(),
            repeat: false,
        };
        let _ = app.on_key(enter, true);
        assert_eq!(app.focus.seen, Seen::Shown);

        // a press on no stop keeps the place but hides it
        let _ = app.on_press();
        let _ = app.on_placed(None);
        assert_eq!(at(&app), (APPLY, Seen::Hidden));
    }

    #[test]
    fn a_press_on_the_table_arms_the_keys_only_from_a_row() {
        let mut app = App::new(Tools::default());
        let _ = app.on_press();
        let _ = app.on_placed(Some(walk().stops.remove(0)));
        assert_eq!(at(&app), (TABLE, Seen::Hidden), "no row was pressed");

        let toggle = Message::Workbench(workbench::Message::Toggle(
            remuxkit_core::spec::TrackRef::input(1),
        ));
        app.before_message(&toggle);
        assert_eq!(at(&app), (TABLE, Seen::Placed));
    }

    #[test]
    fn a_focus_on_a_gone_stop_shows_on_its_neighbour() {
        let mut app = App::new(Tools::default());
        app.focus = Focus {
            at: Id::new("gone"),
            area: Area::Right,
            place: 1,
            ..Focus::table(Seen::Shown)
        };
        press(&mut app, Named::Space);
        assert_eq!(at(&app), (APPLY, Seen::Shown));
    }

    #[test]
    fn i_opens_the_details_of_the_cursors_track() {
        let mut app = with_file();
        app.focus = Focus::table(Seen::Shown);
        let details = |app: &mut App| {
            let i = Key::Character("i".into());
            let _ = app.on_key_among_stops(i, Modifiers::empty(), walk());
            match &app.page {
                Some(Page::TrackDetails(page)) => Some(format!("{page:?}")),
                _ => None,
            }
        };
        assert_eq!(details(&mut app), None, "the key only places the cursor");

        // the video and audio group rows, then the first audio track
        press(&mut app, Named::ArrowDown);
        assert_eq!(details(&mut app), None, "a group row has no details");
        press(&mut app, Named::ArrowDown);
        let page = details(&mut app).expect("the track's details");
        assert!(page.contains("#1 audio"), "{page}");

        press(&mut app, Named::Escape);
        assert!(app.page.is_none());
        let file = app.shown.file().unwrap();
        app.workbench.set_file(Some(file), false, Vec::new());
        assert!(details(&mut app).is_none(), "a job holds the file");
    }

    #[test]
    fn escape_and_an_opened_file_close_the_licences() {
        let mut app = App::new(Tools::default());
        let _ = app.update(Message::OpenLicences);
        assert!(app.page.is_some());
        app.focus = Focus {
            at: LICENCES_TEXT,
            ..Focus::table(Seen::Shown)
        };
        press(&mut app, Named::Escape);
        assert!(app.page.is_none());
        assert_eq!(
            at(&app),
            (TABLE, Seen::Shown),
            "the focus goes to the table"
        );

        let _ = app.update(Message::OpenLicences);
        let (file, _) = app.files.open("m/in.mkv".into());
        let _ = app.update(Message::Select(file));
        assert!(app.page.is_none(), "the file shows in their place");
    }

    #[test]
    fn typing_lets_only_tab_leave_a_field_that_is_no_stop() {
        let mut app = App::new(Tools::default());
        app.focus = Focus::on(&walk().stops[1], Seen::Shown);
        let typing = StopWalk {
            typing: true,
            ..walk()
        };
        let down = Key::Named(Named::ArrowDown);
        let _ = app.on_key_among_stops(down, Modifiers::empty(), typing.clone());
        assert_eq!(app.focus.at, CHOOSE, "a field that is no stop keeps ↓");
        let tab = Key::Named(Named::Tab);
        let _ = app.on_key_among_stops(tab, Modifiers::empty(), typing);
        assert_eq!(app.focus.at, APPLY, "Tab leaves it");
    }

    #[test]
    fn escape_closes_processing_and_goes_back_to_the_table() {
        let mut app = with_file();
        let track = remuxkit_core::spec::TrackRef::input(1);
        let scope = workbench::Scope::Track(track);
        let _ = app.update(Message::Workbench(workbench::Message::Processing(Some(
            scope,
        ))));
        assert!(app.workbench.pane().is_some());
        app.focus = Focus::on(&walk().stops[1], Seen::Shown);

        press(&mut app, Named::Escape);
        assert!(app.workbench.pane().is_none());
        assert_eq!(at(&app), (TABLE, Seen::Shown));

        // a hidden focus stays hidden
        let _ = app.update(Message::Workbench(workbench::Message::Processing(Some(
            scope,
        ))));
        app.focus.seen = Seen::Hidden;
        press(&mut app, Named::Escape);
        assert!(app.workbench.pane().is_none());
        assert_eq!(at(&app), (TABLE, Seen::Hidden));
    }

    #[test]
    fn a_hidden_table_shows_first_and_a_placed_one_acts_at_once() {
        let mut app = with_file();
        let space = || Key::Named(Named::Space);
        let kept = |app: &App| match &app.active_file().unwrap().probe {
            Probe::Ready(session) => session.edits().spec.tracks.len(),
            _ => unreachable!(),
        };

        let _ = app.on_key_among_stops(space(), Modifiers::empty(), walk());
        assert_eq!(at(&app), (TABLE, Seen::Shown), "only shown");
        assert_eq!(kept(&app), 3);

        // a press on a row puts the cursor there, and Space acts at once
        let row = Message::Workbench(workbench::Message::Toggle(
            remuxkit_core::spec::TrackRef::input(2),
        ));
        let _ = app.on_press();
        let _ = app.update(row);
        assert_eq!(kept(&app), 2);
        assert_eq!(app.focus.seen, Seen::Placed);
        let _ = app.on_key_among_stops(space(), Modifiers::empty(), walk());
        assert_eq!(kept(&app), 3, "the pressed row came back");
    }

    #[test]
    fn processing_takes_the_focus_on_its_first_control_after_back() {
        let mut app = App::new(Tools::default());
        let mut walk = walk();
        let back = DrawnStop {
            id: workbench::BACK,
            area: Area::Right,
            kind: StopKind::Control,
            place: 0,
            passed: false,
        };
        walk.stops.insert(1, back);
        let _ = app.on_enter_processing(walk);
        assert_eq!(at(&app), (CHOOSE, Seen::Shown));
    }

    #[test]
    fn a_pane_that_closes_gives_the_focus_to_the_table() {
        let mut app = with_file();
        let scope = workbench::Scope::Track(remuxkit_core::spec::TrackRef::input(1));
        let open = Message::Workbench(workbench::Message::Processing(Some(scope)));
        let _ = app.update(open);
        app.focus = Focus::on(&walk().stops[1], Seen::Shown);

        let _ = app.update(Message::Workbench(workbench::Message::Processing(None)));
        assert_eq!(at(&app), (TABLE, Seen::Shown));
    }

    #[test]
    fn the_rails_keys_change_the_file_and_ctrl_tab_goes_round() {
        let mut app = with_file();
        let (second, _) = app.files.open("m/two.mkv".into());
        let first = app.shown.file().unwrap();
        app.focus = Focus::list(RAIL, Area::Rail, Seen::Shown);
        let mut rail = walk();
        let list = DrawnStop {
            id: RAIL,
            area: Area::Rail,
            kind: StopKind::Region,
            place: 1,
            passed: false,
        };
        rail.stops.insert(0, list);
        let down = Key::Named(Named::ArrowDown);
        let _ = app.on_key_among_stops(down, Modifiers::empty(), rail);
        assert_eq!(app.shown.file(), Some(second));

        let _ = app.run_shortcut(Shortcut::NextFile);
        assert_eq!(app.shown.file(), Some(first), "round the rail");
        let _ = app.run_shortcut(Shortcut::PreviousFile);
        assert_eq!(app.shown.file(), Some(second));
        let tab = Key::Named(Named::Tab);
        assert_eq!(
            shortcut_for_key(&tab, Modifiers::CTRL | Modifiers::SHIFT),
            Some(Shortcut::PreviousFile)
        );
    }

    #[test]
    fn a_opens_the_dialog_that_adds_to_the_cursors_class() {
        let mut app = with_file();
        app.focus = Focus::table(Seen::Shown);
        let a = || Key::Character("a".into());
        let _ = app.on_key_among_stops(a(), Modifiers::empty(), walk());
        assert!(!app.dialog_open, "the first key placed the cursor");

        let _ = app.on_key_among_stops(a(), Modifiers::empty(), walk());
        assert!(app.dialog_open);
    }

    #[test]
    fn a_language_picked_with_the_keys_leaves_the_ring_shown() {
        let mut app = with_file();
        app.focus = Focus::table(Seen::Shown);
        let track = remuxkit_core::spec::TrackRef::input(1);
        let entry = workbench::Message::Language(track, workbench::Entry::bare("fr"));
        let _ = app.update(Message::Workbench(entry));
        assert_eq!(at(&app), (TABLE, Seen::Shown));
    }

    #[test]
    fn command_f_is_the_search_of_an_encoders_parameters() {
        // the command key is Cmd on macOS and Ctrl elsewhere
        let f = Key::Character("f".into());
        assert_eq!(
            shortcut_for_key(&f, Modifiers::COMMAND),
            Some(Shortcut::Search)
        );
        assert_eq!(
            shortcut_for_key(&Key::Character("F".into()), Modifiers::COMMAND),
            Some(Shortcut::Search),
            "with caps lock on"
        );
        assert_eq!(shortcut_for_key(&f, Modifiers::empty()), None);
        assert_eq!(
            shortcut_for_key(&f, Modifiers::COMMAND | Modifiers::SHIFT),
            None
        );
    }

    #[test]
    fn command_enter_applies_only_a_preview() {
        // the command key is Cmd on macOS and Ctrl elsewhere
        let enter = Key::Named(Named::Enter);
        assert_eq!(
            shortcut_for_key(&enter, Modifiers::COMMAND),
            Some(Shortcut::Apply)
        );
        assert_eq!(shortcut_for_key(&enter, Modifiers::empty()), None);
        assert_eq!(
            shortcut_for_key(&enter, Modifiers::COMMAND | Modifiers::SHIFT),
            None
        );

        let mut app = with_file();
        let id = app.shown.file().unwrap();
        app.files.get_mut(id).unwrap().job = Some(JobState::Queued(Tools::default()));
        let _ = app.run_shortcut(Shortcut::Apply);
        assert!(app.queue.is_empty(), "a queued file is not queued again");
    }
}
