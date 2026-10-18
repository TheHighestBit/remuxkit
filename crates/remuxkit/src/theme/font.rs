use iced::font::{Font, Style, Weight};

pub const UI: Font = Font::with_name("IBM Plex Sans");
pub const UI_MEDIUM: Font = Font {
    weight: Weight::Medium,
    ..UI
};
pub const UI_SEMIBOLD: Font = Font {
    weight: Weight::Semibold,
    ..UI
};
/// `unnamed` and `untitled`
pub const UI_ITALIC: Font = Font {
    style: Style::Italic,
    ..UI
};

pub const MONO: Font = Font::with_name("IBM Plex Mono");
/// The advance of every mono glyph, in em
pub const MONO_ADVANCE: f32 = 0.6;
/// A list row's title: medium while its row is open
pub fn row_title(open: bool) -> Font {
    if open { UI_MEDIUM } else { UI }
}

/// The glyphs in [`super::icon`]
pub const ICON: Font = Font::with_name("lucide");

pub const FILES: &[&[u8]] = &[
    include_bytes!("../../fonts/IBMPlexSans.ttf"),
    include_bytes!("../../fonts/IBMPlexMono-Regular.ttf"),
    include_bytes!("../../fonts/lucide.ttf"),
];
