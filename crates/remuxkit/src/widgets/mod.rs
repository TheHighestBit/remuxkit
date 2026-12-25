mod cover;
mod cut;
mod inert;
mod lead;
mod picker;
mod press;
mod reveal;
mod selectable;
pub mod sortable;
mod spinner;
pub mod stop;
#[cfg(test)]
mod stop_tests;
mod tip;

use iced::advanced::text::{Paragraph as _, Renderer as TextRenderer, Text};
use iced::advanced::{Renderer as _, renderer};
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::widget::{Button, button, column, container, row, space, text};
use iced::{
    Center, Color, Fill, Font, Padding, Rectangle, Renderer, Shrink, Size, Vector, alignment,
};

pub use cover::cover;
pub use cut::cut_text;
pub use inert::inert;
pub use lead::{lead, lead_width};
pub use picker::{Picker, picker};
pub use press::press_when;
pub use reveal::reveal;
pub use selectable::{Selectable, selectable};
pub use spinner::{Clock, spinner};

use crate::theme::{self, Element, Theme};

/// A pane's title: the open file's name, or `Licences`
pub fn pane_title<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::TITLE)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::WordOrGlyph)
        .style(theme::text::soft)
}

/// `words` with a capital for their first letter
pub fn capitalised(words: &str) -> String {
    let mut letters = words.chars();
    let first = letters.next().map(char::to_uppercase);

    first.into_iter().flatten().chain(letters).collect()
}

/// A fact in a colour. `tip` carries the hover tooltip
#[derive(Clone)]
pub struct Chip {
    label: String,
    color: fn(&Theme) -> Color,
    tip: Option<String>,
    stays: bool,
}

impl Chip {
    pub fn new(label: impl Into<String>, color: fn(&Theme) -> Color) -> Chip {
        Chip {
            label: label.into(),
            color,
            tip: None,
            stays: false,
        }
    }

    /// Has it stay where the others have no room, ahead of them. It tells
    /// its row from the others
    pub fn stay(self) -> Chip {
        Chip {
            stays: true,
            ..self
        }
    }

    pub fn stays(&self) -> bool {
        self.stays
    }

    pub fn tip(mut self, tip: Option<String>) -> Chip {
        self.tip = tip;
        self
    }

    /// The same fact in other words
    pub fn said(self, label: String) -> Chip {
        Chip { label, ..self }
    }

    /// How wide [`chip`] draws it with `padding`
    pub fn width(&self, padding: [u16; 2]) -> f32 {
        mono_width(&self.label) + 2.0 * f32::from(padding[1])
    }

    pub fn label(&self) -> &str {
        &self.label
    }
}

/// The fact on its tinted ground
pub fn chip<'a, Message: 'a>(chip: Chip, padding: [u16; 2]) -> Element<'a, Message> {
    let body = container(mono(chip.label))
        .padding(padding)
        .style(theme::container::chip(chip.color));

    tipped(body.into(), chip.tip)
}

/// The fact as bare coloured text, for the header's line of them
pub fn fact<'a, Message: 'a>(chip: Chip) -> Element<'a, Message> {
    let body = mono(chip.label)
        .size(theme::text::SMALL)
        .style(theme::text::color(chip.color));

    tipped(body.into(), chip.tip)
}

/// `body` with the full text behind it on hover, for a cell that clips.
/// The text is mono, as values are
pub fn tipped<'a, Message: 'a>(
    body: Element<'a, Message>,
    tip: Option<String>,
) -> Element<'a, Message> {
    match tip {
        Some(tip) => floating(body, tip_box(mono(tip).wrapping(Wrapping::WordOrGlyph))),
        None => body,
    }
}

/// `body` with the words for what it is or does behind it on hover
pub fn hinted<'a, Message: 'a>(
    body: impl Into<Element<'a, Message>>,
    hint: impl Into<String>,
) -> Element<'a, Message> {
    floating(body.into(), hint_box(hint))
}

/// `body` with `problems` in a tooltip's box under it, one to a line. The
/// box shows while the pointer rests on `body`, and for as long as `pinned`
/// holds. Nothing shows without a problem
pub fn problems_under<'a, Message: 'a>(
    body: impl Into<Element<'a, Message>>,
    problems: &[String],
    pinned: bool,
) -> Element<'a, Message> {
    let tip = (!problems.is_empty()).then(|| {
        let lines = problems.iter().map(|problem| {
            let line = text(problem.clone())
                .size(theme::text::SMALL)
                .wrapping(Wrapping::WordOrGlyph)
                .style(theme::text::color(|t| t.danger_text));

            line.into()
        });

        tip_box(container(column(lines).spacing(4)).max_width(HINT_WIDTH))
    });

    tip::tip_under(body.into(), tip, pinned, TIP_GAP, shadow_room())
}

/// A hint's words in a tooltip's box. The words wrap at [`HINT_WIDTH`]
fn hint_box<'a, Message: 'a>(hint: impl Into<String>) -> Element<'a, Message> {
    let words = text(hint.into())
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph);

    tip_box(container(words).max_width(HINT_WIDTH))
}

/// The widest a hint's words run before they wrap
const HINT_WIDTH: f32 = 320.0;

/// Between a tooltip's box and what it holds
const TIP_PADDING: f32 = 8.0;

/// `content` in a tooltip's box
fn tip_box<'a, Message: 'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content)
        .padding(TIP_PADDING)
        .style(theme::container::tooltip)
        .into()
}

/// `content`, a hint's words, set as [`hint_box`] sets them in `font`
fn hint_words<T>(content: T, font: Font) -> Text<T> {
    Text {
        content,
        bounds: Size::new(HINT_WIDTH, f32::INFINITY),
        size: theme::text::SMALL.into(),
        line_height: LineHeight::default(),
        font,
        align_x: text::Alignment::Default,
        align_y: alignment::Vertical::Top,
        shaping: Shaping::default(),
        wrapping: Wrapping::WordOrGlyph,
    }
}

/// The size of the box [`draw_hint_box`] draws `hint` in
fn hint_box_size(renderer: &Renderer, hint: &str) -> Size {
    let words = hint_words(hint, renderer.default_font());
    let words = <Renderer as TextRenderer>::Paragraph::with_text(words).min_bounds();

    words.expand(Size::new(2.0 * TIP_PADDING, 2.0 * TIP_PADDING))
}

/// Draws `hint` in a box at `bounds`, as [`hint_box`] shows it. An overlay
/// draws its hints this way. The renderer keeps only a weak hold on a
/// laid-out paragraph. A paragraph that an overlay lays out is dropped
/// with the overlay, before the frame is rendered, so its words never
/// show. The renderer keeps its own copy of words given to `fill_text`
fn draw_hint_box(
    renderer: &mut Renderer,
    theme: &Theme,
    style: &renderer::Style,
    hint: &str,
    bounds: Rectangle,
) {
    let look = theme::container::tooltip(theme);
    let quad = renderer::Quad {
        bounds,
        border: look.border,
        shadow: look.shadow,
        ..renderer::Quad::default()
    };
    let background = look.background.unwrap_or(Color::TRANSPARENT.into());
    renderer.fill_quad(quad, background);

    // the renderer multiplies the words' bounds by a matrix. An endless
    // height makes the width NaN, and every glyph then wraps
    let words = Text {
        bounds: Size::new(HINT_WIDTH, bounds.height),
        ..hint_words(hint.to_owned(), renderer.default_font())
    };
    let at = bounds.position() + Vector::new(TIP_PADDING, TIP_PADDING);
    let color = look.text_color.unwrap_or(style.text_color);
    renderer.fill_text(words, at, color, bounds);
}

/// How far a tooltip's shadow reaches past its box
fn shadow_room() -> f32 {
    let shadow = theme::float_shadow();

    shadow.blur_radius + shadow.offset.y
}

/// `tip`, already in a tooltip's box, under `body` while the pointer rests
/// on it. The box is drawn over a list open under `body`
fn floating<'a, Message: 'a>(
    body: Element<'a, Message>,
    tip: Element<'a, Message>,
) -> Element<'a, Message> {
    tip::tip_under(body, Some(tip), false, TIP_GAP, shadow_room())
}

/// Between a body and the tooltip's box under it
const TIP_GAP: f32 = 4.0;

/// A mono value at the row size
pub fn mono<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::MONO)
        .font(theme::font::MONO)
        .wrapping(Wrapping::None)
}

/// A mono value at the row size that the pointer selects
pub fn selectable_mono<'a>(s: impl text::IntoFragment<'a>) -> Selectable<'a> {
    selectable(s)
        .size(theme::text::MONO)
        .font(theme::font::MONO)
        .wrapping(Wrapping::None)
}

/// How wide [`mono`] draws `s`. Every mono glyph is as wide as the next
pub fn mono_width(s: &str) -> f32 {
    s.chars().count() as f32 * theme::font::MONO_ADVANCE * theme::text::MONO
}

/// `s` cut with an ellipsis to fit `width` in mono at `size`. `None` when
/// it fits whole
pub fn cut_mono(s: &str, width: f32, size: f32) -> Option<String> {
    let fits = (width / (theme::font::MONO_ADVANCE * size)).max(0.0) as usize;
    if s.chars().count() <= fits {
        return None;
    }

    let mut cut: String = s.chars().take(fits.saturating_sub(1)).collect();
    cut.push('…');

    Some(cut)
}

/// How wide `content` draws in `font` at `size`, on one line. It shapes
/// the text as the text widget does
pub fn text_width(content: &str, font: Font, size: f32) -> f32 {
    let paragraph = <Renderer as TextRenderer>::Paragraph::with_text(Text {
        content,
        bounds: Size::INFINITE,
        size: size.into(),
        line_height: LineHeight::default(),
        font,
        align_x: text::Alignment::Default,
        align_y: alignment::Vertical::Top,
        shaping: Shaping::default(),
        wrapping: Wrapping::None,
    });

    paragraph.min_width()
}

/// A pane's full-width action, what a state ends in: Apply, Cancel, Retry
pub fn action<'a, Message>(label: impl text::IntoFragment<'a>) -> Button<'a, Message, Theme> {
    let label = text(label).font(theme::font::UI_MEDIUM);

    button(label.width(Fill).center())
        .width(Fill)
        .padding([8, 12])
}

/// A short text button in the table of the tracks, at the small controls'
/// height: Keep all, a flag pill
pub fn small_button<'a, Message>(label: impl text::IntoFragment<'a>) -> Button<'a, Message, Theme> {
    button(
        text(label)
            .size(theme::text::SMALL)
            .font(theme::font::UI_MEDIUM)
            .wrapping(Wrapping::None)
            .height(Fill)
            .align_y(Center),
    )
    .height(theme::CONTROL_HEIGHT)
    .padding([0, 8])
}

/// Around the text of the add-files card, which is then as high as the
/// title's box
pub const CARD_PADDING: [f32; 2] = [9.0, 10.0];

/// The height of a button with one line of text in that padding
pub const CARD_HEIGHT: f32 = theme::text::SMALL * 1.3 + 2.0 * CARD_PADDING[0];

/// A text button outside the table of the tracks: Bulk edit, Choose…. It
/// looks as the add-files card does, and is as high as one line of it
pub fn card_button<'a, Message: 'a>(
    label: impl text::IntoFragment<'a>,
) -> Button<'a, Message, Theme> {
    button(
        text(label)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::None),
    )
    .padding([CARD_PADDING[0], 8.0])
    .style(theme::button::card)
}

/// A [`card_button`] in a line of small fields, as high as they are
pub fn field_button<'a, Message: 'a>(
    label: impl text::IntoFragment<'a>,
) -> Button<'a, Message, Theme> {
    card_button(label).padding(theme::PICKER_PADDING)
}

/// A square button at the small controls' height with `glyph` in its
/// middle: a section's `+`, a gear
pub fn glyph_square<'a, Message>(glyph: char) -> Button<'a, Message, Theme> {
    button(
        theme::icon::glyph(glyph)
            .size(theme::text::SMALL)
            .width(Fill)
            .height(Fill)
            .center(),
    )
    .width(theme::CONTROL_HEIGHT)
    .height(theme::CONTROL_HEIGHT)
    .padding(0)
}

/// A small button that shows `glyph` alone, without a frame
pub fn glyph_button<'a, Message>(glyph: char) -> Button<'a, Message, Theme> {
    button(theme::icon::glyph(glyph).size(theme::text::SMALL))
        .padding([2, 4])
        .style(theme::button::ghost)
}

/// The small `×` that takes a row or strip away
pub fn close<'a, Message>() -> Button<'a, Message, Theme> {
    glyph_button(theme::icon::CLOSE)
}

/// What a [`strip`] tells
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Warning,
    Danger,
}

/// A warning or error line: a 2px rule on an 8% ground, no box
pub fn strip<'a, Message: 'a>(line: String, tone: Tone) -> Element<'a, Message> {
    type Ink = fn(&Theme) -> text::Style;
    let (rule, ink): (fn(&Theme) -> Color, Ink) = match tone {
        Tone::Warning => (|t| t.warning, theme::text::warning),
        Tone::Danger => (|t| t.danger, theme::text::danger),
    };

    strip_with(strip_text(line).style(ink).into(), rule, [6, 10])
}

/// A strip's line of text, before its colour. The pointer selects it
pub fn strip_text<'a>(line: String) -> Selectable<'a> {
    selectable_mono(line)
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph)
}

/// The width of a strip's rule
pub const STRIP_RULE: f32 = 2.0;

pub fn strip_with<'a, Message: 'a>(
    content: Element<'a, Message>,
    color: fn(&Theme) -> Color,
    padding: impl Into<Padding>,
) -> Element<'a, Message> {
    let strip = row![
        container(space())
            .width(STRIP_RULE)
            .height(Fill)
            .style(theme::container::rule(color)),
        container(content).width(Fill).padding(padding),
    ]
    .height(Shrink);

    container(strip)
        .width(Fill)
        .style(theme::container::tint(color))
        .into()
}

/// The glyph over the words of [`nothing_here`]
const NOTHING_GLYPH: f32 = 28.0;

/// What a pane or a list shows while it has nothing of its own to show:
/// `glyph` over `title`, in the middle of the room. `hint` is a small line
/// under the title that says what to do
pub fn nothing_here<'a, Message: 'a>(
    glyph: char,
    title: impl text::IntoFragment<'a>,
    hint: Option<&'a str>,
) -> Element<'a, Message> {
    let title = text(title)
        .font(theme::font::UI_MEDIUM)
        .wrapping(Wrapping::WordOrGlyph)
        .style(theme::text::soft)
        .align_x(Center);
    let mut words = column![title].spacing(6).align_x(Center);
    if let Some(hint) = hint {
        let hint = text(hint)
            .size(theme::text::SMALL)
            .style(theme::text::dim)
            .wrapping(Wrapping::WordOrGlyph)
            .align_x(Center);
        words = words.push(hint);
    }

    let glyph = theme::icon::glyph(glyph)
        .size(NOTHING_GLYPH)
        .style(theme::text::dim);

    container(column![glyph, words].spacing(12).align_x(Center))
        .center(Fill)
        .into()
}

/// The line between rows
pub fn hairline<'a, Message: 'a>(color: fn(&Theme) -> Color) -> Element<'a, Message> {
    container(space())
        .width(Fill)
        .height(1)
        .style(theme::container::rule(color))
        .into()
}
