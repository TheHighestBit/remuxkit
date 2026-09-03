use iced::{Shadow, Vector, border};

use super::Theme;
use crate::widgets::sortable::{Status, Style};

pub fn style(theme: &Theme, status: Status) -> Style {
    Style {
        handle: match status {
            Status::Idle => theme.text_dim,
            Status::Hovered | Status::Dragging => theme.text,
        },
        shadow: Shadow {
            color: theme.accent.scale_alpha(0.22),
            offset: Vector::ZERO,
            blur_radius: 14.0,
        },
        border: border::rounded(5)
            .width(1)
            .color(theme.accent.scale_alpha(0.7)),
    }
}
