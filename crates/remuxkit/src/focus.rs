use std::fmt::Display;

use iced::advanced::text::highlighter::PlainText;
use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use iced::widget::{ComboBox, Id, TextEditor, TextInput, text_editor};

use crate::theme::{Element, Theme};
use crate::widgets::stop::{Choices, DrawnStop, StopFlags, StopKind, picker_stop, stop};

/// The track table's stop. Its keys move the row cursor
pub const TABLE: Id = Id::new("focus.table");
/// The stop of the rail's list of files. Its keys change the open file
pub const RAIL: Id = Id::new("focus.rail");
/// The stop of the QUEUE pane's list. Its keys change the open file and
/// reorder the queue
pub const QUEUE: Id = Id::new("focus.queue");
/// The stop of the licences' text. Its keys scroll it
pub const LICENCES_TEXT: Id = Id::new("focus.licences_text");
/// The stop of the keybinds' page. Its keys scroll it
pub const KEYBINDS_TEXT: Id = Id::new("focus.keybinds_text");
/// The stop of a track's details page. Its keys scroll it
pub const DETAILS_TEXT: Id = Id::new("focus.details_text");

/// The part of the window a stop is in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Rail,
    Workbench,
    /// A list at the side of a page in the workbench's place, which picks
    /// what the page shows. The arrows of the page's controls pass it by
    PageList,
    /// The jobs pane, or PROCESSING in its place
    Right,
    Queue,
}

/// Whether the focus shows
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// A key showed it, so its ring shows
    Shown,
    /// A press moved it. Its ring hides, but the next key acts on it
    Placed,
    /// Its ring hides, and the next key only shows it
    Hidden,
}

/// Where the keys go, and whether that shows
#[derive(Debug, Clone, PartialEq)]
pub struct Focus {
    /// The stop that holds the focus. It can be a stop that is gone
    pub at: Id,
    /// The area of that stop
    pub area: Area,
    /// The stop's place among the stops of its area. A key on a gone stop
    /// goes to the stop at this place. On the table it is 0, as the table
    /// is never gone while the area's other stops are there
    pub place: usize,
    pub seen: Seen,
    /// Tab passes by the stops that are drawn with it, as `passing` asks.
    /// It is never set on the focus of the app itself
    pub passed: bool,
}

impl Default for Focus {
    fn default() -> Focus {
        Focus::table(Seen::Hidden)
    }
}

/// A key that moves the focus from stop to stop
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMove {
    /// Tab and Shift+Tab, through the whole window and round
    Window { forward: bool },
    /// ↑ and ↓, within the area of the stop, stopping at its ends
    Area { forward: bool },
}

impl Focus {
    /// The focus on the track table
    pub fn table(seen: Seen) -> Focus {
        Focus {
            at: TABLE,
            area: Area::Workbench,
            place: 0,
            seen,
            passed: false,
        }
    }

    /// The focus on the list region `id` in `area`: the rail's files or the
    /// queue's. The list comes after its area's first button
    pub fn list(id: Id, area: Area, seen: Seen) -> Focus {
        Focus {
            at: id,
            area,
            place: 1,
            seen,
            passed: false,
        }
    }

    /// The focus on `drawn`
    pub fn on(drawn: &DrawnStop, seen: Seen) -> Focus {
        Focus {
            at: drawn.id.clone(),
            area: drawn.area,
            place: drawn.place,
            seen,
            passed: false,
        }
    }

    /// The focus for the rows of a table that its cursor is not on. Tab
    /// passes their stops by, and only a press of the pointer goes there
    pub fn passing(&self) -> Focus {
        Focus {
            passed: true,
            ..self.clone()
        }
    }

    /// The focus is on stop `id`
    pub fn holds(&self, id: &Id) -> bool {
        self.at == *id
    }

    pub fn on_table(&self) -> bool {
        self.holds(&TABLE)
    }

    /// The focus is on stop `id`, and it shows
    pub fn rings(&self, id: &Id) -> bool {
        self.holds(id) && self.seen == Seen::Shown
    }

    /// Whether the row of a table that is drawn with it shows the cursor.
    /// The other rows are drawn with `passing`
    pub fn rings_row(&self) -> bool {
        !self.passed && self.rings(&TABLE)
    }

    /// How stop `id` draws and takes keys. A disabled control is no stop
    fn flags(&self, id: &Id, enabled: bool) -> StopFlags {
        let holds = enabled && self.holds(id);
        StopFlags {
            // the first key after the focus hid only shows it
            takes_keys: holds && self.seen != Seen::Hidden,
            ring: holds && self.seen == Seen::Shown,
            listed: enabled,
            passed: self.passed,
            region_ring: false,
        }
    }

    /// A button or a switch in `area` that Enter and Space press
    pub fn control<'a, Message: 'a>(
        &self,
        area: Area,
        id: impl Into<Id>,
        control: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        self.control_if(true, area, id, control)
    }

    /// A button in `area` that is a stop while `enabled`. Tab passes over a
    /// disabled button
    pub fn control_if<'a, Message: 'a>(
        &self,
        enabled: bool,
        area: Area,
        id: impl Into<Id>,
        control: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let id = id.into();
        let flags = self.flags(&id, enabled);
        stop(id, area, StopKind::Control, flags, control)
    }

    /// A text field in `area`. Its text input takes the id `id`, which the
    /// keys give the typing to
    pub fn field<'a, Message: Clone + 'a>(
        &self,
        area: Area,
        id: impl Into<Id>,
        input: TextInput<'a, Message, Theme>,
    ) -> Element<'a, Message> {
        let id = id.into();
        let flags = self.flags(&id, true);
        stop(id.clone(), area, StopKind::Field, flags, input.id(id))
    }

    /// A text field in `area` whose text wraps over rows. Its editor takes
    /// the id `id`, which the keys give the typing to. Shift+Enter starts a
    /// new row of its text (`key_in_editor`)
    pub fn editor<'a, Message: Clone + 'a>(
        &self,
        area: Area,
        id: impl Into<Id>,
        editor: TextEditor<'a, PlainText, Message, Theme>,
    ) -> Element<'a, Message> {
        let id = id.into();
        let flags = self.flags(&id, true);
        let editor = editor.key_binding(key_in_editor).id(id.clone());
        stop(id, area, StopKind::Field, flags, editor)
    }

    /// A box in `area` that searches a list for what is typed. The keys give
    /// it the typing by `id`
    pub fn search<'a, T, Message>(
        &self,
        area: Area,
        id: impl Into<Id>,
        search: ComboBox<'a, T, Message, Theme>,
    ) -> Element<'a, Message>
    where
        T: Display + Clone + 'static,
        Message: Clone + 'a,
    {
        let id = id.into();
        let flags = self.flags(&id, true);
        stop(id, area, StopKind::Search, flags, search)
    }

    /// A pick list in `area`, which the keys pick from by `choices`
    pub fn picker<'a, Message: 'a>(
        &self,
        area: Area,
        id: impl Into<Id>,
        list: impl Into<Element<'a, Message>>,
        choices: Choices<'a, Message>,
    ) -> Element<'a, Message> {
        let id = id.into();
        let flags = self.flags(&id, true);
        picker_stop(id, area, flags, list, choices)
    }

    /// A part of the window in `area` whose keys the app routes. Its rows
    /// show the focus, and it draws a ring of its own only with
    /// `ring_itself`, when no row can
    pub fn region<'a, Message: 'a>(
        &self,
        area: Area,
        id: impl Into<Id>,
        ring_itself: bool,
        content: impl Into<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let id = id.into();
        let flags = StopFlags {
            region_ring: ring_itself,
            ..self.flags(&id, true)
        };
        stop(id, area, StopKind::Region, flags, content)
    }
}

/// What a key does in a text field whose text wraps over rows. Shift+Enter
/// starts a new row. Enter alone is left to the field's stop, which ends
/// the typing. Enter with another key held is left to the app, whose
/// shortcut it may be. Every other key does what iced's editor does with it
fn key_in_editor<Message>(press: text_editor::KeyPress) -> Option<text_editor::Binding<Message>> {
    if press.key.as_ref() == Key::Named(Named::Enter) {
        let starts_row = press.modifiers == Modifiers::SHIFT;

        return starts_row.then_some(text_editor::Binding::Enter);
    }

    text_editor::Binding::from_key_press(press)
}

/// The move a key makes from the stop `here`, if it moves the focus. ↑
/// and ↓ move in the right pane and out of a field. With `in_page` set
/// they move among the controls of the page in the workbench's place too,
/// which the page of an encode's parameters asks for. Elsewhere the lists
/// take them
pub fn focus_move(
    key: &Key,
    modifiers: Modifiers,
    here: Option<&DrawnStop>,
    in_page: bool,
) -> Option<FocusMove> {
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }

    let arrows = here.is_some_and(|s| {
        let of_a_page = in_page && s.area == Area::Workbench && s.kind != StopKind::Region;

        s.area == Area::Right || s.kind == StopKind::Field || of_a_page
    });
    match key.as_ref() {
        Key::Named(Named::Tab) => Some(FocusMove::Window {
            forward: !modifiers.shift(),
        }),
        Key::Named(Named::ArrowUp) if arrows => Some(FocusMove::Area { forward: false }),
        Key::Named(Named::ArrowDown) if arrows => Some(FocusMove::Area { forward: true }),
        _ => None,
    }
}

/// A key that scrolls a text
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKey {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    /// Home
    Top,
    /// End
    Bottom,
}

pub fn text_key(key: &Key, modifiers: Modifiers) -> Option<TextKey> {
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }

    match key.as_ref() {
        Key::Named(Named::ArrowUp) => Some(TextKey::Up),
        Key::Named(Named::ArrowDown) => Some(TextKey::Down),
        Key::Named(Named::ArrowLeft) => Some(TextKey::Left),
        Key::Named(Named::ArrowRight) => Some(TextKey::Right),
        Key::Named(Named::PageUp) => Some(TextKey::PageUp),
        Key::Named(Named::PageDown) => Some(TextKey::PageDown),
        Key::Named(Named::Home) => Some(TextKey::Top),
        Key::Named(Named::End) => Some(TextKey::Bottom),
        _ => None,
    }
}

/// The stop that `step` moves the focus to from the stop at `here` in
/// `stops`, which are in the order they are drawn. It passes those by that
/// are marked so
pub fn next_stop(stops: &[DrawnStop], here: usize, step: FocusMove) -> Option<&DrawnStop> {
    let n = stops.len();
    match step {
        FocusMove::Window { forward } => {
            let step = if forward { 1 } else { n - 1 };
            let mut others = (1..=n).map(|steps| &stops[(here + steps * step) % n]);

            others.find(|s| !s.passed)
        }
        FocusMove::Area { forward } => {
            let area = stops.get(here)?.area;
            let mut same = (stops.iter().enumerate()).filter(|(_, s)| s.area == area && !s.passed);
            let to = match forward {
                true => same.find(|&(i, _)| i > here),
                false => same.rfind(|&(i, _)| i < here),
            };

            to.map(|(_, s)| s)
        }
    }
}

/// The stop the focus goes to once its own stop is gone. It is the stop at
/// the focus's place in its area, or else the area's last stop. Where Tab
/// passes that one by, it is the one before it that Tab goes to. With no
/// stop left in the area, it is the table, or else the first stop
pub fn stand_in<'a>(stops: &'a [DrawnStop], focus: &Focus) -> Option<&'a DrawnStop> {
    let same = stops.iter().filter(|s| s.area == focus.area);
    let in_area = same.take(focus.place + 1).filter(|s| !s.passed).last();

    in_area
        .or_else(|| stops.iter().find(|s| s.id == TABLE))
        .or(stops.first())
}

#[cfg(test)]
mod tests {
    use iced::keyboard::key::{NativeCode, Physical};

    use super::*;

    fn drawn(id: Id, area: Area, place: usize) -> DrawnStop {
        DrawnStop {
            id,
            area,
            kind: StopKind::Control,
            place,
            passed: false,
        }
    }

    fn stops() -> Vec<DrawnStop> {
        vec![
            drawn(TABLE, Area::Workbench, 0),
            drawn(id("a"), Area::Right, 0),
            drawn(id("b"), Area::Right, 1),
            drawn(id("q"), Area::Queue, 0),
        ]
    }

    fn id(s: &'static str) -> Id {
        Id::new(s)
    }

    fn to(here: usize, step: FocusMove) -> Option<Id> {
        next_stop(&stops(), here, step).map(|s| s.id.clone())
    }

    #[test]
    fn tab_goes_round_the_window() {
        let next = FocusMove::Window { forward: true };
        let back = FocusMove::Window { forward: false };
        assert_eq!(to(0, next), Some(id("a")));
        assert_eq!(to(3, next), Some(TABLE), "round again");
        assert_eq!(to(0, back), Some(id("q")));
    }

    #[test]
    fn the_arrows_stay_in_the_area() {
        let down = FocusMove::Area { forward: true };
        let up = FocusMove::Area { forward: false };
        assert_eq!(to(1, down), Some(id("b")));
        assert_eq!(to(2, down), None, "the area's end holds");
        assert_eq!(to(2, up), Some(id("a")));
        assert_eq!(to(1, up), None);
    }

    #[test]
    fn a_gone_stop_leaves_the_focus_to_its_neighbour() {
        let gone = |area, place| Focus {
            at: id("gone"),
            area,
            place,
            seen: Seen::Shown,
            passed: false,
        };
        let stand_in = |focus| stand_in(&stops(), &focus).map(|s| s.id.clone());
        assert_eq!(stand_in(gone(Area::Right, 1)), Some(id("b")), "its place");
        assert_eq!(
            stand_in(gone(Area::Right, 5)),
            Some(id("b")),
            "the area's last"
        );
        assert_eq!(stand_in(gone(Area::Rail, 0)), Some(TABLE), "an empty area");
    }

    #[test]
    fn a_stop_that_is_passed_by_is_never_moved_to() {
        let mut stops = stops();
        stops[1].passed = true;
        let to = |here, step| next_stop(&stops, here, step).map(|s| s.id.clone());
        let next = FocusMove::Window { forward: true };
        let back = FocusMove::Window { forward: false };
        assert_eq!(to(0, next), Some(id("b")));
        assert_eq!(to(2, back), Some(TABLE));
        assert_eq!(to(1, next), Some(id("b")), "a press went there");
        assert_eq!(to(2, FocusMove::Area { forward: false }), None);

        stops.insert(
            1,
            DrawnStop {
                passed: true,
                ..drawn(id("other row"), Area::Workbench, 1)
            },
        );
        let gone = Focus {
            at: id("gone"),
            place: 1,
            ..Focus::table(Seen::Shown)
        };
        let stand_in = stand_in(&stops, &gone).map(|s| s.id.clone());
        assert_eq!(stand_in, Some(TABLE), "the one before it");
    }

    #[test]
    fn the_arrows_move_in_the_right_pane_and_out_of_a_field() {
        let none = Modifiers::empty();
        let down = Key::Named(Named::ArrowDown);
        let right = drawn(id("a"), Area::Right, 0);
        assert_eq!(
            focus_move(&down, none, Some(&right), false),
            Some(FocusMove::Area { forward: true })
        );
        assert_eq!(focus_move(&down, none, Some(&stops()[0]), false), None);
        let title = DrawnStop {
            kind: StopKind::Field,
            ..drawn(id("title"), Area::Workbench, 0)
        };
        assert_eq!(
            focus_move(&down, none, Some(&title), false),
            Some(FocusMove::Area { forward: true })
        );
        assert_eq!(
            focus_move(&Key::Named(Named::Tab), Modifiers::SHIFT, None, false),
            Some(FocusMove::Window { forward: false })
        );
        assert_eq!(
            focus_move(&Key::Named(Named::Tab), Modifiers::CTRL, None, false),
            None
        );
    }

    #[test]
    fn only_shift_enter_starts_a_new_row_of_an_editors_text() {
        let binding = |key: Key, modifiers| {
            key_in_editor::<()>(text_editor::KeyPress {
                key: key.clone(),
                modified_key: key,
                physical_key: Physical::Unidentified(NativeCode::Unidentified),
                modifiers,
                text: None,
                status: text_editor::Status::Focused { is_hovered: false },
            })
        };
        let enter = || Key::Named(Named::Enter);

        assert_eq!(
            binding(enter(), Modifiers::SHIFT),
            Some(text_editor::Binding::Enter)
        );
        assert_eq!(binding(enter(), Modifiers::empty()), None, "the stop's");
        assert_eq!(binding(enter(), Modifiers::COMMAND), None, "the app's");
        assert_eq!(
            binding(enter(), Modifiers::COMMAND | Modifiers::SHIFT),
            None
        );
        assert_eq!(
            binding(Key::Named(Named::Backspace), Modifiers::empty()),
            Some(text_editor::Binding::Backspace),
            "any other key as iced's editor takes it"
        );
    }

    #[test]
    fn the_arrows_move_among_the_controls_of_a_page() {
        let none = Modifiers::empty();
        let down = Key::Named(Named::ArrowDown);
        let control = drawn(id("a"), Area::Workbench, 0);
        assert_eq!(focus_move(&down, none, Some(&control), false), None);
        assert_eq!(
            focus_move(&down, none, Some(&control), true),
            Some(FocusMove::Area { forward: true })
        );

        // a text and a list take the arrows themselves
        let text = DrawnStop {
            kind: StopKind::Region,
            ..drawn(id("text"), Area::Workbench, 1)
        };
        let list = DrawnStop {
            kind: StopKind::Region,
            ..drawn(id("list"), Area::PageList, 0)
        };
        assert_eq!(focus_move(&down, none, Some(&text), true), None);
        assert_eq!(focus_move(&down, none, Some(&list), true), None);
    }
}
