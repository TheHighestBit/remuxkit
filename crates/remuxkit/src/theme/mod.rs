pub mod button;
pub mod container;
pub mod font;
pub mod icon;
pub mod menu;
pub mod pane_grid;
pub mod progress_bar;
pub mod scrollable;
pub mod sortable;
pub mod text;
pub mod text_input;

use iced::theme::{self, Palette};
use iced::{Color, color};
use remuxkit_core::remux::TrackKind;

use crate::files::JobState;

/// An element drawn with the app theme
pub type Element<'a, Message> = iced::Element<'a, Message, Theme>;

/// The colour tokens of the app, by role
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub name: &'static str,

    // surfaces, dark to light
    /// The window and the centre pane
    pub bg: Color,
    /// The side rails
    pub bg_rail: Color,
    /// Rows, cards, inputs
    pub surface: Color,
    /// A hovered or active surface
    pub surface_raised: Color,
    /// A borrowed track's row: `surface` tinted towards `accent_alt`
    pub surface_borrowed: Color,
    pub surface_borrowed_raised: Color,
    /// Pane dividers
    pub border: Color,
    /// Card and row borders
    pub border_subtle: Color,

    // text
    pub text: Color,
    /// Metadata, section headers
    pub text_dim: Color,
    /// Disabled and least-important text
    pub text_faint: Color,

    // signal: only where something has state
    /// Selection, the primary action, links
    pub accent: Color,
    /// Text on an `accent` fill
    pub on_accent: Color,
    /// Edits: anything that now differs from the source
    pub accent_alt: Color,
    pub running: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,

    pub video: Color,
    pub audio: Color,
    pub subtitle: Color,
    pub dolby_vision: Color,
    pub neutral: Color,
}

impl Theme {
    pub const NEON: Theme = Theme {
        name: "neon",

        bg: color!(0x0b0e14),
        bg_rail: color!(0x10141c),
        surface: color!(0x151b26),
        surface_raised: color!(0x1c2433),
        surface_borrowed: color!(0x281e30),
        surface_borrowed_raised: color!(0x2e263c),
        border: color!(0x1e2636),
        border_subtle: color!(0x232c3b),

        text: color!(0xdbe4f0),
        text_dim: color!(0x8a9ab0),
        text_faint: color!(0x56657a),

        accent: color!(0x2ee6ff),
        on_accent: color!(0x061017),
        accent_alt: color!(0xff3fa4),
        running: color!(0xf2e14a),
        success: color!(0x3ef2a1),
        warning: color!(0xffa94d),
        danger: color!(0xff4f79),

        video: color!(0x5ab0ff),
        audio: color!(0x3ef2a1),
        subtitle: color!(0xffc857),
        dolby_vision: color!(0xc084fc),
        neutral: color!(0x8a9ab0),
    };

    /// The colour a track class is drawn in wherever it appears
    pub fn class_color(&self, kind: TrackKind) -> Color {
        match kind {
            TrackKind::Video => self.video,
            TrackKind::Audio => self.audio,
            TrackKind::Subtitle => self.subtitle,
        }
    }

    /// The colour a job state is signalled in wherever it appears
    pub fn job_color(&self, job: &JobState) -> Color {
        match job {
            JobState::Queued => self.text_dim,
            JobState::Running { .. } => self.running,
            JobState::Done { .. } => self.success,
            JobState::Failed { .. } => self.danger,
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme::NEON
    }
}

impl theme::Base for Theme {
    fn default(_preference: theme::Mode) -> Self {
        Theme::NEON
    }

    fn mode(&self) -> theme::Mode {
        theme::Mode::Dark
    }

    fn base(&self) -> theme::Style {
        theme::Style {
            background_color: self.bg,
            text_color: self.text,
        }
    }

    /// Only iced's devtools read this
    fn palette(&self) -> Option<Palette> {
        Some(Palette {
            background: self.bg,
            text: self.text,
            primary: self.accent,
            success: self.success,
            warning: self.warning,
            danger: self.danger,
        })
    }

    fn name(&self) -> &str {
        self.name
    }
}
