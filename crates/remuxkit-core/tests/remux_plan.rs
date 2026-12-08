//! Fixture-driven plan tests: what the compiler says a spec will do, pinned
//! against the recorded probes. The change lists are the reviewable
//! artifact here

use remuxkit_core::changes::Change;
use remuxkit_core::probe::{MediaInfo, TrackKind};
use remuxkit_core::spec::{
    ChapterPlan, Destination, Edit, Extraction, RemuxSpec, SpecError, TrackRef,
};
use remuxkit_core::testing::{fixture, numbered_chapters, plan_context};

fn identity(name: &str) -> (MediaInfo, RemuxSpec) {
    let info = fixture(name);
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
        let plan = remuxkit_core::plan::plan(&spec, &plan_context(&info));

        assert_eq!(plan.changes, Vec::new(), "fixture: {name}");
        assert_eq!(plan.errors, Vec::new(), "fixture: {name}");

        let [step] = &plan.steps[..] else {
            panic!("{name}: a remux is one step, got {}", plan.steps.len());
        };
        assert_eq!(step.title, "remux");

        let size = info.container.size_bytes;
        assert!(size.is_some(), "{name}: the fixtures know their size");
        assert_eq!(plan.estimate.input_bytes, size, "fixture: {name}");
        // the muxer writes every track plain, and a track that is stored
        // under zlib grows by about half the bytes its statistics count
        let grown: u64 = (info.selectable())
            .filter(|(_, common)| common.content_encoding_algorithms.as_deref() == Some("0"))
            .filter_map(|(_, common)| Some(common.size_bytes? / 2))
            .sum();
        let written = size.map(|size| size + grown);
        assert_eq!(plan.estimate.output_bytes, written, "fixture: {name}");
    }
}

#[test]
fn green_mile_curated_plan() {
    let (info, mut spec) = identity("green-mile");

    // keep video, TrueHD, AC-3 and the English SDH subtitle; TrueHD and
    // the subtitle become defaults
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
    spec.attachments.clear();

    let plan = remuxkit_core::plan::plan(&spec, &plan_context(&info));
    assert_eq!(plan.errors, Vec::new());
    insta::assert_snapshot!("green-mile-curated-changes", lines(&plan.changes));

    // 34 215 479 539 bytes less the 20 dropped tracks' NUMBER_OF_BYTES,
    // and half the 35 953 460 bytes of the kept PGS tracks, which are
    // stored under zlib and come out plain
    assert_eq!(plan.estimate.input_bytes, Some(34_215_479_539));
    assert_eq!(plan.estimate.output_bytes, Some(33_420_940_838));
    assert_eq!(plan.estimate.saves(), Some(794_538_701));
}

#[test]
fn fireflies_audio_reversed_plan() {
    let (mut info, mut spec) = identity("fireflies");
    info.chapters = numbered_chapters(3);
    spec.tracks.retain(|t| t.kind == TrackKind::Audio);
    spec.tracks.reverse();
    spec.chapters = ChapterPlan::Drop;

    let plan = remuxkit_core::plan::plan(&spec, &plan_context(&info));
    assert_eq!(plan.errors, Vec::new());
    insta::assert_snapshot!("fireflies-audio-reversed-changes", lines(&plan.changes));
    assert_eq!(plan.estimate.output_bytes, Some(2_754_062_349));
}

#[test]
fn an_invalid_spec_still_gets_a_plan() {
    let (info, mut spec) = identity("green-mile");
    spec.destination = Destination::new_file(spec.input.clone());
    spec.tracks.retain(|t| t.id != 3);

    let plan = remuxkit_core::plan::plan(&spec, &plan_context(&info));
    assert!(
        matches!(plan.errors[..], [SpecError::OutputIsInput]),
        "got: {:?}",
        plan.errors
    );
    assert!(
        matches!(
            plan.changes[..],
            [Change::Drop {
                track: TrackRef {
                    source: 0,
                    id: 3,
                    ..
                },
                ..
            }]
        ),
        "the changes are still worth showing: {:?}",
        plan.changes
    );
    assert_eq!(plan.steps.len(), 1);
}

#[test]
fn extraction_steps_come_first_and_the_container_step_follows_the_destination() {
    // drop the commentary and keep it as a file
    let (info, mut spec) = identity("green-mile");
    spec.tracks.retain(|t| t.id != 3);
    spec.extracts.push(Extraction::track(
        TrackRef::input(3),
        "green-mile.commentary.ac3",
    ));
    let plan = remuxkit_core::plan::plan(&spec, &plan_context(&info));
    assert_eq!(plan.errors, Vec::new());
    let titles: Vec<&str> = plan.steps.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, ["extract", "remux"]);
    // the dropped track comes off what the file would be with it
    let (_, whole) = identity("green-mile");
    let with_it = remuxkit_core::plan::plan(&whole, &plan_context(&info));
    assert!(plan.estimate.output_bytes < with_it.estimate.output_bytes);
    insta::assert_snapshot!("green-mile-drop-and-keep-changes", lines(&plan.changes));

    // in place beside a flag edit: the extraction still reads first
    let (info, mut spec) = identity("green-mile");
    spec.destination = Destination::InPlace;
    spec.tracks[4].forced = Some(true);
    spec.extracts
        .push(Extraction::track(TrackRef::input(4), "green-mile.eng.sup"));
    let plan = remuxkit_core::plan::plan(&spec, &plan_context(&info));
    assert_eq!(plan.errors, Vec::new());
    let titles: Vec<&str> = plan.steps.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, ["extract", "edit"]);

    // untouched: the read alone, and no container to size
    let (info, mut spec) = identity("green-mile");
    spec.destination = Destination::Untouched;
    spec.extracts
        .push(Extraction::track(TrackRef::input(4), "green-mile.eng.sup"));
    let plan = remuxkit_core::plan::plan(&spec, &plan_context(&info));
    assert_eq!(plan.errors, Vec::new());
    let titles: Vec<&str> = plan.steps.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, ["extract"]);
    assert_eq!(plan.estimate.output_bytes, None);
    assert!(
        matches!(plan.changes[..], [Change::Extract { .. }]),
        "the extraction is the plan's one change: {:?}",
        plan.changes
    );
}

#[test]
fn identity_specs_validate() {
    for name in [
        "green-mile",
        "pianist",
        "expanse-s02e01",
        "fireflies",
        "lantern",
    ] {
        let (info, spec) = identity(name);
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Ok(()),
            "fixture: {name}"
        );
        assert_eq!(
            spec.tracks.len(),
            info.tracks.len(),
            "every probed track selects; attachments sit beside the list"
        );
    }
}

#[test]
fn stale_or_broken_specs_are_rejected() {
    let (info, fresh) = identity("green-mile");

    // the file changed on disk: probed UID no longer matches
    let mut stale = fresh.clone();
    let real_uid = stale.tracks[1].uid.expect("fixture carries UIDs");
    stale.tracks[1].uid = Some(real_uid.wrapping_add(1));
    let errors = stale.validate(&plan_context(&info)).unwrap_err();
    assert!(
        matches!(
            errors[..],
            [SpecError::UidMismatch {
                track: TrackRef { id: 1, .. },
                ..
            }]
        ),
        "got: {errors:?}"
    );

    // an id beyond the source's tracks
    let mut unknown = fresh.clone();
    unknown.tracks[0].id = 99;
    let errors = unknown.validate(&plan_context(&info)).unwrap_err();
    assert!(
        matches!(
            errors[..],
            [SpecError::UnknownTrack {
                track: TrackRef { id: 99, .. }
            }]
        ),
        "got: {errors:?}"
    );
}
