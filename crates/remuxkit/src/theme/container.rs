use iced::widget::container::{Catalog, Style, StyleFn, transparent};
use iced::{Border, Color, border};
use remuxkit_core::probe::TrackKind;

use super::{
    CONTROL_RADIUS, FOCUS_RING_GAP, FOCUS_RING_WIDTH, MAP_RADIUS, SURFACE_RADIUS, Theme,
    float_shadow,
};

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(transparent)
    }

    fn style(&self, class: &Self::Class<'_>) -> Style {
        class(self)
    }
}

pub fn rail(theme: &Theme) -> Style {
    Style::default().background(theme.bg_rail)
}

/// The centre pane
pub fn workbench(theme: &Theme) -> Style {
    Style::default().background(theme.bg)
}

/// Behind the pane grid; seen only in the gaps between panes
pub fn frame(theme: &Theme) -> Style {
    Style::default().background(theme.border)
}

/// A solid fill in one of the theme's colours
pub fn rule(pick: fn(&Theme) -> Color) -> impl Fn(&Theme) -> Style {
    move |theme| Style::default().background(pick(theme))
}

/// A strip's ground, under its rule
pub fn tint(pick: fn(&Theme) -> Color) -> impl Fn(&Theme) -> Style {
    move |theme| Style::default().background(pick(theme).scale_alpha(0.08))
}

/// A tinted chip stating a fact, in a class colour: `chip(|t| t.audio)`
pub fn chip(pick: fn(&Theme) -> Color) -> impl Fn(&Theme) -> Style {
    move |theme| {
        let color = pick(theme);
        Style::default()
            .color(color)
            .background(color.scale_alpha(0.14))
            .border(border::rounded(CONTROL_RADIUS))
    }
}

/// The box a chip floats on hover
pub fn tooltip(theme: &Theme) -> Style {
    Style::default()
        .color(theme.text)
        .background(theme.surface_raised)
        .border(
            border::rounded(SURFACE_RADIUS)
                .width(1)
                .color(theme.outline),
        )
        .shadow(float_shadow())
}

/// A key on the keybinds page
pub fn keycap(theme: &Theme) -> Style {
    Style::default()
        .color(theme.text)
        .background(theme.surface_raised)
        .border(
            border::rounded(CONTROL_RADIUS)
                .width(1)
                .color(theme.outline),
        )
}

/// The frame around a track's transforms on the right pane
pub fn panel(theme: &Theme) -> Style {
    Style::default().border(border::rounded(SURFACE_RADIUS).width(1).color(theme.border))
}

/// One transform in the frame. It is tinted in the edit colour while on
pub fn transform(on: bool) -> impl Fn(&Theme) -> Style {
    move |theme| {
        if on {
            Style::default().background(theme.accent_alt.scale_alpha(0.07))
        } else {
            Style::default()
        }
    }
}

/// The 2px edge of an output map block in its class colour. It tops a
/// written block, and underlines a block whose track is also extracted
pub fn map_edge(kind: Option<TrackKind>) -> impl Fn(&Theme) -> Style {
    move |theme| {
        let class = match kind {
            Some(kind) => theme.class_color(kind),
            None => theme.neutral,
        };

        Style::default().background(class)
    }
}

/// Where the output map will be, while the probe is out
pub fn map_placeholder(theme: &Theme) -> Style {
    Style::default()
        .background(theme.surface)
        .border(border::rounded(MAP_RADIUS))
}

/// A row that is not a button. It is raised while its block on the
/// output map is hovered. It is ringed while the table's cursor is on it
pub fn table_row(lit: bool, cursor: bool) -> impl Fn(&Theme) -> Style {
    move |theme| Style {
        background: lit.then(|| theme.surface_raised.into()),
        border: cursor_ring(theme, cursor),
        ..Style::default()
    }
}

/// A row of the output that is not a button, on the ground of a kept
/// track's row. It is ringed while the table's cursor is on it
pub fn kept_row(cursor: bool) -> impl Fn(&Theme) -> Style {
    move |theme| {
        Style::default()
            .background(theme.surface)
            .border(cursor_ring(theme, cursor))
    }
}

/// A group row of the track table, ringed while the table's cursor is on
/// it
pub fn group_row(cursor: bool) -> impl Fn(&Theme) -> Style {
    move |theme| rail(theme).border(cursor_ring(theme, cursor))
}

/// The ring of the row under the table's cursor, and no border elsewhere
pub fn cursor_ring(theme: &Theme, cursor: bool) -> Border {
    if cursor {
        border::width(FOCUS_RING_WIDTH).color(theme.accent)
    } else {
        Border::default()
    }
}

/// The ring around the control that holds the focus. It stands
/// `FOCUS_RING_GAP` outside the control
pub fn focus_ring(theme: &Theme) -> Border {
    border::rounded(CONTROL_RADIUS + FOCUS_RING_GAP)
        .width(FOCUS_RING_WIDTH)
        .color(theme.accent)
}

/// The well that holds the ways a section works side by side, each a
/// `button::segment`
pub fn segments(theme: &Theme) -> Style {
    Style::default().background(theme.bg).border(
        border::rounded(SURFACE_RADIUS)
            .width(1)
            .color(theme.outline),
    )
}

/// An attachment's cover slot while no cover has loaded
pub fn slot(theme: &Theme) -> Style {
    Style::default().border(
        border::rounded(CONTROL_RADIUS)
            .width(1)
            .color(theme.outline),
    )
}

/// Dims the workbench while a job is running
pub fn dim(theme: &Theme) -> Style {
    Style::default().background(Color { a: 0.6, ..theme.bg })
}

/// The one text line on a covered pane. It floats like a tooltip
pub fn cover_panel_text(theme: &Theme) -> Style {
    Style::default()
        .background(theme.bg_rail)
        .border(
            border::rounded(SURFACE_RADIUS)
                .width(1)
                .color(theme.outline),
        )
        .shadow(float_shadow())
}

/// A solid fill in a colour known only at view time, like a job's
pub fn paint(color: Color) -> impl Fn(&Theme) -> Style {
    move |_theme| Style::default().background(color)
}

/// A job status dot, in [`Theme::job_color`]
pub fn dot(color: Color) -> impl Fn(&Theme) -> Style {
    move |_theme| {
        Style::default()
            .background(color)
            .border(border::rounded(f32::MAX))
    }
}
