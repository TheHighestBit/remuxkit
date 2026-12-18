use std::path::{Path, PathBuf};

use anyhow::Context as _;
use remuxkit_core::ops::extract::{
    attachment_path, chapters_path, derived_path, extraction_refusal, metadata_path,
};
use remuxkit_core::probe::{self, Attachment, MediaInfo, TrackCommon, TrackKind};
use remuxkit_core::spec::{
    Destination, ExtractRef, Extraction, Intents, RemuxSpec, TrackRef, TrackSelection,
};
use remuxkit_core::tools::Tools;

use super::remux::finish;
use crate::{ExtractItem, ExtractOpts, progress};

/// Probe, detect the crops `--crop ID:detect` asks for, build the
/// extract-only spec, and run it
pub(crate) async fn run(tools: &Tools, path: PathBuf, mut opts: ExtractOpts) -> anyhow::Result<()> {
    super::transform::read_saved_sets(&mut opts.encode)?;
    let probing = progress::spinner("Probing input…");
    let probes = vec![probe::probe_with(tools, &path).await?];
    probing.finish_and_clear();
    let paths = [path.clone()];
    super::transform::detect_crops(tools, &probes, &paths, &mut opts.encode).await?;
    let spec = build_spec(&probes, path, &opts)?;

    finish(tools, spec, probes, opts.dry_run).await
}

/// The input left alone, every item and every extractable track of a
/// `--kind` written to a file of its own
fn build_spec(
    probes: &[MediaInfo],
    input: PathBuf,
    opts: &ExtractOpts,
) -> anyhow::Result<RemuxSpec> {
    let metadata: Vec<ExtractItem> = opts
        .extract_rpus
        .iter()
        .chain(&opts.extract_hdr10plus)
        .cloned()
        .collect();
    // the pass reads the metadata of a bare HEVC stream or an IVF file, and
    // writes its conversion. Validation refuses an AV1 stream of OBUs, and
    // names IVF
    let container = &probes[0].container;
    let stream_for_the_pass = container.is_bare_or_obu_stream()
        && (!metadata.is_empty() || !opts.dolby_vision.tracks().is_empty());
    // ffmpeg reads containers other than Matroska. `extractable` still
    // refuses such a file for a track without an encode. remuxkit's MP4
    // reader says which tracks of an MP4 it reads
    let any_encode = !opts.encode.encode.is_empty();
    anyhow::ensure!(
        container.is_matroska() || container.is_mp4() || stream_for_the_pass || any_encode,
        "`{}` is neither a Matroska nor an MP4 file",
        input.display()
    );
    let mut spec = RemuxSpec::keeping_all_to(&probes[0], input, Destination::Untouched);
    spec.overwrite = opts.overwrite;
    super::transform::add_video_transforms(&mut spec, probes, &opts.dolby_vision, &opts.encode)?;
    super::transform::add_audio_encodes(&mut spec, &opts.encode)?;

    let mut kinds: Vec<TrackKind> = Vec::new();
    for kind in opts.kind.iter().map(|k| TrackKind::from(*k)) {
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    let mut items = opts.items.clone();
    for kind in &kinds {
        for selection in probes[0].tracks.iter().filter_map(TrackSelection::keeping) {
            let track = selection.track_ref();
            let listed = items.iter().any(|(t, _)| *t == ExtractRef::Track(track));
            if selection.kind == *kind && !listed && extractable(&spec, probes, track).is_ok() {
                items.push((ExtractRef::Track(track), None));
            }
        }
    }
    // a kind that names no track is an error whatever the attachments add
    if items.is_empty() && !kinds.is_empty() {
        let kinds: Vec<String> = kinds.iter().map(ToString::to_string).collect();
        anyhow::bail!(
            "`{}` has no extractable {} track",
            spec.input.display(),
            kinds.join(" or ")
        );
    }
    // the metadata files first, since they may carry the conversions
    add_extractions(&mut spec, probes, &metadata, opts.dir.as_deref())?;

    for track in opts.dolby_vision.tracks() {
        let cli_option = opts.dolby_vision.cli_option(track);
        extractable(&spec, probes, track).map_err(|e| anyhow::anyhow!("{cli_option}: {e}"))?;
        let listed = items.iter().any(|(t, _)| *t == ExtractRef::Track(track));

        let carried = spec
            .transform(track)
            .is_some_and(|intents| spec.extractions_carry(track, intents));
        if !listed && !carried {
            items.push((ExtractRef::Track(track), None));
        }
    }
    for &(track, _) in &opts.encode.encode {
        extractable(&spec, probes, track).map_err(|e| anyhow::anyhow!("--encode: {e}"))?;
        let listed = items.iter().any(|(t, _)| *t == ExtractRef::Track(track));
        if !listed {
            items.push((ExtractRef::Track(track), None));
        }
    }
    items.extend(opts.attachments.iter().cloned());
    let chapters = opts.extract_chapters.iter();
    items.extend(chapters.map(|path| (ExtractRef::Chapters, path.clone())));
    add_extractions(&mut spec, probes, &items, opts.dir.as_deref())?;

    Ok(spec)
}

/// One extraction per item: the path as given, else the derived name in
/// `dir`, beside the input by default
pub(super) fn add_extractions(
    spec: &mut RemuxSpec,
    probes: &[MediaInfo],
    items: &[(ExtractRef, Option<PathBuf>)],
    dir: Option<&Path>,
) -> anyhow::Result<()> {
    let dir = dir.map_or_else(
        || spec.input.parent().unwrap_or(Path::new("")).to_owned(),
        Path::to_owned,
    );
    for (subject, path) in items {
        let listed = spec.extracts.iter().any(|e| e.subject() == *subject);
        anyhow::ensure!(!listed, "{subject}: listed twice");

        let derived = match *subject {
            ExtractRef::Track(track) => {
                let (common, selection) = extractable(spec, probes, track)?;
                derived_path(spec, probes, &dir, common, &selection).expect("extractable")
            }
            ExtractRef::Attachment(id) => {
                attachment_path(spec, &dir, attachment(spec, probes, id)?)
            }
            ExtractRef::Rpu(track) | ExtractRef::Hdr10Plus(track) => {
                metadata_path(spec, &dir, *subject).with_context(|| {
                    format!(
                        "track {track}: there is no added file {}",
                        TrackRef::source_label(track.source)
                    )
                })?
            }
            ExtractRef::Chapters => chapters_path(spec, &dir),
        };
        let path = path.clone().unwrap_or(derived);
        let mut extraction = match *subject {
            ExtractRef::Track(track) => Extraction::track(track, path),
            ExtractRef::Attachment(id) => Extraction::attachment(id, path),
            ExtractRef::Rpu(track) => Extraction::rpu(track, path),
            ExtractRef::Hdr10Plus(track) => Extraction::hdr10plus(track, path),
            ExtractRef::Chapters => Extraction::chapters(path),
        };
        extraction.normalise_path(spec, probes);
        spec.extracts.push(extraction);
    }

    Ok(())
}

/// The input's attachment `id`, when the extraction can read it
fn attachment<'p>(
    spec: &RemuxSpec,
    probes: &'p [MediaInfo],
    id: u64,
) -> anyhow::Result<&'p Attachment> {
    let a = probes[0]
        .attachments
        .iter()
        .find(|a| a.id == id)
        .with_context(|| {
            format!(
                "attachment {id} does not exist in `{}`",
                spec.input.display()
            )
        })?;
    anyhow::ensure!(
        probes[0].container.extraction_reads_attachments(),
        "attachment {id}: `{}` is neither a Matroska nor an MP4 file",
        spec.input.display()
    );

    Ok(a)
}

/// The track and the selection its file is named by, when the extraction
/// can write it: the spec's selection carries the language and flag edits, a
/// dropped track keeps the probe's
fn extractable<'p>(
    spec: &RemuxSpec,
    probes: &'p [MediaInfo],
    track: TrackRef,
) -> anyhow::Result<(&'p TrackCommon, TrackSelection)> {
    let (source, probe) = spec
        .source_path(track.source)
        .zip(probes.get(track.source))
        .with_context(|| {
            format!(
                "track {track}: there is no added file {}",
                TrackRef::source_label(track.source)
            )
        })?;

    // a derived track is found by its source track. Its identity selection
    // keeps the derived number
    let found = probe.tracks.iter().find_map(|t| {
        let identity = if track.is_derived() {
            TrackSelection::keeping_derived(track, t)?
        } else {
            TrackSelection::keeping_from(track.source, t)?
        };
        if identity.id != track.id {
            return None;
        }
        Some((t.common()?, identity))
    });
    let Some((common, identity)) = found else {
        anyhow::bail!("track {track} does not exist in `{}`", source.display());
    };

    // a bare stream's converted track is written by its last pass, and an
    // encoded track by ffmpeg, which reads more than Matroska. Validation
    // refuses the conversion of an AV1 stream of OBUs. The refusal of a
    // track of an MP4 names the reason of remuxkit's MP4 reader
    let converted_stream =
        probe.container.is_bare_or_obu_stream() && spec.transform(track).is_some();
    let encoded = spec.transform(track).and_then(Intents::encode).is_some();
    anyhow::ensure!(
        !track.is_derived() || encoded,
        "track {track} has no --encode"
    );
    anyhow::ensure!(
        probe.container.is_matroska() || probe.container.is_mp4() || converted_stream || encoded,
        "track {track}: `{}` is neither a Matroska nor an MP4 file",
        source.display()
    );

    let selection = spec
        .tracks
        .iter()
        .find(|t| t.track_ref() == track)
        .cloned()
        .unwrap_or(identity);
    if let Some(refusal) = extraction_refusal(spec, probe, track, common) {
        return Err(refusal.into());
    }

    Ok((common, selection))
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use super::*;
    use crate::commands::remux::render_plan;
    use crate::theme::Theme;
    use crate::{Kind, parse_dolby_vision};
    use remuxkit_core::plan::plan;
    use remuxkit_core::probe::{DvProfile, Mp4Answer, Mp4Facts, Mp4Refusal, Track};
    use remuxkit_core::spec::{
        AudioCodec, AudioEncode, Downmix, Encode, EncoderSettings, Preset, SpecError, VideoCodec,
        VideoEncode, VideoEncoder,
    };
    use remuxkit_core::testing::{
        attachment, audio, dolby_vision_7, fixture, green_mile_in_av1, green_mile_in_ivf,
        green_mile_in_p10_0, hdr10, info, mp4_extraction_facts, mp4_pass_facts, plan_context,
        subtitle, video,
    };

    fn extract_opts() -> ExtractOpts {
        ExtractOpts {
            items: Vec::new(),
            kind: Vec::new(),
            attachments: Vec::new(),
            extract_rpus: Vec::new(),
            extract_hdr10plus: Vec::new(),
            extract_chapters: None,
            dolby_vision: crate::DolbyVisionOpts::default(),
            encode: crate::EncodeOpts::default(),
            dir: None,
            overwrite: false,
            dry_run: false,
        }
    }

    fn track(id: u64) -> ExtractRef {
        ExtractRef::Track(TrackRef::input(id))
    }

    fn att(id: u64) -> ExtractRef {
        ExtractRef::Attachment(id)
    }

    fn paths(spec: &RemuxSpec) -> Vec<&Path> {
        spec.extracts.iter().map(Extraction::path).collect()
    }

    #[test]
    fn names_follow_the_input_and_the_track() {
        let green = fixture("green-mile");
        let mut opts = extract_opts();
        opts.items = vec![
            (track(2), None),
            (track(4), Some("subs/eng.sup".into())),
            (track(0), None),
        ];

        let spec = build_spec(from_ref(&green), "movies/in.mkv".into(), &opts).unwrap();
        assert_eq!(spec.destination, Destination::Untouched);
        assert_eq!(
            paths(&spec),
            [
                Path::new("movies/in.en.ac3"),
                Path::new("subs/eng.sup"),
                Path::new("movies/in.hevc")
            ]
        );
        assert_eq!(spec.validate(&plan_context(&green)), Ok(()));

        opts.dir = Some("out".into());
        opts.overwrite = true;
        let spec = build_spec(from_ref(&green), "movies/in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [
                Path::new("out/in.en.ac3"),
                Path::new("subs/eng.sup"),
                Path::new("out/in.hevc")
            ],
            "--dir re-homes the derived names only"
        );
        assert!(spec.overwrite);
    }

    #[test]
    fn taken_names_step_aside() {
        let green = fixture("green-mile");
        let mut opts = extract_opts();
        // two Portuguese tracks; the named path holds the plain name
        opts.items = vec![(track(18), Some("in.pt.sup".into())), (track(17), None)];
        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [Path::new("in.pt.sup"), Path::new("in.pt.17.sup")]
        );

        // in another folder the name is free
        opts.items[0].1 = Some("subs/in.pt.sup".into());
        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [Path::new("subs/in.pt.sup"), Path::new("in.pt.sup")]
        );

        // `./` and the bare name are one folder, as is `--dir .`
        opts.items = vec![(track(18), Some("./in.pt.sup".into())), (track(17), None)];
        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [Path::new("./in.pt.sup"), Path::new("in.pt.17.sup")]
        );
        opts.items = vec![(track(18), Some("in.pt.sup".into())), (track(17), None)];
        opts.dir = Some(".".into());
        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [Path::new("in.pt.sup"), Path::new("./in.pt.17.sup")]
        );
    }

    #[test]
    fn a_kind_adds_what_is_not_named() {
        let green = fixture("green-mile");
        let mut opts = extract_opts();
        opts.items = vec![(track(3), Some("commentary.ac3".into()))];
        opts.kind = vec![Kind::Audio, Kind::Audio];

        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [
                Path::new("commentary.ac3"),
                Path::new("in.en.thd"),
                Path::new("in.en.ac3")
            ],
            "the named track is skipped, the repeated kind adds nothing"
        );
    }

    #[test]
    fn the_dry_run_shows_a_path_blocker() {
        let green = fixture("green-mile");
        let mut opts = extract_opts();
        opts.items = vec![(track(2), Some("in.mkv".into()))];
        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();

        let out = render_plan(
            &spec,
            &plan(&spec, &plan_context(&green)),
            &[],
            &Theme::plain(),
        );
        assert!(
            out.contains("Cannot run:\n  ! an extraction to `in.mkv` collides"),
            "got: {out}"
        );
    }

    #[test]
    fn a_kind_that_names_nothing_is_an_error() {
        let mut probe = info(vec![video(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        probe.attachments.push(attachment(1));
        let mut opts = extract_opts();
        opts.kind = vec![Kind::Video, Kind::Video, Kind::Audio];
        opts.attachments = vec![(att(1), None)];

        let err = build_spec(from_ref(&probe), "in.mkv".into(), &opts).unwrap_err();
        assert_eq!(
            err.to_string(),
            "`in.mkv` has no extractable video or audio track"
        );
    }

    #[test]
    fn a_kind_passes_over_a_track_the_extraction_cannot_decode() {
        let subtitle_of = |index, algorithm| {
            let mut track = subtitle(index);
            if let Track::Subtitle(s) = &mut track {
                s.common.codec_id = Some("S_TEXT/UTF8".to_owned());
                let encoding = remuxkit_core::probe::TrackEncoding { kind: 0, algorithm };
                s.common.content_encodings = vec![encoding];
            }
            track
        };
        // zlib, then bzlib
        let mut probe = info(vec![video(0), subtitle_of(1, 0), subtitle_of(2, 1)]);
        probe.container.format = Some("matroska,webm".to_owned());
        remuxkit_core::testing::give_tracks_numbers_and_uids(&mut probe);
        let mut opts = extract_opts();
        opts.kind = vec![Kind::Subtitle];

        let spec = build_spec(from_ref(&probe), "in.mkv".into(), &opts).unwrap();
        let tracks: Vec<ExtractRef> = spec.extracts.iter().map(Extraction::subject).collect();
        assert_eq!(tracks, [track(1)]);
    }

    #[test]
    fn items_are_checked() {
        let green = fixture("green-mile");
        let mut opts = extract_opts();
        opts.items = vec![(track(99), None)];
        let err = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap_err();
        assert!(
            err.to_string().starts_with("track 99 does not exist"),
            "got: {err}"
        );

        opts.items = vec![(track(4), None), (track(4), Some("x.sup".into()))];
        let err = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap_err();
        assert!(err.to_string().contains("listed twice"), "got: {err}");

        opts.items = vec![(ExtractRef::Track(TrackRef::new(1, 0)), None)];
        let err = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap_err();
        assert!(err.to_string().contains("no added file A"), "got: {err}");

        // a codec the extraction has no output format for
        let mut dvb = subtitle(1);
        if let Track::Subtitle(s) = &mut dvb {
            s.common.codec_id = Some("S_DVBSUB".to_owned());
        }
        let mut synthetic = info(vec![video(0), dvb]);
        synthetic.container.format = Some("matroska".to_owned());
        opts.items = vec![(track(1), None)];
        let err = build_spec(from_ref(&synthetic), "in.mkv".into(), &opts).unwrap_err();
        assert!(err.to_string().contains("S_DVBSUB"), "got: {err}");

        opts.items.clear();
        opts.kind = vec![Kind::Subtitle];
        let err = build_spec(from_ref(&synthetic), "in.mkv".into(), &opts).unwrap_err();
        assert!(
            err.to_string().contains("no extractable subtitle track"),
            "got: {err}"
        );

        synthetic.container.format = Some("mpegts".to_owned());
        let err = build_spec(from_ref(&synthetic), "in.ts".into(), &opts).unwrap_err();
        assert!(
            err.to_string()
                .contains("neither a Matroska nor an MP4 file"),
            "got: {err}"
        );

        // the conversion's id, named by its CLI option
        opts.kind.clear();
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("99:8.1").unwrap()];
        let err = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("--dolby-vision: track 99 does not exist"),
            "got: {err}"
        );
        // named by an edit alone, the error carries that CLI option
        opts.dolby_vision.dolby_vision.clear();
        opts.dolby_vision.dv_crop = vec![TrackRef::input(99)];
        let err = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("--dv-crop: track 99 does not exist"),
            "got: {err}"
        );
    }

    #[test]
    fn a_bare_stream_is_taken_for_its_conversion_alone() {
        let mut bare = info(vec![video(0)]);
        bare.container.format = Some("hevc".to_owned());
        if let Track::Video(v) = &mut bare.tracks[0] {
            v.common.codec_id = Some("V_MPEGH/ISO/HEVC".to_owned());
        }
        let mut opts = extract_opts();
        let err = build_spec(from_ref(&bare), "in.hevc".into(), &opts).unwrap_err();
        assert!(
            err.to_string()
                .contains("neither a Matroska nor an MP4 file"),
            "got: {err}"
        );

        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];
        let spec = build_spec(from_ref(&bare), "in.hevc".into(), &opts).unwrap();
        assert_eq!(spec.transforms.len(), 1);
        assert_eq!(paths(&spec).len(), 1);
        assert_ne!(paths(&spec)[0], Path::new("in.hevc"), "not over the input");
    }

    #[test]
    fn attachments_keep_their_names_beside_the_input() {
        let lantern = fixture("lantern");
        let mut opts = extract_opts();
        opts.attachments = vec![(att(2), None), (att(1), Some("art/front.jpg".into()))];

        let spec = build_spec(from_ref(&lantern), "movies/in.mkv".into(), &opts).unwrap();
        assert_eq!(spec.destination, Destination::Untouched);
        assert_eq!(
            paths(&spec),
            [Path::new("movies/lantern.ttf"), Path::new("art/front.jpg")]
        );
        assert_eq!(spec.validate(&plan_context(&lantern)), Ok(()));

        opts.dir = Some("out".into());
        opts.items = vec![(track(1), None)];
        let spec = build_spec(from_ref(&lantern), "movies/in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec)[..2],
            [Path::new("out/in.en.aac"), Path::new("out/lantern.ttf")],
            "tracks first, then the attachments, all in --dir"
        );

        opts.attachments = vec![(att(9), None)];
        let err = build_spec(from_ref(&lantern), "in.mkv".into(), &opts).unwrap_err();
        assert!(
            err.to_string().starts_with("attachment 9 does not exist"),
            "got: {err}"
        );
        opts.attachments = vec![(att(1), None), (att(1), Some("x.jpg".into()))];
        let err = build_spec(from_ref(&lantern), "in.mkv".into(), &opts).unwrap_err();
        assert!(err.to_string().contains("listed twice"), "got: {err}");
    }

    #[test]
    fn the_cli_option_alone_converts_and_writes() {
        let clip = fixture("transformers");
        let mut opts = extract_opts();
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];

        let spec = build_spec(from_ref(&clip), "in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("in.en.hevc")]);
        assert_eq!(spec.validate(&plan_context(&clip)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&clip)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-transformers-extract-dolby-vision", rendered);

        // a listed item keeps its path
        opts.items = vec![(track(0), Some("video.hevc".into()))];
        let spec = build_spec(from_ref(&clip), "in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("video.hevc")]);
        assert_eq!(spec.transforms.len(), 1);

        // the converted RPUs alone: the stream is not written
        opts.items.clear();
        opts.extract_rpus = vec![(ExtractRef::Rpu(TrackRef::input(0)), None)];
        let spec = build_spec(from_ref(&clip), "movies/in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("movies/in.rpu.bin")]);
        assert_eq!(spec.validate(&plan_context(&clip)), Ok(()));

        // the HDR10+ file carries no Dolby Vision option, so the stream is
        // written beside it
        opts.extract_rpus.clear();
        opts.extract_hdr10plus = vec![(ExtractRef::Hdr10Plus(TrackRef::input(0)), None)];
        let spec = build_spec(from_ref(&clip), "movies/in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [
                Path::new("movies/in.hdr10plus.json"),
                Path::new("movies/in.en.hevc")
            ]
        );
    }

    #[test]
    fn the_encode_alone_writes_the_encoded_file() {
        let green = fixture("green-mile");
        let eac3 = AudioEncode {
            codec: AudioCodec::Eac3,
            bitrate_kbps: Some(768),
            downmix: None,
        };
        let mut opts = extract_opts();
        opts.encode.encode = vec![(TrackRef::input(1), Encode::Audio(eac3))];

        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("in.en.eac3")]);
        assert_eq!(spec.validate(&plan_context(&green)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&green)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-extract-encode", rendered);

        // a listed item keeps its path, and the downmix is set on the encode
        opts.items = vec![(track(1), Some("stereo.eac3".into()))];
        opts.encode.downmix = vec![(TrackRef::input(1), Downmix::Stereo)];
        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("stereo.eac3")]);
        assert_eq!(
            (spec.transform(TrackRef::input(1))).and_then(Intents::audio_encode),
            Some(AudioEncode {
                downmix: Some(Downmix::Stereo),
                ..eac3
            })
        );

        opts.encode.encode = vec![(TrackRef::input(99), Encode::Audio(eac3))];
        opts.encode.downmix.clear();
        let err = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("--encode: track 99 does not exist"),
            "got: {err}"
        );
    }

    #[test]
    fn a_video_encode_alone_writes_the_encoded_stream() {
        let green = fixture("green-mile");
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(28, Some(Preset::SvtAv1(6))),
            crop: None,
            scale: None,
            fel: None,
        };
        let mut opts = extract_opts();
        opts.encode.encode = vec![(TrackRef::input(0), Encode::Video(av1.clone()))];

        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("in.ivf")]);
        assert_eq!(spec.validate(&plan_context(&green)), Ok(()));
        assert_eq!(
            (spec.transform(TrackRef::input(0))).and_then(Intents::video_encode),
            Some(av1)
        );
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&green)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-extract-video-encode", rendered);
    }

    #[test]
    fn a_gpu_av1_encode_alone_writes_an_ivf_file() {
        let green = fixture("green-mile");
        let video = TrackRef::input(0);
        let av1 = VideoEncode {
            codec: VideoCodec::Av1,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(18, None),
            crop: None,
            scale: None,
            fel: None,
        };
        let mut opts = extract_opts();
        opts.encode.encode = vec![(video, Encode::Video(av1))];
        opts.encode.encoder = vec![(video, VideoEncoder::Qsv)];

        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("in.ivf")]);
        // Quick Sync's AV1 is offered on Windows alone
        let validated = spec.validate(&plan_context(&green));
        assert_eq!(validated.is_ok(), cfg!(windows), "{validated:?}");
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&green)),
            &[],
            &Theme::plain(),
        );
        // off Windows the plan also says why it cannot run
        if cfg!(windows) {
            insta::assert_snapshot!("dry-run-green-mile-extract-gpu-av1-encode", rendered);
        } else {
            assert!(
                rendered.contains("Quick Sync does not encode AV1 here"),
                "{rendered}"
            );
        }
    }

    #[test]
    fn a_derived_id_writes_the_encode_beside_its_source_track() {
        let green = fixture("green-mile");
        let derived = TrackRef::input(2).nth_derived(1);
        let ac3 = AudioEncode {
            codec: AudioCodec::Ac3,
            bitrate_kbps: Some(192),
            downmix: None,
        };
        let mut opts = extract_opts();
        opts.items = vec![(track(2), None)];
        opts.encode.encode = vec![(derived, Encode::Audio(ac3))];
        opts.encode.downmix = vec![(derived, Downmix::Stereo)];

        // both are AC-3, so the second name takes the derived track's id
        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [Path::new("in.en.ac3"), Path::new("in.en.2.1.ac3")]
        );
        assert_eq!(spec.validate(&plan_context(&green)), Ok(()));
        assert!(
            spec.tracks.iter().all(|t| !t.track_ref().is_derived()),
            "the container is left alone"
        );

        opts.items = vec![(ExtractRef::Track(derived), None)];
        opts.encode.encode.clear();
        opts.encode.downmix.clear();
        let err = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap_err();
        assert_eq!(err.to_string(), "track 2.1 has no --encode");
    }

    #[test]
    fn an_encode_reads_a_file_that_is_not_matroska() {
        let mut mp4 = info(vec![video(0), audio(1), audio(2)]);
        mp4.container.format = Some("mov,mp4".to_owned());
        let flac = AudioEncode {
            codec: AudioCodec::Flac,
            bitrate_kbps: None,
            downmix: None,
        };
        let mut opts = extract_opts();
        opts.encode.encode = vec![(TrackRef::input(1), Encode::Audio(flac))];

        let spec = build_spec(from_ref(&mp4), "in.mp4".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("in.flac")]);

        // a track without an encode is read by remuxkit's MP4 reader, and
        // this probe has nothing of it
        opts.items = vec![(track(2), None)];
        let err = build_spec(from_ref(&mp4), "in.mp4".into(), &opts).unwrap_err();
        assert_eq!(
            err.downcast_ref::<SpecError>(),
            Some(&SpecError::ExtractNotMatroska {
                subject: ExtractRef::Track(TrackRef::input(2))
            })
        );
    }

    #[test]
    fn an_mp4_file_gives_the_tracks_its_reader_serves_and_its_covers() {
        let mut mp4 = info(vec![video(0), audio(1), subtitle(2)]);
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let refused = Mp4Answer::Refused(Mp4Refusal::NoTrack);
        for (track, (codec_id, extraction)) in mp4.tracks.iter_mut().zip([
            ("V_MPEGH/ISO/HEVC", Mp4Answer::Served),
            ("A_EAC3", Mp4Answer::Served),
            ("S_TEXT/UTF8", refused),
        ]) {
            let common = match track {
                Track::Video(video) => &mut video.common,
                Track::Audio(audio) => &mut audio.common,
                Track::Subtitle(subtitle) => &mut subtitle.common,
                Track::Other { .. } => unreachable!("the tracks are selectable"),
            };
            common.number = Some(u64::from(common.index) + 1);
            common.codec_id = Some(codec_id.to_owned());
            common.mp4 = Some(mp4_extraction_facts(extraction));
        }
        let mut cover = attachment(1);
        cover.filename = Some("cover.jpg".to_owned());
        mp4.attachments = vec![cover];
        let mut opts = extract_opts();
        opts.items = vec![(track(0), None), (track(1), None)];
        opts.attachments = vec![(att(1), None)];

        let spec = build_spec(from_ref(&mp4), "movies/in.mp4".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [
                Path::new("movies/in.hevc"),
                Path::new("movies/in.eac3"),
                Path::new("movies/cover.jpg")
            ]
        );
        assert_eq!(spec.validate(&plan_context(&mp4)), Ok(()));

        // the refusal names the reader's reason
        opts.items = vec![(track(2), None)];
        let err = build_spec(from_ref(&mp4), "in.mp4".into(), &opts).unwrap_err();
        assert_eq!(
            err.downcast_ref::<SpecError>(),
            Some(&SpecError::ExtractMp4Refused {
                track: TrackRef::input(2),
                refusal: Mp4Refusal::NoTrack
            })
        );
        // and a kind passes over the track
        opts.items.clear();
        opts.kind = vec![Kind::Subtitle];
        let err = build_spec(from_ref(&mp4), "in.mp4".into(), &opts).unwrap_err();
        assert!(
            err.to_string().contains("no extractable subtitle track"),
            "got: {err}"
        );
    }

    /// remuxkit's MP4 reader serves an MP4 video for the pass. Its converted
    /// RPUs are extracted, and so is its converted stream. A refusal names
    /// the reader's reason
    #[test]
    fn an_mp4_video_gives_its_rpus_and_its_conversion() {
        let mut mp4 = info(vec![dolby_vision_7(0)]);
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let served = mp4_pass_facts();
        if let Track::Video(video) = &mut mp4.tracks[0] {
            video.common.number = Some(1);
            video.common.mp4 = Some(served);
        }
        let mut opts = extract_opts();
        let video = TrackRef::input(0);
        opts.extract_rpus = vec![(ExtractRef::Rpu(video), None)];
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];

        let spec = build_spec(from_ref(&mp4), "movies/in.mp4".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("movies/in.rpu.bin")]);
        assert_eq!(spec.validate(&plan_context(&mp4)), Ok(()));
        let mut stream = extract_opts();
        stream.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:8.1").unwrap()];
        let spec = build_spec(from_ref(&mp4), "movies/in.mp4".into(), &stream).unwrap();
        assert_eq!(paths(&spec), [Path::new("movies/in.hevc")]);
        assert_eq!(spec.validate(&plan_context(&mp4)), Ok(()));

        let refusal = Mp4Refusal::NoTrack;
        if let Track::Video(video) = &mut mp4.tracks[0] {
            video.common.mp4 = Some(Mp4Facts {
                pass: Mp4Answer::Refused(refusal),
                ..served
            });
        }
        let spec = build_spec(from_ref(&mp4), "in.mp4".into(), &opts).unwrap();
        let subject = ExtractRef::Rpu(video);
        assert_eq!(
            spec.validate(&plan_context(&mp4)),
            Err(vec![
                SpecError::ExtractMetadataMp4Refused { subject, refusal },
                SpecError::TransformMp4Refused {
                    track: video,
                    refusal
                },
            ])
        );
    }

    #[test]
    fn an_mp4_video_gives_its_measured_hdr10plus() {
        let mut mp4 = info(vec![hdr10(0)]);
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let served = mp4_pass_facts();
        if let Track::Video(video) = &mut mp4.tracks[0] {
            video.common.number = Some(1);
            video.common.mp4 = Some(served);
            video.pix_fmt = Some("yuv420p10le".to_owned());
            video.color.matrix = Some("bt2020nc".to_owned());
        }
        let mut opts = extract_opts();
        let video = TrackRef::input(0);
        opts.extract_hdr10plus = vec![(ExtractRef::Hdr10Plus(video), None)];
        opts.dolby_vision.measure_hdr10plus = vec![video];

        let spec = build_spec(from_ref(&mp4), "movies/in.mp4".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("movies/in.hdr10plus.json")]);
        assert_eq!(spec.validate(&plan_context(&mp4)), Ok(()));

        let refusal = Mp4Refusal::NoTrack;
        if let Track::Video(video) = &mut mp4.tracks[0] {
            video.common.mp4 = Some(Mp4Facts {
                pass: Mp4Answer::Refused(refusal),
                ..served
            });
        }
        let spec = build_spec(from_ref(&mp4), "in.mp4".into(), &opts).unwrap();
        let subject = ExtractRef::Hdr10Plus(video);
        assert_eq!(
            spec.validate(&plan_context(&mp4)),
            Err(vec![
                SpecError::ExtractMetadataMp4Refused { subject, refusal },
                SpecError::TransformMp4Refused {
                    track: video,
                    refusal
                },
            ])
        );
    }

    #[test]
    fn dry_run_renders_an_attachment() {
        let lantern = fixture("lantern");
        let mut opts = extract_opts();
        opts.attachments = vec![(att(1), None)];

        let spec = build_spec(from_ref(&lantern), "in.mkv".into(), &opts).unwrap();
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&lantern)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-lantern-extract-attachment", rendered);
    }

    #[test]
    fn dry_run_renders_two_items() {
        let green = fixture("green-mile");
        let mut opts = extract_opts();
        opts.items = vec![(track(2), None), (track(4), Some("eng.sup".into()))];

        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&green)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-extract", rendered);
    }

    #[test]
    fn dry_run_renders_a_kind() {
        let green = fixture("green-mile");
        let mut opts = extract_opts();
        opts.kind = vec![Kind::Subtitle];
        opts.dir = Some("subs".into());

        let spec = build_spec(from_ref(&green), "in.mkv".into(), &opts).unwrap();
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&green)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-extract-subtitles", rendered);
    }

    #[test]
    fn the_rpus_and_hdr10plus_of_an_av1_track_are_extracted() {
        let av1 = green_mile_in_av1();
        let video = TrackRef::input(0);
        let mut opts = extract_opts();
        opts.extract_rpus = vec![(ExtractRef::Rpu(video), None)];
        opts.extract_hdr10plus = vec![(ExtractRef::Hdr10Plus(video), None)];

        let spec = build_spec(from_ref(&av1), "movies/in.mkv".into(), &opts).unwrap();
        assert_eq!(
            paths(&spec),
            [
                Path::new("movies/in.rpu.bin"),
                Path::new("movies/in.hdr10plus.json")
            ]
        );
        assert_eq!(spec.validate(&plan_context(&av1)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&av1)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-extract-metadata", rendered);

        // an IVF file hands its metadata to the pass, and no track to the
        // extraction
        let ivf = green_mile_in_ivf();
        let spec = build_spec(from_ref(&ivf), "movies/in.ivf".into(), &opts).unwrap();
        assert_eq!(spec.validate(&plan_context(&ivf)), Ok(()));
        opts.extract_rpus.clear();
        opts.extract_hdr10plus.clear();
        opts.items = vec![(track(0), None)];
        assert!(build_spec(from_ref(&ivf), "movies/in.ivf".into(), &opts).is_err());
    }

    #[test]
    fn the_converted_stream_of_an_av1_track_is_written_as_ivf() {
        let av1 = green_mile_in_av1();
        let mut opts = extract_opts();
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:none").unwrap()];

        let spec = build_spec(from_ref(&av1), "in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("in.ivf")]);
        assert_eq!(spec.validate(&plan_context(&av1)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&av1)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-extract-converted", rendered);
    }

    #[test]
    fn an_encode_of_an_av1_track_writes_the_stream_with_its_metadata() {
        let av1 = green_mile_in_av1();
        let video = TrackRef::input(0);
        let encode = |codec, quality| VideoEncode {
            codec,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(quality, None),
            crop: None,
            scale: None,
            fel: None,
        };
        let encodes = [
            (encode(VideoCodec::Hevc, 22), "in.hevc", "hevc"),
            (encode(VideoCodec::Av1, 28), "in.ivf", "av1"),
        ];
        for (encode, path, codec) in encodes {
            let mut opts = extract_opts();
            opts.encode.encode = vec![(video, Encode::Video(encode))];
            opts.extract_rpus = vec![(ExtractRef::Rpu(video), None)];

            let spec = build_spec(from_ref(&av1), "in.mkv".into(), &opts).unwrap();
            assert_eq!(paths(&spec), [Path::new("in.rpu.bin"), Path::new(path)]);
            assert_eq!(spec.validate(&plan_context(&av1)), Ok(()), "{codec}");
            let rendered = render_plan(
                &spec,
                &plan(&spec, &plan_context(&av1)),
                &[],
                &Theme::plain(),
            );
            let snapshot = format!("dry-run-green-mile-av1-extract-encode-{codec}");
            insta::assert_snapshot!(snapshot, rendered);
        }
    }

    #[test]
    fn the_rpus_of_a_p10_0_track_converted_are_written_alone() {
        let p10_0 = green_mile_in_p10_0();
        let track_0 = TrackRef::input(0);
        let mut opts = extract_opts();
        opts.dolby_vision.dolby_vision = vec![parse_dolby_vision("0:10.1").unwrap()];
        opts.extract_rpus = vec![(ExtractRef::Rpu(track_0), None)];

        let spec = build_spec(from_ref(&p10_0), "in.mkv".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("in.rpu.bin")]);
        assert_eq!(spec.validate(&plan_context(&p10_0)), Ok(()));
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&p10_0)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-p10-0-extract-rpu", rendered);

        // the stream beside it would keep the IPT picture
        opts.items = vec![(track(0), None)];
        let spec = build_spec(from_ref(&p10_0), "in.mkv".into(), &opts).unwrap();
        let refused = SpecError::IptPictureNeedsProfile5 {
            track: track_0,
            picture: DvProfile::P10 { compat_id: 0 },
            rpus: 8,
        };
        assert_eq!(spec.validate(&plan_context(&p10_0)), Err(vec![refused]));
    }

    #[test]
    fn the_track_of_an_ivf_file_is_converted_and_an_obu_stream_is_refused() {
        // an IVF file names no codec id
        let ivf = green_mile_in_ivf();
        let mut opts = extract_opts();
        opts.dolby_vision.dv_active_area = vec![(TrackRef::input(0), [0, 0, 8, 8])];

        // its pass writes the track converted into IVF, named as a bare
        // HEVC stream's is
        let spec = build_spec(from_ref(&ivf), "movies/in.ivf".into(), &opts).unwrap();
        assert_eq!(paths(&spec), [Path::new("movies/in.0.ivf")]);
        assert_eq!(spec.validate(&plan_context(&ivf)), Ok(()));
        let spec = build_spec(from_ref(&ivf), "in.ivf".into(), &opts).unwrap();
        let rendered = render_plan(
            &spec,
            &plan(&spec, &plan_context(&ivf)),
            &[],
            &Theme::plain(),
        );
        insta::assert_snapshot!("dry-run-green-mile-av1-ivf-extract-converted", rendered);

        // an AV1 stream of OBUs has no frame times
        let mut obu = ivf;
        obu.container.format = Some("obu".to_owned());
        let spec = build_spec(from_ref(&obu), "movies/in.obu".into(), &opts).unwrap();
        let refused = SpecError::ObuStreamWithoutTimes {
            track: TrackRef::input(0),
        };
        assert_eq!(spec.validate(&plan_context(&obu)), Err(vec![refused]));
    }
}
