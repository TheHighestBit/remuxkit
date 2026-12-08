use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

pub use muxkit::ChapterRow;

use super::SpecError;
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
    /// What the output holds of chapters where the job's input holds
    /// `input`. A list without a row is none. A list that states the
    /// input's own chapters is the input's as they are
    pub fn of_output(&self, input: &SourceChapters) -> OutputChapters<'_> {
        match self {
            ChapterPlan::Keep => OutputChapters::OfInput,
            ChapterPlan::Drop => OutputChapters::None,
            ChapterPlan::List(rows) if rows.is_empty() => OutputChapters::None,
            ChapterPlan::List(rows) if states_the_list_of(rows, input) => OutputChapters::OfInput,
            ChapterPlan::List(rows) => OutputChapters::Rows(rows),
        }
    }

    /// What the plan changes of the chapters of `input`, the job's input.
    /// `None` where the output holds them as they are
    pub fn change(&self, input: &SourceChapters) -> Option<ChapterChange> {
        match self.of_output(input) {
            OutputChapters::OfInput => None,
            OutputChapters::None => {
                (*input != SourceChapters::None).then_some(ChapterChange::Dropped)
            }
            OutputChapters::Rows(rows) => Some(edit_of(rows, input)),
        }
    }

    /// What a probe lists of the output's chapters where the job's input
    /// holds `input`
    pub(crate) fn listed_in_output(&self, input: &SourceChapters) -> ListedChapters {
        match self.of_output(input) {
            OutputChapters::OfInput => ListedChapters::of(input),
            OutputChapters::None => ListedChapters::None,
            OutputChapters::Rows(rows) => {
                let rows = in_time(rows).into_iter();
                ListedChapters::Plain(rows.map(|row| (nanos(row), row.name.clone())).collect())
            }
        }
    }

    /// Why the plan cannot be written over the chapters of `input`, the
    /// job's input
    pub(super) fn problems(&self, input: &SourceChapters) -> Vec<SpecError> {
        let ChapterPlan::List(rows) = self else {
            return Vec::new();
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
