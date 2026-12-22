use iced::border;
use iced::widget::progress_bar::{Catalog, Style, StyleFn};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(job)
    }

    fn style(&self, class: &Self::Class<'_>) -> Style {
        class(self)
    }
}

/// A running job's bar, with round ends: 3 high in the file rail, 6 in the
/// job pane
pub fn job(theme: &Theme) -> Style {
    Style {
        background: theme.outline.into(),
        bar: theme.running.into(),
        border: border::rounded(f32::MAX),
    }
}
