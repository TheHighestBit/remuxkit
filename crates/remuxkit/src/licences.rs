use std::borrow::Cow;
use std::sync::LazyLock;

use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use iced::widget::scrollable::{AbsoluteOffset, RelativeOffset};
use iced::widget::text::{LineHeight, Wrapping};
use iced::widget::{Id, button, column, container, operation, row, scrollable, space, text};
use iced::{Center, Fill, Task, padding};
use remuxkit_ffmpeg::{LICENCE_LINES, NoticePart, notice_parts, quoted_file};

use crate::focus::{Area, Focus, LICENCES_TEXT};
use crate::theme::{self, Element};
use crate::widgets::{self, mono};
use crate::workbench::{SIDE, TITLE_PADDING};

/// The stop of the view's ×
const CLOSE: Id = Id::new("licences.close");
/// The text's scrollable
const SCROLL: &str = "licences.scroll";

/// The height of every line of the text, so a line's index gives its offset
const LINE_HEIGHT: f32 = 18.0;
/// The widest line of the text. A longer line is wrapped
const TEXT_COLUMNS: usize = 80;
/// The lines drawn past each end of the view, at least. The first and last
/// drawn lines are multiples of it, so the drawn text changes only every so
/// many lines of scrolling
const DRAWN_STEP: usize = 100;
/// What an arrow key scrolls
const KEY_STEP: f32 = 3.0 * LINE_HEIGHT;
/// The view's height before iced reports it, which it does after the first
/// frame. A 4K screen's height, so the first frame draws every line in view
const UNMEASURED_HEIGHT: f32 = 2160.0;
const SIDEBAR_WIDTH: f32 = 240.0;

/// The notices, cut into the parts the sidebar lists
static PARTS: LazyLock<Vec<Part>> =
    LazyLock::new(|| notice_parts().into_iter().map(Part::new).collect());

struct Part {
    title: &'static str,
    lines: Vec<Cow<'static, str>>,
    /// The files the part quotes, each with the line of its heading
    files: Vec<(&'static str, usize)>,
}

impl Part {
    fn new(part: NoticePart) -> Part {
        let (mut lines, mut files) = (Vec::new(), Vec::new());
        for line in part.text.lines() {
            if let Some(name) = quoted_file(line) {
                files.push((name, lines.len()));
            }
            lines.extend(wrapped(line));
        }

        Part {
            title: part.title,
            lines,
            files,
        }
    }
}

/// `line` in lines of at most [`TEXT_COLUMNS`] columns. A wrapped line's
/// later lines keep its indent
fn wrapped(line: &'static str) -> Vec<Cow<'static, str>> {
    let indent = &line[..line.len() - line.trim_start().len()];
    textwrap::wrap(
        line,
        textwrap::Options::new(TEXT_COLUMNS).subsequent_indent(indent),
    )
}

/// The licences view, in the workbench's place
#[derive(Debug, Clone, Default)]
pub struct State {
    /// The index of the part shown
    part: usize,
    /// How far down the text the view's top is. iced reports it after
    /// every frame that moved it
    top: f32,
    /// The view's height, as iced last reported it
    height: Option<f32>,
}

#[derive(Debug, Clone)]
pub enum Message {
    /// Show the part at this index, from its top
    ShowPart(usize),
    /// Show the part at the first index from the line at the second, where
    /// a file's heading is
    ShowFile(usize, usize),
    Scrolled(scrollable::Viewport),
    TextKey(TextKey),
    /// The app closes the view
    Close,
}

/// A key of the text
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

impl State {
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ShowPart(part) => {
                self.part = part;
                self.top = 0.0;
                operation::snap_to(SCROLL, RelativeOffset::START)
            }
            Message::ShowFile(part, line) => {
                self.part = part;
                self.scroll_to(line as f32 * LINE_HEIGHT)
            }
            Message::Scrolled(viewport) => {
                self.top = viewport.absolute_offset().y;
                self.height = Some(viewport.bounds().height);
                Task::none()
            }
            Message::TextKey(key) => self.on_key(key),
            Message::Close => Task::none(),
        }
    }

    fn on_key(&mut self, key: TextKey) -> Task<Message> {
        let page = self.view_height() - 2.0 * LINE_HEIGHT;
        let sideways = |x| operation::scroll_by(SCROLL, AbsoluteOffset { x, y: 0.0 });
        match key {
            TextKey::Up => self.scroll_to(self.top - KEY_STEP),
            TextKey::Down => self.scroll_to(self.top + KEY_STEP),
            TextKey::PageUp => self.scroll_to(self.top - page),
            TextKey::PageDown => self.scroll_to(self.top + page),
            TextKey::Top => self.scroll_to(0.0),
            TextKey::Bottom => self.scroll_to(f32::MAX),
            TextKey::Left => sideways(-KEY_STEP),
            TextKey::Right => sideways(KEY_STEP),
        }
    }

    fn view_height(&self) -> f32 {
        self.height.unwrap_or(UNMEASURED_HEIGHT)
    }

    /// Scrolls the text so its line `top` pixels down is the view's top, or
    /// as near as the text's end lets it
    fn scroll_to(&mut self, top: f32) -> Task<Message> {
        let height = PARTS[self.part].lines.len() as f32 * LINE_HEIGHT;
        let last = (height - self.view_height()).max(0.0);
        self.top = top.clamp(0.0, last);

        operation::scroll_to(
            SCROLL,
            AbsoluteOffset {
                x: None,
                y: Some(self.top),
            },
        )
    }
}

/// The view: the licence lines, the parts, and the open part's text
pub fn view<'a>(state: &State, focus: &Focus) -> Element<'a, Message> {
    let close = widgets::close().on_press(Message::Close).padding([1, 3]);
    let title = row![
        container(widgets::pane_title("Licences".to_owned()))
            .padding(TITLE_PADDING)
            .width(Fill),
        focus.control(Area::Workbench, CLOSE, close),
    ]
    .align_y(Center);
    let lines = text(LICENCE_LINES)
        .size(theme::text::SMALL)
        .style(theme::text::soft);
    let top = column![title, container(lines).padding([0.0, TITLE_PADDING[1]])].spacing(9);

    let body = row![sidebar(state, focus), part_text(state, focus)].spacing(14);
    column![top, widgets::hairline(|t| t.border_subtle), body]
        .spacing(14)
        .padding(padding::bottom(14).left(SIDE).right(SIDE))
        .into()
}

/// The parts, and the files of the open one
fn sidebar<'a>(state: &State, focus: &Focus) -> Element<'a, Message> {
    let mut entries = column![].spacing(2);
    for (i, part) in PARTS.iter().enumerate() {
        let open = i == state.part;
        let title = text(part.title)
            .font(theme::font::row_title(open))
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::name(open));
        let entry = button(title)
            .on_press(Message::ShowPart(i))
            .width(Fill)
            .padding([6, 10])
            .style(theme::button::rail_row(open, false));
        let id = Id::from(format!("licences.part.{i}"));
        entries = entries.push(focus.control(Area::Workbench, id, entry));

        if !open {
            continue;
        }

        for (j, &(name, line)) in part.files.iter().enumerate() {
            let file = button(
                mono(name.to_owned())
                    .size(theme::text::SMALL)
                    .wrapping(Wrapping::WordOrGlyph),
            )
            .on_press(Message::ShowFile(i, line))
            .width(Fill)
            .padding(padding::top(3).bottom(3).left(22).right(10))
            .style(theme::button::ghost);
            let id = Id::from(format!("licences.file.{i}.{j}"));
            entries = entries.push(focus.control(Area::Workbench, id, file));
        }
    }

    scrollable(entries)
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .width(SIDEBAR_WIDTH)
        .height(Fill)
        .into()
}

/// The open part's text. Only the lines around the view are drawn: laying
/// out the largest part, the bundle's 315 KB, takes 84 ms, again on every
/// resize
fn part_text<'a>(state: &State, focus: &Focus) -> Element<'a, Message> {
    let lines = &PARTS[state.part].lines;
    let (first, last) = drawn_lines(state.top, state.view_height(), lines.len());
    let drawn = mono(lines[first..last].join("\n"))
        .line_height(LineHeight::Absolute(LINE_HEIGHT.into()))
        .style(theme::text::soft);
    let width = TEXT_COLUMNS as f32 * theme::font::MONO_ADVANCE * theme::text::MONO;
    let content = column![
        space().height(first as f32 * LINE_HEIGHT),
        drawn,
        space().height((lines.len() - last) as f32 * LINE_HEIGHT),
    ]
    .width(width);

    let scrolled = scrollable(content)
        .id(SCROLL)
        .direction(scrollable::Direction::Both {
            vertical: theme::scrollable::thin_scrollbar(),
            horizontal: theme::scrollable::thin_scrollbar(),
        })
        .on_scroll(Message::Scrolled)
        .width(Fill)
        .height(Fill);

    focus.region(Area::Workbench, LICENCES_TEXT, true, scrolled)
}

/// The range of lines drawn for a view `height` pixels tall, whose top is
/// `top` pixels down a text of `count` lines
fn drawn_lines(top: f32, height: f32, count: usize) -> (usize, usize) {
    let top_line = (top / LINE_HEIGHT).max(0.0) as usize;
    let bottom_line = ((top + height) / LINE_HEIGHT).max(0.0).ceil() as usize;
    let first = top_line.saturating_sub(DRAWN_STEP) / DRAWN_STEP * DRAWN_STEP;
    let last = (bottom_line + DRAWN_STEP).div_ceil(DRAWN_STEP) * DRAWN_STEP;

    (first.min(count), last.min(count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_drawn_lines_cover_the_view_and_change_in_steps() {
        let count = 30_000;
        for view in [10, 60, 300] {
            let height = view as f32 * LINE_HEIGHT;
            for top_line in [0, 1, 99, 100, 101, 12_345, 29_990] {
                let top = top_line as f32 * LINE_HEIGHT;
                let (first, last) = drawn_lines(top, height, count);
                let shown = format!("{first}..{last} from {top_line} in {view}");
                assert!(first <= top_line, "{shown}");
                assert!(last >= (top_line + view).min(count), "{shown}");
            }
        }

        // a scroll within a step draws the same lines
        let lines =
            |top_line: usize| drawn_lines(top_line as f32 * LINE_HEIGHT, 60.0 * LINE_HEIGHT, count);
        assert_eq!(lines(1_210), lines(1_235));
        assert_eq!(drawn_lines(0.0, 600.0, 50), (0, 50));
    }

    #[test]
    fn every_part_fits_the_columns_and_lists_its_files() {
        for part in PARTS.iter() {
            for line in &part.lines {
                let width = textwrap::core::display_width(line);
                assert!(
                    width <= TEXT_COLUMNS,
                    "{} has a line of {width}",
                    part.title
                );
            }
        }

        let bundle = (PARTS.iter())
            .find(|part| part.title == "ffmpeg and the libraries it links")
            .expect("the notices have the bundle's part");
        let names: Vec<&str> = bundle.files.iter().map(|&(name, _)| name).collect();
        assert!(names.contains(&"x265/COPYING"), "{names:?}");
        for &(name, line) in &bundle.files {
            assert_eq!(bundle.lines[line], format!("--- {name} ---"));
        }
    }

    #[test]
    fn the_keys_scroll_within_the_text() {
        let mut state = State {
            height: Some(10.0 * LINE_HEIGHT),
            ..State::default()
        };
        let last = (PARTS[0].lines.len() - 10) as f32 * LINE_HEIGHT;

        let _ = state.update(Message::TextKey(TextKey::Up));
        assert_eq!(state.top, 0.0);
        let _ = state.update(Message::TextKey(TextKey::PageDown));
        assert_eq!(state.top, 8.0 * LINE_HEIGHT);
        let _ = state.update(Message::TextKey(TextKey::Bottom));
        assert_eq!(state.top, last);
        let _ = state.update(Message::TextKey(TextKey::Down));
        assert_eq!(state.top, last);
        let _ = state.update(Message::ShowPart(1));
        assert_eq!((state.part, state.top), (1, 0.0));
    }
}
