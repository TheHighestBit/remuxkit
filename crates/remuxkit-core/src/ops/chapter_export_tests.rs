use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::testing::{Element, matroska, track_entry};
use muxkit::{ChapterRow, ChapterShape, Chapters, id};

use super::chapter_export::{ChapterExport, ExportedChapters, check, write};
use super::extract::chapters_path;
use super::graph::{Graph, Node, anchor};
use super::{Step, compile};
use crate::chapter_file::{ChapterFile, ChapterFileFormat, read};
use crate::probe::{MediaInfo, SourceChapter, SourceChapters};
use crate::spec::{ChapterPlan, Destination, Extraction, RemuxSpec};
use crate::testing::{
    audio, chapter_file, info, matroska_info, numbered_chapters, plan_context, video,
};

fn row(uid: Option<u64>, millis: u64, name: &str) -> ChapterRow {
    ChapterRow {
        uid,
        start: Duration::from_millis(millis),
        name: name.to_owned(),
    }
}

/// A Matroska file of one track that holds `chapters`
fn matroska_with(chapters: Option<&Chapters>) -> Vec<u8> {
    let info = vec![
        Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
        Element::Data(id::MUXING_APP, b"test".to_vec()),
        Element::Data(id::WRITING_APP, b"test".to_vec()),
    ];
    let mut segment = vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![track_entry(1, 101, Vec::new())]),
    ];
    let chapters = chapters.map(|chapters| Element::Data(id::CHAPTERS, chapters.data().to_vec()));
    segment.extend(chapters);

    matroska(segment)
}

fn export_of(chapters: ExportedChapters, path: &Path) -> ChapterExport {
    ChapterExport {
        chapters,
        path: path.to_owned(),
        format: ChapterFileFormat::written_at(path),
    }
}

/// The time in milliseconds and the name of each chapter of a plain list
fn times_and_names(chapters: &Chapters) -> Vec<(u128, String)> {
    let ChapterShape::Plain(list) = chapters.shape() else {
        panic!("no plain list: {:?}", chapters.shape());
    };
    let list = list.into_iter();

    list.map(|chapter| (chapter.start.as_millis(), chapter.name))
        .collect()
}

/// The job of `spec` over `probe`
fn compiled(spec: &RemuxSpec, probe: &MediaInfo) -> Graph {
    compile(spec, &plan_context(probe), anchor(spec)).unwrap()
}

/// The steps of `graph` in the order they run
fn steps_of(graph: &Graph) -> Vec<&Node> {
    let order = graph.order().unwrap().into_iter();

    order.map(|ix| &graph[ix]).collect()
}

/// A chapter file holds the chapters its Matroska file has when the file
/// is written, the UIDs among them. So a job reads it out of the file it
/// has just made
#[test]
fn a_chapter_file_holds_the_chapters_its_matroska_file_holds_then() {
    let dir = tempfile::tempdir().unwrap();
    let (file, list) = (dir.path().join("in.mkv"), dir.path().join("list.xml"));
    let rows = [row(None, 0, "Start"), row(None, 90_500, "End")];
    let first = Chapters::of_rows(None, &rows).unwrap();
    let export = export_of(ExportedChapters::OfMatroska(file.clone()), &list);

    std::fs::write(&file, matroska_with(Some(&first))).unwrap();
    assert_eq!(write(&export).unwrap(), None);
    assert_eq!(read(&list).unwrap().chapters, first);

    let second = Chapters::of_rows(None, &[row(None, 5000, "Only")]).unwrap();
    std::fs::write(&file, matroska_with(Some(&second))).unwrap();
    assert_eq!(write(&export).unwrap(), None);
    assert_eq!(read(&list).unwrap().chapters, second);
}

#[test]
fn a_text_chapter_file_states_the_times_and_the_names_of_a_plain_list() {
    let dir = tempfile::tempdir().unwrap();
    let (file, list) = (dir.path().join("in.mkv"), dir.path().join("list.txt"));
    let rows = [row(None, 0, "Start"), row(None, 90_500, "End")];
    let chapters = Chapters::of_rows(None, &rows).unwrap();
    std::fs::write(&file, matroska_with(Some(&chapters))).unwrap();

    let unwritten = write(&export_of(ExportedChapters::OfMatroska(file), &list)).unwrap();

    assert_eq!(unwritten, None);
    let two_lines_each = "CHAPTER01=00:00:00.000\nCHAPTER01NAME=Start\n\
                          CHAPTER02=00:01:30.500\nCHAPTER02NAME=End\n";
    assert_eq!(std::fs::read_to_string(&list).unwrap(), two_lines_each);
}

/// A file that is not Matroska gives its chapters no UID, so they are
/// written as new chapters, each with a UID of its own
#[test]
fn chapters_a_probe_listed_are_written_as_chapters_with_new_uids() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list.xml");
    let rows = vec![row(None, 0, "Start"), row(None, 90_500, "End")];

    let unwritten = write(&export_of(ExportedChapters::Listed(rows), &list)).unwrap();

    assert_eq!(unwritten, None);
    let read = read(&list).unwrap().chapters;
    let expected = [(0, "Start".to_owned()), (90_500, "End".to_owned())];
    assert_eq!(times_and_names(&read), expected);
    let ChapterShape::Plain(chapters) = read.shape() else {
        unreachable!()
    };
    assert!(chapters[0].uid != 0 && chapters[0].uid != chapters[1].uid);
}

/// Validation refuses both before the job, by the probe of its input. A
/// file that is then not what the plan foretold fails no job: the step
/// says why it wrote nothing
#[test]
fn nothing_is_written_of_no_chapters_or_of_chapters_the_text_format_cannot_state() {
    let dir = tempfile::tempdir().unwrap();
    let (file, list) = (dir.path().join("in.mkv"), dir.path().join("list.txt"));
    let of_file = || export_of(ExportedChapters::OfMatroska(file.clone()), &list);

    std::fs::write(&file, matroska_with(None)).unwrap();
    assert!(write(&of_file()).unwrap().is_some());
    let none_listed = export_of(ExportedChapters::Listed(Vec::new()), &list);
    assert!(write(&none_listed).unwrap().is_some());

    let atom = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(id::CHAPTER_UID, 1),
            Element::uint(id::CHAPTER_TIME_START, 0),
        ],
    );
    let edition = Element::Master(id::EDITION_ENTRY, vec![atom]);
    let two_editions = Element::Master(id::CHAPTERS, vec![edition.clone(), edition]);
    let two_editions = Chapters::from_source(&two_editions.data()).unwrap();
    std::fs::write(&file, matroska_with(Some(&two_editions))).unwrap();
    assert!(write(&of_file()).unwrap().is_some());

    assert!(!list.exists());
}

/// The chapter file holds what the output holds, so its step runs once
/// the new file is written and reads that file
#[test]
fn a_job_that_writes_a_new_file_reads_its_chapter_file_out_of_that_file() {
    let mut probe = matroska_info(vec![video(0), audio(1)]);
    probe.chapters = numbered_chapters(2);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.chapters = ChapterPlan::List(vec![row(Some(1), 0, "Start"), row(None, 30_000, "New")]);
    spec.extracts.push(Extraction::chapters("list.xml"));

    let graph = compiled(&spec, &probe);

    let [mux, last] = &steps_of(&graph)[..] else {
        panic!("a mux, then the chapter file");
    };
    assert!(matches!(mux.step, Step::Mux(_)));
    let Step::ExportChapters(export) = &last.step else {
        panic!("the chapter file is written last");
    };
    let of_output = ExportedChapters::OfMatroska("out.mkv".into());
    assert_eq!(**export, export_of(of_output, Path::new("list.xml")));
    assert_eq!(last.writes, [PathBuf::from("list.xml")]);
}

/// A job that only extracts has no output, and its chapter file holds the
/// input's chapters. A file that is not Matroska has the chapters its
/// probe lists
#[test]
fn a_job_that_leaves_its_input_as_it_is_writes_the_inputs_chapters() {
    let mut of_matroska = matroska_info(vec![video(0)]);
    of_matroska.chapters = numbered_chapters(2);
    let mut of_another = info(vec![video(0)]);
    of_another.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    of_another.chapters = SourceChapters::Plain(vec![SourceChapter {
        uid: None,
        nanos: 1_500_000_000,
        name: "Late".to_owned(),
    }]);
    let exported = |probe: &MediaInfo| {
        let mut spec = RemuxSpec::keeping_all_to(probe, "in.file", Destination::Untouched);
        spec.extracts.push(Extraction::chapters("list.xml"));
        let graph = compiled(&spec, probe);
        let [only] = &steps_of(&graph)[..] else {
            panic!("the chapter file is the job's one step");
        };
        let Step::ExportChapters(export) = &only.step else {
            panic!("the chapter file is the job's one step");
        };

        export.chapters.clone()
    };

    let of_input = ExportedChapters::OfMatroska("in.file".into());
    assert_eq!(exported(&of_matroska), of_input);
    let listed = ExportedChapters::Listed(vec![row(None, 1500, "Late")]);
    assert_eq!(exported(&of_another), listed);
}

/// No cancel stops an edit in place. A step after it could be cancelled,
/// and the job would then report an edit it made as not made. So the edit
/// writes the chapter file itself, of the file as it has edited it
#[test]
fn an_edit_in_place_writes_the_chapter_file_itself() {
    let mut probe = matroska_info(vec![video(0), audio(1)]);
    probe.chapters = numbered_chapters(2);
    let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::InPlace);
    spec.chapters = ChapterPlan::List(vec![row(Some(1), 0, "Start")]);
    spec.extracts.push(Extraction::chapters("list.txt"));

    let graph = compiled(&spec, &probe);

    let [only] = &steps_of(&graph)[..] else {
        panic!("the edit is the job's one step");
    };
    let Step::EditInPlace(edit) = &only.step else {
        panic!("the edit is the job's one step");
    };
    let of_edited = ExportedChapters::OfMatroska("in.mkv".into());
    let expected = export_of(of_edited, Path::new("list.txt"));
    assert_eq!(edit.chapter_export, Some(expected));
    assert_eq!(only.writes, [PathBuf::from("list.txt")]);
}

/// A chapter file is held as the output's chapters are: an XML file by its
/// times and its names
#[test]
fn an_xml_chapter_file_is_held_to_the_times_and_the_names_of_the_plan() {
    let mut probe = matroska_info(vec![video(0)]);
    probe.chapters = numbered_chapters(2);
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
    spec.extracts.push(Extraction::chapters("list.xml"));
    let context = plan_context(&probe);
    let held = |read| check(&spec, &context, "list.xml", ChapterFileFormat::Xml, read);

    let as_planned = chapter_file(&[(0, "Chapter 01"), (60, "Chapter 02")]);
    assert_eq!(held(Ok(as_planned)), None);

    let renamed = held(Ok(chapter_file(&[(0, "Chapter 01"), (60, "Another")]))).unwrap();
    assert_eq!(renamed.field, "extracted list.xml: chapter 2");
    assert!(renamed.expected.contains("Chapter 02") && renamed.actual.contains("Another"));
    let one_fewer = held(Ok(chapter_file(&[(0, "Chapter 01")]))).unwrap();
    let counts = (one_fewer.expected.as_str(), one_fewer.actual.as_str());
    assert_eq!(counts, ("2", "1"));
    let unread = held(Err("(empty)")).unwrap();
    assert_eq!(unread.field, "extracted list.xml");
    assert_eq!(unread.actual, "(empty)");
}

/// The text format states a time to the millisecond and trims a name, so
/// a text file is held by its times alone, each cut to the millisecond
#[test]
fn a_text_chapter_file_is_held_to_the_times_of_the_plan_cut_to_the_millisecond() {
    let mut probe = matroska_info(vec![video(0)]);
    probe.chapters = SourceChapters::Plain(vec![
        SourceChapter {
            uid: Some(1),
            nanos: 1_000_999_999,
            name: " Spaced ".to_owned(),
        },
        SourceChapter {
            uid: Some(2),
            nanos: 60_000_000_000,
            name: String::new(),
        },
    ]);
    let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
    spec.extracts.push(Extraction::chapters("list.txt"));
    let context = plan_context(&probe);
    let held = |times: [u64; 2]| {
        let rows = times.map(|millis| row(None, millis, "Spaced"));
        let chapters = Chapters::of_rows(None, &rows).unwrap();
        let read = Ok(ChapterFile { chapters });

        check(&spec, &context, "list.txt", ChapterFileFormat::Text, read)
    };

    assert_eq!(held([1000, 60_000]), None);
    assert!(held([1001, 60_000]).is_some());
}

#[test]
fn the_chapter_file_is_named_after_the_input_unless_the_job_has_that_name() {
    let probe = matroska_info(vec![video(0)]);
    let mut spec = RemuxSpec::keeping_all(&probe, "films/in.mkv", "out/out.mkv");
    let dir = Path::new("films");

    assert_eq!(chapters_path(&spec, dir), dir.join("in.chapters.xml"));

    spec.chapters = ChapterPlan::File(dir.join("in.chapters.xml"));
    assert_eq!(
        chapters_path(&spec, dir),
        dir.join("in.export.chapters.xml")
    );
}
