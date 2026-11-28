use std::io::{BufReader, Read};

use super::super::id;
use super::plan;
use super::plan_overlay::PlanOverlay;
use super::test_files::{
    chapter_tags, chapters, clusters, file_after, info, segment_of, titled, tracks, writes_of,
    written,
};
use super::writes::Step;
use crate::matroska::test_media_type;
use crate::testing::matroska;

#[test]
fn the_overlay_reads_each_state_as_the_writes_leave_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let listed = [id::INFO, id::TRACKS, id::CHAPTERS, id::TAGS];
    let elements = vec![info("A"), tracks(), chapters(), chapter_tags(), clusters()];
    let source = matroska(segment_of(&listed, 0, elements));
    let path = written(dir.path(), &source);
    // two passes, with copies that read the file and a cut
    let plan = plan(
        &path,
        &titled("A title longer than the first"),
        test_media_type,
    )
    .unwrap();
    let mut input = BufReader::new(std::fs::File::open(&path).unwrap());
    let total = writes_of(&plan).len();

    let mut done = 0;
    for (n, step) in plan.steps.iter().enumerate() {
        let Step::Write(_) = step else {
            continue;
        };

        done += 1;
        // the state after every write includes the cut that follows them
        let steps = match done {
            _ if done == total => &plan.steps[..],
            _ => &plan.steps[..=n],
        };
        let mut read = Vec::new();
        let mut overlay = PlanOverlay::reader(&mut input, steps).unwrap();
        overlay.read_to_end(&mut read).unwrap();
        let expected = file_after(&source, &plan, done, 0);
        assert!(read == expected, "after {done} writes");
    }
}
