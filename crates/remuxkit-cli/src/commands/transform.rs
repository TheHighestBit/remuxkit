use std::path::PathBuf;

use remuxkit_core::encoder_parameters::{LineError, SavedSets, read_line, table_of};
use remuxkit_core::probe::{self, MediaInfo, TrackKind, VideoTrack};
use remuxkit_core::spec::{
    ActiveArea, AudioEncode, AudioIntents, CmVersion, DolbyVision, DvTarget, Encode,
    EncoderParameters, EncoderSettings, Hdr10Plus, HdrMetadataFiles, Intents, PeakSource,
    PictureCrop, RemuxSpec, RpuSource, SpecError, TrackRef, TrackSync, TrackTransform, VideoCodec,
    VideoEncode, VideoEncoder, VideoIntents, WrittenInto, bake_measures_hdr10plus, output_codec,
    target_for_named_profile,
};
use remuxkit_core::store::Store;
use remuxkit_core::tools::Tools;

use crate::{Crop, DolbyVisionOpts, DvTargetName, EncodeOpts, dolby_vision_targets, progress};

/// Runs the crop detection for each `--crop ID:detect` and prints what it
/// finds. The offsets found take the place of `detect`. A track whose
/// picture has no black bars loses its `--crop`. `paths` holds the file
/// of each source, the input's first
pub(super) async fn detect_crops(
    tools: &Tools,
    probes: &[MediaInfo],
    paths: &[PathBuf],
    encodes: &mut EncodeOpts,
) -> anyhow::Result<()> {
    // before a detection, which takes a while
    check_video_encodes(encodes)?;
    twice("--crop", encodes.crop.iter().map(|(t, _)| *t))?;
    let mut crops = Vec::with_capacity(encodes.crop.len());
    for &(track, crop) in &encodes.crop {
        if crop != Crop::Detect {
            crops.push((track, crop));
            continue;
        }

        let source_video = || {
            let probe = probes.get(track.source)?;
            let path = paths.get(track.source)?;
            Some((probe, path, probe.video(track.id)?))
        };
        let Some((probe, path, video)) = source_video() else {
            anyhow::bail!("--crop: track {track} is not a video track of the job");
        };
        let duration = video.common.duration_secs.or(probe.container.duration_secs);
        let detecting = progress::spinner("Detecting the black bars…");
        let found = probe::detect_crop(tools, path, video, duration).await;
        detecting.finish_and_clear();

        match found? {
            Some(offsets) => {
                let [left, right, top, bottom] = offsets.offsets();
                let (shown_width, shown_height) = video.shown_size();
                let (width, height) = offsets.cropped_size(shown_width, shown_height);
                anstream::println!(
                    "video #{track}: black bars found. --crop {track}:{left},{right},{top},{bottom} leaves {width}×{height}"
                );
                crops.push((track, Crop::Offsets(offsets)));
            }
            None => anstream::println!("video #{track}: no black bars found"),
        }
    }

    encodes.crop = crops;

    Ok(())
}

/// Fails for a `--crop`, a `--scale`, a `--fel`, an `--encoder`, a
/// `--parallelism`, an `--encoder-params` or an `--encoder-set` of a track
/// without a video `--encode`
fn require_video_encodes(encodes: &EncodeOpts) -> anyhow::Result<()> {
    let crops = encodes.crop.iter().map(|(t, _)| ("--crop", *t));
    let scales = encodes.scale.iter().map(|(t, _)| ("--scale", *t));
    let fel_uses = encodes.fel.iter().map(|(t, _)| ("--fel", *t));
    let encoders = encodes.encoder.iter().map(|(t, _)| ("--encoder", *t));
    let levels = encodes
        .parallelism
        .iter()
        .map(|(t, _)| ("--parallelism", *t));
    let lines = encodes
        .encoder_params
        .iter()
        .map(|(t, _)| ("--encoder-params", *t));
    let sets = encodes
        .encoder_set
        .iter()
        .map(|(t, _)| ("--encoder-set", *t));
    let named = crops
        .chain(scales)
        .chain(fel_uses)
        .chain(encoders)
        .chain(levels)
        .chain(lines)
        .chain(sets);
    for (cli_option, track) in named {
        match of(&encodes.encode, track) {
            Some(Encode::Video(_)) => {}
            Some(Encode::Audio(_)) => {
                anyhow::bail!("{cli_option}: track {track} has an audio --encode")
            }
            None => anyhow::bail!("{cli_option}: track {track} has no --encode"),
        }
    }

    Ok(())
}

/// One transform per video track that a CLI option names. The track's
/// Dolby Vision, HDR10+ and `--encode` CLI options all go into that one
/// transform. A video encode gets the track's `--crop`, `--scale`, `--fel`,
/// `--encoder`, and its `--parallelism`, its `--encoder-params` or its
/// `--encoder-set` (`video_encode_of`). When an encode bakes the FEL of a track with HDR10+
/// of its own, new HDR10+ is measured from the composed picture. An HDR10+
/// CLI option of the track holds over that. `probes` holds the probe of
/// each source, the input's first
pub(super) fn add_video_transforms(
    spec: &mut RemuxSpec,
    probes: &[MediaInfo],
    opts: &DolbyVisionOpts,
    encodes: &EncodeOpts,
) -> anyhow::Result<()> {
    twice("--dolby-vision", opts.dolby_vision.iter().map(|(t, _)| *t))?;
    twice("--dv-rpu", opts.dv_rpu.iter().map(|(t, _)| *t))?;
    twice("--dv-generate", opts.dv_generate.iter().map(|(t, _)| *t))?;
    twice(
        "--dv-generate-measured",
        opts.dv_generate_measured.iter().copied(),
    )?;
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
    twice(
        "--measure-hdr10plus",
        opts.measure_hdr10plus.iter().copied(),
    )?;
    twice("--crop", encodes.crop.iter().map(|(t, _)| *t))?;
    twice("--scale", encodes.scale.iter().map(|(t, _)| *t))?;
    twice("--fel", encodes.fel.iter().map(|(t, _)| *t))?;
    check_video_encodes(encodes)?;

    let mut tracks = opts.tracks();
    for (track, _) in encodes.video_encodes() {
        if !tracks.contains(&track) {
            tracks.push(track);
        }
    }

    for track in tracks {
        let rpu_file = of(&opts.dv_rpu, track);
        let generate = of(&opts.dv_generate, track);
        let generate_measured = opts.dv_generate_measured.contains(&track);
        let peak = of(&opts.dv_peak, track);
        anyhow::ensure!(
            !(rpu_file.is_some() && generate.is_some()),
            "--dv-rpu: track {track} also has --dv-generate"
        );
        anyhow::ensure!(
            !(rpu_file.is_some() && generate_measured),
            "--dv-rpu: track {track} also has --dv-generate-measured"
        );
        anyhow::ensure!(
            !(generate.is_some() && generate_measured),
            "--dv-generate: track {track} also has --dv-generate-measured"
        );
        anyhow::ensure!(
            peak.is_none() || generate.is_some() || generate_measured,
            "--dv-peak: track {track} has no --dv-generate or --dv-generate-measured"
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
        let measure = opts.measure_hdr10plus.contains(&track);
        anyhow::ensure!(
            !(json.is_some() && drop),
            "--hdr10plus-json: track {track} also has --drop-hdr10plus"
        );
        anyhow::ensure!(
            !(measure && json.is_some()),
            "--measure-hdr10plus: track {track} also has --hdr10plus-json"
        );
        anyhow::ensure!(
            !(measure && drop),
            "--measure-hdr10plus: track {track} also has --drop-hdr10plus"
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
            (None, None) if generate_measured => RpuSource::MeasuredHdr10Plus {
                peak: peak.unwrap_or(PeakSource::MEASUREMENT_DEFAULT),
            },
            (None, None) => RpuSource::Track,
        };
        let crop = match of(&encodes.crop, track) {
            Some(Crop::Offsets(offsets)) => Some(offsets),
            // `detect_crops` runs before the spec is built
            Some(Crop::Detect) => {
                anyhow::bail!("--crop: the black bars of track {track} were not detected")
            }
            None => None,
        };
        let encode = match encodes.video_encodes().find(|(t, _)| *t == track) {
            Some((_, given)) => Some(video_encode_of(track, given, encodes, crop)?),
            None => None,
        };
        let source_video = probes
            .get(track.source)
            .and_then(|probe| Some((probe.video(track.id)?, &probe.container)));
        let probed = source_video.map(|(video, _)| video);
        let target = match of(&opts.dolby_vision, track) {
            Some(named) => Some(named_target(track, named, probed, encode.as_ref())?),
            None => None,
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
        let bake_measures = match (&encode, source_video) {
            (Some(encode), Some((video, container))) => {
                bake_measures_hdr10plus(encode, video, container)
            }
            _ => false,
        };
        let hdr10plus = match json {
            Some(path) => Some(Hdr10Plus::File(path)),
            None if measure => Some(Hdr10Plus::Measured),
            None if drop => Some(Hdr10Plus::Drop),
            None => bake_measures.then_some(Hdr10Plus::Measured),
        };

        spec.transforms.push(TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision,
                hdr10plus,
                encode,
            }),
        });
    }

    Ok(())
}

/// Reads the saved sets from the store into `encodes`, for a job with an
/// `--encoder-set`. Another job leaves the store alone
pub(super) fn read_saved_sets(encodes: &mut EncodeOpts) -> anyhow::Result<()> {
    if !encodes.encoder_set.is_empty() {
        encodes.saved_sets = Store::open()?.read()?;
    }

    Ok(())
}

/// Fails where the CLI options of a video encode do not go together: a
/// track with two `--encode`, `--encoder`, `--parallelism`,
/// `--encoder-params` or `--encoder-set`, one of them without a video
/// `--encode`, and what `video_settings_of` refuses. It needs no probe,
/// so it runs ahead of a crop detection
fn check_video_encodes(encodes: &EncodeOpts) -> anyhow::Result<()> {
    twice("--encode", encodes.encode.iter().map(|(t, _)| *t))?;
    twice("--encoder", encodes.encoder.iter().map(|(t, _)| *t))?;
    twice("--parallelism", encodes.parallelism.iter().map(|(t, _)| *t))?;
    twice(
        "--encoder-params",
        encodes.encoder_params.iter().map(|(t, _)| *t),
    )?;
    twice("--encoder-set", encodes.encoder_set.iter().map(|(t, _)| *t))?;
    require_video_encodes(encodes)?;
    for (track, given) in encodes.video_encodes() {
        video_settings_of(track, &given, encodes)?;
    }

    Ok(())
}

/// The video encode of `track` with what the track's other CLI options
/// give it. `given` is the encode as its `--encode` reads, and `crop` the
/// track's crop
fn video_encode_of(
    track: TrackRef,
    given: VideoEncode,
    encodes: &EncodeOpts,
    crop: Option<PictureCrop>,
) -> anyhow::Result<VideoEncode> {
    Ok(VideoEncode {
        encoder: of(&encodes.encoder, track).unwrap_or(VideoEncoder::Cpu),
        settings: video_settings_of(track, &given, encodes)?,
        crop,
        scale: of(&encodes.scale, track),
        fel: of(&encodes.fel, track),
        ..given
    })
}

/// The settings of the video encode of `track`. `given` is the encode as
/// its `--encode` reads. The track's `--encoder-params` or `--encoder-set`
/// gives the encode every parameter of its encoder, so its `--encode`
/// names the codec alone. Without either the `--encode` holds a quality,
/// and an encode without a preset takes its encoder's default preset.
/// Whether the encoder takes the parameters is validate's to say
fn video_settings_of(
    track: TrackRef,
    given: &VideoEncode,
    encodes: &EncodeOpts,
) -> anyhow::Result<EncoderSettings> {
    let codec = given.codec;
    let encoder = of(&encodes.encoder, track).unwrap_or(VideoEncoder::Cpu);
    let level = of(&encodes.parallelism, track);
    let line = of(&encodes.encoder_params, track);
    let set = of(&encodes.encoder_set, track);
    // validate refuses an encoder without the codec. So a line or a set for
    // one is left unread here
    let table = table_of(codec, encoder);
    // the CLI option that gives the parameters, what it holds them in, and
    // the parameters
    let parameters = match (line, set) {
        (Some(_), Some(_)) => anyhow::bail!(
            "--encoder-set: track {track} has --encoder-params too. A track takes its parameters from one of the two"
        ),
        (Some(line), None) => {
            let parameters = match table {
                Some(table) => read_line(table, &line).map_err(|error| {
                    let unread = unread_line(&line, &error);
                    anyhow::anyhow!("--encoder-params: track {track}: {unread}")
                })?,
                None => EncoderParameters::default(),
            };

            Some(("--encoder-params", "line", parameters))
        }
        (None, Some(name)) => {
            let parameters = match (encodes.saved_sets.find(codec, encoder, &name), table) {
                (Some(set), _) => set.parameters.clone(),
                (None, Some(_)) => {
                    let missing = missing_set(&encodes.saved_sets, codec, encoder, &name);
                    anyhow::bail!("--encoder-set: track {track}: {missing}");
                }
                (None, None) => EncoderParameters::default(),
            };

            Some(("--encoder-set", "set", parameters))
        }
        (None, None) => None,
    };

    let codec_name = codec.probe_name();
    let settings = match (given.settings.clone(), parameters) {
        (EncoderSettings::Simple { .. }, Some((cli_option, holder, _))) => anyhow::bail!(
            "{cli_option}: track {track} has a quality in its --encode. The {holder} holds the quality and the preset, so the --encode names the codec alone: --encode {track}:{codec_name}"
        ),
        (EncoderSettings::Expert(_), None) => anyhow::bail!(
            "--encode: track {track} has no quality. A video track takes ID:{codec_name},QUALITY or ID:{codec_name},QUALITY,PRESET, or its encoder's parameters with --encoder-params or --encoder-set"
        ),
        (EncoderSettings::Expert(_), Some((cli_option, holder, parameters))) => {
            anyhow::ensure!(
                level.is_none(),
                "--parallelism: track {track} has {cli_option}, whose {holder} holds every parameter of the encoder"
            );

            EncoderSettings::Expert(parameters)
        }
        (mut settings @ EncoderSettings::Simple { .. }, None) => {
            let preset = settings.preset();
            settings.set_preset(preset.or_else(|| encoder.default_preset(codec)));
            settings.set_parallelism(level);

            settings
        }
    };

    Ok(settings)
}

/// How a message about saved sets names the encoder `encoder` of `codec`:
/// `x265`, `NVENC for AV1`. A GPU encoder has sets for each codec it
/// writes
pub(super) fn owner_of_sets(codec: VideoCodec, encoder: VideoEncoder) -> String {
    let name = encoder.codec_encoder_name(codec);
    match encoder.on_gpu() {
        true => format!("{name} for {codec}"),
        false => name.to_owned(),
    }
}

/// That `sets` hold no set named `name` for `encoder` of `codec`, with the
/// names of the sets that encoder has
pub(super) fn missing_set(
    sets: &SavedSets,
    codec: VideoCodec,
    encoder: VideoEncoder,
    name: &str,
) -> String {
    let owner = owner_of_sets(codec, encoder);
    let held: Vec<String> = (sets.of(codec, encoder))
        .map(|set| format!("\"{}\"", set.name))
        .collect();
    match held.is_empty() {
        true => format!("{owner} has no saved sets"),
        false => format!(
            "{owner} has no saved set \"{name}\". Its sets are {}",
            held.join(", ")
        ),
    }
}

/// Why `line` does not read, with the place in it where the part that
/// does not read starts: `a quote is never closed, at character 35 of the
/// line`
pub(super) fn unread_line(line: &str, error: &LineError) -> String {
    let before = line.char_indices().take_while(|(at, _)| *at < error.at);
    let character = before.count() + 1;

    format!("{error}, at character {character} of the line")
}

/// The target `named` asks of `track`. `probed` is the track as the probe
/// saw it, and `encode` its encode. A name of one codec's family is
/// refused for an output of the other codec. `resolve_named_targets` turns
/// the target into the profile it names, once the RPU files are read
fn named_target(
    track: TrackRef,
    named: DvTargetName,
    probed: Option<&VideoTrack>,
    encode: Option<&VideoEncode>,
) -> anyhow::Result<DvTarget> {
    // a track that is not video, or of a codec remuxkit does not write, is
    // validate's to refuse
    let codec = probed.and_then(|video| output_codec(video, encode));
    if let (Some(family), Some(codec)) = (named.codec, codec)
        && family != codec
    {
        anyhow::bail!(
            "--dolby-vision: track {track} is written as {codec}, so its targets are {}",
            dolby_vision_targets(codec)
        );
    }

    Ok(named.target)
}

/// Each Dolby Vision target of `spec` as the profile it names. A target
/// names the profile the track comes out as, so a target that kept RPUs
/// come out as once an encode changes the codec is `Keep`. So is one that
/// kept RPUs come out as once a Matroska output gives them a record.
/// `probes` holds the probe of each source, the input's first. `files`
/// holds what each picked file was read to hold
pub(super) fn resolve_named_targets(
    spec: &mut RemuxSpec,
    probes: &[MediaInfo],
    files: &HdrMetadataFiles,
) {
    let written_into: Vec<WrittenInto> = (spec.transforms.iter())
        .map(|transform| spec.written_into(transform.track))
        .collect();
    for (transform, written_into) in spec.transforms.iter_mut().zip(written_into) {
        let track = transform.track;
        let probed = probes.get(track.source).and_then(|p| p.video(track.id));
        let (Some(video), Intents::Video(set)) = (probed, &mut transform.intents) else {
            continue;
        };
        let codec = output_codec(video, set.encode.as_ref());
        if let (Some(dv), Some(codec)) = (&mut set.dolby_vision, codec) {
            dv.target = target_for_named_profile(dv, video, files, codec, written_into);
        }
    }
}

/// One transform per audio track with an `--encode`, with the `--downmix`
/// of the track
pub(super) fn add_audio_encodes(spec: &mut RemuxSpec, opts: &EncodeOpts) -> anyhow::Result<()> {
    twice("--encode", opts.encode.iter().map(|(t, _)| *t))?;
    twice("--downmix", opts.downmix.iter().map(|(t, _)| *t))?;
    for &(track, _) in &opts.downmix {
        match of(&opts.encode, track) {
            Some(Encode::Audio(_)) => {}
            Some(Encode::Video(_)) => {
                anyhow::bail!("--downmix: track {track} has a video --encode")
            }
            None => anyhow::bail!("--downmix: track {track} has no --encode"),
        }
    }

    for (track, encode) in opts.audio_encodes() {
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
            // a second `--encode` of the track is refused by
            // `add_audio_encodes`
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
pub(super) fn twice(
    cli_option: &str,
    tracks: impl Iterator<Item = TrackRef>,
) -> anyhow::Result<()> {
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
