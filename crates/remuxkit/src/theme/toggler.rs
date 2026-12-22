use iced::Color;
use iced::widget::toggler::{Catalog, Status, Style, StyleFn};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(switch)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// The switch of a parameter of an encoder's line. It is faint while the
/// line leaves the parameter out, as it then shows the default
pub fn parameter(given: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let style = switch(theme, status);
        match given {
            true => style,
            false => Style {
                background: style.background.scale_alpha(0.6),
                foreground: style.foreground.scale_alpha(0.7),
                ..style
            },
        }
    }
}

/// A transform's on/off switch. It is in the edit colour while on and in
/// the outline colour while off
pub fn switch(theme: &Theme, status: Status) -> Style {
    let (on, hovered) = match status {
        Status::Active { is_toggled } | Status::Disabled { is_toggled } => (is_toggled, false),
        Status::Hovered { is_toggled } => (is_toggled, true),
    };
    let track = if on { theme.accent_alt } else { theme.outline };
    let knob = if on { theme.text } else { theme.text_dim };
    let alpha = match status {
        Status::Disabled { .. } => 0.5,
        _ if hovered => 0.85,
        _ => 1.0,
    };

    Style {
        background: track.scale_alpha(alpha).into(),
        background_border_width: 0.0,
        background_border_color: Color::TRANSPARENT,
        foreground: knob.into(),
        foreground_border_width: 0.0,
        foreground_border_color: Color::TRANSPARENT,
        text_color: None,
        border_radius: None,
        padding_ratio: 0.1,
    }
}
