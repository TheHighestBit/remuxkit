use std::time::Duration;

use super::chapter_check::check;
use crate::chapter_file::ChapterFiles;
use crate::job::Divergence;
use crate::probe::{MediaInfo, SourceChapter, SourceChapters};
use crate::spec::{ChapterPlan, ChapterRow, RemuxSpec};
use crate::testing::{audio, chapter_file, info, matroska_info, numbered_chapters, video};

fn row(uid: impl Into<Option<u64>>, secs: u64, name: &str) -> ChapterRow {
    ChapterRow {
        uid: uid.into(),
        start: Duration::from_secs(secs),
        name: name.to_owned(),
    }
}

/// A plain list as a probe of an output gives it. Each chapter has a UID
/// of the output's own
fn listed(chapters: &[(u64, &str)]) -> SourceChapters {
    let chapters = chapters
        .iter()
        .enumerate()
        .map(|(place, (secs, name))| SourceChapter {
            uid: Some(900 + place as u64),
            nanos: secs * 1_000_000_000,
            name: (*name).to_owned(),
        });

    SourceChapters::Plain(chapters.collect())
}

/// A Matroska file with `chapters`
fn film(chapters: SourceChapters) -> MediaInfo {
    let mut film = matroska_info(vec![video(0), audio(1)]);
    film.chapters = chapters;

    film
}

/// What verify finds of the chapters of an output that holds `output`,
/// written by `plan` from `input`
fn found(plan: ChapterPlan, input: &MediaInfo, output: SourceChapters) -> Option<Divergence> {
    let mut spec = RemuxSpec::keeping_all(input, "in.mkv", "out.mkv");
    spec.chapters = plan;

    check(&spec, input, &film(output), &ChapterFiles::new())
}

/// The field of what verify finds
fn field(found: Option<Divergence>) -> Option<String> {
    found.map(|divergence| divergence.field)
}

/// A chapter file's chapters take the place of the input's, so the output
/// is held to what the file states
#[test]
fn the_chapters_of_a_chapter_file_are_held_by_their_times_and_their_names() {
    let input = film(numbered_chapters(3));
    let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
    spec.chapters = ChapterPlan::File("list.txt".into());
    let of_file = chapter_file(&[(0, "Start"), (90, "End")]);
    let files: ChapterFiles = [("list.txt".into(), Ok(of_file))].into();
    let found = |output: SourceChapters| check(&spec, &input, &film(output), &files);

    assert_eq!(found(listed(&[(0, "Start"), (90, "End")])), None);
    assert_eq!(
        field(found(listed(&[(0, "Start"), (91, "End")]))).as_deref(),
        Some("chapter 2")
    );
    assert_eq!(
        field(found(numbered_chapters(3))).as_deref(),
        Some("chapters")
    );
}

#[test]
fn a_written_list_is_held_by_the_times_and_the_names_of_its_rows_in_time_order() {
    let input = film(numbered_chapters(3));
    let plan = || {
        ChapterPlan::List(vec![
            row(3, 120, "The end"),
            row(1, 0, "Chapter 01"),
            row(None, 90, "New"),
        ])
    };

    let written = listed(&[(0, "Chapter 01"), (90, "New"), (120, "The end")]);
    assert_eq!(found(plan(), &input, written), None);

    let renamed = listed(&[(0, "Chapter 01"), (90, "Old"), (120, "The end")]);
    assert_eq!(
        field(found(plan(), &input, renamed)).as_deref(),
        Some("chapter 2")
    );

    let moved = listed(&[(0, "Chapter 01"), (90, "New"), (121, "The end")]);
    assert_eq!(
        field(found(plan(), &input, moved)).as_deref(),
        Some("chapter 3")
    );

    let short = listed(&[(0, "Chapter 01"), (90, "New")]);
    assert_eq!(
        field(found(plan(), &input, short)).as_deref(),
        Some("chapters")
    );

    let kept = found(plan(), &input, numbered_chapters(3));
    assert!(kept.is_some());

    assert!(found(plan(), &input, SourceChapters::None).is_some());
}

#[test]
fn dropped_chapters_are_held_to_be_gone() {
    let input = film(numbered_chapters(3));

    for plan in [ChapterPlan::Drop, ChapterPlan::List(Vec::new())] {
        assert_eq!(found(plan.clone(), &input, SourceChapters::None), None);

        let still_there = found(plan, &input, numbered_chapters(3));
        assert_eq!(field(still_there).as_deref(), Some("chapters"));
    }
}

#[test]
fn kept_chapters_that_are_a_plain_list_are_held_by_their_times_and_names() {
    let input = film(numbered_chapters(3));
    let own = || {
        vec![
            row(1, 0, "Chapter 01"),
            row(2, 60, "Chapter 02"),
            row(3, 120, "Chapter 03"),
        ]
    };

    // a list that states the input's own chapters keeps them
    for plan in [ChapterPlan::Keep, ChapterPlan::List(own())] {
        assert_eq!(found(plan.clone(), &input, numbered_chapters(3)), None);

        let one_lost = found(plan.clone(), &input, numbered_chapters(2));
        assert_eq!(field(one_lost).as_deref(), Some("chapters"));

        assert!(found(plan, &input, SourceChapters::None).is_some());
    }

    let none = film(SourceChapters::None);
    assert_eq!(found(ChapterPlan::Keep, &none, SourceChapters::None), None);
    assert!(found(ChapterPlan::Keep, &none, numbered_chapters(1)).is_some());
}

#[test]
fn kept_chapters_that_are_no_plain_list_are_held_by_their_counts() {
    let other = |editions, chapters| SourceChapters::Other { editions, chapters };
    let input = film(other(2, 16));

    assert_eq!(found(ChapterPlan::Keep, &input, other(2, 16)), None);
    assert!(found(ChapterPlan::Keep, &input, other(2, 15)).is_some());
    assert!(found(ChapterPlan::Keep, &input, other(1, 16)).is_some());
    assert!(found(ChapterPlan::Keep, &input, SourceChapters::None).is_some());

    // a WebM output leaves out the elements that made one edition's
    // chapters no plain list
    let hidden = film(other(1, 3));
    assert_eq!(
        found(ChapterPlan::Keep, &hidden, numbered_chapters(3)),
        None
    );
    assert!(found(ChapterPlan::Keep, &hidden, numbered_chapters(2)).is_some());
    assert!(found(ChapterPlan::Keep, &input, numbered_chapters(16)).is_some());
}

/// The output has the chapters of ffmpeg's stream of such a file, which it
/// has with a kept track of the file alone. The rows of a list are written
/// whatever the stream holds
#[test]
fn chapters_of_a_file_ffmpeg_reads_are_held_only_where_the_job_writes_or_drops_them() {
    let mut input = info(vec![audio(0)]);
    input.container.format = Some("mp3".to_owned());
    input.chapters = SourceChapters::Plain(vec![
        SourceChapter {
            uid: None,
            nanos: 0,
            name: "One".to_owned(),
        },
        SourceChapter {
            uid: None,
            nanos: 60_000_000_000,
            name: "Two".to_owned(),
        },
    ]);

    assert_eq!(found(ChapterPlan::Keep, &input, SourceChapters::None), None);
    assert_eq!(
        found(ChapterPlan::Keep, &input, listed(&[(0, "One")])),
        None
    );

    let plan = || ChapterPlan::List(vec![row(None, 0, "One"), row(None, 61, "Two")]);
    assert_eq!(
        found(plan(), &input, listed(&[(0, "One"), (61, "Two")])),
        None
    );
    assert!(found(plan(), &input, listed(&[(0, "One"), (60, "Two")])).is_some());
    assert!(found(plan(), &input, SourceChapters::None).is_some());

    assert!(found(ChapterPlan::Drop, &input, listed(&[(0, "One")])).is_some());
}

/// remuxkit's MP4 reader gives the mux an MP4 file's chapters, with or
/// without a kept track of the file
#[test]
fn kept_chapters_of_an_mp4_file_are_held_by_their_times_and_names() {
    let mut input = info(vec![video(0), audio(1)]);
    input.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    input.chapters = SourceChapters::Plain(vec![SourceChapter {
        uid: None,
        nanos: 5_000_000_000,
        name: "One".to_owned(),
    }]);

    assert_eq!(
        found(ChapterPlan::Keep, &input, listed(&[(5, "One")])),
        None
    );
    assert!(found(ChapterPlan::Keep, &input, listed(&[(5, "Uno")])).is_some());
    assert!(found(ChapterPlan::Keep, &input, SourceChapters::None).is_some());
}
