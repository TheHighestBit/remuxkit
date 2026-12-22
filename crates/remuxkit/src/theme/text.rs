use iced::Color;
use iced::widget::text::{Catalog, Style, StyleFn};
use remuxkit_core::job::Verification;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::probe::details::FieldValue;

use super::{Section, Theme};

// The type scale
/// The container title, the file name in an empty pane
pub const TITLE: f32 = 20.0;
/// A pane's headline, like the job result
pub const HEADING: f32 = 16.0;
/// Track names, a pane's full-width buttons
pub const BODY: f32 = 14.0;
/// Section headings, small buttons, the changes list, captions
pub const SMALL: f32 = 12.5;
/// Column labels: uppercase, `text_dim`
pub const MICRO: f32 = 11.0;
/// Every mono value in a row
pub const MONO: f32 = 12.0;

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    /// Text inherits the surrounding colour unless styled
    fn default<'a>() -> Self::Class<'a> {
        Box::new(|_theme| Style::default())
    }

    fn style(&self, class: &Self::Class<'_>) -> Style {
        class(self)
    }
}

/// Text the pointer selects takes the looks of plain text
impl iced_selection::text::Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        <Theme as Catalog>::default()
    }

    fn style(&self, class: &Self::Class<'_>) -> iced_selection::text::Style {
        iced_selection::text::Style {
            color: class(self).color,
            selection: self.selection(),
        }
    }
}

/// Mono values in a table row
pub fn soft(theme: &Theme) -> Style {
    Style {
        color: Some(theme.text_soft),
    }
}

/// Labels, derived facts, section counts
pub fn dim(theme: &Theme) -> Style {
    Style {
        color: Some(theme.text_dim),
    }
}

/// A transform's summary. It is in the edit colour while the transform is
/// on and `text_dim` while off
pub fn lit(on: bool) -> fn(&Theme) -> Style {
    if on { edited } else { dim }
}

/// A transform's name, or a list row's title. It is `text_soft` while the
/// transform is off or the row is not open
pub fn name(on: bool) -> fn(&Theme) -> Style {
    if on { ink } else { soft }
}

fn ink(theme: &Theme) -> Style {
    Style {
        color: Some(theme.text),
    }
}

/// What the user changed, in the edit colour
pub fn edited(theme: &Theme) -> Style {
    Style {
        color: Some(theme.accent_alt),
    }
}

/// Excluded rows
pub fn faint(theme: &Theme) -> Style {
    Style {
        color: Some(theme.text_faint),
    }
}

pub fn warning(theme: &Theme) -> Style {
    Style {
        color: Some(theme.warning),
    }
}

fn success(theme: &Theme) -> Style {
    Style {
        color: Some(theme.success),
    }
}

/// The status of a job that ran to its end, in `Theme::finished_color`
pub fn finished(verification: &Verification) -> fn(&Theme) -> Style {
    match verification {
        Verification::Clean => success,
        Verification::Diverged(_) | Verification::Failed(_) => warning,
    }
}

pub fn danger(theme: &Theme) -> Style {
    Style {
        color: Some(theme.danger_text),
    }
}

/// Why a parameter cannot be set. It is in the danger colour while a line
/// `gives` the parameter all the same, and `text_dim` else
pub fn refusal(gives: bool) -> fn(&Theme) -> Style {
    if gives { danger } else { dim }
}

/// Text in one of the theme's colours, e.g. `color(|t| t.video)`
pub fn color(pick: fn(&Theme) -> Color) -> impl Fn(&Theme) -> Style {
    move |theme| Style {
        color: Some(pick(theme)),
    }
}

/// A field's name on a track's details page. A group's name heads the
/// fields under it, so it is `text_soft`
pub fn detail_name(value: &FieldValue) -> fn(&Theme) -> Style {
    match value {
        FieldValue::Group => soft,
        FieldValue::Text(_) | FieldValue::Unknown => dim,
    }
}

/// A field's value on a track's details page. An unknown value is
/// `text_dim`
pub fn detail_value(value: &FieldValue) -> fn(&Theme) -> Style {
    match value {
        FieldValue::Text(_) => soft,
        FieldValue::Unknown | FieldValue::Group => dim,
    }
}

/// A source's value in a compared row of a track's details page. A value
/// is in the warning colour while its row's sources disagree. A source
/// that gives no value is `text_dim`
pub fn compared_value(known: bool, differs: bool) -> fn(&Theme) -> Style {
    match (known, differs) {
        (false, _) => dim,
        (true, true) => warning,
        (true, false) => soft,
    }
}

/// The heading of a section of the workbench's table
pub fn section(section: Section) -> impl Fn(&Theme) -> Style {
    move |theme| Style {
        color: Some(theme.section_color(section)),
    }
}

/// Text in a track class's colour; `text_dim` for the class-less
pub fn class(kind: Option<TrackKind>) -> impl Fn(&Theme) -> Style {
    move |theme| Style {
        color: Some(match kind {
            Some(kind) => theme.class_color(kind),
            None => theme.text_dim,
        }),
    }
}
