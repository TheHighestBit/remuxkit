use iced::widget::container::{Catalog, Style, StyleFn, transparent};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(transparent)
    }

    fn style(&self, class: &Self::Class<'_>) -> Style {
        class(self)
    }
}

pub fn rail(theme: &Theme) -> Style {
    Style::default().background(theme.bg_rail)
}
