use remuxkit_core::spec::{
    DolbyVision, Intents, RemuxSpec, TrackRef, TrackTransform, VideoIntents,
};

/// One transform per target
pub(super) fn add_dolby_vision(
    spec: &mut RemuxSpec,
    targets: &[(TrackRef, DolbyVision)],
) -> anyhow::Result<()> {
    for (track, target) in targets {
        anyhow::ensure!(
            spec.transform(*track).is_none(),
            "track {track} is listed twice"
        );

        spec.transforms.push(TrackTransform {
            track: *track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(*target),
            }),
        });
    }

    Ok(())
}
