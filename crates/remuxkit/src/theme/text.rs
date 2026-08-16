use iced::widget::text::{Catalog, Style, StyleFn};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    /// Text inherits the surrounding colour unless styled
    fn default<'a>() -> Self::Class<'a> {
        Box::new(|_theme| Style::default())
    }

    fn style(&self, class: &Self::Class<'_>) -> Style {
        class(self)
    }
}

/// Metadata and section headers
pub fn dim(theme: &Theme) -> Style {
    Style {
        color: Some(theme.text_dim),
    }
}

/// Disabled and least-important text
pub fn faint(theme: &Theme) -> Style {
    Style {
        color: Some(theme.text_faint),
    }
}
