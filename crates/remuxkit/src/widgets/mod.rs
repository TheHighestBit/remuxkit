mod bouncer;
pub mod sortable;
mod veil;

use std::time::Duration;

use iced::widget::text::Wrapping;
use iced::widget::{Button, button, container, text, tooltip};
use iced::{Color, Fill};

pub use bouncer::bouncer;
pub use veil::veil;

use crate::theme::{self, Element, Theme};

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
}

pub fn chip<'a, Message: 'a>(chip: Chip, padding: [u16; 2]) -> Element<'a, Message> {
    let body = container(mono(chip.label))
        .padding(padding)
        .style(theme::container::chip(chip.color));
    match chip.tip {
        Some(tip) => tooltip(body, mono(tip), tooltip::Position::Bottom)
            .gap(4)
            .padding(8)
            .delay(Duration::from_millis(200))
            .style(theme::container::tooltip)
            .into(),
        None => body.into(),
    }
}

/// Small monospace text
pub fn mono<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::SMALL)
        .font(theme::font::MONO)
        .wrapping(Wrapping::WordOrGlyph)
}

/// A pane's full-width action, what a state ends in: Remux, Cancel, Retry
pub fn action<'a, Message>(label: &'a str) -> Button<'a, Message, Theme> {
    button(text(label).width(Fill).center())
        .width(Fill)
        .padding([9, 12])
}

/// The small `×` that takes a row or strip away
pub fn close<'a, Message>() -> Button<'a, Message, Theme> {
    button(theme::icon::glyph(theme::icon::CLOSE).size(theme::text::SMALL))
        .padding([2, 4])
        .style(theme::button::ghost)
}
