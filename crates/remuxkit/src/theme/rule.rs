use iced::widget::rule::{Catalog, FillMode, Style, StyleFn};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    /// Rules are pane dividers unless styled
    fn default<'a>() -> Self::Class<'a> {
        Box::new(divider)
    }

    fn style(&self, class: &Self::Class<'_>) -> Style {
        class(self)
    }
}

/// A full-length 1px divider between panes
pub fn divider(theme: &Theme) -> Style {
    Style {
        color: theme.border,
        radius: 0.into(),
        fill_mode: FillMode::Full,
        snap: true,
    }
}
