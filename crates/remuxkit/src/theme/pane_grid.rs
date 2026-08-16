use iced::widget::pane_grid::{Catalog, Highlight, Line, Style, StyleFn};
use iced::{Border, Color};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> StyleFn<'a, Theme> {
        Box::new(default)
    }

    fn style(&self, class: &StyleFn<'_, Theme>) -> Style {
        class(self)
    }
}

/// A split lights up in accent while hovered or dragged
pub fn default(theme: &Theme) -> Style {
    Style {
        hovered_region: Highlight {
            background: Color::TRANSPARENT.into(),
            border: Border::default(),
        },
        hovered_split: Line {
            color: theme.accent,
            width: 2.0,
        },
        picked_split: Line {
            color: theme.accent,
            width: 2.0,
        },
    }
}
