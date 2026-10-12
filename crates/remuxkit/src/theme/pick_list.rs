use iced::border;
use iced::widget::pick_list::{Catalog, Status, Style, StyleFn};

use super::{CONTROL_RADIUS, Theme};

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> <Self as Catalog>::Class<'a> {
        Box::new(field)
    }

    fn style(&self, class: &<Self as Catalog>::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// A picker on the pane: bordered like a field, the accent while open
pub fn field(theme: &Theme, status: Status) -> Style {
    let border_color = match status {
        Status::Active => theme.border,
        Status::Hovered => theme.text_dim,
        Status::Opened { .. } => theme.accent,
    };

    Style {
        text_color: theme.text,
        placeholder_color: theme.text_dim,
        handle_color: theme.text_dim,
        background: theme.bg.into(),
        border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
    }
}
