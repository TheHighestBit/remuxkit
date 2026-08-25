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

/// An action that keeps out of the way until hovered, like a row's ×
pub fn ghost(theme: &Theme, status: Status) -> Style {
    Style {
        text_color: match status {
            Status::Hovered | Status::Pressed => theme.text,
            Status::Active => theme.text_faint,
            Status::Disabled => theme.text_faint.scale_alpha(0.4),
        },
        ..Style::default()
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

/// The pane's main action, eg. Remux
pub fn primary(theme: &Theme, status: Status) -> Style {
    let (background, text_color) = match status {
        Status::Active => (theme.accent, theme.on_accent),
        Status::Hovered | Status::Pressed => (theme.accent.scale_alpha(0.85), theme.on_accent),
        Status::Disabled => (theme.surface, theme.text_faint),
    };

    Style {
        background: Some(background.into()),
        text_color,
        border: border::rounded(5),
        ..Style::default()
    }
}

/// A small outlined action, eg. keep all, exclude all
pub fn secondary(theme: &Theme, status: Status) -> Style {
    let (background, text_color, border_color) = match status {
        Status::Active => (Some(theme.surface), theme.text_dim, theme.border),
        Status::Hovered | Status::Pressed => {
            (Some(theme.surface_raised), theme.text, theme.text_dim)
        }
        Status::Disabled => (None, theme.text_faint, theme.border_subtle),
    };

    Style {
        background: background.map(Into::into),
        text_color,
        border: border::rounded(4).width(1).color(border_color),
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

pub fn track_row(kept: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        let background = match (kept, hovered) {
            (true, false) => theme.surface,
            (true, true) => theme.surface_raised,
            (false, false) => theme.bg_rail,
            (false, true) => theme.surface,
        };

        Style {
            background: Some(background.into()),
            text_color: theme.text,
            border: border::rounded(5).width(1).color(if hovered {
                theme.border
            } else {
                theme.border_subtle
            }),
            ..Style::default()
        }
    }
}

/// A flag toggle: solid accent while set, outlined while not
pub fn pill(set: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        if set {
            Style {
                background: Some(
                    theme
                        .accent
                        .scale_alpha(if hovered { 0.8 } else { 1.0 })
                        .into(),
                ),
                text_color: theme.on_accent,
                border: border::rounded(3),
                ..Style::default()
            }
        } else {
            Style {
                text_color: if hovered {
                    theme.text
                } else {
                    theme.text_faint
                },
                border: border::rounded(3).width(1).color(if hovered {
                    theme.text_dim
                } else {
                    theme.border
                }),
                ..Style::default()
            }
        }
    }
}
