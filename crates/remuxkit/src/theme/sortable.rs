use iced::{Shadow, Vector, border};

use super::{CONTROL_RADIUS, Theme};
use crate::widgets::sortable::{Status, Style};

pub fn style(theme: &Theme, status: Status) -> Style {
    Style {
        handle: match status {
            Status::Idle => theme.grip,
            Status::Hovered | Status::Dragging => theme.text,
        },
        shadow: Shadow {
            color: theme.accent.scale_alpha(0.22),
            offset: Vector::ZERO,
            blur_radius: 14.0,
        },
        border: border::rounded(CONTROL_RADIUS)
            .width(1)
            .color(theme.accent.scale_alpha(0.7)),
    }
}
