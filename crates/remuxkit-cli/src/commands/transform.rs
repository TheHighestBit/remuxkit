use remuxkit_core::probe::{MediaInfo, TrackKind};
use remuxkit_core::spec::{
    ActiveArea, CmVersion, DolbyVision, Hdr10Plus, Intents, RemuxSpec, RpuSource, TrackRef,
    TrackSync, TrackTransform, VideoIntents,
};

use crate::DolbyVisionOpts;

/// One transform per track the flags name, every flag of the track in
/// its one set
pub(super) fn add(spec: &mut RemuxSpec, opts: &DolbyVisionOpts) -> anyhow::Result<()> {
    twice("--dolby-vision", opts.dolby_vision.iter().map(|(t, _)| *t))?;
    twice("--dv-crop", opts.dv_crop.iter().copied())?;
    twice(
        "--dv-active-area",
        opts.dv_active_area.iter().map(|(t, _)| *t),
    )?;
    twice("--dv-level6", opts.dv_level6.iter().map(|(t, _)| *t))?;
    twice("--dv-cm29", opts.dv_cm29.iter().copied())?;
    twice("--drop-hdr10plus", opts.drop_hdr10plus.iter().copied())?;

    for track in opts.tracks() {
        let target = opts
            .dolby_vision
            .iter()
            .find(|(t, _)| *t == track)
            .map(|(_, target)| *target);
        let crop = opts.dv_crop.contains(&track);
        let offsets = opts
            .dv_active_area
            .iter()
            .find(|(t, _)| *t == track)
            .map(|(_, offsets)| *offsets);
        anyhow::ensure!(
            !(crop && offsets.is_some()),
            "--dv-crop: track {track} also has --dv-active-area"
        );
        let level6 = opts
            .dv_level6
            .iter()
            .find(|(t, _)| *t == track)
            .map(|(_, l6)| *l6);
        let cm29 = opts.dv_cm29.contains(&track);

        let active_area = if crop {
            Some(ActiveArea::Crop)
        } else {
            offsets.map(|[left, right, top, bottom]| ActiveArea::Offsets {
                left,
                right,
                top,
                bottom,
            })
        };
        let edited = target.is_some() || active_area.is_some() || level6.is_some() || cm29;
        // TODO: --dv-rpu, --dv-generate and --dv-peak set the source
        let dolby_vision = edited.then(|| DolbyVision {
            source: RpuSource::Track,
            target: target.unwrap_or_default(),
            active_area,
            level6,
            cm_version: cm29.then_some(CmVersion::V29),
        });
        let hdr10plus = opts
            .drop_hdr10plus
            .contains(&track)
            .then_some(Hdr10Plus::Drop);

        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision,
                hdr10plus,
            }),
        });
    }

    Ok(())
}

/// One transform per `--sync`, its intents the kind the probe gives the
/// track. A sync is written into the output, so, like a language or a
/// name, it needs its track kept
pub(super) fn add_syncs(
    spec: &mut RemuxSpec,
    probes: &[MediaInfo],
    syncs: &[(TrackRef, TrackSync)],
) -> anyhow::Result<()> {
    twice("--sync", syncs.iter().map(|(t, _)| *t))?;

    for &(track, sync) in syncs {
        let (kind, _) = probes
            .get(track.source)
            .and_then(|p| p.track(track.id))
            .ok_or_else(|| anyhow::anyhow!("--sync: track {track} does not exist"))?;
        anyhow::ensure!(
            kind != TrackKind::Video,
            "--sync: track {track} is video; only audio and subtitle tracks are synced"
        );
        let intents = Intents::of(kind).with_sync(Some(sync));
        anyhow::ensure!(
            spec.tracks.iter().any(|t| t.track_ref() == track),
            "--sync: track {track} is not among the kept tracks"
        );

        spec.transforms.push(TrackTransform { track, intents });
    }

    Ok(())
}

/// A track named twice by one flag
fn twice(flag: &str, tracks: impl Iterator<Item = TrackRef>) -> anyhow::Result<()> {
    let mut seen = Vec::new();
    for track in tracks {
        anyhow::ensure!(
            !seen.contains(&track),
            "{flag}: track {track} is listed twice"
        );
        seen.push(track);
    }
    Ok(())
}
