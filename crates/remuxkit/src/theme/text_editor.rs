use iced::border;
use iced::widget::text_editor::{Catalog, Status, Style, StyleFn};

use super::{CONTROL_RADIUS, Theme};
use crate::files::LineStanding;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(field)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// A bordered field whose text wraps over rows: an encoder's line of
/// parameters
pub fn field(theme: &Theme, status: Status) -> Style {
    let border_color = match status {
        Status::Active => theme.outline,
        Status::Hovered => theme.text_dim,
        Status::Focused { .. } => theme.accent,
        Status::Disabled => theme.border_subtle,
    };

    Style {
        background: theme.bg.into(),
        border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
        placeholder: theme.text_dim,
        value: theme.text,
        selection: theme.selection(),
    }
}

/// The field of a line of parameters that stands as `standing`
pub fn line(standing: &LineStanding) -> fn(&Theme, Status) -> Style {
    match standing {
        LineStanding::Quiet | LineStanding::Trying => field,
        LineStanding::Noted(_) => noted_field,
        LineStanding::Refused(_) | LineStanding::RefusedByEncoder(_) => refused_field,
    }
}

/// `field` while its text is refused. Its border is in the danger colour,
/// with the focus too
fn refused_field(theme: &Theme, status: Status) -> Style {
    let border_color = match status {
        Status::Disabled => theme.border_subtle,
        _ => theme.danger,
    };

    Style {
        border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
        ..field(theme, status)
    }
}

/// `field` while its text is taken with something said of it. Its border
/// is in the warning colour, with the focus too
fn noted_field(theme: &Theme, status: Status) -> Style {
    let border_color = match status {
        Status::Disabled => theme.border_subtle,
        _ => theme.warning,
    };

    Style {
        border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
        ..field(theme, status)
    }
}
