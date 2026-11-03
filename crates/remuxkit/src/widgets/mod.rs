mod cover;
mod inert;
mod lead;
mod press;
mod reveal;
pub mod sortable;
mod spinner;
pub mod stop;
#[cfg(test)]
mod stop_tests;

use std::time::Duration;

use iced::advanced::text::{Paragraph as _, Renderer as TextRenderer, Text};
use iced::widget::text::{LineHeight, Shaping, Wrapping};
use iced::widget::{Button, button, container, row, space, stack, text, tooltip};
use iced::{Center, Color, Fill, Font, Padding, Renderer, Shrink, Size, alignment};

pub use cover::cover;
pub use inert::inert;
pub use lead::{lead, lead_width};
pub use press::press_when;
pub use reveal::reveal;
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

/// A fact in a colour. `tip` carries the hover tooltip
pub struct Chip {
    label: String,
    color: fn(&Theme) -> Color,
    tip: Option<String>,
}

impl Chip {
    pub fn new(label: impl Into<String>, color: fn(&Theme) -> Color) -> Chip {
        Chip {
            label: label.into(),
            color,
            tip: None,
        }
    }

    pub fn tip(mut self, tip: Option<String>) -> Chip {
        self.tip = tip;
        self
    }

    /// How wide [`chip`] draws it with `padding`
    pub fn width(&self, padding: [u16; 2]) -> f32 {
        mono_width(&self.label) + 2.0 * f32::from(padding[1])
    }

    #[cfg(test)]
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
        Some(tip) => floating(body, mono(tip).wrapping(Wrapping::WordOrGlyph).into()),
        None => body,
    }
}

/// `body` with the words for what it is or does behind it on hover
pub fn hinted<'a, Message: 'a>(
    body: impl Into<Element<'a, Message>>,
    hint: impl Into<String>,
) -> Element<'a, Message> {
    let hint = text(hint.into())
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph);

    floating(body.into(), hint.into())
}

/// `tip` in its box under `body` while the pointer rests on it. The box is
/// drawn over a list open under `body`
fn floating<'a, Message: 'a>(
    body: Element<'a, Message>,
    tip: Element<'a, Message>,
) -> Element<'a, Message> {
    let tip = container(tip).padding(8).style(theme::container::tooltip);
    // a stack draws each child after its first in a layer of its own. In a
    // shared layer, the list's text is drawn over the tooltip's box. The
    // layer must clip to the stack, since the tooltip draws it in an endless
    // viewport, and a layer that large loses its text. The stack leaves room
    // for the box's shadow
    let shadow = theme::float_shadow();
    let room = shadow.blur_radius + shadow.offset.y;
    let tip = stack![container(tip).padding(room)]
        .push_under(space())
        .clip(true);

    tooltip(body, tip, tooltip::Position::Bottom)
        .gap(4.0 - room)
        .padding(0)
        .delay(Duration::from_millis(200))
        .into()
}

/// A mono value at the row size
pub fn mono<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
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

/// A pane's full-width action, what a state ends in: Remux, Cancel, Retry
pub fn action<'a, Message>(label: &'a str) -> Button<'a, Message, Theme> {
    button(text(label).width(Fill).center())
        .width(Fill)
        .padding([8, 12])
}

/// A short text button at the small controls' height: keep all, Choose…,
/// a flag pill
pub fn small_button<'a, Message>(label: impl text::IntoFragment<'a>) -> Button<'a, Message, Theme> {
    button(
        text(label)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::None)
            .height(Fill)
            .align_y(Center),
    )
    .height(theme::CONTROL_HEIGHT)
    .padding([0, 8])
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

/// A warning or error line: a 2px rule on an 8% ground, no box
pub fn strip<'a, Message: 'a>(line: String, color: fn(&Theme) -> Color) -> Element<'a, Message> {
    strip_with(
        strip_text(line).style(theme::text::color(color)).into(),
        color,
        [6, 10],
    )
}

/// A strip's line of text, before its colour
pub fn strip_text<'a>(line: String) -> text::Text<'a, Theme> {
    mono(line)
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

/// The line between rows
pub fn hairline<'a, Message: 'a>(color: fn(&Theme) -> Color) -> Element<'a, Message> {
    container(space())
        .width(Fill)
        .height(1)
        .style(theme::container::rule(color))
        .into()
}
