use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use muxkit::ChapterRow;

use super::SpecError;
use crate::chapter_file::{ChapterFile, ChapterFiles};
use crate::probe::{SourceChapter, SourceChapters};

/// What a job's output holds of chapters
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChapterPlan {
    /// The input's, as they are
    #[default]
    Keep,
    Drop,
    /// The output's whole list, written in the order of the rows' times. A
    /// row with the UID of a chapter of the input is that chapter, and
    /// keeps what else it holds. A row without a UID is a new chapter
    List(Vec<ChapterRow>),
    /// What this chapter file states, and nothing of the input's. A
    /// `PlanContext` holds what was read of the file
    File(PathBuf),
}

/// What a job makes of its input's chapters
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum ChapterChange {
    Dropped,
    /// A list in place of the input's. Each number counts chapters. All
    /// four are 0 for a list that only puts the input's chapters in the
    /// order of their times
    Edited {
        renamed: usize,
        moved: usize,
        added: usize,
        removed: usize,
    },
    /// The chapters of a chapter file in place of the input's
    OfFile {
        path: PathBuf,
        /// How many chapters the file states. `None` for a file that was
        /// not read
        chapters: Option<u64>,
    },
}

/// What a job's output holds of chapters
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputChapters<'p> {
    /// The input's, as they are
    OfInput,
    None,
    /// These rows in the order of their times, in place of the input's
    /// chapters. There is at least one
    Rows(&'p [ChapterRow]),
    /// What this chapter file states, and nothing of the input's
    OfFile(&'p ChapterFile),
}

/// The chapters of a file as a probe lists them, without their UIDs. A
/// plan's output is held against the output's by this
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListedChapters {
    None,
    /// Each chapter's start in nanoseconds and its name, in the file's
    /// order
    Plain(Vec<(u64, String)>),
    /// Chapters that are no plain list
    Counted {
        editions: u64,
        chapters: u64,
    },
}

impl ListedChapters {
    pub(crate) fn of(chapters: &SourceChapters) -> ListedChapters {
        match chapters {
            SourceChapters::None => ListedChapters::None,
            SourceChapters::Plain(list) => {
                // a zero byte ends a name in a Matroska file (RFC 8794, 13)
                let name = |chapter: &SourceChapter| {
                    let name = chapter.name.split('\0').next();
                    name.unwrap_or_default().to_owned()
                };
                let rows = list.iter().map(|chapter| (chapter.nanos, name(chapter)));
                ListedChapters::Plain(rows.collect())
            }
            SourceChapters::Other { editions, chapters } => ListedChapters::Counted {
                editions: *editions,
                chapters: *chapters,
            },
        }
    }
}

impl ChapterPlan {
    /// The chapter file the plan names
    pub fn file(&self) -> Option<&Path> {
        match self {
            ChapterPlan::File(path) => Some(path),
            ChapterPlan::Keep | ChapterPlan::Drop | ChapterPlan::List(_) => None,
        }
    }

    /// What the output holds of chapters where the job's input holds
    /// `input`, and `files` hold what was read of the plan's chapter file.
    /// A list without a row is none. A list that states the input's own
    /// chapters is the input's as they are. So is a chapter file that was
    /// not read, which validation refuses
    pub fn of_output<'p>(
        &'p self,
        input: &SourceChapters,
        files: &'p ChapterFiles,
    ) -> OutputChapters<'p> {
        match self {
            ChapterPlan::Keep => OutputChapters::OfInput,
            ChapterPlan::Drop => OutputChapters::None,
            ChapterPlan::List(rows) if rows.is_empty() => OutputChapters::None,
            ChapterPlan::List(rows) if states_the_list_of(rows, input) => OutputChapters::OfInput,
            ChapterPlan::List(rows) => OutputChapters::Rows(rows),
            ChapterPlan::File(path) => match files.get(path) {
                Some(Ok(file)) => OutputChapters::OfFile(file),
                Some(Err(_)) | None => OutputChapters::OfInput,
            },
        }
    }

    /// What the plan changes of the chapters of `input`, the job's input.
    /// `None` where the output holds them as they are. A chapter file is
    /// a change though it was not read
    pub fn change(&self, input: &SourceChapters, files: &ChapterFiles) -> Option<ChapterChange> {
        if let ChapterPlan::File(path) = self {
            let read = files.get(path).and_then(|read| read.as_ref().ok());

            return Some(ChapterChange::OfFile {
                path: path.clone(),
                chapters: read.map(|file| file.listed().count()),
            });
        }

        match self.of_output(input, files) {
            OutputChapters::OfInput | OutputChapters::OfFile(_) => None,
            OutputChapters::None => {
                (*input != SourceChapters::None).then_some(ChapterChange::Dropped)
            }
            OutputChapters::Rows(rows) => Some(edit_of(rows, input)),
        }
    }

    /// What a probe lists of the output's chapters where the job's input
    /// holds `input`
    pub(crate) fn listed_in_output(
        &self,
        input: &SourceChapters,
        files: &ChapterFiles,
    ) -> ListedChapters {
        match self.of_output(input, files) {
            OutputChapters::OfInput => ListedChapters::of(input),
            OutputChapters::None => ListedChapters::None,
            OutputChapters::Rows(rows) => {
                let rows = in_time(rows).into_iter();
                ListedChapters::Plain(rows.map(|row| (nanos(row), row.name.clone())).collect())
            }
            OutputChapters::OfFile(file) => ListedChapters::of(&file.listed()),
        }
    }

    /// Why the plan cannot be written: rows that the chapters of `input`,
    /// the job's input, cannot take, and a chapter file that `files` do
    /// not hold as read
    pub(super) fn problems(&self, input: &SourceChapters, files: &ChapterFiles) -> Vec<SpecError> {
        let rows = match self {
            ChapterPlan::Keep | ChapterPlan::Drop => return Vec::new(),
            ChapterPlan::List(rows) => rows,
            ChapterPlan::File(path) => {
                let reason = match files.get(path) {
                    Some(Ok(_)) => return Vec::new(),
                    Some(Err(error)) => error.to_string(),
                    None => "the file was not read".to_owned(),
                };

                return vec![SpecError::ChapterFileUnreadable {
                    path: path.clone(),
                    reason,
                }];
            }
        };
        let of_input: &[SourceChapter] = match input {
            SourceChapters::Plain(list) => list,
            SourceChapters::None | SourceChapters::Other { .. } => &[],
        };
        let of_input: HashSet<u64> = of_input.iter().filter_map(|chapter| chapter.uid).collect();

        let mut problems = Vec::new();
        let mut named = HashSet::new();
        for (place, row) in rows.iter().enumerate() {
            let row_number = place + 1;
            if u64::try_from(row.start.as_nanos()).is_err() {
                problems.push(SpecError::ChapterTooLate { row: row_number });
            }

            if row.name.contains('\0') {
                problems.push(SpecError::ChapterNameHoldsZero { row: row_number });
            }

            let Some(uid) = row.uid else {
                continue;
            };

            if !of_input.contains(&uid) {
                problems.push(SpecError::UnknownChapter { uid });
            } else if !named.insert(uid) {
                problems.push(SpecError::DuplicateChapter { uid });
            }
        }

        problems
    }
}

/// The most chapters `marks_every` makes. A file whose length is wrong by
/// far would ask for millions
pub const MOST_MARKS: u32 = 100_000;

/// A new chapter every `minutes` of a file that is `length` long, each
/// named by its number. The first stands at the file's start, and none at
/// its end, where a chapter would have no length. `None` where that is
/// more than `MOST_MARKS` chapters
pub fn marks_every(minutes: NonZeroU32, length: Duration) -> Option<Vec<ChapterRow>> {
    let interval = Duration::from_secs(60 * u64::from(minutes.get()));
    let before_the_end = length.saturating_sub(Duration::from_nanos(1));
    let last = before_the_end.as_nanos() / interval.as_nanos();
    let last = u32::try_from(last).ok().filter(|last| *last < MOST_MARKS)?;
    let mark = |nth: u32| ChapterRow {
        uid: None,
        start: interval * nth,
        name: String::new(),
    };
    let mut marks: Vec<ChapterRow> = (0..=last).map(mark).collect();
    name_by_number(&mut marks);

    Some(marks)
}

/// Names each of `rows` `Chapter` and its number, as `Chapter 01`. The
/// numbers follow the rows' times, the order the rows are written in
pub fn name_by_number(rows: &mut [ChapterRow]) {
    let mut in_time: Vec<&mut ChapterRow> = rows.iter_mut().collect();
    in_time.sort_by_key(|row| row.start);
    for (place, row) in in_time.into_iter().enumerate() {
        row.name = format!("Chapter {:02}", place + 1);
    }
}

/// A row without a name is written as a chapter without one
pub fn clear_names(rows: &mut [ChapterRow]) {
    for row in rows {
        row.name.clear();
    }
}

/// A row's start in nanoseconds. A start past what a file states counts as
/// the last one, and validation refuses such a row
fn nanos(row: &ChapterRow) -> u64 {
    u64::try_from(row.start.as_nanos()).unwrap_or(u64::MAX)
}

/// `rows` in the order of their times, as they are written. Rows at one
/// time keep their order
fn in_time(rows: &[ChapterRow]) -> Vec<&ChapterRow> {
    let mut rows: Vec<&ChapterRow> = rows.iter().collect();
    rows.sort_by_key(|row| row.start);

    rows
}

/// Whether `rows` write the plain list of `input` as it is: the same
/// chapters at the same times with the same names, in the file's order
fn states_the_list_of(rows: &[ChapterRow], input: &SourceChapters) -> bool {
    let SourceChapters::Plain(list) = input else {
        return false;
    };
    let same = |(row, chapter): (&ChapterRow, &SourceChapter)| {
        row.uid == chapter.uid && nanos(row) == chapter.nanos && row.name == chapter.name
    };

    rows.len() == list.len() && in_time(rows).into_iter().zip(list).all(same)
}

/// What `rows` change of the chapters of `input`.
///
/// A row is the chapter whose UID it has. The chapters of a file that is
/// not Matroska have no UID to go by. There a row at a chapter's time is
/// that chapter, and of the rest a row with a chapter's name is that
/// chapter. A row that is no chapter of the input is added, and a chapter
/// that no row is goes. Chapters that are no plain list go whole
fn edit_of(rows: &[ChapterRow], input: &SourceChapters) -> ChapterChange {
    let (of_input, others): (&[SourceChapter], u64) = match input {
        SourceChapters::None => (&[], 0),
        SourceChapters::Plain(list) => (list, 0),
        SourceChapters::Other { chapters, .. } => (&[], *chapters),
    };
    let by_uid: HashMap<u64, usize> = (of_input.iter().enumerate())
        .filter_map(|(place, chapter)| Some((chapter.uid?, place)))
        .collect();

    let mut row_of: Vec<Option<&ChapterRow>> = vec![None; of_input.len()];
    let mut without_chapter: Vec<&ChapterRow> = Vec::new();
    for row in rows {
        match row.uid.and_then(|uid| by_uid.get(&uid)) {
            Some(&place) if row_of[place].is_none() => row_of[place] = Some(row),
            _ => without_chapter.push(row),
        }
    }

    let at_its_time = pair_by(without_chapter, of_input, &mut row_of, nanos, |c| c.nanos);
    let name_of_row = |row: &ChapterRow| row.name.clone();
    let new = pair_by(at_its_time, of_input, &mut row_of, name_of_row, |c| {
        c.name.clone()
    });

    let pairs = || {
        let pairs = row_of.iter().zip(of_input);
        pairs.filter_map(|(row, chapter)| Some(((*row)?, chapter)))
    };

    ChapterChange::Edited {
        renamed: pairs()
            .filter(|(row, chapter)| row.name != chapter.name)
            .count(),
        moved: pairs()
            .filter(|(row, chapter)| nanos(row) != chapter.nanos)
            .count(),
        added: new.len(),
        removed: row_of.iter().filter(|row| row.is_none()).count() + others as usize,
    }
}

/// Gives each row of `rows` that has no UID a chapter of `of_input`: the
/// first one without a UID and without a row whose key is the row's.
/// `row_of` holds each chapter's row. Returns the rows left without a
/// chapter, in their order
fn pair_by<'r, Key: Hash + Eq>(
    rows: Vec<&'r ChapterRow>,
    of_input: &[SourceChapter],
    row_of: &mut [Option<&'r ChapterRow>],
    key_of_row: impl Fn(&ChapterRow) -> Key,
    key_of_chapter: impl Fn(&SourceChapter) -> Key,
) -> Vec<&'r ChapterRow> {
    let mut free: HashMap<Key, VecDeque<usize>> = HashMap::new();
    for (place, chapter) in of_input.iter().enumerate() {
        if chapter.uid.is_none() && row_of[place].is_none() {
            let of_key = free.entry(key_of_chapter(chapter)).or_default();
            of_key.push_back(place);
        }
    }

    let mut left = Vec::new();
    for row in rows {
        let of_key = free.get_mut(&key_of_row(row)).filter(|_| row.uid.is_none());
        match of_key.and_then(VecDeque::pop_front) {
            Some(place) => row_of[place] = Some(row),
            None => left.push(row),
        }
    }

    left
}
