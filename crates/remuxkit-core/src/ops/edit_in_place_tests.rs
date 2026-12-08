use std::time::Duration;

use muxkit::ChapterEdit;

use super::Step;
use super::edit_in_place::editing;
use crate::plan::PlanContext;
use crate::spec::{ChapterPlan, ChapterRow, Destination, RemuxSpec};
use crate::testing::{audio, chapter_file, matroska_info, numbered_chapters, plan_context, video};

/// A chapter file's chapters are written as they were read, the UIDs the
/// read drew among them
#[test]
fn an_edit_in_place_writes_the_chapters_a_plans_chapter_file_states() {
    let mut probe = matroska_info(vec![video(0), audio(1)]);
    probe.chapters = numbered_chapters(2);
    let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::InPlace);
    spec.chapters = ChapterPlan::File("list.txt".into());
    let of_file = chapter_file(&[(0, "Start"), (90, "End")]);
    let context = PlanContext {
        chapter_files: [("list.txt".into(), Ok(of_file.clone()))].into(),
        ..plan_context(&probe)
    };

    let Step::EditInPlace(edit) = editing(&spec, &context).step else {
        panic!("a job in place is an edit in place");
    };

    assert_eq!(edit.edits.chapters, ChapterEdit::Element(of_file.chapters));
}

/// The edit is given what `ChapterPlan::of_output` says the output holds.
/// A list without a row holds none, and a list that states the file's own
/// chapters holds them as they are
#[test]
fn an_edit_in_place_writes_a_plans_list_of_chapters_unless_it_states_the_files_own() {
    let mut probe = matroska_info(vec![video(0), audio(1)]);
    probe.chapters = numbered_chapters(2);
    let edited = |plan: ChapterPlan| {
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::InPlace);
        spec.chapters = plan;
        let Step::EditInPlace(edit) = editing(&spec, &plan_context(&probe)).step else {
            panic!("a job in place is an edit in place");
        };

        edit.edits.chapters
    };
    let row = |uid: Option<u64>, secs: u64, name: &str| ChapterRow {
        uid,
        start: Duration::from_secs(secs),
        name: name.to_owned(),
    };

    assert_eq!(edited(ChapterPlan::Keep), ChapterEdit::Keep);
    assert_eq!(edited(ChapterPlan::Drop), ChapterEdit::Drop);
    assert_eq!(edited(ChapterPlan::List(Vec::new())), ChapterEdit::Drop);

    let own = vec![
        row(Some(1), 0, "Chapter 01"),
        row(Some(2), 60, "Chapter 02"),
    ];
    assert_eq!(edited(ChapterPlan::List(own)), ChapterEdit::Keep);

    let list = vec![row(Some(1), 0, "Start"), row(None, 30, "New")];
    assert_eq!(
        edited(ChapterPlan::List(list.clone())),
        ChapterEdit::List(list)
    );
}
