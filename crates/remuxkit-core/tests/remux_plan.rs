//! Fixture-driven plan tests: what the compiler says a spec will do, pinned
//! against the recorded probes. The change lists are the reviewable
//! artifact here, as the argument vectors are in `remux_args.rs`

use std::slice::from_ref;

use remuxkit_core::probe::{self, MediaInfo};
use remuxkit_core::remux::{Change, Edit, RemuxSpec, SpecError, TrackKind, TrackRef, plan};

fn load(name: &str, doc: &str) -> Vec<u8> {
    let path = format!(
        "{}/tests/fixtures/{name}/{doc}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

fn assemble(name: &str) -> MediaInfo {
    probe::assemble(
        &load(name, "metadata"),
        &[Some(&load(name, "frames"))],
        Some(&load(name, "mkvmerge")),
        Some(&load(name, "mediainfo")),
    )
    .expect("fixture assembles")
}

fn identity(name: &str) -> (MediaInfo, RemuxSpec) {
    let info = assemble(name);
    let spec = RemuxSpec::keeping_all(&info, format!("{name}.mkv"), format!("{name}.remux.mkv"));
    (info, spec)
}

/// One change per line, the snapshot format
fn lines(changes: &[Change]) -> String {
    changes
        .iter()
        .map(|c| format!("{c:?}"))
        .collect::<Vec<_>>()
        .join(
            "
",
        )
}

#[test]
fn identity_plans_change_nothing() {
    for name in [
        "green-mile",
        "pianist",
        "expanse-s02e01",
        "fireflies",
        "lantern",
    ] {
        let (info, spec) = identity(name);
        let plan = plan(&spec, from_ref(&info));

        assert_eq!(plan.changes, Vec::new(), "fixture: {name}");
        assert_eq!(plan.errors, Vec::new(), "fixture: {name}");

        let [step] = &plan.steps[..] else {
            panic!("{name}: a remux is one step, got {}", plan.steps.len());
        };
        assert_eq!(step.engine, "mkvmerge");

        let size = info.container.size_bytes;
        assert!(size.is_some(), "{name}: the fixtures know their size");
        assert_eq!(plan.estimate.input_bytes, size, "fixture: {name}");
        assert_eq!(plan.estimate.output_bytes, size, "fixture: {name}");
    }
}

#[test]
fn green_mile_curated_plan() {
    let (info, mut spec) = identity("green-mile");

    // the same edits as the args snapshot: keep video, TrueHD, AC-3 and
    // the English SDH subtitle; TrueHD and the subtitle become defaults
    spec.tracks.retain(|t| [0, 1, 2, 4].contains(&t.id));
    for t in &mut spec.tracks {
        match t.id {
            1 => t.default = Some(true),
            2 => t.default = Some(false),
            4 => {
                t.default = Some(true);
                t.language = Some("en".to_owned());
            }
            _ => {}
        }
    }
    spec.title = Edit::Set("The Green Mile (1999)".to_owned());
    spec.keep_attachments = false;

    let plan = plan(&spec, from_ref(&info));
    assert_eq!(plan.errors, Vec::new());
    insta::assert_snapshot!("green-mile-curated-changes", lines(&plan.changes));

    // 34 215 479 539 bytes less the 20 dropped tracks' NUMBER_OF_BYTES
    assert_eq!(plan.estimate.input_bytes, Some(34_215_479_539));
    assert_eq!(plan.estimate.output_bytes, Some(33_402_964_108));
    assert_eq!(plan.estimate.saves(), Some(812_515_431));
}

#[test]
fn fireflies_audio_reversed_plan() {
    let (info, mut spec) = identity("fireflies");
    spec.tracks.retain(|t| t.kind == TrackKind::Audio);
    spec.tracks.reverse();
    spec.keep_chapters = false;

    let plan = plan(&spec, from_ref(&info));
    assert_eq!(plan.errors, Vec::new());
    insta::assert_snapshot!("fireflies-audio-reversed-changes", lines(&plan.changes));
    assert_eq!(plan.estimate.output_bytes, Some(2_754_062_349));
}

#[test]
fn an_invalid_spec_still_gets_a_plan() {
    let (info, mut spec) = identity("green-mile");
    spec.destination = remuxkit_core::remux::Destination::new_file(spec.input.clone());
    spec.tracks.retain(|t| t.id != 3);

    let plan = plan(&spec, from_ref(&info));
    assert!(
        matches!(plan.errors[..], [SpecError::OutputIsInput]),
        "got: {:?}",
        plan.errors
    );
    assert!(
        matches!(
            plan.changes[..],
            [Change::Drop {
                track: TrackRef { source: 0, id: 3 },
                ..
            }]
        ),
        "the changes are still worth showing: {:?}",
        plan.changes
    );
    assert_eq!(plan.steps.len(), 1);
}
