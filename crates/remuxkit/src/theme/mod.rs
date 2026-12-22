pub mod button;
pub mod container;
pub mod font;
pub mod icon;
pub mod menu;
pub mod pane_grid;
pub mod pick_list;
pub mod progress_bar;
pub mod scrollable;
pub mod sortable;
pub mod text;
pub mod text_editor;
pub mod text_input;
pub mod toggler;

use iced::theme::{self, Palette};
use iced::{Color, Padding, Shadow, Vector, color};
use remuxkit_core::job::Verification;
use remuxkit_core::probe::TrackKind;

use crate::files::JobState;

/// An element drawn with the app theme
pub type Element<'a, Message> = iced::Element<'a, Message, Theme>;

/// The corners of every control: buttons, fields, pickers and chips
pub const CONTROL_RADIUS: f32 = 3.0;
/// The corners of what holds or floats over controls: a frame, a menu,
/// a tooltip
pub const SURFACE_RADIUS: f32 = 4.0;
/// The corners of a block of the output map. A block can be 5 px wide
pub const MAP_RADIUS: f32 = 2.0;
/// How far the focus ring stands out from its control
pub const FOCUS_RING_GAP: f32 = 2.0;
/// The width of the focus ring and of the table cursor's ring
pub const FOCUS_RING_WIDTH: f32 = 1.5;
/// Inside a picker, around its value, and around each entry of its list
pub const PICKER_PADDING: Padding = Padding {
    top: 4.0,
    right: 8.0,
    bottom: 4.0,
    left: 8.0,
};
/// The height of a small control: a text button, a flag, a glyph button,
/// a row's language box
pub const CONTROL_HEIGHT: f32 = 20.0;

/// The shadow under what floats over the panes: a tooltip, a menu, the
/// locked tracks' notice
pub fn float_shadow() -> Shadow {
    Shadow {
        color: Color::BLACK.scale_alpha(0.45),
        offset: Vector::new(0.0, 2.0),
        blur_radius: 10.0,
    }
}

/// `a` moved `t` of the way to `b`, alpha included
pub fn mix(a: Color, b: Color, t: f32) -> Color {
    Color {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

/// The colour tokens of the app, by role
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub name: &'static str,

    // surfaces, dark to light
    /// The window and the centre pane
    pub bg: Color,
    /// Both rails, group rows, fields
    pub bg_rail: Color,
    /// A kept track's row
    pub surface: Color,
    /// Hover, and the active file's row
    pub surface_raised: Color,
    /// A borrowed track's row
    pub surface_borrowed: Color,
    pub surface_borrowed_raised: Color,
    /// The outline of a control, and of what floats over the panes
    pub outline: Color,
    /// Pane dividers and frames
    pub border: Color,
    /// Row hairlines
    pub border_subtle: Color,
    /// The drag grip, a resting scroller and a glyph that takes no press;
    /// not a text colour
    pub grip: Color,

    // ink: every tone clears 4.5:1 on every surface
    pub text: Color,
    /// Mono values in a row
    pub text_soft: Color,
    /// Labels, derived facts, section counts
    pub text_dim: Color,
    /// Excluded rows, and controls that take no press
    pub text_faint: Color,

    // signal: only where something has state
    /// Selection, the primary action, set flags
    pub accent: Color,
    /// Text on an `accent` fill
    pub on_accent: Color,
    /// Edits: anything that now differs from the source
    pub accent_alt: Color,
    pub running: Color,
    pub success: Color,
    pub warning: Color,
    /// Dots, rules and bars; too dark for text
    pub danger: Color,
    pub danger_text: Color,

    // track classes: small text and 14%-alpha chips only, never a row
    pub video: Color,
    pub audio: Color,
    pub subtitle: Color,
    pub dolby_vision: Color,
    pub neutral: Color,
    /// The heading of the CHAPTERS section and its `+`
    pub chapters: Color,
}

/// A section of the workbench's table
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    /// The tracks of a class. `None` for tracks without one
    Tracks(Option<TrackKind>),
    Attachments,
    Chapters,
}

impl Theme {
    pub const INSTRUMENT: Theme = Theme {
        name: "instrument",

        bg: color!(0x0f1113),
        bg_rail: color!(0x121517),
        surface: color!(0x151a1d),
        surface_raised: color!(0x1b2226),
        surface_borrowed: color!(0x191621),
        surface_borrowed_raised: color!(0x1f1a29),
        outline: color!(0x3a4249),
        border: color!(0x262b30),
        border_subtle: color!(0x1c2023),
        grip: color!(0x4a545c),

        text: color!(0xdfe4e8),
        text_soft: color!(0xc2c8ce),
        text_dim: color!(0xa0a8b0),
        text_faint: color!(0x8a9299),

        accent: color!(0x4fa8c7),
        on_accent: color!(0x0f1113),
        accent_alt: color!(0xb48cc9),
        running: color!(0xe0a33c),
        success: color!(0x63c08a),
        warning: color!(0xd0a765),
        danger: color!(0xc96b4a),
        danger_text: color!(0xe08f70),

        video: color!(0x7cc3dc),
        audio: color!(0x63c08a),
        subtitle: color!(0xc9a13f),
        dolby_vision: color!(0xb48cc9),
        neutral: color!(0xa0a8b0),
        chapters: color!(0x949ddb),
    };

    /// The colour a track class is drawn in wherever it appears
    pub fn class_color(&self, kind: TrackKind) -> Color {
        match kind {
            TrackKind::Video => self.video,
            TrackKind::Audio => self.audio,
            TrackKind::Subtitle => self.subtitle,
        }
    }

    /// The colour of a section's heading and its `+`. ATTACHMENTS has none
    /// of its own
    pub fn section_color(&self, section: Section) -> Color {
        match section {
            Section::Tracks(Some(kind)) => self.class_color(kind),
            Section::Tracks(None) | Section::Attachments => self.text_dim,
            Section::Chapters => self.chapters,
        }
    }

    /// The ground under selected text, in a field and in text the pointer
    /// selects
    pub fn selection(&self) -> Color {
        self.accent.scale_alpha(0.3)
    }

    /// The colour a job state is signalled in wherever it appears
    pub fn job_color(&self, job: &JobState) -> Color {
        match job {
            JobState::Queued(_) => self.text_dim,
            JobState::Running { .. } => self.running,
            JobState::Done { report, .. } => self.finished_color(&report.verification),
            JobState::Failed { .. } => self.danger,
        }
    }

    /// The colour a job that ran to its end is signalled in. An output that
    /// diverges from its spec is a warning. So is one that could not be
    /// verified
    pub fn finished_color(&self, verification: &Verification) -> Color {
        match verification {
            Verification::Clean => self.success,
            Verification::Diverged(_) | Verification::Failed(_) => self.warning,
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme::INSTRUMENT
    }
}

impl theme::Base for Theme {
    fn default(_preference: theme::Mode) -> Self {
        Theme::INSTRUMENT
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `ink` over `ground`, as the contrast ratio of WCAG 2
    fn contrast(ink: Color, ground: Color) -> f32 {
        let (ink, ground) = (ink.relative_luminance(), ground.relative_luminance());

        (ink.max(ground) + 0.05) / (ink.min(ground) + 0.05)
    }

    #[test]
    fn every_text_colour_reads_on_every_ground() {
        let t = Theme::INSTRUMENT;
        let over = |tint: Color, alpha| mix(t.bg_rail, tint, alpha);
        let grounds = [
            ("bg", t.bg),
            ("bg_rail", t.bg_rail),
            ("surface", t.surface),
            ("surface_raised", t.surface_raised),
            ("surface_borrowed", t.surface_borrowed),
            ("surface_borrowed_raised", t.surface_borrowed_raised),
            ("a transform that is on", over(t.accent_alt, 0.07)),
            ("a danger strip", over(t.danger, 0.08)),
            ("a warning strip", over(t.warning, 0.08)),
        ];
        let inks = [
            ("text", t.text),
            ("text_soft", t.text_soft),
            ("text_dim", t.text_dim),
            ("text_faint", t.text_faint),
            ("accent", t.accent),
            ("accent_alt", t.accent_alt),
            ("running", t.running),
            ("success", t.success),
            ("warning", t.warning),
            ("danger_text", t.danger_text),
            ("video", t.video),
            ("audio", t.audio),
            ("subtitle", t.subtitle),
            ("dolby_vision", t.dolby_vision),
            ("neutral", t.neutral),
            ("chapters", t.chapters),
        ];

        for (ground_name, ground) in grounds {
            for (ink_name, ink) in inks {
                let ratio = contrast(ink, ground);
                assert!(ratio >= 4.5, "{ink_name} on {ground_name}: {ratio:.2}");
            }
        }
    }
}
