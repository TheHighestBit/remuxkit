use iced::widget::button::{Catalog, Status, Style, StyleFn};
use iced::{Color, border};
use remuxkit_core::probe::TrackKind;

use super::{CONTROL_RADIUS, MAP_RADIUS, SURFACE_RADIUS, Section, Theme, mix};

impl Catalog for Theme {
    type Class<'a> = StyleFn<'a, Theme>;

    fn default<'a>() -> Self::Class<'a> {
        Box::new(link)
    }

    fn style(&self, class: &Self::Class<'_>, status: Status) -> Style {
        class(self, status)
    }
}

/// A glyph or a word that keeps out of the way until hovered: a row's ×,
/// ✎, ↺
pub fn ghost(theme: &Theme, status: Status) -> Style {
    Style {
        text_color: match status {
            Status::Hovered => theme.text,
            Status::Pressed => theme.text_soft,
            Status::Active => theme.text_dim,
            Status::Disabled => theme.grip,
        },
        ..Style::default()
    }
}

/// A value in a row that a press turns into its field: a chapter's time.
/// On hover a border shows where the field's will be
pub fn value(theme: &Theme, status: Status) -> Style {
    let hovered = matches!(status, Status::Hovered | Status::Pressed);
    let (ink, border_color) = match hovered {
        true => (theme.text, theme.outline),
        false => (theme.text_soft, Color::TRANSPARENT),
    };

    Style {
        text_color: ink,
        border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
        ..Style::default()
    }
}

/// An inline text action
pub fn link(theme: &Theme, status: Status) -> Style {
    Style {
        text_color: match status {
            Status::Hovered => theme.text,
            Status::Pressed => theme.text_soft,
            Status::Active => theme.accent,
            Status::Disabled => theme.text_faint,
        },
        ..Style::default()
    }
}

/// The pane's main action, eg. Remux. It lightens under the pointer and
/// darkens while pressed
pub fn primary(theme: &Theme, status: Status) -> Style {
    let background = match status {
        Status::Active => theme.accent,
        Status::Hovered => mix(theme.accent, theme.text, 0.15),
        Status::Pressed => mix(theme.accent, theme.bg, 0.15),
        // without a press it looks as every other action does
        Status::Disabled => return card(theme, status),
    };

    Style {
        background: Some(background.into()),
        text_color: theme.on_accent,
        border: border::rounded(SURFACE_RADIUS),
        ..Style::default()
    }
}

/// An action in the table of the tracks, eg. Keep all. It is raised as the
/// way in use of a `segment` is. It lightens under the pointer and sinks
/// while pressed. One that takes no press is an outline
pub fn secondary(theme: &Theme, status: Status) -> Style {
    let (background, text_color, border_color) = match status {
        Status::Active => (Some(theme.surface_raised), theme.text, theme.outline),
        Status::Hovered => {
            let lifted = mix(theme.surface_raised, theme.text, 0.08);
            (Some(lifted), theme.text, theme.text_dim)
        }
        Status::Pressed => (Some(theme.surface), theme.text, theme.text_dim),
        Status::Disabled => (None, theme.text_faint, theme.border),
    };

    Style {
        background: background.map(Into::into),
        text_color,
        border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
        ..Style::default()
    }
}

/// An action that takes something of the user's away for good:
/// the removal of a saved set, a save over one. Its word is in the danger
/// colour while it takes a press
pub fn destructive(theme: &Theme, status: Status) -> Style {
    let action = card(theme, status);
    match status {
        Status::Disabled => action,
        Status::Active => Style {
            text_color: theme.danger_text,
            ..action
        },
        Status::Hovered | Status::Pressed => Style {
            background: Some(theme.danger.scale_alpha(0.08).into()),
            text_color: theme.danger_text,
            border: action.border.color(theme.danger),
            ..action
        },
    }
}

/// One of the ways a section works, which stand side by side in a
/// `container::segments`. The way in use is raised
pub fn segment(chosen: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let (background, text_color, border_color) = match (chosen, status) {
            (true, _) => (Some(theme.surface_raised), theme.text, theme.outline),
            (false, Status::Hovered | Status::Pressed) => (None, theme.text, Color::TRANSPARENT),
            (false, _) => (None, theme.text_dim, Color::TRANSPARENT),
        };

        Style {
            background: background.map(Into::into),
            text_color,
            border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
            ..Style::default()
        }
    }
}

/// A field that opens a file dialog. Its border is the accent while
/// pressed, as a typed field's is while it has the focus
pub fn field(theme: &Theme, status: Status) -> Style {
    let border_color = match status {
        Status::Hovered => theme.text_dim,
        Status::Pressed => theme.accent,
        Status::Active | Status::Disabled => theme.outline,
    };

    Style {
        background: Some(theme.bg.into()),
        text_color: theme.text,
        border: border::rounded(CONTROL_RADIUS).width(1).color(border_color),
        ..Style::default()
    }
}

/// The add-files card; lit while files are dragged over the window
pub fn drop_zone(lit: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| match lit {
        true => card(theme, Status::Hovered),
        false => card(theme, status),
    }
}

/// Every action outside the table of the tracks but the main one, eg. Bulk
/// edit, Choose…, Cancel, and the add-files card. It is an outline, in the
/// accent under the pointer
pub fn card(theme: &Theme, status: Status) -> Style {
    let (background, text_color, border_color) = match status {
        Status::Active => (None, theme.text_dim, theme.outline),
        Status::Hovered | Status::Pressed => {
            let tint = theme.accent.scale_alpha(0.08);
            (Some(tint), theme.accent, theme.accent)
        }
        Status::Disabled => (None, theme.text_faint, theme.border),
    };

    Style {
        background: background.map(Into::into),
        text_color,
        border: border::rounded(SURFACE_RADIUS).width(1).color(border_color),
        ..Style::default()
    }
}

/// A row in the file rail, the queue, the licences' list or the editor of
/// an encoder's parameters; the active one is raised
pub fn rail_row(active: bool, ringed: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        Style {
            background: (active || hovered).then(|| theme.surface_raised.into()),
            text_color: theme.text,
            border: super::container::cursor_ring(theme, ringed),
            ..Style::default()
        }
    }
}

/// A track's row: a kept track sits on `surface`, an excluded one on the
/// pane, a borrowed one on the tint of what differs from the source.
/// `lit` raises it as a hover does. It is lit while its block on the
/// output map is hovered. The row under the table's cursor is ringed in
/// the accent
pub fn track_row(
    kept: bool,
    borrowed: bool,
    lit: bool,
    cursor: bool,
) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = lit || matches!(status, Status::Hovered | Status::Pressed);
        let background = match (kept, borrowed, hovered) {
            (true, false, false) => Some(theme.surface),
            (true, false, true) => Some(theme.surface_raised),
            (true, true, false) => Some(theme.surface_borrowed),
            (true, true, true) => Some(theme.surface_borrowed_raised),
            (false, _, false) => None,
            (false, _, true) => Some(theme.surface),
        };

        Style {
            background: background.map(Into::into),
            text_color: theme.text,
            border: super::container::cursor_ring(theme, cursor),
            ..Style::default()
        }
    }
}

/// How a block of the output map is drawn
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// In the file the job writes
    Written,
    /// Kept, but the job writes no file
    Unwritten,
    /// Left out of the output
    Shed,
}

/// A block of the output map. A written block is a tint of its class
/// colour. An unwritten one is an outline of it. A shed block is grey.
/// `lit` deepens the ground and rings the block as a hover does. It is
/// lit while the block's row is hovered. `cursor` rings the block in the
/// accent while the table's cursor is on its row
pub fn map_block(
    kind: Option<TrackKind>,
    block: Block,
    lit: bool,
    cursor: bool,
) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let lit = lit || matches!(status, Status::Hovered | Status::Pressed);
        let class = match kind {
            Some(kind) => theme.class_color(kind),
            None => theme.neutral,
        };

        let (ink, ground) = match block {
            Block::Written => (class, class.scale_alpha(if lit { 0.3 } else { 0.2 })),
            Block::Unwritten => (class, class.scale_alpha(if lit { 0.14 } else { 0.05 })),
            Block::Shed => (
                theme.text_dim,
                theme.text_dim.scale_alpha(if lit { 0.2 } else { 0.11 }),
            ),
        };

        let ring = match (cursor, lit, block) {
            (true, _, _) => theme.accent,
            (false, true, _) => ink,
            (false, false, Block::Unwritten) => class.scale_alpha(0.4),
            (false, false, Block::Written | Block::Shed) => Color::TRANSPARENT,
        };

        Style {
            background: Some(ground.into()),
            text_color: ink,
            border: border::rounded(MAP_RADIUS).width(1).color(ring),
            ..Style::default()
        }
    }
}

/// A section's `+`, in the section's colour
pub fn add(section: Section) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let color = theme.section_color(section);
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        Style {
            background: hovered.then(|| color.scale_alpha(0.15).into()),
            text_color: color,
            border: border::rounded(CONTROL_RADIUS)
                .width(1)
                .color(color.scale_alpha(if hovered { 0.8 } else { 0.5 })),
            ..Style::default()
        }
    }
}

/// The extract pill, in the section's colour like the section's `+`
pub fn extract(section: Section, set: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        let color = theme.section_color(section);

        if set {
            Style {
                background: Some(color.scale_alpha(if hovered { 0.8 } else { 1.0 }).into()),
                text_color: theme.on_accent,
                border: border::rounded(CONTROL_RADIUS),
                ..Style::default()
            }
        } else {
            Style {
                background: hovered.then(|| color.scale_alpha(0.12).into()),
                text_color: color,
                border: border::rounded(CONTROL_RADIUS)
                    .width(1)
                    .color(color.scale_alpha(if hovered { 0.8 } else { 0.5 })),
                ..Style::default()
            }
        }
    }
}

/// A flag toggle: solid accent while set, outlined while not
pub fn pill(set: bool) -> impl Fn(&Theme, Status) -> Style {
    toggle(|t| t.accent, set)
}

/// The toggle of a flag of many tracks. `None` is one that only some have
pub fn pill_of_many(set: Option<bool>) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| match set {
        Some(set) => pill(set)(theme, status),
        None => pill_of_some(theme, status),
    }
}

/// The toggle of a flag that some of the tracks of a row have
pub fn pill_of_some(theme: &Theme, status: Status) -> Style {
    let hovered = matches!(status, Status::Hovered | Status::Pressed);

    Style {
        text_color: theme.accent,
        border: border::rounded(CONTROL_RADIUS)
            .width(1)
            .color(theme.accent.scale_alpha(if hovered { 1.0 } else { 0.6 })),
        ..Style::default()
    }
}

/// A toggle that looks as `card` does while it is not set, and is solid
/// accent while it is. `None` is one that only some of many files have
pub fn card_toggle(set: Option<bool>) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let action = card(theme, status);
        match set {
            Some(false) => action,
            Some(true) => Style {
                border: border::rounded(SURFACE_RADIUS),
                ..pill(true)(theme, status)
            },
            None => Style {
                border: action.border.color(theme.accent),
                ..pill_of_some(theme, status)
            },
        }
    }
}

/// The `In place` toggle, solid accent while set
///
/// It shows only when the job can run in place. Unset, it is lit in the
/// accent, since a grey outline beside `Overwrite` is easy to miss.
pub fn in_place(set: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        if set {
            return card_toggle(Some(true))(theme, status);
        }

        let (tint, outline) = if hovered { (0.16, 1.0) } else { (0.08, 0.6) };
        let lit = card(theme, Status::Hovered);
        Style {
            background: Some(theme.accent.scale_alpha(tint).into()),
            border: lit.border.color(theme.accent.scale_alpha(outline)),
            ..lit
        }
    }
}

fn toggle(fill: fn(&Theme) -> Color, set: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        if set {
            Style {
                background: Some(
                    fill(theme)
                        .scale_alpha(if hovered { 0.8 } else { 1.0 })
                        .into(),
                ),
                text_color: theme.on_accent,
                border: border::rounded(CONTROL_RADIUS),
                ..Style::default()
            }
        } else {
            Style {
                text_color: if hovered { theme.text } else { theme.text_dim },
                border: border::rounded(CONTROL_RADIUS).width(1).color(if hovered {
                    theme.text_dim
                } else {
                    theme.outline
                }),
                ..Style::default()
            }
        }
    }
}

/// The row's transform operation gear
pub fn gear(open: bool, set: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| {
        let hovered = matches!(status, Status::Hovered | Status::Pressed);
        if open {
            Style {
                text_color: theme.accent,
                background: Some(
                    theme
                        .accent
                        .scale_alpha(if hovered { 0.22 } else { 0.14 })
                        .into(),
                ),
                border: border::rounded(CONTROL_RADIUS).width(1).color(theme.accent),
                ..Style::default()
            }
        } else {
            Style {
                text_color: if set {
                    theme.accent
                } else if hovered {
                    theme.text
                } else {
                    theme.text_dim
                },
                background: (set && hovered).then(|| theme.accent.scale_alpha(0.12).into()),
                border: border::rounded(CONTROL_RADIUS),
                ..Style::default()
            }
        }
    }
}

/// The row's `⋯`, lit while one of the options behind it is set
pub fn more(lit: bool) -> impl Fn(&Theme, Status) -> Style {
    move |theme, status| Style {
        text_color: if lit || matches!(status, Status::Hovered | Status::Pressed) {
            theme.text
        } else {
            theme.text_dim
        },
        ..Style::default()
    }
}
