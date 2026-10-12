use iced::border;
use iced::widget::combo_box;
use iced::widget::overlay::menu::{Catalog, Style, StyleFn};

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
        border: border::rounded(SURFACE_RADIUS).width(1).color(theme.border),
        text_color: theme.text,
        selected_text_color: theme.text,
        selected_background: theme.accent.scale_alpha(0.15).into(),
        shadow: float_shadow(),
    }
}
