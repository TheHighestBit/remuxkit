mod veil;

use iced::Fill;
use iced::widget::{Button, button, text};

pub use veil::veil;

use crate::theme::Theme;

/// A pane's full-width action, what a state ends in: Remux, Cancel, Retry
pub fn action<'a, Message>(label: &'a str) -> Button<'a, Message, Theme> {
    button(text(label).width(Fill).center())
        .width(Fill)
        .padding([9, 12])
}
