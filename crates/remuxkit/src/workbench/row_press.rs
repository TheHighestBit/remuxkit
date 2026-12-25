//! What is open of a row of the track table, and what a press in it asks for

use iced::widget::{Id, combo_box};
use remuxkit_core::spec::{ExtractRef, TrackFlag, TrackRef};

use super::languages::Entry;
use super::processing::Scope;
use super::{Message, RowField, State};
use crate::focus::Focus;

/// What a control of a row asks for. The table says which track it is about
#[derive(Debug, Clone)]
pub enum RowPress {
    /// The row itself: keeps the track, or excludes it
    Toggle,
    /// The ⓘ, or the arrow of a row of many files
    Details,
    /// The pencil: the name becomes a field
    EditName,
    /// The name as typed
    Name(String),
    /// The `↺`, with the name that it gives back
    Reset(String),
    /// Enter in the field of the name
    NameDone,
    Language(Entry),
    LanguageTyped(String),
    LanguageOpened,
    LanguageClosed,
    Flag(TrackFlag),
    /// The strip of the rarer flags
    Flags,
    Extract,
    /// Pick where the extraction goes
    ChooseExtract(ExtractRef),
    /// The gear
    Processing,
    /// The `×`
    Remove,
    /// The pointer entered the row, or left it
    Hover(bool),
}

/// What is open of a row, and how it shows beside the others
pub struct RowState<'a> {
    /// The search that the language boxes of all rows share
    pub languages: &'a combo_box::State<Entry>,
    /// A key opened the language box
    pub language_open: bool,
    /// The field of the name, while it is typed in
    pub name_field: Option<Id>,
    /// The strip of the rarer flags is open
    pub flags_open: bool,
    /// Its block on the output map is under the pointer
    pub lit: bool,
    /// The open PROCESSING pane edits it
    pub in_pane: bool,
    /// The stops of the fields of a row of many files. The table of one file
    /// is a single stop, and has none
    pub stops: Option<FieldStops>,
}

/// How the keys give the typing to the fields of a row
pub struct FieldStops {
    pub focus: Focus,
    /// The id of the language box
    pub language: Id,
}

impl State {
    /// What is open of the row of `track`. `None` is a track a job cannot
    /// select, whose row has nothing to open
    pub(super) fn of_row(&self, track: Option<TrackRef>) -> RowState<'_> {
        let is = |of: Option<TrackRef>| track.is_some() && of == track;
        let name = track.map(RowField::TrackName);

        RowState {
            languages: &self.language_picker,
            language_open: is(self.language_open),
            name_field: name.filter(|_| self.typing_in == name).map(RowField::id),
            flags_open: is(self.flags_open),
            lit: is(self.hovered),
            stops: None,
            in_pane: track.is_some_and(|track| self.processing() == Some(Scope::Track(track))),
        }
    }
}

impl RowPress {
    /// The message of the press in the row of `track`
    pub(super) fn on(self, track: TrackRef) -> Message {
        match self {
            RowPress::Toggle => Message::Toggle(track),
            RowPress::Details => Message::Details(track),
            RowPress::EditName => Message::EditName(track),
            RowPress::Name(name) | RowPress::Reset(name) => Message::Name(track, name),
            RowPress::NameDone => Message::TypingDone,
            RowPress::Language(entry) => Message::Language(track, entry),
            RowPress::LanguageTyped(typed) => Message::LanguageTyped(typed),
            RowPress::LanguageOpened => Message::LanguagePickerOpened,
            RowPress::LanguageClosed => Message::LanguagePickerClosed,
            RowPress::Flag(flag) => Message::Flag(track, flag),
            RowPress::Flags => Message::Flags(track),
            RowPress::Extract => Message::Extract(track),
            RowPress::ChooseExtract(subject) => Message::ChooseExtract(subject),
            RowPress::Processing => Message::Processing(Some(Scope::Track(track))),
            RowPress::Remove => Message::Remove(track),
            RowPress::Hover(entered) => Message::Hover(track, entered),
        }
    }
}
