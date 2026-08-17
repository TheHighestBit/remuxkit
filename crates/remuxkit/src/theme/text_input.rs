use iced::widget::text_input::{Catalog, Status, Style, StyleFn};
use iced::{Color, border};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(inline)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// A value edited where it is shown: plain text until hovered, an outline
/// on hover, the accent while focused. The placeholder is the stand-in a
/// value would replace, so it reads as content, only dimmer
pub fn inline(theme: &Theme, status: Status) -> Style {
    let border_color = match status {
        Status::Active | Status::Disabled => Color::TRANSPARENT,
        Status::Hovered => theme.border,
        Status::Focused { .. } => theme.accent,
    };

    Style {
        background: Color::TRANSPARENT.into(),
        border: border::rounded(4).width(1).color(border_color),
        icon: theme.text_dim,
        placeholder: theme.text_dim,
        value: theme.text,
        selection: theme.accent.scale_alpha(0.3),
    }
}

/// The language picker: outlined like a dropdown at all times, since it
/// opens a list rather than taking free text. Its placeholder is the tag
/// the track has now, so it reads as the value
pub fn language(theme: &Theme, status: Status) -> Style {
    let border_color = match status {
        Status::Active | Status::Disabled => theme.border,
        Status::Hovered => theme.text_dim,
        Status::Focused { .. } => theme.accent,
    };

    Style {
        border: border::rounded(4).width(1).color(border_color),
        ..inline(theme, status)
    }
}
