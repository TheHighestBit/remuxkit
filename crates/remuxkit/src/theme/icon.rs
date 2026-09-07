use iced::widget::{Text, text};

use super::{Theme, font};

// Lucide 1.34.0 in fonts/lucide.ttf
pub const GRIP: char = '\u{e0eb}';
pub const MORE: char = '\u{e0b6}';
pub const RESET: char = '\u{e148}';
pub const CHEVRON: char = '\u{e06d}';
pub const CLOSE: char = '\u{e1b2}';
pub const PLUS: char = '\u{e13d}';
pub const CORNER: char = '\u{e0a2}';
pub const PENCIL: char = '\u{e1f9}';

pub fn glyph<'a>(c: char) -> Text<'a, Theme> {
    text(c.to_string()).font(font::ICON)
}
