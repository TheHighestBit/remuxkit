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

/// A box's on/off switch: the accent while on, the border colour while off
pub fn switch(theme: &Theme, status: Status) -> Style {
    let (on, hovered) = match status {
        Status::Active { is_toggled } | Status::Disabled { is_toggled } => (is_toggled, false),
        Status::Hovered { is_toggled } => (is_toggled, true),
    };
    let track = if on { theme.accent } else { theme.border };
    let knob = if on { theme.on_accent } else { theme.text_dim };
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
