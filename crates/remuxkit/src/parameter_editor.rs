use std::sync::Arc;
use std::{fmt, iter};

use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use iced::widget::scrollable::RelativeOffset;
use iced::widget::text::{Rich, Span, Wrapping};
use iced::widget::text_editor::{Action, Edit, Motion};
use iced::widget::{
    Button, Id, button, column, container, keyed, operation, rich_text, row, scrollable, space,
    span, stack, text, text_editor, text_input, toggler,
};
use iced::{Center, Fill, Font, Right, Task, padding};
use remuxkit_core::encoder_parameters::{
    EntryState, Group, NamedValue, ParameterTable, SavedSet, SavedSets, TableEntry, ValueKind,
    is_line_of_recorded_settings, parameter_problems, table_of, write_line, write_name,
};
use remuxkit_core::spec::{
    EncoderParameters, Parameter, TrackRef, VideoCodec, VideoEncoder, worded_parameter_problems,
};

use crate::files::{Edits, FileId, LineStanding};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element};
use crate::widgets::{self, Tone};
use crate::workbench::{self, LineField, SIDE, ShownLine, TITLE_PADDING};

/// The stop of the page's ×
const CLOSE: Id = Id::new("parameter_editor.close");
/// The stop of the field of the line
pub const LINE: Id = Id::new("parameter_editor.line");
/// The scrollable of the open group's parameters
const SCROLL: &str = "parameter_editor.scroll";
/// The stop of the field that searches the encoder's parameters
pub const SEARCH: Id = Id::new("parameter_editor.search");
/// The stop of the list of groups. Its keys change the entry whose
/// parameters the rows are of
pub const GROUPS: Id = Id::new("parameter_editor.groups");
/// The stop of the picker of the encoder's saved sets
const SAVED: Id = Id::new("parameter_editor.saved");
/// The stop of the button that asks for a name to save the line under
const NAME_SET: Id = Id::new("parameter_editor.name_set");
/// The stop of the button that asks whether to remove the saved set whose
/// parameters the line gives
const ASK_TO_REMOVE_SET: Id = Id::new("parameter_editor.ask_to_remove_set");
/// The stop of the field of a set's name
pub const SET_NAME: Id = Id::new("parameter_editor.set_name");
/// The stop of the button that saves the line under the typed name
const SAVE_SET: Id = Id::new("parameter_editor.save_set");
/// The stop of the button that removes the saved set that was asked about
const REMOVE_SET: Id = Id::new("parameter_editor.remove_set");
/// The stop of the button that saves the line over the saved set that was
/// asked about
const REPLACE_SET: Id = Id::new("parameter_editor.replace_set");
/// The stop of the button that takes back what the page asks about a
/// saved set
pub const LEAVE_SETS: Id = Id::new("parameter_editor.leave_sets");

const GROUPS_WIDTH: f32 = 188.0;
/// Right of the entries of the list of groups, for the scroller of a list
/// taller than its room
const GROUPS_SCROLLER_ROOM: f32 = 8.0;
/// Between a parameter's row and the line that parts it from the next
const ROW_GAP: f32 = 2.0;
/// Around what a parameter's row holds
const ROW_PADDING: [f32; 2] = [7.0, 8.0];
/// The width of a row's control, the same on every row, so the controls
/// stand in a column
const CONTROL_WIDTH: f32 = 130.0;
/// The height of a row's first line, as tall as a field
const CONTROL_HEIGHT: f32 = 26.0;
/// The width of the button after a row's control, which takes the
/// parameter out of the line. A row without the button keeps the room, so
/// the controls stand in a column
const AFTER_CONTROL_WIDTH: f32 = 22.0;
/// Between a row's control and what stands after it
const AFTER_CONTROL_GAP: f32 = 4.0;
/// The width of the picker of the saved sets, and of the field of a set's
/// name in its place
const SAVED_WIDTH: f32 = 260.0;
/// Between two parts of the row of the saved sets
const SETS_GAP: f32 = 8.0;
/// The width of the name in a question about a saved set. It is the room
/// of the picker and of the buttons after it. So the button that goes
/// ahead stands right of every button whose press asks, and a second press
/// in the same place answers nothing
const ASKED_NAME_WIDTH: f32 = SAVED_WIDTH + 72.0;

/// Every parameter of the encoder of one track's encode, shown in the
/// workbench's place
#[derive(Debug)]
pub struct Page {
    file: FileId,
    track: TrackRef,
    /// The field of the encode's line. It holds the line that the pane's
    /// field held
    line: LineField,
    /// Which parameters the rows are of while nothing is searched for
    shown: Shown,
    /// What is searched for. While it holds more than spaces, the rows
    /// are of the parameters it matches
    search: String,
    /// What the page asks before it changes the saved sets
    asked: Option<Asked>,
    /// The name of the saved set the line last came from, or was last
    /// saved as. The field of a set's name starts at it
    last_set: Option<String>,
    /// The parameter that its emptied field took out of the line. It goes
    /// with the next thing done that is not typed in that field
    emptied: Option<Emptied>,
}

/// A parameter that the field on its row took out of the line, once the
/// last character of its value was deleted. Its row stays in `Changed`.
/// What is typed in the field next puts the parameter back as the line had
/// it
#[derive(Debug, Clone, PartialEq, Eq)]
struct Emptied {
    /// The table's name of the parameter
    name: &'static str,
    /// The name the line called it
    called: String,
    /// Its place among the line's parameters
    place: usize,
}

/// Which of the encoder's parameters the rows are of
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// Those of one group, by its place in the table
    Group(usize),
    /// Those the line gives
    Changed,
}

impl Shown {
    /// The place of its entry in the list of groups. `Changed` is first
    fn place(self) -> usize {
        match self {
            Shown::Changed => 0,
            Shown::Group(group) => group + 1,
        }
    }

    /// What the entry at `place` in the list of groups shows
    fn at(place: usize) -> Shown {
        match place.checked_sub(1) {
            Some(group) => Shown::Group(group),
            None => Shown::Changed,
        }
    }
}

/// A key of the list of groups
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupsKey {
    Up,
    Down,
    /// Home
    First,
    /// End
    Last,
}

pub fn groups_key(key: &Key, modifiers: Modifiers) -> Option<GroupsKey> {
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }

    match key.as_ref() {
        Key::Named(Named::ArrowUp) => Some(GroupsKey::Up),
        Key::Named(Named::ArrowDown) => Some(GroupsKey::Down),
        Key::Named(Named::Home) => Some(GroupsKey::First),
        Key::Named(Named::End) => Some(GroupsKey::Last),
        _ => None,
    }
}

/// What the page asks before it changes the saved sets. Nothing is saved
/// or removed without an answer
#[derive(Debug, Clone, PartialEq, Eq)]
enum Asked {
    /// The name to save the line under, as typed so far
    Name(String),
    /// Whether to save the line over the saved set of this name
    Replacement(String),
    /// Whether to remove the saved set of this name
    Removal(String),
}

#[derive(Debug, Clone)]
pub enum Message {
    Close,
    /// Show the parameters of this group, and search for nothing
    ShowGroup(usize),
    /// Show the parameters the line gives, and search for nothing
    ShowChanged,
    /// A key of the list of groups, which shows another entry's parameters
    GroupsKey(GroupsKey),
    /// Show the parameters this text matches
    Search(String),
    /// What the keys or the pointer did in the field of the line
    Line(text_editor::Action),
    /// Add the parameter of this name to the end of the line
    Add(&'static str),
    /// Give the parameter of this name this value in the line. An empty
    /// value takes the parameter out of the line
    Set(&'static str, String),
    /// The field of the parameter of this name holds this text after a
    /// key. The text is the parameter's value in the line. Empty text
    /// takes the parameter out of the line, and its row stays for what is
    /// typed next
    Typed(&'static str, String),
    /// Make the parameters of this saved set the line
    TakeSet(SavedSet),
    /// Ask for the name to save the line under
    NameSet,
    SetNameTyped(String),
    /// Save the line under the typed name. A name that one of the
    /// encoder's sets has is asked about first, and the next `SaveSet`
    /// saves over that set. The app keeps the set in the store
    SaveSet,
    /// Ask whether to remove the saved set of this name
    AskToRemoveSet(String),
    /// Remove the saved set that was asked about. The app takes it out of
    /// the store
    RemoveSet,
    /// Take back what the page asks about a saved set. Nothing is saved
    /// or removed. A question whether to save over a set gives way to
    /// the field of the name
    LeaveSets,
}

impl Page {
    /// The page of the encode of `track` in `edits`, a track of `file`.
    /// `None` for an encode that is not in expert mode
    pub fn new(file: FileId, track: TrackRef, edits: &Edits) -> Option<Page> {
        let line = workbench::line_field(None, edits, track)?;
        let (codec, encoder) = encoder_of(&line);
        let group = first_group(table_of(codec, encoder)?);

        Some(Page {
            file,
            track,
            line,
            shown: Shown::Group(group),
            search: String::new(),
            asked: None,
            last_set: None,
            emptied: None,
        })
    }

    pub fn file(&self) -> FileId {
        self.file
    }

    pub fn track(&self) -> TrackRef {
        self.track
    }

    /// The field of the line
    pub(crate) fn line(&self) -> &LineField {
        &self.line
    }

    /// The page as it follows the encode of its track in `edits`. The
    /// field keeps its text and its cursor while the text stands for the
    /// encode. Another encoder's parameters show from their first group
    /// with nothing searched for. Its sets are other sets, so nothing is
    /// asked of them and no name is kept. `None` once the encode is in
    /// expert mode no longer
    pub fn following(self, edits: &Edits) -> Option<Page> {
        let before = encoder_of(&self.line);
        let line = workbench::line_field(Some(self.line), edits, self.track)?;
        let (codec, encoder) = encoder_of(&line);
        let table = table_of(codec, encoder)?;
        if before != (codec, encoder) {
            return Some(Page {
                line,
                shown: Shown::Group(first_group(table)),
                search: String::new(),
                asked: None,
                last_set: None,
                emptied: None,
                ..self
            });
        }

        Some(Page { line, ..self })
    }

    /// The encoder whose parameters the page shows
    pub fn encoder(&self) -> (VideoCodec, VideoEncoder) {
        encoder_of(&self.line)
    }

    /// The saved set that a `SaveSet` keeps now: the line under the typed
    /// name, where the encoder has no set of that name among `held`, or
    /// the line under the name the page asked whether to save over.
    /// `None` for a name in use that was not asked about yet. `None` too
    /// while no name is held, for a name of spaces alone, and for a line
    /// that does not read
    pub fn set_to_save(&self, held: &SavedSets) -> Option<SavedSet> {
        let set = self.named_set()?;
        let in_use = held.find(set.codec, set.encoder, &set.name).is_some();
        let asked = matches!(self.asked, Some(Asked::Replacement(_)));

        (asked || !in_use).then_some(set)
    }

    /// The line as a saved set under the name the page holds: the name
    /// that is typed, or the one it asked whether to save over. `None`
    /// for a name of spaces alone, and for a line that does not read
    fn named_set(&self) -> Option<SavedSet> {
        let (Some(Asked::Name(name)) | Some(Asked::Replacement(name))) = &self.asked else {
            return None;
        };
        if !self.line.reads() {
            return None;
        }
        let subject = self.line.subject();
        let table = table_of(subject.codec, subject.encoder)?;

        SavedSet::new(name, table, subject.parameters.clone())
    }

    /// The name of the saved set the page asks whether to remove
    pub fn set_to_remove(&self) -> Option<&str> {
        match &self.asked {
            Some(Asked::Removal(name)) => Some(name),
            _ => None,
        }
    }

    /// Whether the page shows the field of the name to save the line under
    pub fn asks_for_a_name(&self) -> bool {
        matches!(self.asked, Some(Asked::Name(_)))
    }

    /// The stop the focus goes to from the stop `held`, now that the page
    /// asks whether to save over a set. Enter in the field of the name
    /// asked, and the focus goes to the button that takes the question
    /// back. So another Enter does not save over the set
    pub fn stop_once_asked(&self, held: &Id) -> Option<Id> {
        let asks = matches!(self.asked, Some(Asked::Replacement(_)));

        (asks && *held == SET_NAME).then_some(LEAVE_SETS)
    }

    /// Searches for nothing any more. Returns whether the page searched
    /// for something
    pub fn leave_search(&mut self) -> bool {
        let searched = !self.search.trim().is_empty();
        self.search.clear();

        searched
    }

    /// Takes back what the page asks about a saved set. A question
    /// whether to save over a set gives way to the field of the name,
    /// which takes the typing. `None` when the page asked nothing
    pub fn leave_sets(&mut self) -> Option<Task<Message>> {
        match self.asked.take()? {
            Asked::Replacement(name) => {
                self.asked = Some(Asked::Name(name));
                Some(operation::focus(SET_NAME))
            }
            Asked::Name(_) | Asked::Removal(_) => Some(Task::none()),
        }
    }

    /// Does what `message` says. Text typed in the field is read into
    /// `edits` as the line of the track's encode. `held` are the saved
    /// sets as the store last gave them
    pub fn update(
        &mut self,
        message: Message,
        edits: &mut Edits,
        held: &SavedSets,
    ) -> Task<Message> {
        let emptied = self.emptied.take();
        match message {
            Message::ShowGroup(group) => {
                self.shown = Shown::Group(group);
                self.search.clear();
                operation::snap_to(SCROLL, RelativeOffset::START)
            }
            Message::ShowChanged => {
                self.shown = Shown::Changed;
                self.search.clear();
                operation::snap_to(SCROLL, RelativeOffset::START)
            }
            Message::GroupsKey(key) => self.move_in_groups(key),
            Message::Search(text) => {
                self.search = text;
                operation::snap_to(SCROLL, RelativeOffset::START)
            }
            Message::Line(action) => {
                workbench::edit_line(edits, self.track, &mut self.line, action);
                Task::none()
            }
            Message::Add(name) => self.add(name, edits),
            Message::Set(name, value) => {
                self.set(name, &value, None, edits);
                Task::none()
            }
            Message::Typed(name, typed) => {
                self.type_value(name, &typed, emptied, edits);
                Task::none()
            }
            Message::TakeSet(set) => {
                self.take(&set, edits);
                Task::none()
            }
            Message::NameSet => {
                let name = self.last_set.clone().unwrap_or_default();
                self.asked = Some(Asked::Name(name));
                operation::focus(SET_NAME).chain(operation::select_all(SET_NAME))
            }
            Message::SetNameTyped(name) => {
                if let Some(Asked::Name(typed)) = &mut self.asked {
                    *typed = name;
                }
                Task::none()
            }
            Message::SaveSet => {
                if let Some(set) = self.set_to_save(held) {
                    // the app keeps the set in the store
                    edits.note_last_set(self.track, &set);
                    self.last_set = Some(set.name);
                    self.asked = None;
                } else if let Some(set) = self.named_set() {
                    self.asked = Some(Asked::Replacement(set.name));
                }
                Task::none()
            }
            Message::AskToRemoveSet(name) => {
                self.asked = Some(Asked::Removal(name));
                Task::none()
            }
            // the app takes the set out of the store
            Message::RemoveSet => {
                let is_removal = |asked: &mut Asked| matches!(asked, Asked::Removal(_));
                if let Some(Asked::Removal(name)) = self.asked.take_if(is_removal) {
                    self.last_set.take_if(|last| *last == name);
                }
                Task::none()
            }
            Message::LeaveSets => self.leave_sets().unwrap_or_else(Task::none),
            // the app closes the page
            Message::Close => Task::none(),
        }
    }

    /// Shows the parameters of another entry of the list of groups, as a
    /// press on that entry does. ↑ and ↓ go to the entry before and the
    /// one after. While a search lists its matches no entry is open, and
    /// they open the entry that was open before the search
    fn move_in_groups(&mut self, key: GroupsKey) -> Task<Message> {
        let (codec, encoder) = self.encoder();
        let last = table_of(codec, encoder).map_or(0, |table| table.groups.len());
        let searches = !self.search.trim().is_empty();
        let at = self.shown.place();
        let to = match key {
            GroupsKey::First => 0,
            GroupsKey::Last => last,
            GroupsKey::Up | GroupsKey::Down if searches => at,
            GroupsKey::Up => at.saturating_sub(1),
            GroupsKey::Down => (at + 1).min(last),
        };
        if to == at && !searches {
            return Task::none();
        }

        self.shown = Shown::at(to);
        self.search.clear();

        Task::batch([
            operation::snap_to(SCROLL, RelativeOffset::START),
            widgets::reveal(group_entry_id(self.shown)),
        ])
    }

    /// Adds the parameter `name` to the end of the line, at the value
    /// `added_to_a_line` gives, and reads the line into `edits`. The value
    /// is selected, so typing replaces it, and the field takes the
    /// typing. The text before it stays as typed. A line of the settings
    /// x265 records in a stream is written anew first, in the form of
    /// x265's own program. Nothing is added to a line that does not read,
    /// nor a parameter the line gives or cannot set
    fn add(&mut self, name: &str, edits: &mut Edits) -> Task<Message> {
        let (codec, encoder) = encoder_of(&self.line);
        let Some(table) = table_of(codec, encoder) else {
            return Task::none();
        };
        let Some(entry) = table.entry(name) else {
            return Task::none();
        };
        let given = given_to(entry, &self.line.subject().parameters);
        if !self.line.reads() || given.is_some() || entry.closed_because().is_some() {
            return Task::none();
        }

        // a line of recorded settings reads no option after a setting
        if is_line_of_recorded_settings(&self.line.text()) {
            let as_options = write_line(table, &self.line.subject().parameters);
            self.rewrite(as_options, edits);
        }

        let preset = table.preset_of(&self.line.subject().parameters);
        let (added, typed_over) = added_to_a_line(table, entry, preset);
        let line = self.line.text();
        let gap = match line.is_empty() || line.ends_with(char::is_whitespace) {
            true => "",
            false => " ",
        };
        let pasted = Edit::Paste(Arc::new(format!("{gap}{added}")));
        let actions = [Action::Move(Motion::DocumentEnd), Action::Edit(pasted)]
            .into_iter()
            .chain(iter::repeat_n(Action::Select(Motion::Left), typed_over));
        for action in actions {
            workbench::edit_line(edits, self.track, &mut self.line, action);
        }

        operation::focus(LINE)
    }

    /// Gives the parameter `name` the value `value` in the line, and reads
    /// the line into `edits`. An empty value takes the parameter out. The
    /// parameter keeps its place in the line. One the line left out goes
    /// to its end, or back where `back` says the line had it. The whole
    /// line is written anew, in the form of the encoder's own program.
    /// Nothing changes in a line that does not read. A parameter a line
    /// cannot set is only taken out
    fn set(&mut self, name: &str, value: &str, back: Option<&Emptied>, edits: &mut Edits) {
        let (codec, encoder) = encoder_of(&self.line);
        let Some(table) = table_of(codec, encoder) else {
            return;
        };
        let Some(entry) = table.entry(name) else {
            return;
        };
        let value = Some(value).filter(|value| !value.is_empty());
        if !self.line.reads() || (value.is_some() && entry.closed_because().is_some()) {
            return;
        }

        let given = &self.line.subject().parameters;
        let parameters = with_value(entry, given, value, back);
        if parameters == *given {
            return;
        }

        self.rewrite(write_line(table, &parameters), edits);
    }

    /// Makes `typed` the value of the parameter `name` in the line, as
    /// the field on its row holds it after a key. Empty text takes the
    /// parameter out of the line. The page keeps where the line had it,
    /// so its row stays in `Changed`, and what is typed next puts it back
    /// there under the name the line called it. `emptied` is the parameter
    /// the page kept so before this key
    fn type_value(
        &mut self,
        name: &'static str,
        typed: &str,
        emptied: Option<Emptied>,
        edits: &mut Edits,
    ) {
        let emptied = emptied.filter(|emptied| emptied.name == name);
        if !typed.is_empty() {
            self.set(name, typed, emptied.as_ref(), edits);
            return;
        }

        let (codec, encoder) = encoder_of(&self.line);
        let Some(entry) = table_of(codec, encoder).and_then(|table| table.entry(name)) else {
            return;
        };
        let given = &self.line.subject().parameters;
        let held = (given.iter().enumerate())
            .find(|(_, parameter)| is_called(entry, &parameter.name))
            .map(|(place, parameter)| Emptied {
                name,
                called: parameter.name.clone(),
                place,
            });
        self.set(name, "", None, edits);

        let taken_out = given_to(entry, &self.line.subject().parameters).is_none();
        self.emptied = held.or(emptied).filter(|_| taken_out);
    }

    /// Makes the parameters of `set` the line, and reads the line into
    /// `edits`. A set of another encoder changes nothing
    fn take(&mut self, set: &SavedSet, edits: &mut Edits) {
        if workbench::take_set(edits, self.track, &mut self.line, set) {
            self.last_set = Some(set.name.clone());
        }
    }

    /// Makes `line` the whole text of the line's field, and reads it into
    /// `edits`
    fn rewrite(&mut self, line: String, edits: &mut Edits) {
        let line = Edit::Paste(Arc::new(line));
        for action in [Action::SelectAll, Action::Edit(line)] {
            workbench::edit_line(edits, self.track, &mut self.line, action);
        }
    }

    /// The name that is typed for the line as a saved set
    #[cfg(test)]
    pub fn typed_set_name(&self) -> Option<&str> {
        match &self.asked {
            Some(Asked::Name(name)) => Some(name),
            _ => None,
        }
    }

    /// The name of the saved set the page asks whether to save over
    #[cfg(test)]
    pub fn set_to_replace(&self) -> Option<&str> {
        match &self.asked {
            Some(Asked::Replacement(name)) => Some(name),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn line_text(&self) -> String {
        self.line.text()
    }

    /// The parameters of `table` that the rows are of, in the rows'
    /// order. A search lists what it matches (`matches_of`). Else the rows
    /// are of a group, or of the parameters the line gives, in the line's
    /// order. A parameter that its emptied field took out of the line
    /// keeps its row among those, where the line had it. A group lists the
    /// parameters a line may set, then those it cannot, each in the
    /// table's order
    fn listed(&self, table: &'static ParameterTable) -> Vec<&'static TableEntry> {
        let search = self.search.trim();
        if !search.is_empty() {
            return matches_of(table, search);
        }

        match self.shown {
            Shown::Group(group) => {
                let id = table
                    .groups
                    .get(group)
                    .map_or("", |group| group.id.as_str());

                settable(table, id).chain(closed(table, id)).collect()
            }
            Shown::Changed => {
                let emptied = self.emptied.as_ref().and_then(|emptied| {
                    let entry = rows_of(table).find(|entry| entry.name == emptied.name)?;

                    Some((emptied.place, entry))
                });
                let mut listed: Vec<&'static TableEntry> = Vec::new();
                // a line may give a parameter twice
                let mut list = |entry: &'static TableEntry| {
                    if !listed.iter().any(|held| held.name == entry.name) {
                        listed.push(entry);
                    }
                };
                for (place, given) in self.line.subject().parameters.iter().enumerate() {
                    if let Some((_, emptied)) = emptied.filter(|(at, _)| *at == place) {
                        list(emptied);
                    }
                    if let Some(entry) = rows_of(table).find(|entry| is_called(entry, &given.name))
                    {
                        list(entry);
                    }
                }
                // the line ended with it
                if let Some((_, emptied)) = emptied {
                    list(emptied);
                }

                listed
            }
        }
    }

    /// The title of the group whose parameters show
    #[cfg(test)]
    pub fn open_group(&self) -> Option<&'static str> {
        let Shown::Group(group) = self.shown else {
            return None;
        };
        let (codec, encoder) = encoder_of(&self.line);
        let group = table_of(codec, encoder)?.groups.get(group)?;

        Some(group.title.as_str())
    }

    /// What the page searches for
    #[cfg(test)]
    pub fn searched(&self) -> &str {
        &self.search
    }

    /// The names of the parameters the rows are of, in the rows' order
    #[cfg(test)]
    pub fn listed_names(&self) -> Vec<&'static str> {
        let (codec, encoder) = encoder_of(&self.line);
        let table = table_of(codec, encoder).expect("the page is of a table");

        (self.listed(table).into_iter())
            .map(|entry| entry.name.as_str())
            .collect()
    }

    /// The value that the picker on the row of the parameter `name` shows
    /// as the line's
    #[cfg(test)]
    pub fn value_picked_for(&self, name: &str) -> Option<&'static str> {
        let (codec, encoder) = encoder_of(&self.line);
        let entry = table_of(codec, encoder)?.entry(name)?;
        let Some(ValueKind::Choice { values }) = &entry.kind else {
            return None;
        };
        let given = given_to(entry, &self.line.subject().parameters)?;

        value_meant(values, given).map(|meant| meant.value.as_str())
    }

    /// The name of the set among `sets` that the picker of the saved sets
    /// shows as the line's
    #[cfg(test)]
    pub fn set_shown<'s>(&self, sets: &'s SavedSets) -> Option<&'s str> {
        (self.line.saved_set(sets)).map(|set| set.name.as_str())
    }

    /// What the row of the parameter `name` says of its default
    #[cfg(test)]
    pub fn default_shown_for(&self, name: &str) -> Option<String> {
        let (codec, encoder) = encoder_of(&self.line);
        let table = table_of(codec, encoder).expect("the page is of a table");
        let preset = table.preset_of(&self.line.subject().parameters);

        default_line(table.entry(name)?, preset)
    }
}

/// The encoder that the line of `field` is for
fn encoder_of(field: &LineField) -> (VideoCodec, VideoEncoder) {
    let subject = field.subject();

    (subject.codec, subject.encoder)
}

/// Whether a line may call the parameter `entry` `name`
fn is_called(entry: &TableEntry, name: &str) -> bool {
    entry.names().any(|own| own == name)
}

/// The value that `given`, the parameters of a line, hold for the
/// parameter `entry`, under any of its names
fn given_to<'a>(entry: &TableEntry, given: &'a EncoderParameters) -> Option<&'a str> {
    let held = (given.iter()).find(|parameter| is_called(entry, &parameter.name));

    held.map(|parameter| parameter.value.as_str())
}

/// `given` with the parameter `entry` at `value`, and without it for no
/// `value`. The parameter keeps the place and the name that `given` has it
/// at first, and is dropped where `given` holds it again. A parameter that
/// `given` does not hold goes to the end, under the table's name. With
/// `back` it goes to the place and under the name a line had it before
fn with_value(
    entry: &TableEntry,
    given: &EncoderParameters,
    value: Option<&str>,
    back: Option<&Emptied>,
) -> EncoderParameters {
    let first = (given.iter()).position(|parameter| is_called(entry, &parameter.name));
    let mut parameters = Vec::new();
    for (place, parameter) in given.iter().enumerate() {
        match (is_called(entry, &parameter.name), value) {
            (false, _) => parameters.push(parameter.clone()),
            (true, Some(value)) if Some(place) == first => {
                parameters.push(Parameter::new(&parameter.name, value));
            }
            (true, _) => {}
        }
    }
    match (first, value, back) {
        (None, Some(value), Some(back)) => {
            let place = back.place.min(parameters.len());
            parameters.insert(place, Parameter::new(&back.called, value));
        }
        (None, Some(value), None) => parameters.push(Parameter::new(&entry.name, value)),
        _ => {}
    }

    EncoderParameters::new(parameters)
}

/// The parameters of the group `id` that a line may set, in the table's
/// order
fn settable<'a>(
    table: &'a ParameterTable,
    id: &'a str,
) -> impl Iterator<Item = &'a TableEntry> + 'a {
    let is_settable = move |entry: &&TableEntry| {
        entry.group.as_deref() == Some(id) && entry.closed_because().is_none()
    };

    rows_of(table).filter(is_settable)
}

/// The parameters of the group `id` that a line cannot set, in the table's
/// order
fn closed<'a>(table: &'a ParameterTable, id: &'a str) -> impl Iterator<Item = &'a TableEntry> + 'a {
    let is_closed = move |entry: &&TableEntry| {
        entry.group.as_deref() == Some(id) && entry.closed_because().is_some()
    };

    rows_of(table).filter(is_closed)
}

/// The parameters of `table` that have a row, in the table's order: those
/// listed under one of its groups, whether a line may set them or not
fn rows_of(table: &ParameterTable) -> impl Iterator<Item = &TableEntry> {
    let has_group = |entry: &&TableEntry| {
        let listed = |group: &Group| Some(group.id.as_str()) == entry.group.as_deref();

        table.groups.iter().any(listed)
    };

    table.parameters.iter().filter(has_group)
}

/// `text` as a search compares it: in lower case, with `_` as `-`
fn compared(text: &str) -> String {
    text.to_lowercase().replace('_', "-")
}

/// How a search matches a parameter, the closest match first
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Match {
    /// The search is one of its names
    WholeName,
    /// One of its names starts with the search
    StartOfName,
    /// One of its names holds the search further in
    PartOfName,
    /// Its description holds the search, and none of its names does
    Description,
}

impl Match {
    /// How `searched` matches the name `own`
    fn of_name(own: &str, searched: &str) -> Option<Match> {
        if own == searched {
            Some(Match::WholeName)
        } else if own.starts_with(searched) {
            Some(Match::StartOfName)
        } else if own.contains(searched) {
            Some(Match::PartOfName)
        } else {
            None
        }
    }
}

/// The parameters of `table` that `search` matches, among those with a
/// row. The closest matches come first, as [`Match`] orders them. Among
/// those that match alike, the parameters a line may set come first, and
/// each kind keeps the table's order. Upper and lower case are the
/// same, and so are `-` and `_`. Dashes before a name do not count, so a
/// parameter is found as a line writes it. A switch is found by its name
/// after `no-` too
fn matches_of(table: &'static ParameterTable, search: &str) -> Vec<&'static TableEntry> {
    let search = compared(search);
    let name = Some(search.trim_start_matches('-')).filter(|name| !name.is_empty());
    let match_of = |entry: &TableEntry| {
        let is_switch = matches!(entry.kind, Some(ValueKind::Switch));
        let switched_off = name
            .and_then(|name| name.strip_prefix("no-"))
            .filter(|rest| is_switch && !rest.is_empty());
        let by_name = |own: &str| {
            let own = compared(own);

            (name.into_iter().chain(switched_off))
                .filter_map(|searched| Match::of_name(&own, searched))
                .min()
        };
        let is_described = || {
            let description = entry.description.as_deref().map(compared);

            description.is_some_and(|description| description.contains(&search))
        };

        (entry.names().filter_map(by_name).min())
            .or_else(|| is_described().then_some(Match::Description))
    };

    let mut matches: Vec<(Match, &'static TableEntry)> = rows_of(table)
        .filter_map(|entry| Some((match_of(entry)?, entry)))
        .collect();
    // a stable sort, so equal matches stay in the table's order
    matches.sort_by_cached_key(|(closeness, entry)| {
        let is_closed = entry.closed_because().is_some();

        (*closeness, is_closed)
    });

    matches.into_iter().map(|(_, entry)| entry).collect()
}

/// The value a line starts the parameter `entry` at when a press on its
/// row adds it. It is the default under `preset`, the line's preset, where
/// a line may give the default. A switch starts turned the other way than
/// its default: at its default it changes nothing, and x265's line has no
/// value to type over. `None` where the table has no default, or one that
/// only the encoder picks, such as `auto`
fn starting_value(
    table: &ParameterTable,
    entry: &TableEntry,
    preset: Option<&str>,
) -> Option<String> {
    let default = entry.default_under(preset);
    if matches!(entry.kind, Some(ValueKind::Switch)) {
        let on_by_default = matches!(default, Some("1" | "true"));

        return Some(if on_by_default { "0" } else { "1" }.to_owned());
    }

    let default = default?.to_owned();
    let alone = EncoderParameters::new(vec![Parameter::new(&entry.name, &default)]);

    parameter_problems(table, &alone)
        .is_empty()
        .then_some(default)
}

/// What a press on the row of `entry` adds to a line of the encoder of
/// `table`, and how many of its last characters are a value to type over.
/// `preset` is the line's preset. A parameter without a starting value is
/// added by its name alone, for its value to be typed after it
fn added_to_a_line(
    table: &ParameterTable,
    entry: &TableEntry,
    preset: Option<&str>,
) -> (String, usize) {
    let Some(value) = starting_value(table, entry, preset) else {
        return (format!("{} ", write_name(table, &entry.name)), 0);
    };

    let alone = EncoderParameters::new(vec![Parameter::new(&entry.name, value)]);
    let added = write_line(table, &alone);
    // x265's line gives a switch without a value
    let typed_over = added.split_once(' ');
    let typed_over = typed_over.map_or(0, |(_, value)| value.chars().count());

    (added, typed_over)
}

/// The first group of `table` with a parameter a line may set
fn first_group(table: &ParameterTable) -> usize {
    let has_rows = |group: &Group| settable(table, &group.id).next().is_some();

    table.groups.iter().position(has_rows).unwrap_or(0)
}

/// What the page shows of the saved sets
#[derive(Debug, Clone, Copy)]
pub struct Saved<'a> {
    /// Every encoder's sets, as the store last gave them
    pub sets: &'a SavedSets,
    /// Why the store could not be read or changed, the last time either
    /// was tried
    pub problem: Option<&'a str>,
}

/// `page` with the line's field on top, the saved sets under it, the
/// groups on the left, and the open group's parameters beside them. `of`
/// says which encodes the line is of, and `standing` is how it stands
pub fn view<'a>(
    page: &'a Page,
    of: String,
    standing: LineStanding,
    saved: Saved<'a>,
    focus: &Focus,
) -> Element<'a, Message> {
    let subject = page.line.subject();
    let Some(table) = table_of(subject.codec, subject.encoder) else {
        return space().into();
    };

    let close = widgets::close().on_press(Message::Close);
    let heading = column![
        widgets::pane_title(table.made_by()),
        text(of).size(theme::text::SMALL).style(theme::text::dim),
    ]
    .spacing(2);
    let title = row![
        container(heading).padding(TITLE_PADDING).width(Fill),
        focus.control(Area::Workbench, CLOSE, close),
    ]
    .spacing(8)
    .align_y(Center);

    let line = ShownLine {
        field: &page.line,
        standing,
    };
    let (line, strips) =
        workbench::line_view(line, (Area::Workbench, LINE), focus, Message::Line, None);
    // the strips come and go while a set is named. They are in one place
    // with the line, so that the name's field keeps its own and the typing
    let line = column![line].extend(strips).spacing(6);
    let line = column![line]
        .extend(saved_sets(page, saved, focus))
        .spacing(6);
    let top = column![title, container(line).padding([0.0, TITLE_PADDING[1]])].spacing(9);

    let given = Given {
        parameters: &subject.parameters,
        reads: page.line.reads(),
        preset: table.preset_of(&subject.parameters),
        problems: worded_parameter_problems(subject.codec, subject.encoder, &subject.parameters),
    };
    let searches = !page.search.trim().is_empty();
    let open = (!searches).then_some(page.shown);
    let changed = rows_of(table).filter(|entry| given_to(entry, given.parameters).is_some());
    let search = text_input("Search", &page.search)
        .on_input(Message::Search)
        .size(theme::text::SMALL)
        .padding([4, 6])
        .style(theme::text_input::field);
    let search = focus.field(Area::Workbench, SEARCH, search);
    let left = column![search, groups(table, open, changed.count(), focus)]
        .spacing(8)
        .width(GROUPS_WIDTH);
    let listed = page.listed(table);
    let rows = match (listed.is_empty(), searches) {
        (false, _) => parameters(listed, &given, focus),
        (true, true) => widgets::nothing_here(theme::icon::SEARCH_X, "No match", None),
        (true, false) => widgets::nothing_here(theme::icon::SLIDERS, "Nothing set", None),
    };
    let body = row![left, rows].spacing(14);

    column![top, widgets::hairline(|t| t.border_subtle), body]
        .spacing(14)
        .padding(padding::bottom(14).left(SIDE).right(SIDE))
        .into()
}

/// The saved sets of the page's encoder, in a row under the line. The row
/// holds the picker of the sets (`set_picking`). While the page asks for a
/// name it holds the field of the name (`set_naming`). While the page asks
/// whether to save over a set, or to remove one, it holds that question
/// (`set_question`). A strip under the row says why the store could not be
/// read or changed
fn saved_sets<'a>(page: &'a Page, saved: Saved<'a>, focus: &Focus) -> Vec<Element<'a, Message>> {
    let name = text("Saved")
        .size(theme::text::SMALL)
        .style(theme::text::dim);
    let controls = match &page.asked {
        Some(Asked::Name(typed)) => set_naming(page, typed, focus),
        Some(Asked::Replacement(name)) => {
            let replace = page.named_set().map(|_| Message::SaveSet);

            set_question(name, ("Replace", replace, REPLACE_SET), focus)
        }
        Some(Asked::Removal(name)) => {
            let remove = Some(Message::RemoveSet);

            set_question(name, ("Remove", remove, REMOVE_SET), focus)
        }
        None => set_picking(page, saved.sets, focus),
    };
    let sets = row![name]
        .extend(controls)
        .spacing(SETS_GAP)
        .align_y(Center);
    let problem = (saved.problem).map(|problem| widgets::strip(problem.to_owned(), Tone::Danger));

    iter::once(sets.into()).chain(problem).collect()
}

/// The field of the name to save the line under, which holds `typed`,
/// then a button that saves and one that takes the question back. The
/// button takes no press for a name of spaces alone, nor for a line that
/// does not read. Enter in the field saves as the button does
fn set_naming<'a>(page: &'a Page, typed: &'a str, focus: &Focus) -> Vec<Element<'a, Message>> {
    let save = page.named_set().map(|_| Message::SaveSet);
    let field = text_input("Name", typed)
        .on_input(Message::SetNameTyped)
        .on_submit(Message::SaveSet)
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .style(theme::text_input::field);
    let field = focus.field(Area::Workbench, SET_NAME, field);
    let save = widgets::small_button("Save")
        .on_press_maybe(save)
        .style(theme::button::secondary);
    let leave = widgets::close().on_press(Message::LeaveSets);

    vec![
        container(field).width(SAVED_WIDTH).into(),
        focus.control(Area::Workbench, SAVE_SET, save),
        focus.control(Area::Workbench, LEAVE_SETS, leave),
    ]
}

/// What the page asks before it saves over the saved set `name` or
/// removes it: the name, where the picker showed it, then a button that
/// goes ahead and one that takes the question back. `answer` is the word
/// on the button that goes ahead, what it sends, and its stop. The button
/// takes no press while it has nothing to send. Both buttons stand right
/// of where the buttons beside the picker were
fn set_question<'a>(
    name: &'a str,
    answer: (&'static str, Option<Message>, Id),
    focus: &Focus,
) -> Vec<Element<'a, Message>> {
    let (word, go_ahead, stop) = answer;
    let room = SAVED_WIDTH - theme::PICKER_PADDING.x();
    let cut = widgets::cut_mono(name, room, theme::text::MONO);
    let name = widgets::mono(cut.unwrap_or_else(|| name.to_owned())).wrapping(Wrapping::None);
    let name = container(name)
        .padding(theme::PICKER_PADDING)
        .width(ASKED_NAME_WIDTH);
    let goes_ahead = go_ahead.is_some();
    let go_ahead = widgets::small_button(word)
        .on_press_maybe(go_ahead)
        .style(theme::button::destructive);
    let leave = widgets::close().on_press(Message::LeaveSets);

    vec![
        name.into(),
        focus.control_if(goes_ahead, Area::Workbench, stop, go_ahead),
        focus.control(Area::Workbench, LEAVE_SETS, leave),
    ]
}

/// The picker of the encoder's sets among `sets`, then a button that asks
/// for a name to save the line under. A pick becomes the line. A button
/// that asks whether to remove a set stands last while the line gives that
/// set's parameters. A line that does not read is not saved
fn set_picking<'a>(page: &'a Page, sets: &SavedSets, focus: &Focus) -> Vec<Element<'a, Message>> {
    let reads = page.line.reads();
    let stop = (Area::Workbench, SAVED);
    let picker = workbench::saved_picker(&page.line, sets, stop, focus, Message::TakeSet);
    let name_set =
        widgets::glyph_button(theme::icon::SAVE).on_press_maybe(reads.then_some(Message::NameSet));
    let name_set = focus.control_if(reads, Area::Workbench, NAME_SET, name_set);
    let ask_to_remove = page.line.saved_set(sets).map(|set| {
        let ask = widgets::glyph_button(theme::icon::TRASH)
            .on_press(Message::AskToRemoveSet(set.name.clone()));

        focus.control(Area::Workbench, ASK_TO_REMOVE_SET, ask)
    });

    [container(picker).width(SAVED_WIDTH).into(), name_set]
        .into_iter()
        .chain(ask_to_remove)
        .collect()
}

/// The container of the entry of the list of groups that shows `shown`,
/// which the list scrolls into view
fn group_entry_id(shown: Shown) -> Id {
    Id::from(format!("parameter_editor.group.{}", shown.place()))
}

/// One entry of the list of groups: `title`, with `count`, how many
/// parameters it lists. A press sends `on_press`. `is_open` marks the entry
/// whose parameters the rows are of, and `ringed` that it shows the focus
/// of the list. `lists_changes` is set for `Changed`, which is in the edit
/// colour, so it stands apart from the groups. A group with a count of 0
/// is dim
fn group_entry<'a>(
    title: &'a str,
    count: usize,
    (is_open, ringed): (bool, bool),
    lists_changes: bool,
    on_press: Message,
) -> Button<'a, Message, theme::Theme> {
    type Ink = fn(&theme::Theme) -> text::Style;
    let (title_ink, count_ink): (Ink, Ink) = match (lists_changes, count) {
        (true, _) => (theme::text::edited, theme::text::edited),
        (false, 0) => (theme::text::dim, theme::text::dim),
        (false, _) => (theme::text::name(is_open), theme::text::dim),
    };
    let title = text(title)
        .font(theme::font::row_title(is_open))
        .wrapping(Wrapping::WordOrGlyph)
        .style(title_ink);
    let count = text(count.to_string())
        .size(theme::text::SMALL)
        .style(count_ink);
    let entry = row![container(title).width(Fill), count]
        .spacing(8)
        .align_y(Center);

    button(entry)
        .on_press(on_press)
        .width(Fill)
        .padding([6, 10])
        .style(theme::button::rail_row(is_open, ringed))
}

/// The list of groups: `Changed`, which lists the `changed` parameters the
/// line gives, then the groups of `table`, each with how many parameters a
/// line may set in it. `open` is what the rows are of. It is `None` while
/// a search lists its matches. The list is one stop of the keys, and its
/// open entry shows the focus. With no entry open the list shows it
fn groups<'a>(
    table: &'static ParameterTable,
    open: Option<Shown>,
    changed: usize,
    focus: &Focus,
) -> Element<'a, Message> {
    let rings = focus.rings(&GROUPS);
    let look = |shown: Shown| {
        let is_open = open == Some(shown);

        (is_open, is_open && rings)
    };
    let look_of_changed = look(Shown::Changed);
    let entry = group_entry(
        "Changed",
        changed,
        look_of_changed,
        true,
        Message::ShowChanged,
    );
    let mut entries = column![container(entry).id(group_entry_id(Shown::Changed))].spacing(2);
    for (i, group) in table.groups.iter().enumerate() {
        let shown = Shown::Group(i);
        let count = settable(table, &group.id).count();
        let entry = group_entry(
            &group.title,
            count,
            look(shown),
            false,
            Message::ShowGroup(i),
        );
        entries = entries.push(container(entry).id(group_entry_id(shown)));
    }

    // the scroller floats over the room right of the entries
    let list = scrollable(entries.padding(padding::right(GROUPS_SCROLLER_ROOM)))
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .width(Fill)
        .height(Fill);

    focus.region(Area::PageList, GROUPS, open.is_none(), list)
}

/// What the rows show of the line
struct Given<'a> {
    /// The parameters of the line's text while it reads, else of the text
    /// that read last
    parameters: &'a EncoderParameters,
    /// Whether the line's text reads
    reads: bool,
    /// The preset the line gives, by the name the table's defaults go by
    preset: Option<&'a str>,
    /// Each parameter that the encoder's table refuses, by the name the
    /// line calls it, with the reason
    problems: Vec<(String, String)>,
}

impl Given<'_> {
    /// What the table has against the parameter `entry` as the line gives
    /// it
    fn problems_of(&self, entry: &TableEntry) -> Vec<String> {
        let of_entry = (self.problems.iter()).filter(|(name, _)| is_called(entry, name));

        of_entry.map(|(_, problem)| problem.clone()).collect()
    }
}

/// What a part of the list of rows is of. The list tells its parts apart
/// by it, so a field keeps the typing only while its row is of the same
/// parameter. A row that goes hands nothing to the row that takes its
/// place
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowsPart {
    /// The row of the parameter of this name
    Row(&'static str),
    /// The line above the row of the parameter of this name
    LineAbove(&'static str),
}

/// The parameters `listed`, a row each, with a line between two rows.
/// `given` is what the rows show of the line
fn parameters<'a>(
    listed: Vec<&'static TableEntry>,
    given: &Given<'a>,
    focus: &Focus,
) -> Element<'a, Message> {
    let mut rows: keyed::Column<'a, RowsPart, Message, theme::Theme> =
        keyed::Column::new().spacing(ROW_GAP);
    for (i, entry) in listed.into_iter().enumerate() {
        let name: &'static str = &entry.name;
        if i > 0 {
            let line = widgets::hairline(|t| t.border_subtle);
            rows = rows.push(RowsPart::LineAbove(name), line);
        }
        rows = rows.push(RowsPart::Row(name), parameter(entry, given, focus));
    }

    scrollable(rows.padding(padding::right(12)))
        .id(SCROLL)
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .width(Fill)
        .height(Fill)
        .into()
}

/// One parameter: its name, a control that holds its value, what it does,
/// and its default under the line's preset. `line` is what the rows show
/// of the line. The control sets the parameter in the line. After the
/// control stands a button that takes the parameter out of the line. A
/// press on the row of a parameter the line leaves out adds it to the
/// line. A line that does not read takes no parameter. Its rows are dim,
/// without a control, and show the values of the text that read last. The
/// row of a parameter a line cannot set is dim and without a control too.
/// It says why in the default's place
fn parameter<'a>(
    entry: &'static TableEntry,
    line: &Given<'a>,
    focus: &Focus,
) -> Element<'a, Message> {
    let given = given_to(entry, line.parameters);
    let reads = line.reads;
    let closed = why_closed(entry);
    let settable = reads && closed.is_none();
    let addable = settable && given.is_none();
    let ink = |ink: fn(&theme::Theme) -> text::Style| match settable {
        true => ink,
        false => theme::text::dim,
    };
    let name = text(entry.name.as_str())
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .style(ink(theme::text::name(given.is_some())));
    // the controls lie over the row, in the room its first line leaves them
    let value: Option<Element<'a, Message>> = match (reads, given) {
        (true, _) => {
            let controls_width = CONTROL_WIDTH + AFTER_CONTROL_GAP + AFTER_CONTROL_WIDTH;

            Some(space().width(controls_width).into())
        }
        (false, Some(value)) => Some(
            text(shown_value(entry, value))
                .font(theme::font::MONO)
                .size(theme::text::MONO)
                .wrapping(Wrapping::WordOrGlyph)
                .style(theme::text::dim)
                .into(),
        ),
        (false, None) => None,
    };
    let head = row![container(name).width(Fill)]
        .extend(value)
        .spacing(8)
        .height(CONTROL_HEIGHT)
        .align_y(Center);
    let description = entry.description.as_deref().map(|description| {
        prose(description, theme::text::SMALL)
            .style(ink(theme::text::soft))
            .into()
    });
    let default = entry.default_under(line.preset);
    let last_line: Option<Element<'a, Message>> = match &closed {
        Some(reason) => Some(refusal(reason, given.is_some())),
        None => default_line(entry, line.preset).map(|default| {
            prose(&default, theme::text::MICRO)
                .style(theme::text::dim)
                .into()
        }),
    };

    let row = column![head]
        .extend(description)
        .extend(last_line)
        .spacing(3);
    let row = button(row)
        .on_press_maybe(addable.then_some(Message::Add(&entry.name)))
        .width(Fill)
        .padding(ROW_PADDING)
        .style(theme::button::rail_row(false, false));
    if !reads {
        return row.into();
    }

    let control = match closed {
        Some(_) => space().into(),
        None => control(entry, given, default, &line.problems_of(entry), focus),
    };
    let take_out: Element<'a, Message> = match given {
        Some(_) => {
            let take_out = widgets::glyph_button(theme::icon::RESET)
                .on_press(Message::Set(&entry.name, String::new()));

            focus.control(Area::Workbench, take_out_stop(&entry.name), take_out)
        }
        None => space().into(),
    };
    let controls = row![
        container(control).width(CONTROL_WIDTH).align_x(Right),
        container(take_out).center_x(AFTER_CONTROL_WIDTH),
    ]
    .spacing(AFTER_CONTROL_GAP)
    .height(CONTROL_HEIGHT)
    .align_y(Center);
    let controls = container(controls)
        .width(Fill)
        .align_x(Right)
        .padding(ROW_PADDING);

    stack![row, controls].into()
}

/// The last line of the row of the parameter `entry`: its default under
/// `preset`, the line's preset. It names the preset that changes the
/// default. `None` for a parameter without a default
fn default_line(entry: &TableEntry, preset: Option<&str>) -> Option<String> {
    let default = entry.default_under(preset)?;
    let default = format!("Default `{}`", shown_value(entry, default));
    let changing = preset.filter(|preset| entry.default_by_preset.contains_key(*preset));

    Some(match (changing, &entry.default_says) {
        (Some(preset), _) => format!("{default} · preset `{preset}`"),
        (None, Some(says)) => format!("{default} ({says})"),
        (None, None) => default,
    })
}

/// Why a line cannot set the parameter `entry`, as its row says it. `None`
/// for a parameter a line may set. What core says of every parameter
/// remuxkit sets is a label here, with a capital. A table's own reason is
/// a sentence, and stays as written
fn why_closed(entry: &TableEntry) -> Option<String> {
    let reason = entry.closed_because()?;
    let is_managed = entry.state == EntryState::Owned && entry.is_on_this_platform();

    Some(match is_managed {
        true => widgets::capitalised(&reason),
        false => reason,
    })
}

/// Why a line cannot set a parameter, as the last line of its row.
/// `given` says that the line gives the parameter all the same
fn refusal<'a>(reason: &str, given: bool) -> Element<'a, Message> {
    let ink = theme::text::refusal(given);
    let glyph = theme::icon::glyph(theme::icon::REFUSED)
        .size(theme::text::MICRO)
        .style(ink);
    let reason = text(reason.to_owned())
        .size(theme::text::MICRO)
        .wrapping(Wrapping::WordOrGlyph)
        .style(ink);

    row![glyph, reason].spacing(5).align_y(Center).into()
}

/// The stop of the control of the parameter `entry`
fn control_stop(entry: &TableEntry) -> Id {
    control_stop_of(&entry.name)
}

/// The stop of the control on the row of the parameter `name`
pub fn control_stop_of(name: &str) -> Id {
    Id::from(format!("parameter_editor.value.{name}"))
}

/// The stop of the button that takes the parameter `name` out of the line
pub fn take_out_stop(name: &str) -> Id {
    Id::from(format!("parameter_editor.take_out.{name}"))
}

/// The stop the focus goes to from the stop `held` once `message` is
/// handled. The button that takes a parameter out of the line is gone
/// after its press, and the focus goes to the control of its row
pub fn stop_after(message: &Message, held: &Id) -> Option<Id> {
    let Message::Set(name, value) = message else {
        return None;
    };
    let took_out = value.is_empty() && *held == take_out_stop(name);

    took_out.then(|| control_stop_of(name))
}

/// The control that holds the value of the parameter `entry` on its row:
/// a switch, a picker for one of several values, a field for a number or
/// for text. `given` is the value the line gives the parameter, and
/// `default` the one the encoder takes when the line gives none. A value
/// that the table refuses, with its reasons in `problems`, gets a field in
/// the danger colour. So does a value that the switch or the picker
/// cannot show
fn control<'a>(
    entry: &'static TableEntry,
    given: Option<&'a str>,
    default: Option<&'static str>,
    problems: &[String],
    focus: &Focus,
) -> Element<'a, Message> {
    let of_kind = match &entry.kind {
        _ if !problems.is_empty() => None,
        Some(ValueKind::Switch) => switch(entry, given, default, focus),
        Some(ValueKind::Choice { values }) => choice(entry, values, given, default, focus),
        _ => None,
    };

    of_kind.unwrap_or_else(|| field(entry, given, default, problems, focus))
}

/// Whether the value of a switch turns it on. `None` for a value that is
/// neither on nor off
fn turns_on(value: &str) -> Option<bool> {
    match value {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

/// The switch of the parameter `entry`. It shows the value the line
/// gives, else `default`, faint. A parameter without a default shows off.
/// `None` for a value that is neither on nor off
fn switch<'a>(
    entry: &'static TableEntry,
    given: Option<&str>,
    default: Option<&str>,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let on = match given {
        Some(given) => turns_on(given)?,
        None => default.and_then(turns_on).unwrap_or(false),
    };
    let name: &'static str = &entry.name;
    let value = |on| if on { "1" } else { "0" };
    let switch = toggler(on)
        .on_toggle(move |on| Message::Set(name, value(on).to_owned()))
        .size(14)
        .style(theme::toggler::parameter(given.is_some()));

    Some(focus.control(Area::Workbench, control_stop(entry), switch))
}

/// A value that a picker offers for a parameter
#[derive(Debug, Clone, Copy)]
struct Offered(&'static NamedValue);

impl PartialEq for Offered {
    fn eq(&self, other: &Offered) -> bool {
        self.0.value == other.0.value
    }
}

impl fmt::Display for Offered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.value)
    }
}

/// The picker of the parameter `entry`, which takes one of `values`. Its
/// open list says beside a value what the value means. It shows the value
/// the line gives. While the line leaves the parameter out it shows
/// `default`, dim, and ←/→ step from it. `None` for a value that is none
/// of `values`
fn choice<'a>(
    entry: &'static TableEntry,
    values: &'static [NamedValue],
    given: Option<&str>,
    default: Option<&'static str>,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let named = |value: &str| value_meant(values, value).map(Offered);
    let chosen = match given {
        Some(given) => Some(named(given)?),
        None => None,
    };
    let name: &'static str = &entry.name;
    let stop = (Area::Workbench, control_stop(entry));
    let options = values.iter().map(Offered).collect();
    let picker = widgets::picker(focus, stop, options, chosen, move |Offered(picked)| {
        Message::Set(name, picked.value.clone())
    })
    .hint(|Offered(offered)| offered.says.as_deref().map(plain).unwrap_or_default());
    // ←/→ step from the default the picker shows
    let default_value = default.and_then(named);
    let picker = match default_value {
        Some(default_value) => picker.steps_from(default_value),
        None => picker,
    };
    let default = default.map(|default| match default_value {
        Some(Offered(named)) => named.value.as_str(),
        None => default,
    });

    Some(match default {
        Some(default) => picker.placeholder(default).into(),
        None => picker.into(),
    })
}

/// The one of `values` that a line means by `text`: the value of that
/// name, or else the value of that number, which ffmpeg takes in the
/// name's place. The name comes first, since one value's number can be
/// another value's name
fn value_meant<'a>(values: &'a [NamedValue], text: &str) -> Option<&'a NamedValue> {
    let is_numbered = |offered: &&NamedValue| {
        let number = offered.number.map(|number| number.to_string());

        number.as_deref() == Some(text)
    };
    let named = values.iter().find(|offered| offered.value == text);

    named.or_else(|| values.iter().find(is_numbered))
}

/// The field of the parameter `entry`, for a number or for text. It holds
/// the value the line gives. While the line leaves the parameter out it
/// is empty over `default`, dim. What is typed goes into the line, and
/// a cleared field takes the parameter out, to put it back with what is
/// typed next. The field is in the danger
/// colour for a value the table refuses. The reasons, in `problems`, show
/// in a box under it while the pointer rests on it, and while the keys
/// have the focus on it
fn field<'a>(
    entry: &'static TableEntry,
    given: Option<&str>,
    default: Option<&str>,
    problems: &[String],
    focus: &Focus,
) -> Element<'a, Message> {
    let name: &'static str = &entry.name;
    let id = control_stop(entry);
    let input = text_input(default.unwrap_or(""), given.unwrap_or(""))
        .on_input(move |typed| Message::Typed(name, typed))
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .style(theme::text_input::parameter(!problems.is_empty()));
    let pinned = focus.rings(&id);
    let field = focus.field(Area::Workbench, id, input);

    widgets::problems_under(field, problems, pinned)
}

/// `words` of a table without the backticks around each name and value
fn plain(words: &str) -> String {
    words.replace('`', "")
}

/// `value` of the parameter `entry` as a row shows it. A switch is `on`
/// or `off`
fn shown_value<'a>(entry: &TableEntry, value: &'a str) -> &'a str {
    match (&entry.kind, value) {
        (Some(ValueKind::Switch), "1" | "true") => "on",
        (Some(ValueKind::Switch), "0" | "false") => "off",
        _ => value,
    }
}

/// Holds two characters on one line, and takes no room itself
const WORD_JOINER: char = '\u{2060}';

/// `words` at `size`, with each part between two backticks in the mono
/// font and without them. The tables write a parameter's name and a value
/// that way. The text shaper gives a word of plain ASCII the font it starts
/// in, so [`WORD_JOINER`] parts a name from the comma after it
fn prose<'a>(words: &str, size: f32) -> Rich<'a, (), Message, theme::Theme> {
    // the mono font is as tall at its own size as the words at theirs
    let mono_size = size * theme::text::MONO / theme::text::SMALL;
    let spans = words.split('`').enumerate().map(|(i, part)| match i % 2 {
        1 => span(part.to_owned())
            .font(theme::font::MONO)
            .size(mono_size),
        _ => span(format!("{WORD_JOINER}{part}{WORD_JOINER}")),
    });
    let spans: Vec<Span<'a, (), Font>> = spans.collect();

    rich_text(spans).size(size).wrapping(Wrapping::WordOrGlyph)
}
