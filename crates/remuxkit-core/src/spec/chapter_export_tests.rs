use super::{ChapterPlan, Destination, ExtractRef, Extraction, RemuxSpec, SpecError};
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, SourceChapters};
use crate::testing::{chapter_file, matroska_info, numbered_chapters, plan_context, video};

/// A Matroska file with two chapters
fn with_chapters() -> MediaInfo {
    let mut probe = matroska_info(vec![video(0)]);
    probe.chapters = numbered_chapters(2);

    probe
}

/// What validation says of a job that leaves `probe` as it is and extracts
/// its chapters into `path`
fn extracting_into(probe: &MediaInfo, path: &str) -> Result<(), Vec<SpecError>> {
    let mut spec = RemuxSpec::keeping_all_to(probe, "in.mkv", Destination::Untouched);
    spec.extracts.push(Extraction::chapters(path));

    spec.validate(&plan_context(probe))
}

#[test]
fn the_chapters_of_a_file_are_extracted_into_xml_or_text() {
    assert_eq!(extracting_into(&with_chapters(), "list.xml"), Ok(()));
    assert_eq!(extracting_into(&with_chapters(), "list.txt"), Ok(()));
}

/// A chapter file without a chapter is none. So the job is refused where
/// the input has no chapters, and where the output is to hold none
#[test]
fn chapters_are_not_extracted_where_there_are_none() {
    let bare = matroska_info(vec![video(0)]);
    assert_eq!(
        extracting_into(&bare, "list.xml"),
        Err(vec![SpecError::NoChaptersToExtract])
    );

    let probe = with_chapters();
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.chapters = ChapterPlan::Drop;
    spec.extracts.push(Extraction::chapters("list.xml"));
    assert_eq!(
        spec.validate(&plan_context(&probe)),
        Err(vec![SpecError::NoChaptersToExtract])
    );
}

/// The text format states a time and a name for each chapter of one list
#[test]
fn chapters_that_are_no_plain_list_are_extracted_into_xml_alone() {
    let mut probe = with_chapters();
    probe.chapters = SourceChapters::Other {
        editions: 2,
        chapters: 5,
    };

    assert_eq!(extracting_into(&probe, "list.xml"), Ok(()));
    assert_eq!(
        extracting_into(&probe, "list.txt"),
        Err(vec![SpecError::ChaptersNotPlainForText {
            path: "list.txt".into()
        }])
    );
}

/// The chapter file holds what the output holds, so it is judged by the
/// plan: a list of rows in place of chapters that are no plain list goes
/// into text
#[test]
fn the_chapters_a_job_extracts_are_those_of_its_output() {
    let mut probe = with_chapters();
    probe.chapters = SourceChapters::Other {
        editions: 2,
        chapters: 5,
    };
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.extracts.push(Extraction::chapters("list.txt"));
    let of_file = chapter_file(&[(0, "Start"), (90, "End")]);
    let context = PlanContext {
        chapter_files: [("new.txt".into(), Ok(of_file))].into(),
        ..plan_context(&probe)
    };

    spec.chapters = ChapterPlan::File("new.txt".into());

    assert_eq!(spec.validate(&context), Ok(()));
}

#[test]
fn the_chapters_are_extracted_once_and_not_over_the_chapter_file_the_job_reads() {
    let probe = with_chapters();
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.extracts.push(Extraction::chapters("list.xml"));
    spec.extracts.push(Extraction::chapters("again.txt"));
    assert_eq!(
        spec.validate(&plan_context(&probe)),
        Err(vec![SpecError::DuplicateExtraction {
            subject: ExtractRef::Chapters
        }])
    );

    spec.extracts.pop();
    spec.chapters = ChapterPlan::File("list.xml".into());
    let of_file = chapter_file(&[(0, "Start")]);
    let context = PlanContext {
        chapter_files: [("list.xml".into(), Ok(of_file))].into(),
        ..plan_context(&probe)
    };
    assert_eq!(
        spec.validate(&context),
        Err(vec![SpecError::ExtractPathClash {
            path: "list.xml".into()
        }])
    );
}
