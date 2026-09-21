//! Fixture-driven compiler tests: specs built from the recorded probe
//! fixtures, argument vectors pinned as insta snapshots. The entire
//! command line for a remux is a reviewable artifact.

use std::slice::from_ref;

use remuxkit_core::backends::{mkvextract, mkvmerge};
use remuxkit_core::probe::{MediaInfo, TrackKind};
use remuxkit_core::spec::{
    AttachmentSelection, Edit, Extraction, HdrMetadataFiles, RemuxSpec, SpecError, TrackRef,
};
use remuxkit_core::testing::fixture;

fn identity(name: &str) -> (MediaInfo, RemuxSpec) {
    let info = fixture(name);
    let spec = RemuxSpec::keeping_all(&info, format!("{name}.mkv"), format!("{name}.remux.mkv"));
    (info, spec)
}

fn rendered_args(spec: &RemuxSpec, info: &MediaInfo) -> String {
    mkvmerge::args(spec, from_ref(info))
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n")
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
            spec.validate(from_ref(&info), &HdrMetadataFiles::new()),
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
fn green_mile_identity_args() {
    let (info, spec) = identity("green-mile");
    assert_eq!(
        spec.validate(from_ref(&info), &HdrMetadataFiles::new()),
        Ok(())
    );
    insta::assert_snapshot!("green-mile-identity", rendered_args(&spec, &info));
}

#[test]
fn green_mile_extract_args() {
    let (info, mut spec) = identity("green-mile");
    spec.extracts = [(2, "green-mile.eng.ac3"), (4, "green-mile.eng.sup")]
        .map(|(id, name)| Extraction::track(TrackRef::input(id), name))
        .to_vec();
    assert_eq!(
        spec.validate(from_ref(&info), &HdrMetadataFiles::new()),
        Ok(())
    );

    let rendered = mkvextract::args(&spec, 0, &[])
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    insta::assert_snapshot!("green-mile-extract", rendered);
    assert!(
        mkvextract::args(&spec, 1, &[]).is_empty(),
        "a source without extractions has no invocation"
    );
}

#[test]
fn green_mile_drop_commentary_truehd_default() {
    let (info, mut spec) = identity("green-mile");

    // 0 video / 1 TrueHD / 2 AC-3 / 3 commentary / 4 English (SDH), 5..24 other subs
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

    assert_eq!(
        spec.validate(from_ref(&info), &HdrMetadataFiles::new()),
        Ok(())
    );
    insta::assert_snapshot!("green-mile-curated", rendered_args(&spec, &info));
}

#[test]
fn fireflies_audio_only_reorder_args() {
    let (info, mut spec) = identity("fireflies");

    // an audio-first reorder with the video dropped entirely: exercises
    // --no-video plus --track-order disagreeing with file order
    spec.tracks.retain(|t| t.kind == TrackKind::Audio);
    spec.tracks.reverse();
    spec.keep_chapters = false;

    assert_eq!(
        spec.validate(from_ref(&info), &HdrMetadataFiles::new()),
        Ok(())
    );
    insta::assert_snapshot!("fireflies-audio-reversed", rendered_args(&spec, &info));
}

#[test]
fn lantern_cover_swap_args() {
    let (info, mut spec) = identity("lantern");

    // swap the cover: drop attachment 1, keep the font, attach the new
    // art under its reserved name
    spec.attachments = vec![
        AttachmentSelection::Keep(2),
        AttachmentSelection::Attach {
            path: "new-cover.png".into(),
            name: Some("cover.png".to_owned()),
        },
    ];

    assert_eq!(
        spec.validate(from_ref(&info), &HdrMetadataFiles::new()),
        Ok(())
    );
    insta::assert_snapshot!("lantern-cover-swap", rendered_args(&spec, &info));
}

#[test]
fn stale_or_broken_specs_are_rejected() {
    let (info, fresh) = identity("green-mile");

    // the file changed on disk: probed UID no longer matches
    let mut stale = fresh.clone();
    let real_uid = stale.tracks[1].uid.expect("fixture carries UIDs");
    stale.tracks[1].uid = Some(real_uid.wrapping_add(1));
    let errors = stale
        .validate(from_ref(&info), &HdrMetadataFiles::new())
        .unwrap_err();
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
    let errors = unknown
        .validate(from_ref(&info), &HdrMetadataFiles::new())
        .unwrap_err();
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
