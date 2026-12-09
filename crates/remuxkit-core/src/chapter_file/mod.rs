#[cfg(test)]
mod format_tests;
#[cfg(test)]
mod read_tests;
mod text;
#[cfg(test)]
mod text_tests;
mod xml;
#[cfg(test)]
mod xml_tests;

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use muxkit::{ChapterShape, Chapters};

pub use self::text::{start_as_typed, text_of};
pub use self::xml::xml_of;
use crate::mux::utf8_of_utf16;
use crate::probe::SourceChapters;

/// The most bytes of a chapter file that are read. A file past it is no
/// list of chapters
const MOST_BYTES: u64 = 16 << 20;

/// The byte order mark of UTF-8
const UTF8_MARK: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// What each chapter file a spec names holds, by path
pub type ChapterFiles = HashMap<PathBuf, Result<ChapterFile, ChapterFileError>>;

/// What a chapter file states
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterFile {
    /// The file's chapters as the Chapters of a Matroska file. A chapter
    /// the file gives no UID has a drawn one, so two reads of one file
    /// differ in it
    pub chapters: Chapters,
}

impl ChapterFile {
    /// The file's chapters as a probe lists those of a Matroska file
    pub fn listed(&self) -> SourceChapters {
        SourceChapters::of_matroska(Some(&self.chapters.shape()))
    }
}

/// The format a chapter file is written in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChapterFileFormat {
    /// Matroska's chapter XML, which states any chapters
    Xml,
    /// The simple text format, which states a plain list
    Text,
}

impl ChapterFileFormat {
    /// The format of a chapter file written at `path`. It is XML for a
    /// name that ends in `.xml`, in letters of either case, and the text
    /// format for any other
    pub fn written_at(path: &Path) -> ChapterFileFormat {
        let extension = path.extension();
        match extension.is_some_and(|extension| extension.eq_ignore_ascii_case("xml")) {
            true => ChapterFileFormat::Xml,
            false => ChapterFileFormat::Text,
        }
    }
}

/// `chapters` as a chapter file in `format`. `None` for the text format
/// and chapters that are no plain list
pub fn written(chapters: &Chapters, format: ChapterFileFormat) -> Option<String> {
    match (format, chapters.shape()) {
        (ChapterFileFormat::Xml, _) => Some(xml_of(chapters)),
        (ChapterFileFormat::Text, ChapterShape::Plain(list)) => Some(text_of(&list)),
        (ChapterFileFormat::Text, ChapterShape::Other { .. }) => None,
    }
}

/// Why a chapter file cannot be used
#[derive(Debug, Clone, thiserror::Error)]
pub enum ChapterFileError {
    /// Shared, since `io::Error` cannot be cloned
    #[error(transparent)]
    Io(Arc<std::io::Error>),

    #[error("the file is larger than {} MiB", MOST_BYTES >> 20)]
    TooLarge,

    #[error("the text is neither UTF-8 nor UTF-16 behind a byte order mark")]
    Encoding,

    #[error(
        "line {line} is neither the time of a chapter, as `CHAPTER01=00:00:00.000`, nor its \
         name, as `CHAPTER01NAME=A name`"
    )]
    NoChapterLine { line: usize },

    #[error("line {line} states no time that reads as hours, minutes and seconds, `1:02:03.456`")]
    Time { line: usize },

    #[error("line {line} names a chapter whose time is not on the line above it")]
    NameWithoutTime { line: usize },

    #[error("the name on line {line} holds a zero byte, which ends a name in a Matroska file")]
    NameHoldsZero { line: usize },

    #[error("the file states no chapter")]
    NoChapter,

    #[error("the file is no XML that reads: {0}")]
    Xml(String),

    #[error("the root element of the XML is `<{name}>`, and chapters are a `<Chapters>`")]
    XmlRoot { name: String },

    #[error("line {line}: a `<{inside}>` holds no `<{name}>`")]
    XmlElement {
        line: usize,
        name: String,
        inside: String,
    },

    #[error("line {line}: the attribute `{attribute}` of `<{name}>` is not read")]
    XmlAttribute {
        line: usize,
        name: String,
        attribute: String,
    },

    #[error("line {line}: `<{name}>` states no {expected}")]
    XmlValue {
        line: usize,
        name: String,
        expected: &'static str,
    },

    #[error(
        "line {line}: `<{name}>` states its bytes as `{format}`, and they are read as `hex` or \
         `ascii`"
    )]
    XmlBinaryFormat {
        line: usize,
        name: String,
        format: String,
    },

    #[error(
        "line {line}: the elements lie more than {} deep inside each other",
        xml::MOST_NESTED
    )]
    XmlTooDeep { line: usize },

    #[error("{0}")]
    Unwritable(String),
}

impl From<std::io::Error> for ChapterFileError {
    fn from(error: std::io::Error) -> Self {
        ChapterFileError::Io(Arc::new(error))
    }
}

/// The chapter file at `path`, read now. A text that starts with `<` is
/// Matroska's chapter XML. Any other is the simple text format: pairs of
/// lines, `CHAPTER01=00:00:00.000` and `CHAPTER01NAME=A name`
pub fn read(path: &Path) -> Result<ChapterFile, ChapterFileError> {
    let mut bytes = Vec::new();
    let file = File::open(path)?;
    file.take(MOST_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MOST_BYTES {
        return Err(ChapterFileError::TooLarge);
    }

    let text = decoded(&bytes)?;
    if text.trim_start().starts_with('<') {
        let chapters = xml::chapters_of(&text)?;

        return Ok(ChapterFile { chapters });
    }

    let rows = text::rows_of(&text)?;
    let chapters = Chapters::of_rows(None, &rows)
        .map_err(|error| ChapterFileError::Unwritable(error.to_string()))?;

    Ok(ChapterFile { chapters })
}

/// The text of `bytes`. It is UTF-8, with or without a byte order mark, or
/// UTF-16 behind its mark. No other encoding is guessed
fn decoded(bytes: &[u8]) -> Result<String, ChapterFileError> {
    let utf8 = match utf8_of_utf16(bytes) {
        Some(utf8) => utf8,
        None => bytes.strip_prefix(&UTF8_MARK).unwrap_or(bytes).to_vec(),
    };

    String::from_utf8(utf8).map_err(|_| ChapterFileError::Encoding)
}
