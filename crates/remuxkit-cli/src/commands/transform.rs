use remuxkit_core::probe::{MediaInfo, TrackKind};
use remuxkit_core::spec::{
    ActiveArea, AudioEncode, AudioIntents, CmVersion, DolbyVision, Hdr10Plus, Intents, RemuxSpec,
    RpuSource, SpecError, TrackRef, TrackSync, TrackTransform, VideoIntents,
};

use crate::{DolbyVisionOpts, EncodeOpts};

/// One transform per track the CLI options name, every CLI option of the
/// track in its one set
pub(super) fn add(spec: &mut RemuxSpec, opts: &DolbyVisionOpts) -> anyhow::Result<()> {
    twice("--dolby-vision", opts.dolby_vision.iter().map(|(t, _)| *t))?;
    twice("--dv-rpu", opts.dv_rpu.iter().map(|(t, _)| *t))?;
    twice("--dv-generate", opts.dv_generate.iter().map(|(t, _)| *t))?;
    twice("--dv-peak", opts.dv_peak.iter().map(|(t, _)| *t))?;
    twice("--dv-crop", opts.dv_crop.iter().copied())?;
    twice(
        "--dv-active-area",
        opts.dv_active_area.iter().map(|(t, _)| *t),
    )?;
    twice("--dv-level6", opts.dv_level6.iter().map(|(t, _)| *t))?;
    twice("--dv-cm29", opts.dv_cm29.iter().copied())?;
    twice("--drop-hdr10plus", opts.drop_hdr10plus.iter().copied())?;
    twice(
        "--hdr10plus-json",
        opts.hdr10plus_json.iter().map(|(t, _)| *t),
    )?;

    for track in opts.tracks() {
        let target = of(&opts.dolby_vision, track);
        let rpu_file = of(&opts.dv_rpu, track);
        let generate = of(&opts.dv_generate, track);
        let peak = of(&opts.dv_peak, track);
        anyhow::ensure!(
            !(rpu_file.is_some() && generate.is_some()),
            "--dv-rpu: track {track} also has --dv-generate"
        );
        anyhow::ensure!(
            peak.is_none() || generate.is_some(),
            "--dv-peak: track {track} has no --dv-generate"
        );
        let crop = opts.dv_crop.contains(&track);
        let offsets = of(&opts.dv_active_area, track);
        anyhow::ensure!(
            !(crop && offsets.is_some()),
            "--dv-crop: track {track} also has --dv-active-area"
        );
        let level6 = of(&opts.dv_level6, track);
        let cm29 = opts.dv_cm29.contains(&track);
        let json = of(&opts.hdr10plus_json, track);
        let drop = opts.drop_hdr10plus.contains(&track);
        anyhow::ensure!(
            !(json.is_some() && drop),
            "--hdr10plus-json: track {track} also has --drop-hdr10plus"
        );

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
        let source = match (rpu_file, generate) {
            (Some(path), _) => RpuSource::File(path),
            (None, Some(file)) => RpuSource::Hdr10Plus {
                peak: peak.unwrap_or_default(),
                file,
            },
            (None, None) => RpuSource::Track,
        };
        let edited = source != RpuSource::Track
            || target.is_some()
            || active_area.is_some()
            || level6.is_some()
            || cm29;
        let dolby_vision = edited.then(|| DolbyVision {
            source,
            target: target.unwrap_or_default(),
            active_area,
            level6,
            cm_version: cm29.then_some(CmVersion::V29),
        });
        let hdr10plus = match json {
            Some(path) => Some(Hdr10Plus::File(path)),
            None => drop.then_some(Hdr10Plus::Drop),
        };

        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision,
                hdr10plus,
                encode: None,
            }),
        });
    }

    Ok(())
}

/// One transform per `--encode`, with the `--downmix` of its track
pub(super) fn add_encodes(spec: &mut RemuxSpec, opts: &EncodeOpts) -> anyhow::Result<()> {
    twice("--encode", opts.encode.iter().map(|(t, _)| *t))?;
    twice("--downmix", opts.downmix.iter().map(|(t, _)| *t))?;
    for (track, _) in &opts.downmix {
        anyhow::ensure!(
            opts.encode.iter().any(|(t, _)| t == track),
            "--downmix: track {track} has no --encode"
        );
    }

    for &(track, encode) in &opts.encode {
        let encode = AudioEncode {
            downmix: of(&opts.downmix, track),
            ..encode
        };
        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Audio(AudioIntents {
                sync: None,
                encode: Some(encode),
            }),
        });
    }

    Ok(())
}

/// Keeps each derived track that an `--encode` names, right after its
/// source track. Every other CLI option then finds its selection.
/// `named_tracks` holds the tracks those CLI options name. A derived
/// track among them without an `--encode` of it is refused, since only an
/// encode makes one
pub(super) fn keep_derived_tracks(
    spec: &mut RemuxSpec,
    probes: &[MediaInfo],
    opts: &EncodeOpts,
    named_tracks: &[(&str, TrackRef)],
) -> anyhow::Result<()> {
    let encoded = |track: TrackRef| opts.encode.iter().any(|(t, _)| *t == track);
    for &(cli_option, track) in named_tracks {
        anyhow::ensure!(
            !track.is_derived() || encoded(track),
            "{cli_option}: track {track} has no --encode"
        );
    }

    for &(track, _) in opts.encode.iter().filter(|(t, _)| t.is_derived()) {
        match spec.keep_derived(track, probes) {
            // a second `--encode` of the track is refused by `add_encodes`
            Ok(()) | Err(SpecError::DuplicateTrack { .. }) => {}
            Err(_) => anyhow::bail!(
                "--encode: track {track} is derived from track {}, which does not exist",
                track.base()
            ),
        }
    }

    Ok(())
}

/// Sets each `--sync` on the transform of its track. A track with an
/// `--encode` has a transform already. Any other track gets a new one, of
/// the kind the probe gives the track. A sync is written into the output,
/// so, like a language or a name, it needs its track kept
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
        anyhow::ensure!(
            spec.tracks.iter().any(|t| t.track_ref() == track),
            "--sync: track {track} is not among the kept tracks"
        );

        match spec.transforms.iter_mut().find(|t| t.track == track) {
            Some(transform) => {
                transform.intents = transform.intents.clone().with_sync(Some(sync));
            }
            None => spec.transforms.push(TrackTransform {
                track,
                intents: Intents::of(kind).with_sync(Some(sync)),
            }),
        }
    }

    Ok(())
}

/// The value `track` was given among `pairs`, the `ID:VALUE` pairs of a
/// repeatable option
fn of<T: Clone>(pairs: &[(TrackRef, T)], track: TrackRef) -> Option<T> {
    pairs
        .iter()
        .find(|(t, _)| *t == track)
        .map(|(_, value)| value.clone())
}

/// A track named twice by one CLI option
fn twice(cli_option: &str, tracks: impl Iterator<Item = TrackRef>) -> anyhow::Result<()> {
    let mut seen = Vec::new();
    for track in tracks {
        anyhow::ensure!(
            !seen.contains(&track),
            "{cli_option}: track {track} is listed twice"
        );
        seen.push(track);
    }
    Ok(())
}
