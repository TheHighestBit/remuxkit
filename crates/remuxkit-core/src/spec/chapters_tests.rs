use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::chapters::{
    ChapterChange, ChapterPlan, ChapterRow, EditedRow, ListedChapters, MOST_MARKS, OutputChapters,
    clear_names, marks_every, name_by_number,
};
use super::{Destination, RemuxSpec, SpecError};
use crate::chapter_file::{ChapterFile, ChapterFileError, ChapterFiles};
use crate::plan::PlanContext;
use crate::probe::{ChapterNames, SourceChapter, SourceChapters};
use crate::testing::{
    chapter_file, chapter_file_of_two_editions, matroska_info, numbered_chapters, plan_context,
    video,
};

fn row(uid: impl Into<Option<u64>>, secs: u64, name: &str) -> ChapterRow {
    ChapterRow {
        uid: uid.into(),
        start: Duration::from_secs(secs),
        name: name.to_owned(),
    }
}

fn chapter(uid: impl Into<Option<u64>>, secs: u64, name: &str) -> SourceChapter {
    SourceChapter {
        uid: uid.into(),
        nanos: secs * 1_000_000_000,
        name: name.to_owned(),
    }
}

/// Three chapters of a Matroska file, a minute apart
fn of_matroska() -> SourceChapters {
    SourceChapters::Plain(vec![
        chapter(71, 0, "One"),
        chapter(72, 60, "Two"),
        chapter(73, 120, "Three"),
    ])
}

/// The same three chapters of a file that is not Matroska, which have no
/// UIDs
fn without_uids() -> SourceChapters {
    SourceChapters::Plain(vec![
        chapter(None, 0, "One"),
        chapter(None, 60, "Two"),
        chapter(None, 120, "Three"),
    ])
}

fn edited(renamed: usize, moved: usize, added: usize, removed: usize) -> Option<ChapterChange> {
    Some(ChapterChange::Edited {
        renamed,
        moved,
        added,
        removed,
    })
}

fn change_of(rows: Vec<ChapterRow>, input: &SourceChapters) -> Option<ChapterChange> {
    ChapterPlan::List(rows).change(input, &ChapterFiles::new())
}

#[test]
fn a_list_that_states_the_inputs_own_chapters_changes_nothing() {
    let own = vec![row(71, 0, "One"), row(72, 60, "Two"), row(73, 120, "Three")];
    let plan = ChapterPlan::List(own.clone());

    assert_eq!(plan.change(&of_matroska(), &ChapterFiles::new()), None);
    assert_eq!(
        plan.of_output(&of_matroska(), &ChapterFiles::new()),
        OutputChapters::OfInput
    );
    assert_eq!(
        plan.listed_in_output(&of_matroska(), &ChapterFiles::new()),
        ListedChapters::of(&of_matroska())
    );

    // the rows are written in the order of their times, so their own order
    // changes nothing
    let shuffled = vec![own[2].clone(), own[0].clone(), own[1].clone()];
    assert_eq!(change_of(shuffled, &of_matroska()), None);

    let own = vec![
        row(None, 0, "One"),
        row(None, 60, "Two"),
        row(None, 120, "Three"),
    ];
    assert_eq!(change_of(own, &without_uids()), None);
}

#[test]
fn a_list_is_counted_by_the_chapters_it_renames_moves_adds_and_leaves_out() {
    let renamed = vec![
        row(71, 0, "Eins"),
        row(72, 60, "Two"),
        row(73, 120, "Three"),
    ];
    assert_eq!(change_of(renamed, &of_matroska()), edited(1, 0, 0, 0));

    let moved = vec![row(71, 0, "One"), row(72, 61, "Two"), row(73, 120, "Three")];
    assert_eq!(change_of(moved, &of_matroska()), edited(0, 1, 0, 0));

    // a chapter with a new name at a new time counts as both
    let both = vec![
        row(71, 0, "One"),
        row(72, 61, "Zwei"),
        row(73, 120, "Three"),
    ];
    assert_eq!(change_of(both, &of_matroska()), edited(1, 1, 0, 0));

    let added = vec![
        row(71, 0, "One"),
        row(72, 60, "Two"),
        row(73, 120, "Three"),
        row(None, 180, "Four"),
    ];
    assert_eq!(change_of(added, &of_matroska()), edited(0, 0, 1, 0));

    let left_out = vec![row(71, 0, "One"), row(73, 120, "Three")];
    assert_eq!(change_of(left_out, &of_matroska()), edited(0, 0, 0, 1));
}

/// A row without a UID is a new chapter of a Matroska file, whatever its
/// time and its name: it has none of the chapter's other elements
#[test]
fn a_row_without_a_uid_is_no_chapter_of_a_matroska_file() {
    let rows = vec![
        row(71, 0, "One"),
        row(None, 60, "Two"),
        row(73, 120, "Three"),
    ];

    assert_eq!(change_of(rows, &of_matroska()), edited(0, 0, 1, 1));
}

#[test]
fn chapters_without_uids_are_told_by_their_times_and_then_by_their_names() {
    let renamed = vec![
        row(None, 0, "One"),
        row(None, 60, "Zwei"),
        row(None, 120, "Three"),
    ];
    assert_eq!(change_of(renamed, &without_uids()), edited(1, 0, 0, 0));

    let moved = vec![
        row(None, 0, "One"),
        row(None, 61, "Two"),
        row(None, 120, "Three"),
    ];
    assert_eq!(change_of(moved, &without_uids()), edited(0, 1, 0, 0));

    // a row at no chapter's time with no chapter's name is new, and the
    // chapter it stands for is gone
    let replaced = vec![
        row(None, 0, "One"),
        row(None, 61, "Zwei"),
        row(None, 120, "Three"),
    ];
    assert_eq!(change_of(replaced, &without_uids()), edited(0, 0, 1, 1));
}

#[test]
fn a_list_over_chapters_that_are_no_plain_list_adds_its_rows_and_removes_them_all() {
    let input = SourceChapters::Other {
        editions: 2,
        chapters: 16,
    };
    let rows = vec![row(None, 0, "One"), row(None, 60, "Two")];

    assert_eq!(change_of(rows.clone(), &input), edited(0, 0, 2, 16));
    assert_eq!(change_of(rows, &SourceChapters::None), edited(0, 0, 2, 0));
}

#[test]
fn a_drop_and_an_empty_list_change_only_an_input_that_has_chapters() {
    for plan in [ChapterPlan::Drop, ChapterPlan::List(Vec::new())] {
        assert_eq!(
            plan.change(&of_matroska(), &ChapterFiles::new()),
            Some(ChapterChange::Dropped)
        );
        assert_eq!(
            plan.change(&SourceChapters::None, &ChapterFiles::new()),
            None
        );
        assert_eq!(
            plan.of_output(&of_matroska(), &ChapterFiles::new()),
            OutputChapters::None
        );
        assert_eq!(
            plan.listed_in_output(&of_matroska(), &ChapterFiles::new()),
            ListedChapters::None
        );
    }

    assert_eq!(
        ChapterPlan::Keep.change(&of_matroska(), &ChapterFiles::new()),
        None
    );
}

/// A file may hold its chapters out of the order of their times. A list
/// of them is written in that order, which is a change though no chapter
/// is renamed, moved, added or left out
#[test]
fn a_list_of_chapters_the_input_holds_out_of_time_order_changes_their_order() {
    let input = SourceChapters::Plain(vec![chapter(72, 60, "Two"), chapter(71, 0, "One")]);
    let rows = vec![row(72, 60, "Two"), row(71, 0, "One")];
    let plan = ChapterPlan::List(rows);

    assert_eq!(
        plan.change(&input, &ChapterFiles::new()),
        edited(0, 0, 0, 0)
    );
    let in_time = vec![(0, "One".to_owned()), (60_000_000_000, "Two".to_owned())];
    assert_eq!(
        plan.listed_in_output(&input, &ChapterFiles::new()),
        ListedChapters::Plain(in_time)
    );
}

#[test]
fn the_output_lists_the_rows_in_the_order_of_their_times_and_rows_at_one_time_in_theirs() {
    let rows = vec![
        row(71, 60, "First at a minute"),
        row(None, 60, "Second at a minute"),
        row(None, 0, "Start"),
    ];
    let plan = ChapterPlan::List(rows);

    let listed = vec![
        (0, "Start".to_owned()),
        (60_000_000_000, "First at a minute".to_owned()),
        (60_000_000_000, "Second at a minute".to_owned()),
    ];
    assert_eq!(
        plan.listed_in_output(&of_matroska(), &ChapterFiles::new()),
        ListedChapters::Plain(listed)
    );
}

#[test]
fn a_row_the_input_cannot_take_is_a_problem_of_the_list() {
    let problems = |rows: Vec<ChapterRow>, input: &SourceChapters| {
        ChapterPlan::List(rows).problems(input, &ChapterFiles::new())
    };

    let unknown = problems(vec![row(99, 0, "")], &of_matroska());
    assert_eq!(unknown, [SpecError::UnknownChapter { uid: 99 }]);

    let twice = problems(vec![row(71, 0, ""), row(71, 5, "")], &of_matroska());
    assert_eq!(twice, [SpecError::DuplicateChapter { uid: 71 }]);

    // chapters that are no plain list have no chapter a row may be
    let other = SourceChapters::Other {
        editions: 2,
        chapters: 3,
    };
    let of_other = problems(vec![row(71, 0, "")], &other);
    assert_eq!(of_other, [SpecError::UnknownChapter { uid: 71 }]);

    // a zero byte ends a name in a Matroska file
    let zero = problems(
        vec![row(None, 0, "One"), row(None, 5, "T\0wo")],
        &of_matroska(),
    );
    assert_eq!(zero, [SpecError::ChapterNameHoldsZero { row: 2 }]);

    // a chapter's start counts nanoseconds in 64 bits
    let too_late = ChapterRow {
        uid: None,
        start: Duration::from_nanos(u64::MAX) + Duration::from_nanos(1),
        name: String::new(),
    };
    let late = problems(vec![too_late], &SourceChapters::None);
    assert_eq!(late, [SpecError::ChapterTooLate { row: 1 }]);

    let fine = vec![row(71, 0, "One"), row(None, 5, "New")];
    assert_eq!(problems(fine, &of_matroska()), []);
    assert_eq!(
        ChapterPlan::Drop.problems(&of_matroska(), &ChapterFiles::new()),
        []
    );
}

/// The rows are held against the chapters of the job's input when its spec
/// is validated
#[test]
fn a_spec_with_a_list_the_input_cannot_take_is_refused() {
    let mut probe = matroska_info(vec![video(0)]);
    probe.chapters = numbered_chapters(2);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");

    spec.chapters = ChapterPlan::List(vec![row(1, 0, "One"), row(9, 5, "Nine")]);
    assert_eq!(
        spec.validate(&plan_context(&probe)),
        Err(vec![SpecError::UnknownChapter { uid: 9 }])
    );

    spec.chapters = ChapterPlan::List(vec![row(1, 0, "One"), row(None, 5, "New")]);
    assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
}

/// What a read gave of the chapter file `list.txt`
fn files_with(read: Result<ChapterFile, ChapterFileError>) -> ChapterFiles {
    [(PathBuf::from("list.txt"), read)].into()
}

/// The input's chapters give the output nothing, whatever they are
#[test]
fn a_chapter_files_chapters_are_the_outputs_and_none_of_the_inputs() {
    let plan = ChapterPlan::File("list.txt".into());
    let file = chapter_file(&[(0, "Start"), (90, "")]);
    let files = files_with(Ok(file.clone()));

    for input in [of_matroska(), SourceChapters::None] {
        assert_eq!(
            plan.of_output(&input, &files),
            OutputChapters::OfFile(&file)
        );
        let listed = vec![(0, "Start".to_owned()), (90_000_000_000, String::new())];
        assert_eq!(
            plan.listed_in_output(&input, &files),
            ListedChapters::Plain(listed)
        );
        let change = ChapterChange::OfFile {
            path: "list.txt".into(),
            chapters: Some(2),
        };
        assert_eq!(plan.change(&input, &files), Some(change));
        assert_eq!(plan.problems(&input, &files), []);
    }
}

/// A file that does not read is refused when the spec is validated, with
/// what its read said. So is a file that nothing read. Its change is
/// listed all the same, without a count
#[test]
fn a_chapter_file_that_was_not_read_is_refused_and_still_listed_as_a_change() {
    let mut probe = matroska_info(vec![video(0)]);
    probe.chapters = numbered_chapters(2);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.chapters = ChapterPlan::File("list.txt".into());
    let context = |read: Option<Result<ChapterFile, ChapterFileError>>| PlanContext {
        chapter_files: read.map(files_with).unwrap_or_default(),
        ..plan_context(&probe)
    };
    let refused = |reason: String| {
        Err(vec![SpecError::ChapterFileUnreadable {
            path: "list.txt".into(),
            reason,
        }])
    };

    let unread = context(None);
    assert_eq!(
        spec.validate(&unread),
        refused("the file was not read".to_owned())
    );
    let without_a_chapter = ChapterFileError::NoChapter;
    assert_eq!(
        spec.validate(&context(Some(Err(without_a_chapter.clone())))),
        refused(without_a_chapter.to_string())
    );

    let files = &unread.chapter_files;
    let change = ChapterChange::OfFile {
        path: "list.txt".into(),
        chapters: None,
    };
    assert_eq!(spec.chapters.change(&probe.chapters, files), Some(change));
    assert_eq!(
        spec.chapters.of_output(&probe.chapters, files),
        OutputChapters::OfInput
    );
}

/// An edit in place writes a chapter file's chapters, so a job with one
/// needs no remux
#[test]
fn a_job_takes_a_chapter_file_that_was_read_into_a_new_file_and_in_place() {
    let mut probe = matroska_info(vec![video(0)]);
    probe.chapters = numbered_chapters(2);
    let read = PlanContext {
        chapter_files: files_with(Ok(chapter_file(&[(0, "Start")]))),
        ..plan_context(&probe)
    };

    for destination in [Destination::new_file("out.mkv"), Destination::InPlace] {
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", destination);
        spec.chapters = ChapterPlan::File("list.txt".into());

        assert_eq!(spec.validate(&read), Ok(()));
    }
}

/// An edit in place writes a list of chapters, so a job with one needs no
/// remux
#[test]
fn a_job_in_place_takes_a_list_of_chapters() {
    let mut probe = matroska_info(vec![video(0)]);
    probe.chapters = numbered_chapters(2);
    let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::InPlace);

    spec.chapters = ChapterPlan::List(vec![row(1, 0, "One"), row(None, 5, "New")]);
    assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));

    // a list of the file's own chapters leaves the job nothing to do
    spec.chapters = ChapterPlan::List(vec![row(1, 0, "Chapter 01"), row(2, 60, "Chapter 02")]);
    assert_eq!(
        spec.validate(&plan_context(&probe)),
        Err(vec![SpecError::InPlaceNothingToDo])
    );
}

/// The names of `rows`, in the rows' order
fn names_of(rows: &[ChapterRow]) -> Vec<&str> {
    rows.iter().map(|row| row.name.as_str()).collect()
}

/// A mark starts a chapter. So none stands at the file's end, and a file
/// has the one at its start however short it is
#[test]
fn a_mark_stands_at_the_start_and_at_each_interval_before_the_files_end() {
    let minutes = |count: u64| Duration::from_secs(60 * count);
    let starts = |every: u32, length: Duration| {
        let marks = marks_every(NonZeroU32::new(every).unwrap(), length).unwrap();

        marks.iter().map(|row| row.start).collect::<Vec<_>>()
    };
    let three = [minutes(0), minutes(10), minutes(20)];

    assert_eq!(starts(10, minutes(25)), three);
    assert_eq!(starts(10, minutes(20)), three[..2]);
    assert_eq!(starts(10, minutes(20) + Duration::from_nanos(1)), three);
    assert_eq!(starts(10, minutes(3)), three[..1]);
    assert_eq!(starts(10, Duration::ZERO), three[..1]);
}

/// A probe of the output reads the names as numbered names
#[test]
fn marks_are_new_chapters_with_numbered_names() {
    let every_minute = NonZeroU32::new(1).unwrap();

    let marks = marks_every(every_minute, Duration::from_secs(150)).unwrap();

    assert_eq!(names_of(&marks), ["Chapter 01", "Chapter 02", "Chapter 03"]);
    assert!(marks.iter().all(|row| row.uid.is_none()));
    let names = ChapterNames::of(names_of(&marks).into_iter());
    assert_eq!(names, ChapterNames::Numbered);
}

/// A file whose length is wrong by far would ask for millions of marks
#[test]
fn no_more_marks_are_made_than_the_most() {
    let every_minute = NonZeroU32::new(1).unwrap();
    let longest = Duration::from_secs(60 * u64::from(MOST_MARKS));
    let count = |length| marks_every(every_minute, length).map(|marks| marks.len());

    assert_eq!(count(longest), Some(MOST_MARKS as usize));
    assert_eq!(count(longest + Duration::from_nanos(1)), None);
    assert_eq!(count(Duration::MAX), None);
}

/// The numbers follow the times, the order the chapters are written in.
/// Rows at one time keep their order
#[test]
fn numbered_names_follow_the_rows_times_and_change_nothing_else() {
    let mut rows = vec![
        row(7, 120, "Third"),
        row(None, 0, ""),
        row(9, 60, "Second"),
        row(None, 60, "Second too"),
    ];

    name_by_number(&mut rows);

    let numbered = [
        row(7, 120, "Chapter 04"),
        row(None, 0, "Chapter 01"),
        row(9, 60, "Chapter 02"),
        row(None, 60, "Chapter 03"),
    ];
    assert_eq!(rows, numbered);
}

#[test]
fn a_numbered_name_has_two_digits_and_more_past_99() {
    let mut rows: Vec<ChapterRow> = (0..100).map(|secs| row(None, secs, "")).collect();

    name_by_number(&mut rows);

    assert_eq!(rows[8].name, "Chapter 09");
    assert_eq!(rows[99].name, "Chapter 100");
}

#[test]
fn cleared_names_leave_each_row_without_a_name_and_change_nothing_else() {
    let mut rows = vec![row(7, 120, "Third"), row(None, 0, "")];

    clear_names(&mut rows);

    assert_eq!(rows, [row(7, 120, ""), row(None, 0, "")]);
}

/// An edit of the input's list starts from its rows, so a list of them
/// alone changes nothing
#[test]
fn the_rows_of_the_inputs_list_state_it_as_it_is() {
    let input = of_matroska();

    let rows = input.rows().unwrap();

    let stated = [row(71, 0, "One"), row(72, 60, "Two"), row(73, 120, "Three")];
    assert_eq!(rows, stated);
    let unchanged = ChapterPlan::List(rows).change(&input, &ChapterFiles::new());
    assert_eq!(unchanged, None);
    assert_eq!(without_uids().rows().unwrap()[1], row(None, 60, "Two"));
}

#[test]
fn chapters_that_are_no_plain_list_have_no_rows() {
    let other = SourceChapters::Other {
        editions: 2,
        chapters: 5,
    };

    assert_eq!(other.rows(), None);
    assert_eq!(SourceChapters::None.rows(), None);
}

/// A zero byte ends a name in a Matroska file (RFC 8794, 13), and a row
/// with one in its name is refused. So the row has the name a reader reads
#[test]
fn a_rows_name_ends_where_a_zero_byte_ends_the_chapters_name() {
    let input = SourceChapters::Plain(vec![chapter(71, 0, "One\0padding")]);

    let rows = input.rows().unwrap();

    assert_eq!(rows, [row(71, 0, "One")]);
    let problems = ChapterPlan::List(rows).problems(&input, &ChapterFiles::new());
    assert_eq!(problems, []);
}

/// A row of the list a person edits that changes nothing of its chapter
fn listed(index: usize, secs: u64, name: &str) -> EditedRow {
    EditedRow {
        index,
        start: Duration::from_secs(secs),
        name: name.to_owned(),
        renamed_from: None,
        moved_from: None,
    }
}

fn other_chapters() -> SourceChapters {
    SourceChapters::Other {
        editions: 2,
        chapters: 5,
    }
}

#[test]
fn the_rows_to_edit_are_the_inputs_plain_list_or_the_plans_list_in_time_order() {
    let input = of_matroska();
    let list = ChapterPlan::List(vec![row(73, 120, "Three"), row(None, 30, "New")]);

    let own = [
        listed(0, 0, "One"),
        listed(1, 60, "Two"),
        listed(2, 120, "Three"),
    ];
    assert_eq!(ChapterPlan::Keep.rows_to_edit(&input).unwrap(), own);
    // a row keeps its index in the plan's list wherever its time puts it
    let in_time = [listed(1, 30, "New"), listed(0, 120, "Three")];
    assert_eq!(list.rows_to_edit(&input).unwrap(), in_time);
    assert_eq!(list.rows_to_edit(&other_chapters()).unwrap(), in_time);
}

#[test]
fn dropped_chapters_and_a_file_without_chapters_are_an_empty_list_to_edit() {
    let none = SourceChapters::None;

    assert_eq!(ChapterPlan::Drop.rows_to_edit(&of_matroska()), Some(vec![]));
    assert_eq!(
        ChapterPlan::Drop.rows_to_edit(&other_chapters()),
        Some(vec![])
    );
    assert_eq!(ChapterPlan::Keep.rows_to_edit(&none), Some(vec![]));
}

#[test]
fn chapters_that_are_no_plain_list_and_a_chapter_files_chapters_are_no_list_to_edit() {
    let of_file = ChapterPlan::File("chapters.xml".into());

    assert_eq!(ChapterPlan::Keep.rows_to_edit(&other_chapters()), None);
    assert_eq!(of_file.rows_to_edit(&of_matroska()), None);
}

#[test]
fn a_rename_names_the_row_at_its_index_and_makes_the_plan_a_list() {
    let input = of_matroska();
    let mut plan = ChapterPlan::Keep;

    plan.rename(1, "Second".to_owned(), &input);

    let rows = vec![
        row(71, 0, "One"),
        row(72, 60, "Second"),
        row(73, 120, "Three"),
    ];
    assert_eq!(plan, ChapterPlan::List(rows));
    let change = plan.change(&input, &ChapterFiles::new());
    assert_eq!(change, edited(1, 0, 0, 0));
}

#[test]
fn an_edit_changes_nothing_where_the_list_has_no_row_at_its_index() {
    let of_file = ChapterPlan::File("chapters.xml".into());
    let plans = [
        (ChapterPlan::Keep, of_matroska(), 3),
        (ChapterPlan::List(vec![row(71, 0, "One")]), of_matroska(), 1),
        (ChapterPlan::Keep, other_chapters(), 0),
        (ChapterPlan::Keep, SourceChapters::None, 0),
        (ChapterPlan::Drop, of_matroska(), 0),
        (of_file, of_matroska(), 0),
    ];

    for (plan, input, index) in plans {
        let mut renamed = plan.clone();
        renamed.rename(index, "Name".to_owned(), &input);
        let mut moved = plan.clone();
        moved.move_row(index, Duration::from_secs(7), &input);
        let mut removed = plan.clone();
        removed.remove_row(index, &input);

        assert_eq!(renamed, plan);
        assert_eq!(moved, plan);
        assert_eq!(removed, plan);
    }
}

/// A plan that keeps the input's chapters stays as it is, so that a name
/// typed as it was is no edit
#[test]
fn an_edit_that_leaves_its_row_as_it_was_leaves_the_plan_as_it_was() {
    let input = of_matroska();
    let mut plan = ChapterPlan::Keep;

    plan.rename(1, "Two".to_owned(), &input);
    plan.move_row(1, Duration::from_secs(60), &input);

    assert_eq!(plan, ChapterPlan::Keep);
}

#[test]
fn a_renamed_row_says_the_name_the_input_has_for_its_chapter() {
    let input = of_matroska();
    let rows = vec![
        row(None, 30, "New"),
        row(73, 120, "Three"),
        row(71, 0, "One"),
    ];
    let mut plan = ChapterPlan::List(rows);

    plan.rename(1, "Last".to_owned(), &input);

    // a new chapter has no name in the input
    let last = EditedRow {
        renamed_from: Some("Three".to_owned()),
        ..listed(1, 120, "Last")
    };
    let rows = [listed(2, 0, "One"), listed(0, 30, "New"), last];
    assert_eq!(plan.rows_to_edit(&input).unwrap(), rows);

    plan.rename(1, "Three".to_owned(), &input);

    let rows = [
        listed(2, 0, "One"),
        listed(0, 30, "New"),
        listed(1, 120, "Three"),
    ];
    assert_eq!(plan.rows_to_edit(&input).unwrap(), rows);
}

#[test]
fn a_renamed_row_without_a_uid_is_the_chapter_at_its_time() {
    let input = without_uids();
    let mut plan = ChapterPlan::Keep;

    plan.rename(1, "Second".to_owned(), &input);

    let second = EditedRow {
        renamed_from: Some("Two".to_owned()),
        ..listed(1, 60, "Second")
    };
    let rows = [listed(0, 0, "One"), second, listed(2, 120, "Three")];
    assert_eq!(plan.rows_to_edit(&input).unwrap(), rows);
}

/// A row has the name a reader reads, which ends at a zero byte. So a row
/// that states such a name gives its chapter no other name
#[test]
fn a_row_that_states_a_name_up_to_its_zero_byte_does_not_rename_the_chapter() {
    let padded = chapter(71, 0, "One\0padding");
    let input = SourceChapters::Plain(vec![padded, chapter(72, 60, "Two")]);
    let mut plan = ChapterPlan::Keep;

    plan.rename(1, "Second".to_owned(), &input);

    let change = plan.change(&input, &ChapterFiles::new());
    assert_eq!(change, edited(1, 0, 0, 0));
    assert_eq!(plan.rows_to_edit(&input).unwrap()[0], listed(0, 0, "One"));

    plan.rename(1, "Two".to_owned(), &input);

    assert_eq!(plan.change(&input, &ChapterFiles::new()), None);
}

#[test]
fn a_moved_row_goes_to_its_place_in_time_and_says_where_its_chapter_starts_in_the_input() {
    let input = of_matroska();
    let mut plan = ChapterPlan::Keep;

    plan.move_row(0, Duration::from_secs(90), &input);

    let moved = EditedRow {
        moved_from: Some(Duration::ZERO),
        ..listed(0, 90, "One")
    };
    let rows = [listed(1, 60, "Two"), moved, listed(2, 120, "Three")];
    assert_eq!(plan.rows_to_edit(&input).unwrap(), rows);
    let change = plan.change(&input, &ChapterFiles::new());
    assert_eq!(change, edited(0, 1, 0, 0));

    plan.move_row(0, Duration::ZERO, &input);

    assert_eq!(plan.change(&input, &ChapterFiles::new()), None);
}

#[test]
fn a_typed_time_moves_its_row_and_a_text_that_states_no_time_moves_none() {
    let input = of_matroska();
    let start_typed = |typed: &str| {
        let mut plan = ChapterPlan::Keep;
        plan.move_row_to_typed(1, typed, &input);
        let rows = plan.rows_to_edit(&input).unwrap();

        rows.iter().find(|row| row.index == 1).unwrap().start
    };

    assert_eq!(start_typed("0:01:30.5"), Duration::from_millis(90_500));
    assert_eq!(start_typed("1:02:03"), Duration::from_secs(3723));
    assert_eq!(start_typed("1:15"), Duration::from_secs(75));
    assert_eq!(start_typed("0:00:59,250"), Duration::from_millis(59_250));

    for no_time in ["", "soon", "90", "0:61:00", "1:2:3:4", "-0:00:10"] {
        let mut plan = ChapterPlan::Keep;
        plan.move_row_to_typed(1, no_time, &input);

        assert_eq!(plan, ChapterPlan::Keep, "{no_time:?}");
    }
}

/// A row shows its time cut to the millisecond. The time typed as it is
/// shown would otherwise move a chapter by the part that was cut
#[test]
fn a_typed_time_that_is_the_time_the_row_shows_keeps_the_rows_finer_start() {
    let finer = SourceChapter {
        uid: Some(71),
        nanos: 5_041_708_333,
        name: "One".to_owned(),
    };
    let input = SourceChapters::Plain(vec![finer]);
    let mut plan = ChapterPlan::Keep;

    plan.move_row_to_typed(0, "0:00:05.041", &input);

    assert_eq!(plan, ChapterPlan::Keep);

    plan.move_row_to_typed(0, "0:00:05.0417", &input);

    let start = plan.rows_to_edit(&input).unwrap()[0].start;
    assert_eq!(start, Duration::from_nanos(5_041_700_000));
}

#[test]
fn a_new_row_starts_a_minute_after_the_lists_last_chapter_and_has_no_name() {
    let input = of_matroska();
    let mut plan = ChapterPlan::List(vec![row(73, 120, "Three"), row(71, 0, "One")]);

    let index = plan.add_row(&input);

    assert_eq!(index, Some(2));
    let rows = vec![row(73, 120, "Three"), row(71, 0, "One"), row(None, 180, "")];
    assert_eq!(plan, ChapterPlan::List(rows));
    let change = plan.change(&input, &ChapterFiles::new());
    assert_eq!(change, edited(0, 0, 1, 1));
}

#[test]
fn a_new_row_of_a_list_without_a_chapter_starts_at_the_files_start() {
    let first = Some(vec![listed(0, 0, "")]);
    let plans = [
        (ChapterPlan::Keep, SourceChapters::None),
        (ChapterPlan::Drop, of_matroska()),
        (ChapterPlan::Drop, other_chapters()),
        (ChapterPlan::List(Vec::new()), of_matroska()),
    ];

    for (mut plan, input) in plans {
        let index = plan.add_row(&input);

        assert_eq!(index, Some(0));
        // the chapter of the input at the file's start is another chapter
        let rows = plan.rows_to_edit(&SourceChapters::None);
        assert_eq!(rows, first);
    }
}

#[test]
fn no_row_is_added_to_chapters_that_are_no_list_to_edit() {
    let of_file = ChapterPlan::File("chapters.xml".into());

    for (plan, input) in [
        (ChapterPlan::Keep, other_chapters()),
        (of_file, of_matroska()),
    ] {
        let mut added = plan.clone();

        assert_eq!(added.add_row(&input), None);
        assert_eq!(added, plan);
    }
}

#[test]
fn a_removed_row_goes_and_the_rows_after_it_are_named_by_an_index_one_lower() {
    let input = of_matroska();
    let mut plan = ChapterPlan::Keep;

    plan.remove_row(1, &input);

    let rows = [listed(0, 0, "One"), listed(1, 120, "Three")];
    assert_eq!(plan.rows_to_edit(&input).unwrap(), rows);
    let change = plan.change(&input, &ChapterFiles::new());
    assert_eq!(change, edited(0, 0, 0, 1));
}

#[test]
fn a_list_whose_last_row_is_removed_drops_the_inputs_chapters() {
    let input = SourceChapters::Plain(vec![chapter(71, 0, "One")]);
    let mut plan = ChapterPlan::Keep;

    plan.remove_row(0, &input);

    assert_eq!(plan.rows_to_edit(&input), Some(vec![]));
    let change = plan.change(&input, &ChapterFiles::new());
    assert_eq!(change, Some(ChapterChange::Dropped));
}

#[test]
fn the_lists_names_are_numbered_in_the_order_of_the_rows_times() {
    let input = of_matroska();
    let mut plan = ChapterPlan::List(vec![
        row(73, 120, "Three"),
        row(None, 30, ""),
        row(71, 0, "One"),
    ]);

    plan.number_names(&input);

    let rows = vec![
        row(73, 120, "Chapter 03"),
        row(None, 30, "Chapter 02"),
        row(71, 0, "Chapter 01"),
    ];
    assert_eq!(plan, ChapterPlan::List(rows));
}

#[test]
fn the_lists_names_are_cleared_and_each_row_stays_its_chapter() {
    let input = of_matroska();
    let mut plan = ChapterPlan::Keep;

    plan.clear_names(&input);

    let rows = vec![row(71, 0, ""), row(72, 60, ""), row(73, 120, "")];
    assert_eq!(plan, ChapterPlan::List(rows));
    let change = plan.change(&input, &ChapterFiles::new());
    assert_eq!(change, edited(3, 0, 0, 0));
}

/// So a control that numbers or clears the names can tell that it has
/// nothing to do
#[test]
fn names_that_are_as_asked_for_leave_the_plan_as_it_was() {
    let numbered = numbered_chapters(3);
    let without_names = SourceChapters::Plain(vec![chapter(71, 0, ""), chapter(72, 60, "")]);
    let mut plan = ChapterPlan::Keep;

    plan.number_names(&numbered);
    plan.clear_names(&without_names);
    plan.number_names(&SourceChapters::None);

    assert_eq!(plan, ChapterPlan::Keep);
}

#[test]
fn no_names_are_numbered_or_cleared_in_chapters_that_are_no_list_to_edit() {
    let of_file = ChapterPlan::File("chapters.xml".into());

    for (plan, input) in [
        (ChapterPlan::Keep, other_chapters()),
        (of_file, of_matroska()),
    ] {
        let mut numbered = plan.clone();
        numbered.number_names(&input);
        let mut cleared = plan.clone();
        cleared.clear_names(&input);

        assert_eq!(numbered, plan);
        assert_eq!(cleared, plan);
    }
}

/// The plain list a chapter file holds, with the UIDs its read drew
fn listed_of(file: &ChapterFile) -> Vec<SourceChapter> {
    match file.listed() {
        SourceChapters::Plain(list) => list,
        other => panic!("the file holds no plain list: {other:?}"),
    }
}

#[test]
fn an_imported_plain_list_is_the_list_to_edit_and_a_row_with_a_uid_of_the_input_is_its_chapter() {
    let file = chapter_file(&[(0, "Start"), (90, "Middle"), (200, "End")]);
    let of_file = listed_of(&file);
    // the file's first chapter under another name, and a chapter the file
    // does not state
    let input = SourceChapters::Plain(vec![
        chapter(of_file[0].uid, 0, "One"),
        chapter(72, 60, "Two"),
    ]);

    let plan = ChapterPlan::of_imported(Path::new("list.xml"), &file, &input);

    let rows = vec![
        row(of_file[0].uid, 0, "Start"),
        row(None, 90, "Middle"),
        row(None, 200, "End"),
    ];
    assert_eq!(plan, ChapterPlan::List(rows));
    assert_eq!(plan.problems(&input, &ChapterFiles::new()), []);
    let change = plan.change(&input, &ChapterFiles::new());
    assert_eq!(change, edited(1, 0, 2, 1));
}

#[test]
fn an_imported_file_that_states_the_inputs_own_list_changes_nothing() {
    let file = chapter_file(&[(0, "One"), (60, "Two")]);
    let input = SourceChapters::Plain(listed_of(&file));

    let plan = ChapterPlan::of_imported(Path::new("list.xml"), &file, &input);

    assert_eq!(plan.change(&input, &ChapterFiles::new()), None);
}

#[test]
fn imported_chapters_that_are_no_plain_list_stay_the_files() {
    let file = chapter_file_of_two_editions();

    let plan = ChapterPlan::of_imported(Path::new("list.xml"), &file, &of_matroska());

    assert_eq!(plan, ChapterPlan::File("list.xml".into()));
}
