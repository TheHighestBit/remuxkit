use iced::border;
use iced::widget::button::{Catalog, Status, Style, StyleFn};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(link)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// An inline text action
pub fn link(theme: &Theme, status: Status) -> Style {
    Style {
        text_color: match status {
            Status::Hovered | Status::Pressed => theme.text,
            Status::Active => theme.accent,
            Status::Disabled => theme.text_faint,
        },
        ..Style::default()
    }
}

/// The add-files card; lit while files are dragged over the window
pub fn drop_zone(lit: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let lit = lit || matches!(status, Status::Hovered | Status::Pressed);
        Style {
            background: lit.then(|| theme.accent.scale_alpha(0.08).into()),
            text_color: if lit { theme.accent } else { theme.text_dim },
            border: border::rounded(6).width(1).color(if lit {
                theme.accent
            } else {
                theme.border_subtle
            }),
            ..Style::default()
        }
    }
}

/// A row in the file rail; the active file is outlined in accent
pub fn file_row(active: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        Style {
            background: Some(if active || hovered {
                theme.surface_raised.into()
            } else {
                theme.surface.into()
            }),
            text_color: theme.text,
            border: border::rounded(5).width(1).color(if active {
                theme.accent
            } else {
                theme.border_subtle
            }),
            ..Style::default()
        }
    }
}
