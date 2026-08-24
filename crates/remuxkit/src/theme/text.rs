use iced::Color;
use iced::widget::text::{Catalog, Style, StyleFn};
use remuxkit_core::remux::TrackKind;

use super::Theme;

// The type scale
pub const TITLE: f32 = 24.0;
/// A pane's headline, like the job result
pub const HEADING: f32 = 19.0;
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

/// Text in one of the theme's colours, e.g. `color(|t| t.video)`
pub fn color(pick: fn(&Theme) -> Color) -> impl Fn(&Theme) -> Style {
    move |theme| Style {
        color: Some(pick(theme)),
    }
}

/// Text in a track class's colour; `text_dim` for the class-less
pub fn class(kind: Option<TrackKind>) -> impl Fn(&Theme) -> Style {
    move |theme| Style {
        color: Some(match kind {
            Some(kind) => theme.class_color(kind),
            None => theme.text_dim,
        }),
    }
}
