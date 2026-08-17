use iced::widget::combo_box;
use iced::widget::overlay::menu::{Catalog, Style, StyleFn};
use iced::{Color, Shadow, Vector, border};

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

impl combo_box::Catalog for Theme {}

/// The list a picker drops down: raised like a tooltip, the hovered entry
/// tinted in the accent
pub fn default(theme: &Theme) -> Style {
    Style {
        background: theme.surface_raised.into(),
        border: border::rounded(4).width(1).color(theme.border),
        text_color: theme.text,
        selected_text_color: theme.text,
        selected_background: theme.accent.scale_alpha(0.15).into(),
        shadow: Shadow {
            color: Color::BLACK.scale_alpha(0.45),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 10.0,
        },
    }
}
