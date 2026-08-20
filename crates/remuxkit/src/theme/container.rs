use iced::widget::container::{Catalog, Style, StyleFn, transparent};
use iced::{Color, Shadow, Vector, border};

use super::Theme;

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

/// A row or panel on the pane background
pub fn card(theme: &Theme) -> Style {
    Style::default()
        .background(theme.surface)
        .border(border::rounded(5).width(1).color(theme.border_subtle))
}

/// A tinted chip stating a fact, in a class colour: `chip(|t| t.audio)`
pub fn chip(pick: fn(&Theme) -> Color) -> impl Fn(&Theme) -> Style {
    move |theme| {
        let color = pick(theme);
        Style::default()
            .color(color)
            .background(color.scale_alpha(0.12))
            .border(border::rounded(3))
    }
}

/// The box a chip floats on hover
pub fn tooltip(theme: &Theme) -> Style {
    Style::default()
        .color(theme.text)
        .background(theme.surface_raised)
        .border(border::rounded(4).width(1).color(theme.border))
        .shadow(Shadow {
            color: Color::BLACK.scale_alpha(0.45),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 10.0,
        })
}

pub fn tag(theme: &Theme) -> Style {
    Style::default()
        .color(theme.text_dim)
        .border(border::rounded(3).width(1).color(theme.border))
}

/// A strip under a track for a probe warning
pub fn warning(theme: &Theme) -> Style {
    Style::default()
        .color(theme.warning)
        .background(theme.warning.scale_alpha(0.08))
        .border(
            border::rounded(5)
                .width(1)
                .color(theme.warning.scale_alpha(0.35)),
        )
}

/// A file row's job status dot, in [`Theme::job_color`]
pub fn dot(color: Color) -> impl Fn(&Theme) -> Style {
    move |_theme| {
        Style::default()
            .background(color)
            .border(border::rounded(4))
    }
}

/// Success text
pub fn success(theme: &Theme) -> Style {
    Style::default()
        .color(theme.success)
        .background(theme.success.scale_alpha(0.08))
        .border(
            border::rounded(5)
                .width(1)
                .color(theme.success.scale_alpha(0.35)),
        )
}

/// A strip for a blocker: the job cannot run while one shows
pub fn danger(theme: &Theme) -> Style {
    Style::default()
        .color(theme.danger)
        .background(theme.danger.scale_alpha(0.08))
        .border(
            border::rounded(5)
                .width(1)
                .color(theme.danger.scale_alpha(0.35)),
        )
}
