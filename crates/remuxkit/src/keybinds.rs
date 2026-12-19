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

/// The press that goes to the field that searches an encoder's parameters
const SEARCH: Press = if cfg!(target_os = "macos") {
    "cmd F"
} else {
    "ctrl F"
};

/// One keycap's text: a key, or a key with the modifiers held for it
type Press = &'static str;

/// The presses that do one thing, and the words for what it is
type Binding = (&'static [Press], &'static str);

/// A heading, and the bindings of the keys that act there
type Group = (&'static str, &'static [Binding]);

/// The groups, a column at a time. A narrow pane puts the second column
/// under the first
const COLUMNS: &[&[Group]] = &[&[TABLE, CHAPTERS], &[WINDOW, RAIL_AND_QUEUE, PARAMETERS]];

const TABLE: Group = (
    "TABLE",
    &[
        (&["↑", "↓"], "move"),
        (&["home", "end"], "first, last row"),
        (&["page ↑", "page ↓"], "ten rows"),
        (&["alt ↑", "alt ↓"], "move the track"),
        (&["space"], "keep or exclude, all on a group row"),
        (&["D", "F", "S"], "default, forced, SDH"),
        (
            &["V", "C", "O", "T"],
            "visual impaired, commentary, original, text descriptions",
        ),
        (&["E"], "extract, all on a group row"),
        (&["L"], "language"),
        (&["A"], "add tracks or files"),
        (&["delete"], "remove an added track or file"),
        (&["enter"], "processing"),
        (&["I"], "details"),
        (&["F2"], "rename"),
    ],
);

const CHAPTERS: Group = (
    "CHAPTERS",
    &[
        (&["enter"], "time"),
        (&["N"], "new chapter"),
        (&["delete"], "remove, all on the group row"),
        (&["M"], "number names, on the group row"),
        (&["X"], "clear names, on the group row"),
    ],
);

const WINDOW: Group = (
    "WINDOW",
    &[
        (&["tab"], "the next control"),
        (&["shift tab"], "the control before"),
        (
            &["↑", "↓"],
            "the controls of processing, the job and the parameters",
        ),
        (&["←", "→"], "a picker's next choice"),
        (&["enter", "space"], "press, or open a picker's list"),
        (&["esc"], "back, then hide the focus"),
        (&[APPLY], "apply"),
        (&[ADD_FILES], "add files"),
        (&["ctrl tab", "ctrl page ↓"], "the next file"),
        (&["ctrl shift tab", "ctrl page ↑"], "the file before"),
    ],
);

const PARAMETERS: Group = (
    "PARAMETERS",
    &[
        (&[SEARCH], "search"),
        (&["↑", "↓"], "another group, on the list of groups"),
        (&["home", "end"], "the first, the last group"),
    ],
);

const RAIL_AND_QUEUE: Group = (
    "RAIL AND QUEUE",
    &[
        (&["↑", "↓"], "another file"),
        (&["home", "end"], "the first, the last file"),
        (&["delete"], "close the rail's file"),
        (&["alt ↑", "alt ↓"], "move the queue's file"),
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
    let close = widgets::close().on_press(close).padding([1, 3]);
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
