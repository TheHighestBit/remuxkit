use iced::border;
use iced::widget::text_input::{Catalog, Status, Style, StyleFn};

use super::{CONTROL_RADIUS, Theme};

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(field)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// A bordered field on the pane: the language picker, a name being typed
pub fn field(theme: &Theme, status: Status) -> Style {
    let border_color = match status {
        Status::Active => theme.border,
        Status::Hovered => theme.text_dim,
        Status::Focused { .. } => theme.accent,
        Status::Disabled => theme.border_subtle,
    };

    Style {
        background: theme.bg.into(),
        border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
        icon: theme.text_dim,
        placeholder: theme.text_dim,
        value: theme.text,
        selection: theme.selection(),
    }
}

/// The field of a parameter of an encoder's line. Its border is in the
/// danger colour, with the focus too, while the encoder's table refuses
/// the value
pub fn parameter(refused: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let style = field(theme, status);
        match (refused, status) {
            (false, _) | (true, Status::Disabled) => style,
            (true, _) => Style {
                border: style.border.color(theme.danger),
                ..style
            },
        }
    }
}

/// A field whose text is entered once the typing ends: a chapter's time.
/// Its border is in the warning colour while the text does not read
pub fn entered(reads: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let style = field(theme, status);
        match reads {
            true => style,
            false => Style {
                border: style.border.color(theme.warning),
                ..style
            },
        }
    }
}

/// The container title: a raised box while set, a recessed one while
/// empty, so the field carries both "editable" and "nothing here"
pub fn title(empty: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let (background, border_color) = match status {
            Status::Focused { .. } => (theme.surface, theme.accent),
            Status::Disabled => (theme.bg_rail, theme.border_subtle),
            _ if empty => (theme.bg_rail, theme.border_subtle),
            _ => (theme.surface, theme.border),
        };

        Style {
            background: background.into(),
            border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
            value: if matches!(status, Status::Disabled) {
                theme.text_soft
            } else {
                theme.text
            },
            ..field(theme, status)
        }
    }
}
