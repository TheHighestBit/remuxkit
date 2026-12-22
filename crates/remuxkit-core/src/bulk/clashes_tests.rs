use std::path::PathBuf;

use super::{Clash, FileUse, Job, clashes};
use crate::plan::PlanContext;
use crate::spec::{AttachmentSelection, ChapterPlan, Destination, Extraction, RemuxSpec, TrackRef};
use crate::testing::{info, matroska_info, plan_context, subtitle, video};

/// The job that remuxes `input` to `output`
fn remux(input: &str, output: &str) -> (RemuxSpec, PlanContext) {
    let probe = matroska_info(vec![video(0), subtitle(1)]);

    (
        RemuxSpec::keeping_all(&probe, input, output),
        plan_context(&probe),
    )
}

fn clashes_of(jobs: &[(RemuxSpec, PlanContext)]) -> Vec<Clash> {
    let jobs: Vec<Job<'_>> = (jobs.iter())
        .map(|(spec, context)| Job { spec, context })
        .collect();

    clashes(&jobs)
}

fn clash(writer: usize, other: usize, other_does: FileUse, path: &str) -> Clash {
    Clash {
        writer,
        other,
        other_does,
        path: path.into(),
    }
}

#[test]
fn jobs_with_files_of_their_own_do_not_clash() {
    let mut in_place = remux("/tv/e03.mkv", "/tv/e03.mkv");
    in_place.0.destination = Destination::InPlace;
    let jobs = [
        remux("/tv/e01.mkv", "/out/e01.mkv"),
        remux("/tv/e02.mkv", "/out/e02.mkv"),
        in_place,
    ];

    assert_eq!(clashes_of(&jobs), vec![]);
}

#[test]
fn every_job_that_writes_one_file_with_another_is_named() {
    let jobs = [
        remux("/tv/a.mkv", "/out/show.mkv"),
        remux("/tv/b.mkv", "/out/other.mkv"),
        remux("/tv/c.mkv", "/out/./show.mkv"),
        remux("/tv/d.mkv", "/out/show.mkv"),
    ];

    let found = clashes_of(&jobs);

    let write = |other| clash(0, other, FileUse::Writes, "/out/show.mkv");
    assert_eq!(found, vec![write(2), write(3)]);
    assert_eq!(found[0].to_string(), "two jobs write /out/show.mkv");
    assert!(found[0].involves(0) && found[0].involves(2) && !found[0].involves(1));
}

/// One episode written under the name of the next would be read by its job
#[test]
fn a_job_that_writes_over_a_file_another_reads_clashes() {
    let jobs = [
        remux("/tv/e01.mkv", "/tv/e02.mkv"),
        remux("/tv/e02.mkv", "/out/e02.mkv"),
    ];

    let found = clashes_of(&jobs);

    assert_eq!(found, vec![clash(0, 1, FileUse::Reads, "/tv/e02.mkv")]);
    assert_eq!(
        found[0].to_string(),
        "one job writes over /tv/e02.mkv, which another reads"
    );
}

#[test]
fn a_file_edited_in_place_clashes_with_a_job_that_borrows_from_it() {
    let mut in_place = remux("/tv/e01.mkv", "/tv/e01.mkv");
    in_place.0.destination = Destination::InPlace;
    let mut borrows = remux("/tv/e02.mkv", "/out/e02.mkv");
    let borrowed = info(vec![subtitle(0)]);
    borrows.0.add_extra("/tv/e01.mkv".into(), &borrowed);
    borrows.1.sources.push(borrowed);

    let found = clashes_of(&[borrows, in_place]);

    assert_eq!(found, vec![clash(1, 0, FileUse::Reads, "/tv/e01.mkv")]);
}

#[test]
fn an_attached_file_and_a_chapter_file_are_read() {
    let (cover, chapters) = ("/tv/cover.jpg", "/tv/chapters.xml");
    let mut attaches = remux("/tv/e01.mkv", "/out/e01.mkv");
    attaches.0.attachments.push(AttachmentSelection::Attach {
        path: cover.into(),
        name: None,
    });
    attaches.0.chapters = ChapterPlan::File(chapters.into());
    let mut extracts = remux("/tv/e02.mkv", "/out/e02.mkv");
    for path in [cover, chapters] {
        extracts.0.extracts.push(extraction(path));
    }

    let found = clashes_of(&[attaches, extracts]);

    let mut paths: Vec<PathBuf> = found.into_iter().map(|clash| clash.path).collect();
    paths.sort();
    assert_eq!(paths, [PathBuf::from(chapters), PathBuf::from(cover)]);
}

/// The subtitle track written to `path`
fn extraction(path: &str) -> Extraction {
    Extraction::Track {
        track: TrackRef::input(1),
        path: path.into(),
    }
}

#[test]
fn an_extraction_clashes_with_a_container_and_with_another_extraction() {
    let mut first = remux("/tv/e01.mkv", "/out/e01.mkv");
    first.0.extracts.push(extraction("/out/subs.srt"));
    let mut second = remux("/tv/e02.mkv", "/out/e02.mkv");
    second.0.extracts.push(extraction("/out/subs.srt"));
    second.0.extracts.push(extraction("/out/e01.mkv"));

    let found = clashes_of(&[first, second]);

    let write = |path| clash(0, 1, FileUse::Writes, path);
    assert_eq!(found, vec![write("/out/subs.srt"), write("/out/e01.mkv")]);
}

/// A VobSub track is two files, whatever extension its path has
#[test]
fn both_files_of_a_vobsub_extraction_are_compared() {
    let vobsub = |input, output, extracted: &str| {
        let (mut spec, mut context) = remux(input, output);
        let common = context.sources[0].tracks[1].common_mut().expect("a track");
        common.codec_id = Some("S_VOBSUB".to_owned());
        common.codec = "dvd_subtitle".to_owned();
        spec.extracts.push(extraction(extracted));
        (spec, context)
    };

    let found = clashes_of(&[
        vobsub("/tv/e01.mkv", "/out/e01.mkv", "/out/subs.idx"),
        vobsub("/tv/e02.mkv", "/out/e02.mkv", "/out/subs.sub"),
    ]);

    let write = |path| clash(0, 1, FileUse::Writes, path);
    assert_eq!(found, vec![write("/out/subs.idx"), write("/out/subs.sub")]);
}
