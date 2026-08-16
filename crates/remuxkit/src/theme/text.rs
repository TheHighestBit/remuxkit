use iced::widget::text::{Catalog, Style, StyleFn};

use super::Theme;

// The type scale
pub const TITLE: f32 = 24.0;
/// The default
pub const BODY: f32 = 15.0;
/// Metadata lines, footers
pub const SMALL: f32 = 13.0;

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

pub fn warning(theme: &Theme) -> Style {
    Style {
        color: Some(theme.warning),
    }
}

pub fn danger(theme: &Theme) -> Style {
    Style {
        color: Some(theme.danger),
    }
}
