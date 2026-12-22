use iced::widget::combo_box;
use iced::widget::overlay::menu::{Catalog, Style, StyleFn};
use iced::{Border, Color, border};

use super::{SURFACE_RADIUS, Theme, float_shadow};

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
        border: border::rounded(SURFACE_RADIUS)
            .width(1)
            .color(theme.outline),
        text_color: theme.text,
        selected_text_color: theme.text,
        selected_background: theme.accent.scale_alpha(0.15).into(),
        shadow: float_shadow(),
    }
}

/// The ink of a choice that cannot be picked, in a picker's open list
pub fn refused_choice(theme: &Theme) -> Color {
    theme.text_faint
}

/// The mark on a choice that cannot be picked, where the pointer or the
/// keys rest on it: an outline, without the tint of a choice that can
pub fn refused_mark(theme: &Theme) -> Border {
    border::rounded(SURFACE_RADIUS)
        .width(1)
        .color(theme.outline)
}
