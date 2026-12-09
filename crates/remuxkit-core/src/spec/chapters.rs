use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use muxkit::ChapterRow;

use super::SpecError;
use crate::chapter_file::{ChapterFile, ChapterFiles, start_as_typed};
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
pub enum ListedChapters {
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

/// One row of the list a person edits, with what it changes of its
/// chapter
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedRow {
    /// The row's place in the list, from 0. An edit names the row by it.
    /// It stays as it is while the row moves in time
    pub index: usize,
    pub start: Duration,
    pub name: String,
    /// The name the input has for the chapter, where the row gives it
    /// another
    pub renamed_from: Option<String>,
    /// Where the chapter starts in the input, where the row starts
    /// elsewhere
    pub moved_from: Option<Duration>,
}

/// How long after a list's last chapter a new chapter starts
const NEW_ROW_AFTER: Duration = Duration::from_secs(60);

impl ListedChapters {
    pub(crate) fn of(chapters: &SourceChapters) -> ListedChapters {
        match chapters {
            SourceChapters::None => ListedChapters::None,
            SourceChapters::Plain(list) => {
                let name = |chapter: &SourceChapter| chapter.name_as_read().to_owned();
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

    /// The plan that takes in the chapter file at `path`, which holds
    /// `file`, where the job's input holds `input`. A plain list becomes
    /// the list a person edits. A row of it is the input's chapter whose
    /// UID the file states for it, and any other row is a new chapter.
    /// Chapters that are no plain list stay the file's
    pub fn of_imported(path: &Path, file: &ChapterFile, input: &SourceChapters) -> ChapterPlan {
        let Some(mut rows) = file.listed().rows() else {
            return ChapterPlan::File(path.to_owned());
        };
        let of_input = plain_list_of(input).iter();
        let of_input: HashSet<u64> = of_input.filter_map(|chapter| chapter.uid).collect();
        for row in &mut rows {
            row.uid = row.uid.filter(|uid| of_input.contains(uid));
        }

        ChapterPlan::List(rows)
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
    pub fn listed_in_output(&self, input: &SourceChapters, files: &ChapterFiles) -> ListedChapters {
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

    /// The list a person edits, in the order the plan holds it in: the
    /// plan's own list, or the rows that state the plain list of `input`,
    /// the job's input. Empty for dropped chapters and for a file without
    /// chapters. `None` where the output's chapters are no such list:
    /// chapters that are no plain list, and a chapter file's chapters
    fn list_to_edit(&self, input: &SourceChapters) -> Option<Vec<ChapterRow>> {
        match (self, input) {
            (ChapterPlan::Keep, SourceChapters::Other { .. }) => None,
            (ChapterPlan::Keep, input) => Some(input.rows().unwrap_or_default()),
            (ChapterPlan::Drop, _) => Some(Vec::new()),
            (ChapterPlan::List(rows), _) => Some(rows.clone()),
            (ChapterPlan::File(_), _) => None,
        }
    }

    /// The rows of the list a person edits, in the order the output lists
    /// them in, where the job's input holds `input`. Empty for dropped
    /// chapters and for a file without chapters. `None` where the output's
    /// chapters are no such list: chapters that are no plain list, and a
    /// chapter file's chapters
    pub fn rows_to_edit(&self, input: &SourceChapters) -> Option<Vec<EditedRow>> {
        let list = self.list_to_edit(input)?;
        let of_input = plain_list_of(input);
        let rows: Vec<&ChapterRow> = list.iter().collect();
        let chapter_of = chapter_of_each(&rows, of_input);
        let edited = |(index, (row, place)): (usize, (&ChapterRow, Option<usize>))| {
            let chapter = place.map(|place| &of_input[place]);
            let own_name = chapter.map(SourceChapter::name_as_read);
            let own_start = chapter.map(|chapter| chapter.nanos);

            EditedRow {
                index,
                start: row.start,
                name: row.name.clone(),
                renamed_from: own_name.filter(|own| *own != row.name).map(str::to_owned),
                moved_from: (own_start.filter(|own| *own != nanos(row))).map(Duration::from_nanos),
            }
        };
        let mut rows: Vec<EditedRow> = (list.iter().zip(chapter_of).enumerate())
            .map(edited)
            .collect();
        // a list is written in the order of its rows' times. The input's
        // own chapters are kept in the file's order
        if matches!(self, ChapterPlan::List(_)) {
            rows.sort_by_key(|row| row.start);
        }

        Some(rows)
    }

    /// Gives the row at `index` of the list a person edits the name
    /// `name`. Changes nothing where the list has no such row
    pub fn rename(&mut self, index: usize, name: String, input: &SourceChapters) {
        self.edit_row(index, input, |row| row.name = name);
    }

    /// Moves the row at `index` of the list a person edits to `start`.
    /// Changes nothing where the list has no such row
    pub fn move_row(&mut self, index: usize, start: Duration, input: &SourceChapters) {
        self.edit_row(index, input, |row| row.start = start);
    }

    /// Moves the row at `index` of the list a person edits to the time
    /// `typed` states, as `1:02:03.456` or `2:03`. Changes nothing where
    /// `typed` states no time. Changes nothing either where it states the
    /// time the row shows, which is cut to its millisecond. So a row whose
    /// time was not changed keeps its finer start
    pub fn move_row_to_typed(&mut self, index: usize, typed: &str, input: &SourceChapters) {
        let Some(start) = start_as_typed(typed) else {
            return;
        };

        self.edit_row(index, input, |row| {
            let shown = Duration::from_millis(nanos(row) / 1_000_000);
            if start != shown {
                row.start = start;
            }
        });
    }

    /// Makes `edit` of the row at `index` of the list a person edits. The
    /// plan is that list from then on. An edit that leaves the row as it
    /// was leaves the plan as it was
    fn edit_row(
        &mut self,
        index: usize,
        input: &SourceChapters,
        edit: impl FnOnce(&mut ChapterRow),
    ) {
        let Some(mut rows) = self.list_to_edit(input) else {
            return;
        };
        let Some(row) = rows.get_mut(index) else {
            return;
        };
        let before = row.clone();
        edit(row);

        if *row != before {
            *self = ChapterPlan::List(rows);
        }
    }

    /// Names each row of the list a person edits `Chapter` and its number,
    /// as `Chapter 01`, in the order of the rows' times. Changes nothing
    /// where the output's chapters are no such list
    pub fn number_names(&mut self, input: &SourceChapters) {
        self.edit_list(input, name_by_number);
    }

    /// Leaves each row of the list a person edits without a name. Changes
    /// nothing where the output's chapters are no such list
    pub fn clear_names(&mut self, input: &SourceChapters) {
        self.edit_list(input, clear_names);
    }

    /// Makes `edit` of the list a person edits. The plan is that list from
    /// then on. An edit that leaves the list as it was leaves the plan as
    /// it was
    fn edit_list(&mut self, input: &SourceChapters, edit: impl FnOnce(&mut [ChapterRow])) {
        let Some(mut rows) = self.list_to_edit(input) else {
            return;
        };
        let before = rows.clone();
        edit(&mut rows);

        if rows != before {
            *self = ChapterPlan::List(rows);
        }
    }

    /// Adds a new chapter without a name to the list a person edits. It
    /// starts a minute after the list's last chapter, and at the file's
    /// start in a list without a chapter. Returns the new row's index.
    /// `None` where the output's chapters are no such list
    pub fn add_row(&mut self, input: &SourceChapters) -> Option<usize> {
        let mut rows = self.list_to_edit(input)?;
        let last = rows.iter().map(|row| row.start).max();
        rows.push(ChapterRow {
            uid: None,
            start: last.map_or(Duration::ZERO, |last| last.saturating_add(NEW_ROW_AFTER)),
            name: String::new(),
        });
        let index = rows.len() - 1;
        *self = ChapterPlan::List(rows);

        Some(index)
    }

    /// Takes the row at `index` out of the list a person edits. The rows
    /// after it are named by an index one lower from then on. Changes
    /// nothing where the list has no such row
    pub fn remove_row(&mut self, index: usize, input: &SourceChapters) {
        let Some(mut rows) = self.list_to_edit(input) else {
            return;
        };
        if index >= rows.len() {
            return;
        }
        rows.remove(index);

        *self = ChapterPlan::List(rows);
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
/// chapters at the same times with the names a reader reads, in the
/// file's order
fn states_the_list_of(rows: &[ChapterRow], input: &SourceChapters) -> bool {
    let SourceChapters::Plain(list) = input else {
        return false;
    };
    let same = |(row, chapter): (&ChapterRow, &SourceChapter)| {
        row.uid == chapter.uid && nanos(row) == chapter.nanos && row.name == chapter.name_as_read()
    };

    rows.len() == list.len() && in_time(rows).into_iter().zip(list).all(same)
}

/// The chapters of `input` where they are a plain list
fn plain_list_of(input: &SourceChapters) -> &[SourceChapter] {
    match input {
        SourceChapters::Plain(list) => list,
        SourceChapters::None | SourceChapters::Other { .. } => &[],
    }
}

/// What `rows` change of the chapters of `input`. A row that is no chapter
/// of the input is added, and a chapter that no row is goes. Chapters that
/// are no plain list go whole
fn edit_of(rows: &[ChapterRow], input: &SourceChapters) -> ChapterChange {
    let of_input = plain_list_of(input);
    let others = match input {
        SourceChapters::None | SourceChapters::Plain(_) => 0,
        SourceChapters::Other { chapters, .. } => *chapters as usize,
    };
    let rows: Vec<&ChapterRow> = rows.iter().collect();
    let chapter_of = chapter_of_each(&rows, of_input);
    let pairs = || {
        let pairs = rows.iter().zip(&chapter_of);
        pairs.filter_map(|(row, place)| Some((*row, &of_input[(*place)?])))
    };
    let kept = pairs().count();

    ChapterChange::Edited {
        renamed: pairs()
            .filter(|(row, chapter)| row.name != chapter.name_as_read())
            .count(),
        moved: pairs()
            .filter(|(row, chapter)| nanos(row) != chapter.nanos)
            .count(),
        added: rows.len() - kept,
        removed: of_input.len() - kept + others,
    }
}

/// The place in `of_input` of the chapter that each of `rows` is. `None`
/// for a row that is a new chapter.
///
/// A row is the chapter whose UID it has. The chapters of a file that is
/// not Matroska have no UID to go by. There a row at a chapter's time is
/// that chapter, and of the rest a row with a chapter's name is that
/// chapter
fn chapter_of_each(rows: &[&ChapterRow], of_input: &[SourceChapter]) -> Vec<Option<usize>> {
    let by_uid: HashMap<u64, usize> = (of_input.iter().enumerate())
        .filter_map(|(place, chapter)| Some((chapter.uid?, place)))
        .collect();

    let mut chapter_of: Vec<Option<usize>> = vec![None; rows.len()];
    let mut has_row = vec![false; of_input.len()];
    for (row, chapter) in rows.iter().zip(&mut chapter_of) {
        let named = row.uid.and_then(|uid| by_uid.get(&uid));
        if let Some(&place) = named.filter(|place| !has_row[**place]) {
            has_row[place] = true;
            *chapter = Some(place);
        }
    }

    let (chapters, taken) = (&mut chapter_of, &mut has_row);
    pair_by(rows, of_input, chapters, taken, nanos, |c| c.nanos);
    let name_of_row = |row: &ChapterRow| row.name.clone();
    pair_by(rows, of_input, chapters, taken, name_of_row, |c| {
        c.name_as_read().to_owned()
    });

    chapter_of
}

/// Gives each row of `rows` that has no UID and no chapter a chapter of
/// `of_input`: the first one without a UID and without a row whose key is
/// the row's. `chapter_of` holds each row's chapter, and `has_row` says
/// which chapters have a row
fn pair_by<Key: Hash + Eq>(
    rows: &[&ChapterRow],
    of_input: &[SourceChapter],
    chapter_of: &mut [Option<usize>],
    has_row: &mut [bool],
    key_of_row: impl Fn(&ChapterRow) -> Key,
    key_of_chapter: impl Fn(&SourceChapter) -> Key,
) {
    let mut free: HashMap<Key, VecDeque<usize>> = HashMap::new();
    for (place, chapter) in of_input.iter().enumerate() {
        if chapter.uid.is_none() && !has_row[place] {
            let of_key = free.entry(key_of_chapter(chapter)).or_default();
            of_key.push_back(place);
        }
    }

    for (row, chapter) in rows.iter().zip(chapter_of) {
        if row.uid.is_some() || chapter.is_some() {
            continue;
        }

        let of_key = free.get_mut(&key_of_row(row));
        if let Some(place) = of_key.and_then(VecDeque::pop_front) {
            has_row[place] = true;
            *chapter = Some(place);
        }
    }
}
