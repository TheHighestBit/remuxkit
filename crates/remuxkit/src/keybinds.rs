use iced::widget::scrollable::{AbsoluteOffset, RelativeOffset};
use iced::widget::text::Wrapping;
use iced::widget::{Id, column, container, operation, row, scrollable, text};
use iced::{Center, Fill, Task, padding};

use crate::focus::{Area, Focus, KEYBINDS_TEXT, TextKey};
use crate::theme::{self, Element};
use crate::widgets::{self, mono};
use crate::workbench::{SIDE, TITLE_PADDING};

/// The stop of the page's ×
const CLOSE: Id = Id::new("keybinds.close");
/// The page's scrollable
const SCROLL: &str = "keybinds.scroll";

/// What an arrow key scrolls
const KEY_STEP: f32 = 60.0;
/// What PageUp and PageDown scroll
const PAGE_STEP: f32 = 400.0;
/// A column's width. The columns stand side by side where the pane is wide
/// enough
const COLUMN_WIDTH: f32 = 460.0;
/// Between groups, down and across
const GROUP_GAP: [f32; 2] = [28.0, 40.0];
/// Around a keycap's text
const CAP_PADDING: [f32; 2] = [1.0, 6.0];
/// Between a binding's keycaps
const CAP_GAP: f32 = 4.0;

/// Apply's press. The command key is Cmd on macOS and Ctrl elsewhere
const APPLY: Press = if cfg!(target_os = "macos") {
    "cmd enter"
} else {
    "ctrl enter"
};
/// The press that adds files
const ADD_FILES: Press = if cfg!(target_os = "macos") {
    "cmd O"
} else {
    "ctrl O"
};

/// What it adds. Only the dialog of macOS takes folders with files
const ADDED: &str = if cfg!(target_os = "macos") {
    "Add files or folders"
} else {
    "Add files"
};

/// The press that takes back the last edit of the selected files
const UNDO: Press = if cfg!(target_os = "macos") {
    "cmd Z"
} else {
    "ctrl Z"
};

/// The press that goes to the field that searches an encoder's parameters
const SEARCH: Press = if cfg!(target_os = "macos") {
    "cmd F"
} else {
    "ctrl F"
};

/// The press that selects every file of the rail
const EVERY_FILE: Press = if cfg!(target_os = "macos") {
    "cmd A"
} else {
    "ctrl A"
};
/// The press that adds a file to the selected ones
const ADD_FILE: Press = if cfg!(target_os = "macos") {
    "cmd click"
} else {
    "ctrl click"
};

/// One keycap's text: a key, or a key with the modifiers held for it
type Press = &'static str;

/// The presses that do one thing, and the words for what it is
type Binding = (&'static [Press], &'static str);

/// A heading, and the bindings of the keys that act there
type Group = (&'static str, &'static [Binding]);

/// The groups, a column at a time. A narrow pane puts the second column
/// under the first
const COLUMNS: &[&[Group]] = &[
    &[TABLE, CHAPTERS, SEVERAL_FILES],
    &[WINDOW, RAIL_AND_QUEUE, PARAMETERS],
];

const TABLE: Group = (
    "TABLE",
    &[
        (&["↑", "↓"], "Move"),
        (&["home", "end"], "First or last row"),
        (&["page ↑", "page ↓"], "Ten rows"),
        (&["alt ↑", "alt ↓"], "Move the track"),
        (&["space"], "Keep or exclude a track"),
        (&["D", "F", "S"], "Default, forced, SDH"),
        (
            &["V", "C", "O", "T"],
            "Visual impaired, commentary, original, text descriptions",
        ),
        (&["E"], "Extract a track"),
        (&["space", "E"], "Keep or extract every track (group row)"),
        (&["L"], "Language"),
        (&["A"], "Add tracks or files"),
        (&["delete"], "Remove an added track or file"),
        (&["enter"], "Processing"),
        (&["I"], "Details"),
        (&["F2"], "Rename"),
    ],
);

const CHAPTERS: Group = (
    "CHAPTERS",
    &[
        (&["enter"], "Time"),
        (&["N"], "New chapter"),
        (&["delete"], "Remove a chapter"),
        (&["M"], "Number chapter names (group row)"),
        (&["X"], "Clear chapter names (group row)"),
    ],
);

/// What the table of several files does with a key that is not what the table
/// of one file does with it
const SEVERAL_FILES: Group = (
    "BULK EDIT",
    &[
        (&["→", "←"], "Open or close a row"),
        (&["tab"], "Files of an open row, or the answers under a row"),
        (&["A"], "Attach a file to each (group row)"),
        (&["alt ↑", "alt ↓", "I", "N"], "Not in bulk edit"),
    ],
);

const WINDOW: Group = (
    "WINDOW",
    &[
        (&["tab"], "Next control"),
        (&["shift tab"], "Previous control"),
        (&["↑", "↓"], "Move between controls"),
        (&["←", "→"], "Change a picker's choice"),
        (&["enter", "space"], "Press or open a picker"),
        (&["esc"], "Go back or hide the focus"),
        (&[APPLY], "Apply"),
        (&[ADD_FILES], ADDED),
        (&[UNDO], "Undo an edit of several files"),
        (&["ctrl tab", "ctrl page ↓"], "Next file"),
        (&["ctrl shift tab", "ctrl page ↑"], "Previous file"),
    ],
);

const PARAMETERS: Group = (
    "PARAMETERS",
    &[
        (&[SEARCH], "Search"),
        (&["↑", "↓"], "Switch group"),
        (&["home", "end"], "First or last group"),
    ],
);

const RAIL_AND_QUEUE: Group = (
    "RAIL AND QUEUE",
    &[
        (&["↑", "↓"], "Switch file"),
        (&["home", "end"], "First or last file"),
        (&["delete"], "Close a file"),
        (&[EVERY_FILE], "Bulk edit every file"),
        (
            &[ADD_FILE, "shift click"],
            "Add a file, or every file up to it",
        ),
        (&["alt ↑", "alt ↓"], "Move a queued file"),
    ],
);

/// Scrolls the page for `key`. iced keeps the scroll within the page
pub fn scroll<T: Send + 'static>(key: TextKey) -> Task<T> {
    let by = |y| operation::scroll_by(SCROLL, AbsoluteOffset { x: 0.0, y });
    match key {
        TextKey::Up => by(-KEY_STEP),
        TextKey::Down => by(KEY_STEP),
        TextKey::PageUp => by(-PAGE_STEP),
        TextKey::PageDown => by(PAGE_STEP),
        TextKey::Top => operation::snap_to(SCROLL, RelativeOffset::START),
        TextKey::Bottom => operation::snap_to(SCROLL, RelativeOffset::END),
        TextKey::Left | TextKey::Right => Task::none(),
    }
}

/// The page, in the workbench's place. Its × sends `close`
pub fn view<'a, Message: Clone + 'a>(focus: &Focus, close: Message) -> Element<'a, Message> {
    let close = widgets::close().on_press(close);
    let title = row![
        container(widgets::pane_title("Keybinds".to_owned()))
            .padding(TITLE_PADDING)
            .width(Fill),
        focus.control(Area::Workbench, CLOSE, close),
    ]
    .align_y(Center);

    let columns = row(COLUMNS.iter().map(|groups| groups_column(groups)))
        .spacing(GROUP_GAP[1])
        .wrap()
        .vertical_spacing(GROUP_GAP[0]);
    let page = scrollable(container(columns).padding([0.0, TITLE_PADDING[1]]))
        .id(SCROLL)
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .width(Fill)
        .height(Fill);

    column![
        title,
        widgets::hairline(|t| t.border_subtle),
        focus.region(Area::Workbench, KEYBINDS_TEXT, true, page),
    ]
    .spacing(14)
    .padding(padding::bottom(14).left(SIDE).right(SIDE))
    .into()
}

/// `groups` one under the other. Their words line up past the column's
/// widest keycaps
fn groups_column<'a, Message: 'a>(groups: &'static [Group]) -> Element<'a, Message> {
    let caps_width = (groups.iter())
        .flat_map(|&(_, bindings)| bindings)
        .map(|(presses, _)| keycaps_width(presses))
        .fold(0.0, f32::max);
    let groups = (groups.iter()).map(|&(heading, bindings)| group(heading, bindings, caps_width));

    column(groups)
        .spacing(GROUP_GAP[0])
        .width(COLUMN_WIDTH)
        .into()
}

/// A group's heading over its bindings. The keycaps take `caps_width`
fn group<'a, Message: 'a>(
    heading: &'static str,
    bindings: &'static [Binding],
    caps_width: f32,
) -> Element<'a, Message> {
    let lines = bindings.iter().map(|&(presses, does)| {
        let caps = row(presses.iter().map(|&press| keycap(press))).spacing(CAP_GAP);
        let does = text(does)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::soft)
            .width(Fill);

        row![container(caps).width(caps_width), does]
            .spacing(14)
            .align_y(Center)
            .into()
    });
    let heading = text(heading)
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .style(theme::text::dim);

    column![heading, column(lines).spacing(8)]
        .spacing(12)
        .width(Fill)
        .into()
}

fn keycap<'a, Message: 'a>(press: Press) -> Element<'a, Message> {
    container(mono(press.to_owned()))
        .padding(CAP_PADDING)
        .style(theme::container::keycap)
        .into()
}

/// How wide `presses` are as keycaps in a row
fn keycaps_width(presses: &[Press]) -> f32 {
    let caps: f32 = (presses.iter())
        .map(|press| widgets::mono_width(press).ceil() + 2.0 * CAP_PADDING[1])
        .sum();

    caps + CAP_GAP * presses.len().saturating_sub(1) as f32
}
