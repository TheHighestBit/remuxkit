use iced::widget::{Text, text};
use remuxkit_core::changes::Change;
use remuxkit_core::spec::ChapterChange;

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
pub const MINUS: char = '\u{e11c}';
pub const PAPERCLIP: char = '\u{e12d}';
pub const UP_DOWN: char = '\u{e37d}';
pub const STAR: char = '\u{e176}';
pub const FLAG: char = '\u{e0d1}';
pub const FLAG_OFF: char = '\u{e292}';
pub const LANGUAGES: char = '\u{e0fe}';
pub const FILE_OUT: char = '\u{e0c8}';
pub const TYPE: char = '\u{e198}';
pub const WAND: char = '\u{e246}';
pub const SETTINGS: char = '\u{e154}';
pub const CHEVRON_LEFT: char = '\u{e06e}';
pub const CHEVRON_RIGHT: char = '\u{e06f}';
pub const CHECK: char = '\u{e06c}';
pub const FOLDER_OPEN: char = '\u{e247}';
pub const COPY_PLUS: char = '\u{e3fd}';
pub const FOLDER_PLUS: char = '\u{e0d9}';
pub const FILM: char = '\u{e0d0}';
pub const INFO: char = '\u{e0f9}';
pub const SLIDERS: char = '\u{e29a}';
pub const SAVE: char = '\u{e14d}';
pub const TRASH: char = '\u{e18e}';
pub const SEARCH_X: char = '\u{e4ad}';
pub const EQUAL: char = '\u{e1bd}';
pub const PLAY: char = '\u{e13c}';
/// A device or codec that a refusal rules out
pub const REFUSED: char = '\u{e051}';

pub fn glyph<'a>(c: char) -> Text<'a, Theme> {
    text(c.to_string()).font(font::ICON)
}

/// A change's verb as a glyph; the word stays in its tooltip
pub fn verb(c: &Change) -> char {
    match c {
        Change::Title { .. } => TYPE,
        Change::Drop { .. }
        | Change::Chapters(ChapterChange::Dropped)
        | Change::DropAttachment { .. } => MINUS,
        Change::Chapters(ChapterChange::Edited { .. } | ChapterChange::OfFile { .. }) => PENCIL,
        Change::Add { .. } => PLUS,
        Change::Attach { .. } => PAPERCLIP,
        Change::Reorder => UP_DOWN,
        Change::Default { .. } => STAR,
        Change::Flag { set: true, .. } => FLAG,
        Change::Flag { set: false, .. } => FLAG_OFF,
        Change::Language { .. } => LANGUAGES,
        Change::Name { .. } => PENCIL,
        Change::Transform { .. } => WAND,
        Change::Extract { .. }
        | Change::ExtractChapters { .. }
        | Change::ExtractAttachment { .. }
        | Change::ExtractRpu { .. }
        | Change::ExtractHdr10Plus { .. } => FILE_OUT,
    }
}
