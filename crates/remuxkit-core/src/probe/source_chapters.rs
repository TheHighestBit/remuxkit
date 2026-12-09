use std::collections::HashMap;
use std::time::Duration;

use muxkit::{ChapterRow, ChapterShape};

use crate::mp4;

/// The chapters a file gives the output of a job that keeps them
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub enum SourceChapters {
    #[default]
    None,
    /// Chapters that have a time and one name at most, in the file's order
    Plain(Vec<SourceChapter>),
    /// Chapters that are more than times and names: several editions, a
    /// chapter inside a chapter, a hidden chapter. A chapter inside a
    /// chapter is counted too
    Other { editions: u64, chapters: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SourceChapter {
    /// The ChapterUID of a Matroska file's chapter. `None` for a file of
    /// another kind, whose chapters get their UIDs when they are written
    pub uid: Option<u64>,
    /// Where it starts, in nanoseconds
    pub nanos: u64,
    /// Empty for a chapter without a name
    pub name: String,
}

impl SourceChapter {
    /// The name a reader of the file reads. A name ends at its first zero
    /// byte in a Matroska file (RFC 8794, 13)
    pub fn name_as_read(&self) -> &str {
        self.name.split('\0').next().unwrap_or_default()
    }
}

/// What the names of a list of chapters say
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChapterNames {
    /// No chapter has a name
    Absent,
    /// Each name is `Chapter` and a number, as `Chapter 01`
    Numbered,
    /// A chapter has a name of its own
    Own,
}

impl ChapterNames {
    /// What `names` say, the names of the chapters of one list
    pub fn of<'n>(names: impl Iterator<Item = &'n str> + Clone) -> ChapterNames {
        let numbered = |name: &str| {
            let number = name.strip_prefix("Chapter ").unwrap_or_default();
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        };

        match names {
            names if names.clone().all(str::is_empty) => ChapterNames::Absent,
            names if names.clone().all(numbered) => ChapterNames::Numbered,
            _ => ChapterNames::Own,
        }
    }
}

/// How many chapters that are no plain list there are, as "16 in 2
/// editions"
pub fn chapters_in_editions(chapters: u64, editions: u64) -> String {
    match editions {
        1 => format!("{chapters} in 1 edition"),
        _ => format!("{chapters} in {editions} editions"),
    }
}

impl SourceChapters {
    /// How many chapters the file has
    pub fn count(&self) -> u64 {
        match self {
            SourceChapters::None => 0,
            SourceChapters::Plain(chapters) => chapters.len() as u64,
            SourceChapters::Other { chapters, .. } => *chapters,
        }
    }

    /// The chapters in a few words: "16, numbered names", "16 in 2
    /// editions". `None` for a file without chapters
    pub fn summary(&self) -> Option<String> {
        match self {
            SourceChapters::None => None,
            SourceChapters::Plain(chapters) => {
                let names = ChapterNames::of(chapters.iter().map(|chapter| chapter.name.as_str()));
                let names = match names {
                    ChapterNames::Absent => "without names",
                    ChapterNames::Numbered => "numbered names",
                    ChapterNames::Own => "with names",
                };
                Some(format!("{}, {names}", chapters.len()))
            }
            SourceChapters::Other { editions, chapters } => {
                Some(chapters_in_editions(*chapters, *editions))
            }
        }
    }

    /// The rows that state a plain list as it is, each chapter with its
    /// UID and the name a reader reads. `None` for chapters that are no
    /// plain list, and for a file without chapters
    pub fn rows(&self) -> Option<Vec<ChapterRow>> {
        let SourceChapters::Plain(chapters) = self else {
            return None;
        };
        let rows = chapters.iter().map(|chapter| ChapterRow {
            uid: chapter.uid,
            start: Duration::from_nanos(chapter.nanos),
            name: chapter.name_as_read().to_owned(),
        });

        Some(rows.collect())
    }

    /// The chapters of a Matroska file whose Chapters have `shape`
    pub(crate) fn of_matroska(shape: Option<&ChapterShape>) -> SourceChapters {
        match shape {
            None => SourceChapters::None,
            Some(ChapterShape::Plain(chapters)) => {
                let chapters = chapters.iter().map(|chapter| SourceChapter {
                    uid: Some(chapter.uid),
                    nanos: u64::try_from(chapter.start.as_nanos()).unwrap_or(u64::MAX),
                    name: chapter.name.clone(),
                });
                SourceChapters::Plain(chapters.collect())
            }
            Some(&ChapterShape::Other { editions, chapters }) => {
                SourceChapters::Other { editions, chapters }
            }
        }
    }

    /// The chapters of an MP4 file, which remuxkit's reader read as
    /// `chapters`
    pub(super) fn of_mp4(chapters: &[mp4::Chapter]) -> SourceChapters {
        let chapters = chapters.iter().map(|chapter| SourceChapter {
            uid: None,
            nanos: chapter.nanos,
            name: chapter.name.clone(),
        });

        SourceChapters::unless_empty(chapters.collect())
    }

    /// The chapters ffprobe lists as `chapters`, in its order. A start is
    /// the nanosecond nearest to it, which ffmpeg's Matroska muxer writes
    /// of it. A name is the chapter's `title`, as that muxer writes it.
    /// `None` where a chapter's start does not read, or lies before 0
    pub(super) fn of_ffprobe(chapters: &[RawChapter]) -> SourceChapters {
        let read = chapters.iter().map(|chapter| {
            let title = (chapter.tags.iter()).find(|(name, _)| name.eq_ignore_ascii_case("title"));
            Some(SourceChapter {
                uid: None,
                nanos: chapter.start_nanos()?,
                name: title.map(|(_, title)| title.clone()).unwrap_or_default(),
            })
        });
        let read: Option<Vec<SourceChapter>> = read.collect();

        read.map_or(SourceChapters::None, SourceChapters::unless_empty)
    }

    fn unless_empty(chapters: Vec<SourceChapter>) -> SourceChapters {
        match chapters.is_empty() {
            true => SourceChapters::None,
            false => SourceChapters::Plain(chapters),
        }
    }
}

/// A chapter of ffprobe's `-show_chapters`
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
pub(super) struct RawChapter {
    /// The seconds of a tick of `start`, as a fraction
    pub(super) time_base: Option<String>, // "1/1000"
    pub(super) start: Option<i64>,            // 1500
    pub(super) tags: HashMap<String, String>, // {"title": "Chapter 02"}
}

impl RawChapter {
    /// The chapter's start in nanoseconds, to the nearest. A half goes up.
    /// `None` for a start before 0, and for one that does not read
    fn start_nanos(&self) -> Option<u64> {
        let (numerator, denominator) = self.time_base.as_deref()?.split_once('/')?;
        let numerator: u64 = numerator.parse().ok()?;
        let denominator: u64 = denominator.parse().ok().filter(|ticks| *ticks != 0)?;
        let start = u128::from(u64::try_from(self.start?).ok()?);
        let nanos = start * u128::from(numerator) * 1_000_000_000;
        let nearest = (nanos + u128::from(denominator) / 2) / u128::from(denominator);

        u64::try_from(nearest).ok()
    }
}
