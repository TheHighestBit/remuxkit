use iced::widget::container;
use iced::widget::scrollable::{
    AutoScroll, Catalog, Rail, Scrollbar, Scroller, Status, Style, StyleFn,
};
use iced::{Border, Color, Shadow, border};

use super::Theme;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(default)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// Floating over the content's edge padding, so nothing shifts when it shows
pub fn thin_scrollbar() -> Scrollbar {
    Scrollbar::new().width(6).scroller_width(6)
}

/// A thin scroller on a bare rail, invisible while nothing overflows
pub fn default(theme: &Theme, status: Status) -> Style {
    let (lit, disabled) = match status {
        Status::Active {
            is_vertical_scrollbar_disabled,
            ..
        } => (false, is_vertical_scrollbar_disabled),
        Status::Hovered {
            is_vertical_scrollbar_hovered,
            is_vertical_scrollbar_disabled,
            ..
        } => (
            is_vertical_scrollbar_hovered,
            is_vertical_scrollbar_disabled,
        ),
        Status::Dragged {
            is_vertical_scrollbar_dragged,
            is_vertical_scrollbar_disabled,
            ..
        } => (
            is_vertical_scrollbar_dragged,
            is_vertical_scrollbar_disabled,
        ),
    };

    let scroller = if disabled {
        Color::TRANSPARENT
    } else if lit {
        theme.text_dim
    } else {
        theme.text_faint
    };

    let rail = Rail {
        background: None,
        border: Border::default(),
        scroller: Scroller {
            background: scroller.into(),
            border: border::rounded(3),
        },
    };

    Style {
        container: container::Style::default(),
        vertical_rail: rail,
        horizontal_rail: rail,
        gap: None,
        auto_scroll: AutoScroll {
            background: theme.surface.into(),
            border: border::rounded(u32::MAX).width(1).color(theme.border),
            shadow: Shadow::default(),
            icon: theme.text_dim,
        },
    }
}
