use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use muxkit::encoding::unread_encoding;

use super::encode::{LENGTH_SLACK_SECS, length_bounds};
use super::graph::Node;
use super::output_move::{ffmpeg_first_frame_nanos, moves_by_ffprobe_starts, output_move_nanos};
use super::source_of_encode::source_of_encode;
use super::{
    STAGING_SUFFIX, Step, audio_encode_check, chapter_export, transform, video_encode_check,
};
use crate::backends::ffmpeg::MOST_REORDERED_FRAMES;
use crate::backends::ffmpeg::{self, CopiedStream};
use crate::chapter_file::{self, ChapterFileFormat};
use crate::dovi::{self, IvfHeader};
use crate::extract::{
    AttachmentExtraction, Route, SourceContainer, SourceExtraction, TrackExtraction, codec_in_wav,
    holds_times, route,
};
use crate::job::{Divergence, Extracted};
use crate::languages;
use crate::mp4::lengthened_to_start_at_0;
use crate::plan::PlanContext;
use crate::probe::{
    self, Attachment, AudioTrack, ContainerInfo, HdrMetadataFile, MediaInfo, Mp4Answer, Mp4Feature,
    Rational, TrackCommon, TrackKind, VideoTrack,
};
use crate::spec::{
    AudioEncode, Destination, ExtractRef, Extraction, HdrMetadataFiles, Intents, RemuxSpec,
    SpecError, TrackFlag, TrackRef, TrackSelection, VideoCodec, VideoIntents, bakes_fel, same_path,
};
use crate::tools::Tools;

pub use crate::extract::{extension, files_written, refused_format};

/// `clip.eng.srt` is written as `clip.eng.remuxkit-tmp.srt` until the job
/// completes. The marker goes before the extension, since VobSub's `.sub`
/// takes the name the extraction is given
pub(crate) fn staging_path(path: &Path) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_owned();
    name.push(STAGING_SUFFIX);
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }

    path.with_file_name(name)
}

/// Every file the extraction writes, by the codec the output carries for
/// its track: a VobSub track's `.idx` and `.sub` whatever extension its
/// path carries, one file otherwise
pub(crate) fn files(spec: &RemuxSpec, e: &Extraction, probes: &[MediaInfo]) -> Vec<PathBuf> {
    match e {
        Extraction::Track { track, path } => {
            let probed = probes.get(track.source).and_then(|p| p.track(track.id));
            let codec_id = probed.and_then(|(_, common)| output_codec_id(spec, *track, common));
            files_written(path, codec_id)
        }
        Extraction::Attachment { path, .. }
        | Extraction::Rpu { path, .. }
        | Extraction::Hdr10Plus { path, .. }
        | Extraction::Chapters { path } => vec![path.clone()],
    }
}

/// The steps that write the extractions of tracks and attachments from file
/// `source`, each with the files it writes. The extraction in process reads
/// the file once. ffmpeg copies the codecs it does not write.
/// The tracks in `skipped` are left out. A conversion or an encode writes
/// their files
pub(crate) fn nodes(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    source: usize,
    skipped: &[TrackRef],
) -> Vec<Node> {
    let Some(input) = spec.source_path(source) else {
        return Vec::new();
    };

    // an MP4's extracted tracks line up with the output's copies of the
    // file's tracks
    let container = match probes.get(source) {
        Some(probe) if probe.container.is_mp4() => SourceContainer::Mp4 {
            moved_nanos: output_move_nanos(spec, probes, source),
        },
        _ => SourceContainer::Matroska,
    };
    let mut in_process = SourceExtraction {
        source: input.to_owned(),
        container,
        ..SourceExtraction::default()
    };
    let mut in_process_writes = Vec::new();
    let mut copied = Vec::new();
    let mut copied_writes = Vec::new();
    let mut copied_tracks = Vec::new();
    for e in &spec.extracts {
        match e {
            Extraction::Track { track, path }
                if track.source == source && !skipped.contains(track) =>
            {
                let Some(probe) = probes.get(source) else {
                    continue;
                };
                let Some((_, common)) = probe.track(track.id) else {
                    continue;
                };
                let codec_id = output_codec_id(spec, *track, common);
                match codec_id.and_then(route) {
                    Some(Route::Ffmpeg(muxer)) => {
                        copied.push(CopiedStream {
                            stream: track.id,
                            muxer,
                            path: path.clone(),
                            rate: probe.video(track.id).and_then(frame_rate),
                        });
                        copied_writes.extend(e.files(spec, probes));
                        copied_tracks.push(*track);
                    }
                    // validate refuses a track without a number of its own
                    _ => {
                        let Some(number) = common.number else {
                            continue;
                        };
                        in_process.tracks.push(TrackExtraction {
                            number,
                            label: track.to_string(),
                            path: path.clone(),
                        });
                        in_process_writes.extend(e.files(spec, probes));
                    }
                }
            }
            Extraction::Attachment { id, path } if source == 0 => {
                in_process.attachments.push(AttachmentExtraction {
                    place: *id,
                    path: path.clone(),
                });
                in_process_writes.push(path.clone());
            }
            Extraction::Track { .. }
            | Extraction::Attachment { .. }
            | Extraction::Rpu { .. }
            | Extraction::Hdr10Plus { .. }
            | Extraction::Chapters { .. } => {}
        }
    }

    let reads = vec![input.to_owned()];
    let mut nodes = Vec::new();
    if !in_process.tracks.is_empty() || !in_process.attachments.is_empty() {
        nodes.push(Node {
            step: Step::Extract(Box::new(in_process)),
            reads: reads.clone(),
            writes: in_process_writes,
            rewrites: None,
        });
    }

    if !copied.is_empty() {
        let duration = probes.get(source).and_then(|p| p.container.duration_secs);
        nodes.push(Node {
            step: Step::ExtractThroughFfmpeg {
                args: ffmpeg::extraction_args(input, &copied),
                duration,
                tracks: copied_tracks,
            },
            reads,
            writes: copied_writes,
            rewrites: None,
        });
    }

    nodes
}

/// Why track `track` of `probe` cannot be extracted, as the output of `spec`
/// carries it. `None` when it can
pub fn extraction_refusal(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    track: TrackRef,
    common: &TrackCommon,
) -> Option<SpecError> {
    let intents = spec.transform(track);
    let encoded = intents.and_then(Intents::encode).is_some();
    // a converted track of a bare stream is written by its last pass. The
    // transform's checks refuse a change of the metadata of an AV1 stream
    // of OBUs
    if probe.container.is_bare_or_obu_stream() && intents.is_some() {
        return None;
    }
    // ffmpeg writes an encoded track, and reads more than Matroska.
    // remuxkit's MP4 reader says which tracks of an MP4 it reads
    if !probe.container.is_matroska() && !encoded {
        match common.mp4_answer(&probe.container, Mp4Feature::Extraction) {
            Some(Mp4Answer::Served) => {}
            Some(Mp4Answer::Refused(refusal)) => {
                return Some(SpecError::ExtractMp4Refused { track, refusal });
            }
            None => {
                let subject = ExtractRef::Track(track);
                return Some(SpecError::ExtractNotMatroska { subject });
            }
        }
    }

    let codec_id = output_codec_id(spec, track, common);
    if let Some(format) = codec_id.and_then(refused_format) {
        return Some(SpecError::ExtractRefused { track, format });
    }
    let Some(route) = codec_id.and_then(route) else {
        let codec_id = codec_id.unwrap_or_default().to_owned();
        return Some(SpecError::ExtractUnsupported { track, codec_id });
    };
    if encoded {
        return None;
    }

    match route {
        // ffmpeg's WavPack file has no room for the correction data a
        // hybrid track keeps in its block additions
        Route::Ffmpeg(_)
            if common.block_additions && common.codec_id.as_deref() == Some("A_WAVPACK4") =>
        {
            Some(SpecError::ExtractRefused {
                track,
                format: "hybrid WavPack",
            })
        }
        Route::Ffmpeg(_) => None,
        Route::InProcess if common.number.is_none() => Some(SpecError::ExtractUnnumbered { track }),
        Route::InProcess => (common.content_encodings.iter())
            .find_map(|e| unread_encoding(e.kind, e.algorithm))
            .map(|reason| SpecError::ExtractEncoded { track, reason }),
    }
}

/// Whether remuxkit's MP4 reader extracts `track` of `probe`, as the output
/// of `spec` carries it, into a file whose times move by ffprobe's starts
/// (`moves_by_ffprobe_starts`). That move stands in where the reader does
/// not time a track of a job that writes no new file
pub(crate) fn moved_by_ffprobe_starts(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    track: TrackRef,
    common: &TrackCommon,
) -> bool {
    let encoded = spec.transform(track).and_then(Intents::encode).is_some();
    let holds_times = output_codec_id(spec, track, common).is_some_and(holds_times);

    probe.container.is_mp4()
        && !encoded
        && holds_times
        && extraction_refusal(spec, probe, track, common).is_none()
        && moves_by_ffprobe_starts(spec, probe, track.source)
}

/// How much later than the output's tracks the extracted file of `track`,
/// a track of an MP4 file, starts the track, in nanoseconds. `spec` is the
/// job, and `context` holds the probe of each source. `None` when the file
/// starts the track where the output's tracks start it.
///
/// The job's move starts a track before 0 when the track starts ahead of
/// every track the move counts. A file that holds times then starts the
/// track's first frame at 0, so that it keeps the frames the rest decode
/// from. remuxkit's MP4 reader and the bake read the track from the start
/// the reader gives it. ffmpeg's encode that a pass reads starts at its own
/// first frame (`ffmpeg_first_frame_nanos`). ffmpeg writes the file of any
/// other encode at its own times. The file of a kept encode holds the
/// output's times. Subtitles keep the move and lose the cues before 0
pub(crate) fn mp4_extraction_delay_nanos(
    spec: &RemuxSpec,
    context: &PlanContext,
    track: TrackRef,
) -> Option<i64> {
    let probe = context.sources.get(track.source)?;
    let (kind, common) = probe.track(track.id)?;
    let holds_times = output_codec_id(spec, track, common).is_some_and(holds_times);
    let extracted = extraction_refusal(spec, probe, track, common).is_none();
    if !probe.container.is_mp4() || kind == TrackKind::Subtitle || !holds_times || !extracted {
        return None;
    }

    let container = &probe.container;
    let reader_start = common.mp4.and_then(|facts| facts.start_nanos);
    let baked = |encode| (probe.video(track.id)).is_some_and(|v| bakes_fel(encode, v, container));
    let first_frame = match spec.transform(track).and_then(Intents::video_encode) {
        None => reader_start,
        Some(_) if spec.new_file_keeps(track) => return None,
        Some(encode) if baked(&encode) => reader_start,
        Some(_) if transform::pass_reads_encode(spec, context, track) => {
            ffmpeg_first_frame_nanos(common, container)
        }
        Some(_) => return None,
    };
    let moved = output_move_nanos(spec, &context.sources, track.source);
    let delay = lengthened_to_start_at_0(moved, first_frame).saturating_sub(moved);

    (delay > 0).then_some(delay)
}

/// The frame rate of `video`: the probed one, else the one its entry's
/// DefaultDuration gives
fn frame_rate(video: &VideoTrack) -> Option<Rational> {
    if let Some(rate) = video.frame_rate.filter(|rate| rate.num > 0 && rate.den > 0) {
        return Some(rate);
    }

    let nanos = video.header.as_ref()?.default_duration.filter(|&d| d > 0)?;
    Some(Rational {
        num: 1_000_000_000,
        den: i64::try_from(nanos).ok()?,
    })
}

/// The Matroska codec id the output carries for `track`. A pass writes the
/// stream of a track it converts in the track's codec. A bare stream's
/// track has no codec id, and takes its codec's, converted or not
pub fn output_codec_id<'a>(
    spec: &RemuxSpec,
    track: TrackRef,
    common: &'a TrackCommon,
) -> Option<&'a str> {
    if let Some(encode) = spec.transform(track).and_then(Intents::encode) {
        return Some(encode.codec_id());
    }

    let codec = || VideoCodec::of_common(common).map(VideoCodec::codec_id);

    common.codec_id.as_deref().or_else(codec)
}

/// `<stem>[.<lang>][.forced][.sdh].<ext>`. The track's ref goes before
/// the extension when an earlier track of its file would get the same
/// name, whatever else is extracted. It also goes there when `taken`
/// already holds the name. `None` for a codec with no file format to
/// extract it to
pub fn file_name(
    spec: &RemuxSpec,
    sources: &[MediaInfo],
    stem: &str,
    track: &TrackCommon,
    selection: &TrackSelection,
    taken: &[impl AsRef<str>],
) -> Option<String> {
    let r = selection.track_ref();
    let (base, ext) = plain_name(spec, stem, track, selection)?;
    // a derived track follows the track it is derived from
    let earlier = |other: TrackRef| (other.id, other.derived) < (r.id, r.derived);
    let shared = sources.get(r.source).is_some_and(|probe| {
        let tracks = probe.tracks.iter().filter_map(|t| {
            let common = t.common()?;
            let other = TrackRef::new(r.source, u64::from(common.index));
            let edits = (spec.track(other).cloned())
                .or_else(|| TrackSelection::keeping_from(r.source, t))?;
            Some((other, common, edits))
        });
        let derived = (spec.tracks.iter())
            .filter(|t| t.source == r.source && t.derived > 0)
            .filter_map(|t| Some((t.track_ref(), probe.track(t.id)?.1, t.clone())));

        tracks.chain(derived).any(|(other, common, edits)| {
            earlier(other)
                && plain_name(spec, stem, common, &edits)
                    .is_some_and(|(b, e)| b == base && e == ext)
        })
    });

    Some(free_name(&base, ext, &r.to_string(), !shared, taken))
}

/// `<stem>[.<lang>][.forced][.sdh]` and the extension of `track` as the
/// output of `spec` carries it with the edits of `selection`
fn plain_name(
    spec: &RemuxSpec,
    stem: &str,
    track: &TrackCommon,
    selection: &TrackSelection,
) -> Option<(String, &'static str)> {
    let codec_id = output_codec_id(spec, selection.track_ref(), track)?;
    let ext = extension(codec_id)?;

    let mut base = stem.to_owned();
    if let Some(lang) = language(track, selection) {
        base.push('.');
        base.push_str(lang);
    }
    let flag = |flag: TrackFlag| selection.flag(flag).unwrap_or_else(|| flag.of(track));
    if flag(TrackFlag::Forced) {
        base.push_str(".forced");
    }
    if flag(TrackFlag::HearingImpaired) {
        base.push_str(".sdh");
    }

    Some((base, ext))
}

/// The attachment's own name, `attachment-<id>` when it has none; when
/// `taken` already holds the name, the id goes before the extension
pub fn attachment_file_name(a: &Attachment, taken: &[impl AsRef<str>]) -> String {
    let (base, ext) = attachment_name_parts(a);

    free_name(&base, &ext, &a.id.to_string(), true, taken)
}

/// The attachment's own name, before the extension and after it
fn attachment_name_parts(a: &Attachment) -> (String, String) {
    let own = a
        .filename
        .as_deref()
        .map(safe_file_name)
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("attachment-{}", a.id));
    let own = Path::new(&own);
    let part = |part: Option<&OsStr>| part.unwrap_or_default().to_string_lossy().into_owned();

    (part(own.file_stem()), part(own.extension()))
}

/// What follows the last separator of `name`, with `_` for each
/// character Windows refuses in a file name. A `:` would otherwise
/// write into an alternate stream of another file
fn safe_file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let safe: String = last
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();

    // Windows drops the dots and spaces a name ends in, and opens a device
    // for `nul` or `con.txt`
    let safe = safe.trim_end_matches(['.', ' ']);
    let stem = safe
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    if device {
        format!("_{safe}")
    } else {
        safe.to_owned()
    }
}

/// `base.ext` unless `plain` is false or `taken` holds it, then with
/// `id` before the extension, then numbered
fn free_name(base: &str, ext: &str, id: &str, plain: bool, taken: &[impl AsRef<str>]) -> String {
    let free = |name: &str| !taken.iter().any(|t| t.as_ref().eq_ignore_ascii_case(name));
    let with = |infix: &str| {
        if ext.is_empty() {
            format!("{base}{infix}")
        } else {
            format!("{base}{infix}.{ext}")
        }
    };

    let name = with("");
    if plain && free(&name) {
        return name;
    }
    let with_id = with(&format!(".{id}"));
    if free(&with_id) {
        return with_id;
    }
    let mut n = 2;
    loop {
        let name = with(&format!(".{id}-{n}"));
        if free(&name) {
            return name;
        }
        n += 1;
    }
}

/// Where an extraction of `track` into `dir` goes when it doesn't get
/// an explicit path in `spec`
pub fn derived_path(
    spec: &RemuxSpec,
    sources: &[MediaInfo],
    dir: &Path,
    track: &TrackCommon,
    selection: &TrackSelection,
) -> Option<PathBuf> {
    let source = spec.source_path(selection.source)?;
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();

    let name = file_name(spec, sources, &stem, track, selection, &taken(spec, dir))?;

    Some(dir.join(name))
}

/// Where an extraction of attachment `a` into `dir` goes when it doesn't
/// get an explicit path in `spec`
pub fn attachment_path(spec: &RemuxSpec, dir: &Path, a: &Attachment) -> PathBuf {
    dir.join(attachment_file_name(a, &taken(spec, dir)))
}

/// Where an extraction of attachment `a` into `dir` goes when those of
/// other inputs go there too: `<stem>.<name>`, after the input. The episodes
/// of a season have fonts of the same names
pub fn attachment_path_after_input(spec: &RemuxSpec, dir: &Path, a: &Attachment) -> PathBuf {
    let stem = spec.input.file_stem().unwrap_or_default();
    let (own, ext) = attachment_name_parts(a);
    let base = format!("{}.{own}", stem.to_string_lossy());

    dir.join(free_name(
        &base,
        &ext,
        &a.id.to_string(),
        true,
        &taken(spec, dir),
    ))
}

/// Where an RPU or HDR10+ extraction into `dir` goes when it doesn't get
/// an explicit path in `spec`: `<stem>.rpu.bin` or `<stem>.hdr10plus.json`,
/// after the track's source file. When the name is taken, the track's ref
/// goes before `.rpu.bin` or `.hdr10plus.json`. `None` for another subject,
/// or a track of no source
pub fn metadata_path(spec: &RemuxSpec, dir: &Path, subject: ExtractRef) -> Option<PathBuf> {
    let (track, ext) = match subject {
        ExtractRef::Rpu(track) => (track, "rpu.bin"),
        ExtractRef::Hdr10Plus(track) => (track, "hdr10plus.json"),
        ExtractRef::Track(_) | ExtractRef::Attachment(_) | ExtractRef::Chapters => return None,
    };
    let source = spec.source_path(track.source)?;
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();

    Some(dir.join(free_name(
        &stem,
        ext,
        &track.to_string(),
        true,
        &taken(spec, dir),
    )))
}

/// Where the chapters go when they are extracted into `dir` and get no
/// path of their own in `spec`: `<stem>.chapters.xml`, after the input.
/// When the name is taken, `export` goes before `.chapters.xml`
pub fn chapters_path(spec: &RemuxSpec, dir: &Path) -> PathBuf {
    let stem = spec.input.file_stem().unwrap_or_default();
    let name = free_name(
        &stem.to_string_lossy(),
        "chapters.xml",
        "export",
        true,
        &taken(spec, dir),
    );

    dir.join(name)
}

/// The names the job already writes or reads in `dir`: its extractions,
/// its output, every source it reads, the metadata files its transforms
/// read, its chapter file and the files it attaches
fn taken(spec: &RemuxSpec, dir: &Path) -> Vec<String> {
    let output = match &spec.destination {
        Destination::NewFile { path } => Some(path.as_path()),
        Destination::InPlace | Destination::Untouched => None,
    };

    spec.extracts
        .iter()
        .map(Extraction::path)
        .chain(output)
        .chain(spec.read_sources())
        .chain(spec.hdr_metadata_files())
        .chain(spec.chapters.file())
        .chain(spec.attached_files().map(|(path, _)| path))
        .filter(|path| same_path(path.parent().unwrap_or(Path::new("")), dir))
        .filter_map(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .collect()
}

/// The folder every extraction of the spec sits in; `None` while there
/// are none, or they are spread over several
pub fn shared_folder(spec: &RemuxSpec) -> Option<&Path> {
    let mut folders = spec
        .extracts
        .iter()
        .map(|e| e.path().parent().unwrap_or(Path::new("")));
    let first = folders.next()?;

    folders.all(|f| same_path(f, first)).then_some(first)
}

/// The language the output would carry, as the tag mkvmerge writes
fn language<'a>(track: &'a TrackCommon, selection: &'a TrackSelection) -> Option<&'a str> {
    let tag = selection
        .language
        .as_deref()
        .or(track.language_ietf.as_deref())
        .or(track.language.as_deref())
        .map(languages::tag_for)?;

    (!tag.is_empty() && !tag.eq_ignore_ascii_case("und")).then_some(tag)
}

/// Every extraction as found on disk, with whatever disagrees with the
/// track or attachment it came from
pub(crate) async fn verify(
    tools: &Tools,
    spec: &RemuxSpec,
    context: &PlanContext,
) -> (Vec<Extracted>, Vec<Divergence>) {
    let PlanContext {
        sources: probes,
        files,
        ..
    } = context;
    let mut extracted = Vec::with_capacity(spec.extracts.len());
    let mut divergences = Vec::new();
    let chains = transform::chains(spec, context);
    for e in &spec.extracts {
        let written = e.files(spec, probes);
        let Some((path, twins)) = written.split_first() else {
            continue;
        };
        let size = tokio::fs::metadata(path).await.ok().map(|m| m.len());
        extracted.push(Extracted {
            path: path.clone(),
            size,
        });
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();

        // the twin was staged with it and moved into place with it
        for twin in twins {
            let size = tokio::fs::metadata(twin).await.ok().map(|m| m.len());
            extracted.push(Extracted {
                path: twin.clone(),
                size,
            });
        }

        let track = match e.subject() {
            ExtractRef::Track(track) => track,
            ExtractRef::Rpu(track) | ExtractRef::Hdr10Plus(track) => {
                let read = match size {
                    None => Err("(missing)"),
                    Some(0) => Err("(empty)"),
                    // the reads block, so they run off the async threads
                    Some(_) => {
                        let (path, rpus) = (path.clone(), matches!(e, Extraction::Rpu { .. }));
                        let read = tokio::task::spawn_blocking(move || {
                            if rpus {
                                probe::rpu_file(&path)
                            } else {
                                probe::hdr10plus_file(&path)
                            }
                        });
                        match read.await {
                            Ok(Ok(file)) => Ok(file),
                            Ok(Err(_)) | Err(_) => Err("(unreadable)"),
                        }
                    }
                };
                let source = probes.get(track.source).and_then(|p| p.video(track.id));
                divergences.extend(metadata_check(
                    &name,
                    read,
                    source,
                    spec.transform(track),
                    files,
                ));
                continue;
            }
            ExtractRef::Attachment(id) => {
                let expected = probes[0]
                    .attachments
                    .iter()
                    .find(|a| a.id == id)
                    .and_then(|a| a.size);
                divergences.extend(attachment_check(&name, expected, size));
                continue;
            }
            ExtractRef::Chapters => {
                let read = match size {
                    None => Err("(missing)"),
                    Some(0) => Err("(empty)"),
                    Some(_) => {
                        let path = path.clone();
                        let read = tokio::task::spawn_blocking(move || chapter_file::read(&path));
                        match read.await {
                            Ok(Ok(file)) => Ok(file),
                            Ok(Err(_)) | Err(_) => Err("(unreadable)"),
                        }
                    }
                };
                let format = ChapterFileFormat::written_at(path);
                divergences.extend(chapter_export::check(spec, context, &name, format, read));
                continue;
            }
        };
        let Some((kind, codec)) = extracted_codec(spec, probes, track) else {
            continue;
        };
        let found = match size {
            None => Found::Missing,
            Some(0) => Found::Empty,
            Some(_) => match probe::probe_with(tools, path).await {
                Ok(file) => Found::Probed(Box::new(file)),
                Err(_) => Found::Unreadable,
            },
        };
        let probe = probes.get(track.source);
        // a track with no frames extracts to a file with nothing to read
        let no_frames = probe
            .and_then(|p| p.track(track.id))
            .is_some_and(|(_, common)| common.frames == Some(0));
        if no_frames && matches!(found, Found::Empty | Found::Unreadable) {
            continue;
        }

        let intents = spec.transform(track);
        // the pass writes the IVF of an AV1 track it converts. The mux writes
        // a kept track's out of the packets the output gets
        let ivf = matches!(&found, Found::Probed(file) if file.container.is_ivf());
        let ivf_by_the_pass = ivf
            && (intents.and_then(Intents::video)).is_some_and(VideoIntents::asks_metadata_pass)
            && intents.and_then(Intents::encode).is_none();
        // a pass writes the IVF of an encode it reads, and so does a bake
        let encoded_ivf_by_a_pass = ivf
            && intents.and_then(Intents::encode).is_some()
            && (chains.iter()).any(|chain| chain.track == track && chain.writes_its_encode());
        let converted = intents.zip(probe).and_then(|(intents, probe)| {
            Some(Made::FromVideoIntents {
                intents,
                source: probe.video(track.id)?,
                source_container: &probe.container,
                into_webm: spec.keeps_in_webm(track),
            })
        });
        let fed = (probe.and_then(|p| p.audio(track.id)))
            .map(|source| super::as_fed_to_its_encode(spec, probes, track, source));
        let encoded = (intents.and_then(Intents::audio_encode))
            .zip(fed.as_deref())
            .map(|(encode, source)| Made::Encoded(encode, source));
        divergences.extend(track_check(
            &name,
            kind,
            codec,
            converted.or(encoded),
            found,
            files,
        ));

        // the times of a file that holds them start at 0. A VobSub track's
        // path names its index file
        let format = probe
            .and_then(|p| p.track(track.id))
            .and_then(|(_, common)| output_codec_id(spec, track, common))
            .and_then(extension);
        if let Some(format) = format {
            let (path, name) = (path.clone(), name.to_string());
            // the read blocks, so it runs off the async threads
            let checked =
                tokio::task::spawn_blocking(move || time_before_0_check(&name, format, &path));
            divergences.extend(checked.await.ok().flatten());
        }

        if encoded_ivf_by_a_pass {
            let (written, name) = (path.clone(), name.to_string());
            let unreadable = unreadable_ivf(&name);
            // the read blocks, so it runs off the async threads
            let checked = tokio::task::spawn_blocking(move || encoded_ivf_check(&name, &written));
            divergences.extend(checked.await.unwrap_or_else(|_| vec![unreadable]));
        }

        let probe = probe.filter(|_| ivf_by_the_pass);
        let source = (probe.zip(spec.source_path(track.source))).and_then(|(probe, input)| {
            let source = probe.video(track.id)?.clone();
            Some((source, probe.container.is_ivf(), input.to_owned()))
        });
        if let Some((source, input_is_ivf, input)) = source {
            let (written, name) = (path.clone(), name.into_owned());
            let unreadable = unreadable_ivf(&name);
            // the reads block, so they run off the async threads
            let checked = tokio::task::spawn_blocking(move || match input_is_ivf {
                true => ivf_of_ivf_check(&name, &written, &input),
                false => ivf_of_matroska_check(&name, &written, &source),
            });
            divergences.extend(checked.await.unwrap_or_else(|_| vec![unreadable]));
        }
    }

    (extracted, divergences)
}

/// The disagreement of the extracted file `name`, written to `path` in
/// the format of `extension`, that holds a time before 0: an SRT cue, an
/// IVF frame, or an entry of a VobSub index. A file that cannot be read
/// holds none
fn time_before_0_check(name: &str, extension: &str, path: &Path) -> Option<Divergence> {
    let early_line = |early: fn(&str) -> bool| {
        let text = std::fs::read(path).ok()?;
        let text = String::from_utf8_lossy(&text);
        let line = text.lines().find(|line| early(line))?;

        Some(line.trim().to_owned())
    };
    let actual = match extension {
        "ivf" => {
            let (_, times) = dovi::whole_ivf_frame_times(path).ok()?;
            // the frame number is a signed field
            let first = times
                .into_iter()
                .map(|time| time as i64)
                .find(|&time| time < 0)?;
            format!("frame number {first}")
        }
        "srt" => early_line(srt_time_before_0)?,
        "idx" => early_line(index_time_before_0)?,
        _ => return None,
    };

    Some(Divergence {
        track: None,
        field: format!("extracted {name} time"),
        expected: "0 or later".to_owned(),
        actual,
    })
}

/// Whether `line` of an SRT file is a timing line of a time before 0. A
/// timing line holds two SRT times about an arrow. A cue's position can
/// follow the second time. A line of a cue's text is no timing line
fn srt_time_before_0(line: &str) -> bool {
    let Some((start, rest)) = line.split_once("-->") else {
        return false;
    };
    let start = start.trim();
    let end = rest.split_whitespace().next().unwrap_or_default();

    is_srt_time(start) && is_srt_time(end) && (start.contains('-') || end.contains('-'))
}

/// Whether `text` is an SRT time, `HH:MM:SS,mmm`. Each of its four numbers
/// can carry a minus sign. A time before 0 is written so
fn is_srt_time(text: &str) -> bool {
    let numbers: Vec<&str> = text.split([':', ',']).collect();
    let number = |n: &&str| {
        let digits = n.strip_prefix('-').unwrap_or(n);
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    };

    numbers.len() == 4 && numbers.iter().all(number)
}

/// Whether `line` of a VobSub index is an entry of a time before 0
fn index_time_before_0(line: &str) -> bool {
    let time = line
        .strip_prefix("timestamp:")
        .and_then(|rest| rest.split(',').next());

    time.is_some_and(|time| time.contains('-'))
}

/// A disagreement of the extracted IVF file `name` over `what`
fn ivf_divergence(name: &str, what: &str, expected: String, actual: String) -> Divergence {
    Divergence {
        track: None,
        field: format!("extracted {name} {what}"),
        expected,
        actual,
    }
}

/// The disagreement of the extracted IVF file `name` that cannot be read
fn unreadable_ivf(name: &str) -> Divergence {
    ivf_divergence(name, "IVF", "a file".to_owned(), "(unreadable)".to_owned())
}

/// The IVF file `written`, which a pass wrote of the track of the IVF file
/// `input`, against that file. Its file header and its frames' times stay.
/// A last frame that `input` ends inside is not among them, as mkvmerge
/// leaves it out of its mux of the file
fn ivf_of_ivf_check(name: &str, written: &Path, input: &Path) -> Vec<Divergence> {
    let Ok((header, times)) = dovi::ivf_frame_times(written) else {
        return vec![unreadable_ivf(name)];
    };
    let Ok((input_header, input_times)) = dovi::whole_ivf_frame_times(input) else {
        return Vec::new();
    };
    let header_text = |h: IvfHeader| format!("{}x{} at {}/{}", h.width, h.height, h.rate, h.scale);
    let mut out = Vec::new();

    if header != input_header {
        let (expected, actual) = (header_text(input_header), header_text(header));
        out.push(ivf_divergence(name, "IVF header", expected, actual));
    }

    let moved = (input_times.iter().zip(&times)).position(|(input, written)| input != written);
    if input_times.len() != times.len() {
        let count = |times: &[u64]| times.len().to_string();
        let (expected, actual) = (count(&input_times), count(&times));
        out.push(ivf_divergence(name, "frames", expected, actual));
    } else if let Some(frame) = moved {
        let (expected, actual) = (input_times[frame].to_string(), times[frame].to_string());
        out.push(ivf_divergence(
            name,
            &format!("frame {frame}'s time"),
            expected,
            actual,
        ));
    }

    out
}

/// The IVF file `written`, which a pass or a bake wrote of an AV1 encode.
/// Its header's rate is its frames' own (`empty_steps_check`)
fn encoded_ivf_check(name: &str, written: &Path) -> Vec<Divergence> {
    let Ok((header, times)) = dovi::ivf_frame_times(written) else {
        return vec![unreadable_ivf(name)];
    };

    empty_steps_check(name, header, &times)
        .into_iter()
        .collect()
}

/// The disagreement of the IVF file `name` of `header` whose frames at
/// `times`, in steps of the header's rate, leave more steps empty than
/// `dovi::most_empty_steps_at_a_frame_rate` allows. The rate is then finer
/// than the frames' own. mkvmerge numbers the frames of IVF one per step,
/// and would play such a file too fast. Fewer empty steps are frames the
/// track lacks, and the job warns of them. A header that holds a time base
/// is written for frames at no steady frame rate, and the job warns of
/// those. Its steps are not the frames' own
fn empty_steps_check(name: &str, header: IvfHeader, times: &[u64]) -> Option<Divergence> {
    if header.holds_a_time_base() {
        return None;
    }

    let (empty, most) = (
        dovi::empty_steps(times.iter().copied()),
        dovi::most_empty_steps_at_a_frame_rate(times.len()),
    );

    (empty > most).then(|| {
        let (expected, actual) = (format!("at most {most}"), empty.to_string());
        ivf_divergence(name, "empty steps", expected, actual)
    })
}

/// The IVF file `written`, which a pass wrote of `source`, a video track of
/// a Matroska file, against its source. It names the track's picture size,
/// and holds as many frames as the track does. Its header's rate is its
/// frames' own (`empty_steps_check`). Its first frame lies within a frame
/// of the track's start, and within a millisecond under a time base. Its
/// frames last as long as the track
fn ivf_of_matroska_check(name: &str, written: &Path, source: &VideoTrack) -> Vec<Divergence> {
    let Ok((header, times)) = dovi::ivf_frame_times(written) else {
        return vec![unreadable_ivf(name)];
    };
    let diverged = |what: &str, expected, actual| ivf_divergence(name, what, expected, actual);
    let mut out = Vec::new();

    let size = (u32::from(header.width), u32::from(header.height));
    if size != (source.width, source.height) {
        let expected = format!("{}x{}", source.width, source.height);
        let actual = format!("{}x{}", header.width, header.height);
        out.push(diverged("IVF picture size", expected, actual));
    }

    if let Some(frames) = source.common.frames
        && frames != times.len() as u64
    {
        let (expected, actual) = (frames.to_string(), times.len().to_string());
        out.push(diverged("frames", expected, actual));
    }

    out.extend(empty_steps_check(name, header, &times));

    let (first, last) = (times.iter().min(), times.iter().max());
    let Some(((first, last), step_secs)) = first.zip(last).zip(header.secs(1)) else {
        return out;
    };
    let secs = |secs: f64| format!("{secs:.3} s");
    let start = *first as f64 * step_secs;
    // the first frame under a time base keeps its own time. It is held to
    // a millisecond, since a step of a nanosecond is finer than the start
    // the probe reads
    let start_slack = match header.holds_a_time_base() {
        true => 0.001,
        false => step_secs,
    };
    if let Some(expected) = source.common.start_secs
        && (start - expected).abs() > start_slack
    {
        out.push(diverged("start", secs(expected), secs(start)));
    }

    let length = (last - first + 1) as f64 * step_secs;
    if let Some((shortest, longest)) = length_bounds(&source.common)
        && (length < shortest - LENGTH_SLACK_SECS || length > longest + LENGTH_SLACK_SECS)
    {
        out.push(diverged("length", secs(longest), secs(length)));
    }

    out
}

/// The step that made an extracted file's stream out of its source track
enum Made<'a> {
    /// A conversion or an encode that follows the video track's intents
    FromVideoIntents {
        intents: &'a Intents,
        source: &'a VideoTrack,
        /// The file the source track is in
        source_container: &'a ContainerInfo,
        /// Whether a WebM output keeps the track
        into_webm: bool,
    },
    /// An encode of the audio track
    Encoded(AudioEncode, &'a AudioTrack),
}

/// What the driver found at an extraction's path
enum Found {
    Missing,
    Empty,
    /// The probe could not read it
    Unreadable,
    Probed(Box<MediaInfo>),
}

/// The kind of `track` and the ffprobe codec name of its extraction. The
/// name is its encode's when `spec` has one, and its source's otherwise.
/// An MPEG audio track of an MP4 takes the name of the layer its CodecID
/// names. `probes` holds one probe per source
fn extracted_codec<'a>(
    spec: &RemuxSpec,
    probes: &'a [MediaInfo],
    track: TrackRef,
) -> Option<(TrackKind, &'a str)> {
    let probe = probes.get(track.source)?;
    let (kind, common) = probe.track(track.id)?;
    let encode = spec.transform(track).and_then(Intents::encode);
    // ffmpeg names every MPEG audio track of an MP4 `mp3` (`isom.c:51-54`).
    // The reader's CodecID names the layer of its frames
    let source = match common.codec_id.as_deref() {
        Some("A_MPEG/L1") if probe.container.is_mp4() => "mp1",
        Some("A_MPEG/L2") if probe.container.is_mp4() => "mp2",
        _ => common.codec.as_str(),
    };

    Some((kind, encode.map_or(source, |encode| encode.probe_name())))
}

/// An extracted file against the track it came from. `made` is the
/// conversion or the encode that made its stream. It is `None` for a
/// stream written as the source has it
fn track_check(
    name: &str,
    kind: TrackKind,
    codec: &str,
    made: Option<Made>,
    found: Found,
    files: &HdrMetadataFiles,
) -> Option<Divergence> {
    let actual = match found {
        Found::Missing => "(missing)".to_owned(),
        Found::Empty => "(empty)".to_owned(),
        Found::Unreadable => "(unreadable)".to_owned(),
        Found::Probed(file) => {
            let tracks: Vec<_> = file.selectable().collect();
            match tracks[..] {
                [(k, c)] if k == kind && same_codec(codec, &c.codec) => {
                    let id = u64::from(c.index);
                    let short = match made {
                        Some(Made::FromVideoIntents {
                            intents,
                            source,
                            source_container,
                            into_webm,
                        }) => {
                            let encoded_from =
                                source_of_encode(intents, source, source_container, into_webm);
                            file.video(id).map(|video| {
                                let mut short = (intents.video_encode())
                                    .map(|encode| {
                                        video_encode_check::check(
                                            &encode,
                                            &encoded_from,
                                            video,
                                            None,
                                        )
                                    })
                                    .unwrap_or_default();
                                short.extend(transform::check(
                                    intents,
                                    source,
                                    source_container,
                                    video,
                                    &file.container,
                                    files,
                                    into_webm,
                                    false,
                                ));

                                short
                            })
                        }
                        Some(Made::Encoded(encode, source)) => file
                            .audio(id)
                            .map(|audio| audio_encode_check::check(&encode, source, audio, None)),
                        None => None,
                    };
                    let first = short.and_then(|short| short.into_iter().next());
                    return first.map(|d| Divergence {
                        field: format!("extracted {name} {}", d.field),
                        ..d
                    });
                }
                [(k, c)] => format!("{k} ({})", c.codec),
                [] => "no tracks".to_owned(),
                _ => format!("{} tracks", tracks.len()),
            }
        }
    };

    Some(Divergence {
        track: None,
        field: format!("extracted {name}"),
        expected: format!("{kind} ({codec})"),
        actual,
    })
}

/// An extracted RPU or HDR10+ file against `source`, the video track it
/// came from. `read` is what the file holds, or what stands in for it when
/// it could not be read. The file must hold one entry per frame where the
/// track's frame count is known. An encoded track's file may hold up to
/// 16 fewer. An encode leaves out the leading frames no decoder can show.
/// An RPU file's first RPU is checked as the output track's would be,
/// against the track's `intents`
fn metadata_check(
    name: &str,
    read: Result<HdrMetadataFile, &str>,
    source: Option<&VideoTrack>,
    intents: Option<&Intents>,
    files: &HdrMetadataFiles,
) -> Vec<Divergence> {
    let diverged = |field: String, expected: String, actual: String| Divergence {
        track: None,
        field,
        expected,
        actual,
    };
    let (count, first, entries) = match read {
        Ok(HdrMetadataFile::Rpu { count, first }) => (count, Some(first), "RPUs"),
        Ok(HdrMetadataFile::Hdr10Plus { count, .. }) => (count, None, "entries"),
        Err(actual) => {
            let field = format!("extracted {name}");
            return vec![diverged(field, "a file".to_owned(), actual.to_owned())];
        }
    };

    let mut out = Vec::new();
    let encoded = intents.and_then(Intents::video_encode).is_some();
    let fewest = |frames: u64| match encoded {
        true => frames.saturating_sub(MOST_REORDERED_FRAMES),
        false => frames,
    };
    if let Some(frames) = source.and_then(|v| v.common.frames)
        && !(fewest(frames)..=frames).contains(&count)
    {
        let field = format!("extracted {name} {entries}");
        out.push(diverged(field, frames.to_string(), count.to_string()));
    }
    if let (Some(first), Some(intents), Some(source)) = (first, intents, source) {
        let short = transform::check_rpu_file(intents, source, first, files);
        out.extend(short.into_iter().map(|d| Divergence {
            field: format!("extracted {name} {}", d.field),
            ..d
        }));
    }

    out
}

/// ffprobe's name for the stream in Matroska against its name in the
/// bare file the extraction writes, where the two differ
fn same_codec(source: &str, extracted: &str) -> bool {
    // ffprobe names no codec for some tracks inside Matroska, WebVTT
    // among them, so only the extraction's presence counts
    // S_TEXT/ASCII is `text` in Matroska and SubRip on its own, as an MP4's
    // timed text is
    source == extracted
        || source == "unknown"
        || matches!((source, extracted), ("text" | "mov_text", "subrip"))
        || codec_in_wav(source) == extracted
}

/// An extracted attachment against its source. The extraction copies the
/// bytes, so the size is exact whenever the probe knows it
fn attachment_check(name: &str, expected: Option<u64>, size: Option<u64>) -> Option<Divergence> {
    let actual = match size {
        None => "(missing)".to_owned(),
        Some(bytes) if expected.is_some_and(|e| e == bytes) => return None,
        Some(0) => "(empty)".to_owned(),
        Some(_) if expected.is_none() => return None,
        Some(bytes) => format!("{bytes} bytes"),
    };

    Some(Divergence {
        track: None,
        field: format!("extracted {name}"),
        expected: expected.map_or_else(|| "a file".to_owned(), |e| format!("{e} bytes")),
        actual,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{RpuInfo, Track};
    use crate::spec::{DolbyVision, DvTarget, PeakSource, RpuSource, TrackTransform, VideoIntents};
    use crate::testing::av1::write_ivf_at;
    use crate::testing::{attachment, common, dolby_vision_7, info, subtitle, video, x265_encode};

    /// A spec with no transform
    fn plain() -> RemuxSpec {
        RemuxSpec::keeping_all(&info(Vec::new()), "in.mkv", "out.mkv")
    }

    fn probed(codec_id: &str) -> (TrackCommon, TrackSelection) {
        let mut track = common(4);
        track.codec_id = Some(codec_id.to_owned());
        (track, TrackSelection::keeping(&subtitle(4)).unwrap())
    }

    /// What the driver found at a path that `file` probed as
    fn found_probed(file: MediaInfo) -> Found {
        Found::Probed(Box::new(file))
    }

    #[test]
    fn the_steps_select_a_track_by_its_entry_s_number_and_copy_vfw_at_its_rate() {
        let mut probe = info(vec![video(0), subtitle(1)]);
        probe.container.format = Some("matroska,webm".to_owned());
        let Track::Video(vfw) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        vfw.common.codec_id = Some("V_MS/VFW/FOURCC".to_owned());
        vfw.frame_rate = Some(Rational { num: 25, den: 1 });
        let Track::Subtitle(srt) = &mut probe.tracks[1] else {
            unreachable!("track 1 is the subtitle");
        };
        srt.common.codec_id = Some("S_TEXT/UTF8".to_owned());
        srt.common.number = Some(5);
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.extracts = vec![
            Extraction::track(TrackRef::input(0), "in.avi"),
            Extraction::track(TrackRef::input(1), "in.srt"),
        ];

        let probes = [probe];
        let nodes = nodes(&spec, &probes, 0, &[]);
        let [in_process, copied] = &nodes[..] else {
            panic!("two steps, got {}", nodes.len());
        };
        let Step::Extract(extraction) = &in_process.step else {
            panic!("the extraction in process comes first");
        };
        let numbers: Vec<u64> = extraction.tracks.iter().map(|t| t.number).collect();
        assert_eq!(numbers, [5], "the entry's number, not the id + 1");
        let Step::ExtractThroughFfmpeg { args, .. } = &copied.step else {
            panic!("ffmpeg copies the VFW track");
        };
        let args: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
        let rate = args
            .iter()
            .position(|arg| arg == "-r")
            .map(|at| &args[at + 1]);
        assert_eq!(rate.map(|rate| rate.as_ref()), Some("25/1"));
    }

    #[test]
    fn derived_paths_step_aside_within_their_folder() {
        let (track, selection) = probed("S_TEXT/UTF8");
        let mut spec = RemuxSpec::keeping_all(&info(vec![subtitle(4)]), "movies/in.mkv", "out.mkv");
        assert_eq!(shared_folder(&spec), None, "nothing extracted yet");

        let dir = Path::new("movies");
        let first = derived_path(&spec, &[], dir, &track, &selection).unwrap();
        assert_eq!(first, Path::new("movies/in.srt"));
        spec.extracts
            .push(Extraction::track(selection.track_ref(), first));
        assert_eq!(shared_folder(&spec), Some(dir));

        assert_eq!(
            derived_path(&spec, &[], dir, &track, &selection).unwrap(),
            Path::new("movies/in.4.srt"),
            "the name is taken in that folder"
        );
        assert_eq!(
            derived_path(&spec, &[], Path::new("subs"), &track, &selection).unwrap(),
            Path::new("subs/in.srt"),
            "and free in another"
        );

        spec.extracts
            .push(Extraction::track(selection.track_ref(), "subs/in.srt"));
        assert_eq!(shared_folder(&spec), None, "spread over two folders");
    }

    #[test]
    fn metadata_files_are_named_after_their_source() {
        let mut spec = RemuxSpec::keeping_all(&info(vec![video(0)]), "movies/in.mkv", "out.mkv");
        let dir = Path::new("movies");
        let rpu = ExtractRef::Rpu(TrackRef::input(0));
        let json = ExtractRef::Hdr10Plus(TrackRef::input(0));

        assert_eq!(
            metadata_path(&spec, dir, rpu),
            Some(PathBuf::from("movies/in.rpu.bin"))
        );
        assert_eq!(
            metadata_path(&spec, dir, json),
            Some(PathBuf::from("movies/in.hdr10plus.json"))
        );
        spec.extracts
            .push(Extraction::rpu(TrackRef::input(1), "movies/in.rpu.bin"));
        assert_eq!(
            metadata_path(&spec, dir, rpu),
            Some(PathBuf::from("movies/in.0.rpu.bin")),
            "the name is taken"
        );
        assert_eq!(
            metadata_path(&spec, dir, ExtractRef::Rpu(TrackRef::new(1, 0))),
            None
        );
        assert_eq!(metadata_path(&spec, dir, ExtractRef::Attachment(1)), None);

        // a picked file keeps its name, likely an earlier extraction's
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::Hdr10Plus {
                        peak: PeakSource::Histogram,
                        file: Some("movies/in.hdr10plus.json".into()),
                    },
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });
        assert_eq!(
            metadata_path(&spec, dir, json),
            Some(PathBuf::from("movies/in.0.hdr10plus.json"))
        );
    }

    #[test]
    fn what_the_job_reads_or_writes_holds_its_name() {
        let (track, selection) = probed("S_TEXT/UTF8");
        let dir = Path::new("movies");

        // a borrowed file under the derived name
        let mut spec = RemuxSpec::keeping_all(&info(vec![subtitle(4)]), "movies/in.mkv", "out.mkv");
        spec.extras.push("movies/in.srt".into());
        let mut borrowed = TrackSelection::keeping(&subtitle(0)).unwrap();
        borrowed.source = 1;
        spec.tracks.push(borrowed);
        assert_eq!(
            derived_path(&spec, &[], dir, &track, &selection).unwrap(),
            Path::new("movies/in.4.srt")
        );

        // an extra nothing reads is not in the way
        spec.tracks.pop();
        assert_eq!(
            derived_path(&spec, &[], dir, &track, &selection).unwrap(),
            Path::new("movies/in.srt")
        );

        // the output
        spec.destination = Destination::new_file("movies/in.srt");
        assert_eq!(
            derived_path(&spec, &[], dir, &track, &selection).unwrap(),
            Path::new("movies/in.4.srt")
        );
    }

    #[test]
    fn attachments_keep_their_own_names() {
        let named = |id: u64, name: &str| {
            let mut a = attachment(id);
            a.filename = Some(name.to_owned());
            a
        };
        let none: &[&str] = &[];
        assert_eq!(
            attachment_file_name(&named(1, "cover.jpg"), none),
            "cover.jpg"
        );
        assert_eq!(
            attachment_file_name(&named(1, "cover.jpg"), &["Cover.JPG"]),
            "cover.1.jpg"
        );
        assert_eq!(
            attachment_file_name(&named(1, "cover.jpg"), &["cover.jpg", "cover.1.jpg"]),
            "cover.1-2.jpg"
        );
        assert_eq!(
            attachment_file_name(&named(2, "fonts/a.ttf"), none),
            "a.ttf",
            "a stored path keeps its last part"
        );
        assert_eq!(
            attachment_file_name(&named(3, "README"), &["README"]),
            "README.3"
        );
        assert_eq!(attachment_file_name(&attachment(4), none), "attachment-4");
        assert_eq!(
            attachment_file_name(&named(5, "notes:hidden.txt"), none),
            "notes_hidden.txt",
            "a colon would write into a stream of another file"
        );
        assert_eq!(
            attachment_file_name(&named(6, "a:b?.txt"), none),
            "a_b_.txt"
        );
        assert_eq!(attachment_file_name(&named(7, ".."), none), "attachment-7");
        assert_eq!(
            attachment_file_name(&named(8, "nul.txt"), none),
            "_nul.txt",
            "a device name"
        );

        let mut spec = RemuxSpec::keeping_all(&info(Vec::new()), "movies/in.mkv", "out.mkv");
        spec.extracts
            .push(Extraction::attachment(1, "movies/cover.jpg"));
        assert_eq!(
            attachment_path(&spec, Path::new("movies"), &named(2, "cover.jpg")),
            Path::new("movies/cover.2.jpg")
        );
        let beside_others = |a| attachment_path_after_input(&spec, Path::new("movies"), &a);
        assert_eq!(
            beside_others(named(2, "cover.jpg")),
            Path::new("movies/in.cover.jpg")
        );
        assert_eq!(
            beside_others(named(3, "../LICENSE")),
            Path::new("movies/in.LICENSE")
        );
        assert_eq!(shared_folder(&spec), Some(Path::new("movies")));
    }

    #[test]
    fn a_track_keeps_its_name_whatever_else_is_extracted() {
        let english = |index| {
            let mut track = crate::testing::audio(index);
            let common = track.common_mut().unwrap();
            common.codec_id = Some("A_AAC".to_owned());
            common.language = Some("eng".to_owned());
            track
        };
        let probe = info(vec![english(1), english(2)]);
        let spec = RemuxSpec::keeping_all(&probe, "movies/in.mkv", "out.mkv");
        let dir = Path::new("movies");
        let named = |id: u32| {
            let track = english(id);
            let selection = TrackSelection::keeping(&track).unwrap();
            let common = track.common().unwrap().clone();
            derived_path(
                &spec,
                std::slice::from_ref(&probe),
                dir,
                &common,
                &selection,
            )
            .unwrap()
        };

        assert_eq!(named(1), Path::new("movies/in.en.aac"));
        assert_eq!(
            named(2),
            Path::new("movies/in.en.2.aac"),
            "track 1 takes the plain name even when it is not extracted"
        );
    }

    #[test]
    fn staging_keeps_the_extension_last() {
        assert_eq!(
            staging_path(Path::new("a/clip.eng.srt")),
            Path::new("a/clip.eng.remuxkit-tmp.srt")
        );
        assert_eq!(
            staging_path(Path::new("noext")),
            Path::new("noext.remuxkit-tmp")
        );
    }

    #[test]
    fn name_carries_the_effective_language() {
        let none: &[&str] = &[];
        let (mut track, mut selection) = probed("S_TEXT/UTF8");
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none).as_deref(),
            Some("clip.srt")
        );

        track.language = Some("eng".to_owned());
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none).as_deref(),
            Some("clip.en.srt"),
            "the ISO code reads as its tag"
        );

        track.language_ietf = Some("en-US".to_owned());
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none).as_deref(),
            Some("clip.en-US.srt"),
            "the IETF tag wins over the ISO code"
        );

        selection.language = Some("ger".to_owned());
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none).as_deref(),
            Some("clip.de.srt"),
            "the edit wins over both"
        );

        selection.language = Some("und".to_owned());
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none).as_deref(),
            Some("clip.srt"),
            "und is left out"
        );
    }

    #[test]
    fn name_carries_the_effective_flags() {
        let none: &[&str] = &[];
        let (mut track, mut selection) = probed("S_HDMV/PGS");
        track.language = Some("ja".to_owned());
        track.forced = true;
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none).as_deref(),
            Some("clip.ja.forced.sup")
        );

        selection.forced = Some(false);
        selection.hearing_impaired = Some(true);
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none).as_deref(),
            Some("clip.ja.sdh.sup"),
            "edits override the probed flags"
        );

        selection.forced = None;
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none).as_deref(),
            Some("clip.ja.forced.sdh.sup"),
            "forced before sdh"
        );
    }

    #[test]
    fn taken_names_get_the_track_ref() {
        let (mut track, selection) = probed("S_TEXT/UTF8");
        track.language = Some("en".to_owned());

        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, &["clip.en.srt"]).as_deref(),
            Some("clip.en.4.srt")
        );
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, &["CLIP.EN.SRT"]).as_deref(),
            Some("clip.en.4.srt"),
            "taken regardless of case"
        );
        assert_eq!(
            file_name(
                &plain(),
                &[],
                "clip",
                &track,
                &selection,
                &["clip.en.srt", "clip.en.4.srt"]
            )
            .as_deref(),
            Some("clip.en.4-2.srt"),
            "still free when the ref is taken too"
        );

        let borrowed = TrackSelection::keeping_from(1, &subtitle(4)).unwrap();
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &borrowed, &["clip.en.srt"]).as_deref(),
            Some("clip.en.A4.srt"),
            "a borrowed track's ref carries its letter"
        );
    }

    #[test]
    fn an_encoded_track_is_named_and_counted_by_the_codec_it_becomes() {
        use crate::spec::{AudioCodec, AudioEncode, AudioIntents};

        // a TrueHD track of a file the extraction cannot read
        let mut track = common(1);
        track.codec = "truehd".to_owned();
        track.codec_id = Some("A_TRUEHD".to_owned());
        track.language = Some("eng".to_owned());
        let probes = [info(vec![video(0), audio(track.clone())])];
        let mut spec = RemuxSpec::keeping_all(&probes[0], "movies/in.mp4", "out.mkv");
        let (r, selection) = (TrackRef::input(1), spec.tracks[1].clone());
        let dir = Path::new("movies");
        let named = |spec: &RemuxSpec| derived_path(spec, &[], dir, &track, &selection).unwrap();

        assert_eq!(output_codec_id(&spec, r, &track), Some("A_TRUEHD"));
        assert_eq!(named(&spec), Path::new("movies/in.en.thd"));
        assert_eq!(
            extracted_codec(&spec, &probes, r),
            Some((TrackKind::Audio, "truehd"))
        );

        spec.transforms.push(TrackTransform {
            track: r,
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec: AudioCodec::Ac3,
                    bitrate_kbps: Some(640),
                    downmix: None,
                }),
                sync: None,
            }),
        });
        assert_eq!(output_codec_id(&spec, r, &track), Some("A_AC3"));
        assert_eq!(named(&spec), Path::new("movies/in.en.ac3"));
        assert_eq!(
            extracted_codec(&spec, &probes, r),
            Some((TrackKind::Audio, "ac3")),
            "the file is probed as what the encode makes"
        );

        // one file, and the video beside it keeps its own codec
        let extraction = Extraction::track(r, named(&spec));
        assert_eq!(extraction.files(&spec, &probes), [named(&spec)]);
        let video = probes[0].tracks[0].common().unwrap();
        assert_eq!(output_codec_id(&spec, TrackRef::input(0), video), None);
    }

    #[test]
    fn an_encoded_video_track_is_extracted_as_a_bare_stream_or_as_ivf() {
        use crate::spec::{
            EncoderSettings, Preset, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
            X265Preset,
        };

        let mut source = video(0);
        let track = source.common_mut().unwrap();
        track.codec = "h264".to_owned();
        track.codec_id = Some("V_MPEG4/ISO/AVC".to_owned());
        let track = track.clone();
        let probes = [info(vec![source])];
        let mut spec = RemuxSpec::keeping_all(&probes[0], "movies/in.mkv", "out.mkv");
        let (r, selection) = (TrackRef::input(0), spec.tracks[0].clone());
        let dir = Path::new("movies");
        let mut named_for = |codec, preset| {
            let encode = VideoEncode {
                codec,
                encoder: VideoEncoder::Cpu,
                settings: EncoderSettings::simple(20, Some(preset)),
                crop: None,
                scale: None,
                fel: None,
            };
            spec.transforms = vec![TrackTransform {
                track: r,
                intents: Intents::Video(VideoIntents {
                    encode: Some(encode),
                    ..VideoIntents::default()
                }),
            }];
            let codec_id = output_codec_id(&spec, r, &track).map(str::to_owned);
            let probed = extracted_codec(&spec, &probes, r).map(|(_, codec)| codec.to_owned());

            (
                derived_path(&spec, &[], dir, &track, &selection).unwrap(),
                codec_id,
                probed,
            )
        };

        let slow = Preset::X265(X265Preset::Slow);
        let (path, codec_id, probed) = named_for(VideoCodec::Hevc, slow);
        assert_eq!(path, Path::new("movies/in.hevc"));
        assert_eq!(codec_id.as_deref(), Some("V_MPEGH/ISO/HEVC"));
        assert_eq!(probed.as_deref(), Some("hevc"));

        let (path, codec_id, probed) = named_for(VideoCodec::Av1, Preset::SvtAv1(4));
        assert_eq!(path, Path::new("movies/in.ivf"));
        assert_eq!(codec_id.as_deref(), Some("V_AV1"));
        assert_eq!(probed.as_deref(), Some("av1"));
    }

    #[test]
    fn no_name_without_an_output_format() {
        let none: &[&str] = &[];
        let (track, selection) = probed("S_DVBSUB");
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none),
            None
        );

        let (mut track, selection) = probed("S_TEXT/UTF8");
        track.codec_id = None;
        assert_eq!(
            file_name(&plain(), &[], "clip", &track, &selection, none),
            None
        );
    }

    fn audio(c: TrackCommon) -> Track {
        let mut track = crate::testing::audio(c.index);
        *track.common_mut().unwrap() = c;
        track
    }

    /// What `intents` make of `source`, a track of the Matroska file
    /// `matroska` that no WebM output keeps
    fn made_from<'a>(
        intents: &'a Intents,
        source: &'a VideoTrack,
        matroska: &'a ContainerInfo,
    ) -> Made<'a> {
        Made::FromVideoIntents {
            intents,
            source,
            source_container: matroska,
            into_webm: false,
        }
    }

    #[test]
    fn extracted_files_check_presence_kind_and_codec() {
        let coded = |mut track: Track, codec: &str| {
            track.common_mut().unwrap().codec = codec.to_owned();
            track
        };
        let check = |found: Found| {
            track_check(
                "clip.eng.srt",
                TrackKind::Subtitle,
                "subrip",
                None,
                found,
                &HdrMetadataFiles::new(),
            )
            .map(|d| d.to_string())
        };
        let diverged = |got: &str| {
            Some(format!(
                "extracted clip.eng.srt: expected subtitle (subrip), got {got}"
            ))
        };

        assert_eq!(check(Found::Missing), diverged("(missing)"));
        assert_eq!(check(Found::Empty), diverged("(empty)"));
        assert_eq!(check(Found::Unreadable), diverged("(unreadable)"));
        assert_eq!(
            check(found_probed(info(vec![coded(subtitle(0), "subrip")]))),
            None
        );
        assert_eq!(
            track_check(
                "clip.srt",
                TrackKind::Subtitle,
                "text",
                None,
                found_probed(info(vec![coded(subtitle(0), "subrip")])),
                &HdrMetadataFiles::new()
            ),
            None,
            "S_TEXT/ASCII probes as text in Matroska, subrip on its own"
        );
        assert_eq!(
            track_check(
                "clip.wav",
                TrackKind::Audio,
                "pcm_s16be",
                None,
                found_probed(info(vec![coded(audio(common(0)), "pcm_s16le")])),
                &HdrMetadataFiles::new()
            ),
            None
        );
        assert!(!same_codec("subrip", "text"), "one way only");
        assert_eq!(
            check(found_probed(info(vec![coded(subtitle(0), "ass")]))),
            diverged("subtitle (ass)")
        );
        assert_eq!(
            check(found_probed(info(vec![coded(audio(common(0)), "ac3")]))),
            diverged("audio (ac3)")
        );
        assert_eq!(check(found_probed(info(vec![]))), diverged("no tracks"));
        assert_eq!(
            check(found_probed(info(vec![
                video(0),
                coded(subtitle(1), "subrip")
            ]))),
            diverged("2 tracks")
        );

        // the expectation comes from the track's own probe
        let probes = [info(vec![video(0), coded(subtitle(1), "subrip")])];
        let expected = |track| extracted_codec(&plain(), &probes, track);
        assert_eq!(
            expected(TrackRef::input(1)),
            Some((TrackKind::Subtitle, "subrip"))
        );
        assert_eq!(expected(TrackRef::input(9)), None);
        assert_eq!(expected(TrackRef::new(1, 0)), None);
    }

    #[test]
    fn a_converted_stream_must_carry_the_profile() {
        let intents = Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: crate::spec::DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            encode: None,
        });
        let Track::Video(source) = crate::testing::dolby_vision_7(0) else {
            unreachable!()
        };
        let stream = |profile: Option<u8>| {
            let mut file = info(vec![video(0)]);
            file.container.format = Some("hevc".to_owned());
            let Track::Video(v) = &mut file.tracks[0] else {
                unreachable!()
            };
            v.common.codec = "hevc".to_owned();
            v.rpu = profile.map(|profile| RpuInfo {
                profile,
                enhancement: None,
                dm_version: 1,
                active_area: None,
                level6: None,
                mapped: false,
                el_units: false,
                rpus_in_access_unit: 1,
            });
            found_probed(file)
        };
        let matroska = crate::testing::matroska_info(Vec::new()).container;
        let check = |intents: Option<&Intents>, found: Found| {
            let converted = intents.map(|i| made_from(i, &source, &matroska));
            track_check(
                "clip.hevc",
                TrackKind::Video,
                "hevc",
                converted,
                found,
                &HdrMetadataFiles::new(),
            )
            .map(|d| d.to_string())
        };

        assert_eq!(check(Some(&intents), stream(Some(8))), None);
        assert_eq!(
            check(Some(&intents), stream(Some(7))).as_deref(),
            Some("extracted clip.hevc RPU profile: expected 8, got 7")
        );
        assert_eq!(
            check(Some(&intents), stream(None)).as_deref(),
            Some("extracted clip.hevc RPU profile: expected 8, got (none)")
        );
        assert_eq!(check(None, stream(Some(7))), None, "no intent, no promise");
    }

    #[test]
    fn an_encoded_stream_must_keep_its_source_s_static_values() {
        use crate::probe::{BitstreamInfo, Hdr10Info};
        use crate::testing::x265_encode;

        let intents = Intents::Video(VideoIntents {
            encode: Some(x265_encode()),
            ..VideoIntents::default()
        });
        let Track::Video(mut source) = crate::testing::hdr10(0) else {
            unreachable!()
        };
        source.hdr10 = Some(Hdr10Info {
            max_cll: Some(1000),
            ..Hdr10Info::default()
        });
        let stream = |hdr10: Option<Hdr10Info>| {
            let mut file = info(vec![crate::testing::hdr10(0)]);
            file.container.format = Some("hevc".to_owned());
            let Track::Video(v) = &mut file.tracks[0] else {
                unreachable!()
            };
            v.bitstream = Some(BitstreamInfo {
                hdr10,
                ..BitstreamInfo::default()
            });
            found_probed(file)
        };
        let matroska = crate::testing::matroska_info(Vec::new()).container;
        let check = |found: Found| {
            let made = made_from(&intents, &source, &matroska);
            track_check(
                "clip.hevc",
                TrackKind::Video,
                "hevc",
                Some(made),
                found,
                &HdrMetadataFiles::new(),
            )
            .map(|d| d.to_string())
        };

        assert_eq!(check(stream(source.hdr10)), None);
        assert_eq!(
            check(stream(None)).as_deref(),
            Some("extracted clip.hevc MaxCLL: expected 1000, got (none)")
        );
    }

    #[test]
    fn an_encoded_file_must_be_what_its_encode_asks() {
        use crate::spec::{AudioCodec, Downmix};

        let sound = |codec: &str, channels: u32| {
            let Track::Audio(mut sound) = audio(common(0)) else {
                unreachable!()
            };
            sound.common.codec = codec.to_owned();
            sound.channels = Some(channels);
            sound
        };
        let source = sound("truehd", 8);
        let encode = AudioEncode {
            codec: AudioCodec::Flac,
            bitrate_kbps: None,
            downmix: Some(Downmix::Stereo),
        };
        let check = |codec: &str, channels: u32| {
            let file = info(vec![Track::Audio(sound(codec, channels))]);
            track_check(
                "clip.en.flac",
                TrackKind::Audio,
                "flac",
                Some(Made::Encoded(encode, &source)),
                found_probed(file),
                &HdrMetadataFiles::new(),
            )
            .map(|d| d.to_string())
        };

        assert_eq!(check("flac", 2), None);
        assert_eq!(
            check("flac", 8).as_deref(),
            Some("extracted clip.en.flac channels: expected 2, got 8")
        );
        assert_eq!(
            check("truehd", 8).as_deref(),
            Some("extracted clip.en.flac: expected audio (flac), got audio (truehd)")
        );
    }

    #[test]
    fn an_encoded_stream_must_be_the_picture_its_encode_asks_for() {
        use crate::spec::{ScaleToFit, VideoEncode};

        let Track::Video(source) = crate::testing::hdr10(0) else {
            unreachable!()
        };
        let intents = Intents::Video(VideoIntents {
            encode: Some(VideoEncode {
                scale: Some(ScaleToFit {
                    width: 1280,
                    height: 720,
                }),
                ..x265_encode()
            }),
            ..VideoIntents::default()
        });
        let matroska = crate::testing::matroska_info(Vec::new()).container;
        let check = |width: u32, height: u32| {
            let mut file = info(vec![crate::testing::hdr10(0)]);
            file.container.format = Some("hevc".to_owned());
            let Track::Video(video) = &mut file.tracks[0] else {
                unreachable!()
            };
            (video.width, video.height) = (width, height);
            track_check(
                "clip.hevc",
                TrackKind::Video,
                "hevc",
                Some(made_from(&intents, &source, &matroska)),
                found_probed(file),
                &HdrMetadataFiles::new(),
            )
            .map(|d| d.to_string())
        };

        assert_eq!(check(1280, 720), None);
        assert_eq!(
            check(1920, 1080).as_deref(),
            Some("extracted clip.hevc picture size: expected 1280x720, got 1920x1080")
        );
    }

    #[test]
    fn a_converted_ivf_file_keeps_the_header_and_the_times_of_its_source() {
        use crate::dovi::{shown, unit};
        use crate::testing::av1::write_ivf_at;

        let dir = tempfile::tempdir().unwrap();
        let uhd = IvfHeader {
            width: 3840,
            height: 2160,
            rate: 24000,
            scale: 1001,
        };
        let write = |name: &str, header: IvfHeader, times: &[u64]| {
            let path = dir.path().join(name);
            write_ivf_at(&path, header, &vec![unit(&[shown()]); times.len()], times);

            path
        };
        let fields = |checked: Vec<Divergence>| -> Vec<String> {
            checked.into_iter().map(|d| d.field).collect()
        };

        // of an IVF input: its header and each frame's time
        let input = write("in.ivf", uhd, &[0, 1, 3]);
        let of_ivf = |written: &Path| fields(ivf_of_ivf_check("out.ivf", written, &input));
        assert!(of_ivf(&write("same.ivf", uhd, &[0, 1, 3])).is_empty());
        let moved = write("moved.ivf", uhd, &[0, 2, 3]);
        assert_eq!(of_ivf(&moved), ["extracted out.ivf frame 1's time"]);
        let pal = IvfHeader {
            rate: 25,
            scale: 1,
            ..uhd
        };
        let pal = write("pal.ivf", pal, &[0, 1, 3]);
        assert_eq!(of_ivf(&pal), ["extracted out.ivf IVF header"]);

        // of a Matroska track: its picture size, its frames, its start and
        // its length
        let Track::Video(mut source) = crate::testing::hdr10(0) else {
            unreachable!()
        };
        (source.width, source.height) = (3840, 2160);
        source.common.frames = Some(11);
        (source.common.start_secs, source.common.duration_secs) = (Some(0.0), Some(0.5));
        // eleven frames, one step left empty
        let eleven: Vec<u64> = (0..10).chain([11]).collect();
        let fitted = write("fitted.ivf", uhd, &eleven);
        let of_matroska =
            |source: &VideoTrack| fields(ivf_of_matroska_check("out.ivf", &fitted, source));
        assert!(of_matroska(&source).is_empty());
        source.common.frames = Some(12);
        source.common.start_secs = Some(1.0);
        assert_eq!(
            of_matroska(&source),
            ["extracted out.ivf frames", "extracted out.ivf start"]
        );

        // frames that leave every other step empty, of a Matroska track and
        // of an encode
        let field_rate = IvfHeader { rate: 48000, ..uhd };
        let doubled = write("doubled.ivf", field_rate, &[0, 2, 4]);
        let empty_steps = "extracted out.ivf empty steps".to_owned();
        let of_doubled = fields(ivf_of_matroska_check("out.ivf", &doubled, &source));
        assert!(of_doubled.contains(&empty_steps), "{of_doubled:?}");
        let of_encode = |written: &Path| fields(encoded_ivf_check("out.ivf", written));
        assert_eq!(of_encode(&doubled), [empty_steps]);
        assert!(
            of_encode(&fitted).is_empty(),
            "one step in eleven left empty"
        );
        let missing = dir.path().join("missing.ivf");
        assert_eq!(of_encode(&missing), ["extracted out.ivf IVF"]);

        // frames at no steady frame rate, each at its own time under a time
        // base: a millisecond, or a nanosecond. They leave most of its steps
        // empty, and the job warns of them. Under a time base the start is
        // held to a millisecond
        let at = |base: u32| IvfHeader {
            rate: base,
            scale: 1,
            ..uhd
        };
        source.common.frames = Some(3);
        (source.common.start_secs, source.common.duration_secs) = (Some(0.0), Some(0.12));
        let in_millis = write("millis.ivf", at(1000), &[0, 40, 73]);
        let in_nanos = write("nanos.ivf", at(1_000_000_000), &[0, 40_000_000, 73_366_667]);
        for own_times in [&in_millis, &in_nanos] {
            assert!(of_encode(own_times).is_empty(), "{own_times:?}");
            let checked = fields(ivf_of_matroska_check("out.ivf", own_times, &source));
            assert!(checked.is_empty(), "{own_times:?}: {checked:?}");
        }
        source.common.start_secs = Some(0.0011);
        let checked = fields(ivf_of_matroska_check("out.ivf", &in_nanos, &source));
        assert_eq!(checked, ["extracted out.ivf start"]);
        // the same frames under a header of 1000 frames a second that is no
        // time base
        let thousand = write(
            "thousand.ivf",
            IvfHeader {
                scale: 2,
                ..at(2000)
            },
            &[0, 40, 73],
        );
        assert_eq!(of_encode(&thousand), ["extracted out.ivf empty steps"]);
    }

    #[test]
    fn extracted_attachments_match_their_source_byte_for_byte() {
        let check = |expected: Option<u64>, size: Option<u64>| {
            attachment_check("cover.jpg", expected, size).map(|d| d.to_string())
        };
        assert_eq!(check(Some(100), Some(100)), None);
        assert_eq!(check(Some(0), Some(0)), None, "an empty one copied whole");
        assert_eq!(
            check(Some(100), Some(99)).as_deref(),
            Some("extracted cover.jpg: expected 100 bytes, got 99 bytes")
        );
        assert_eq!(
            check(Some(100), None).as_deref(),
            Some("extracted cover.jpg: expected 100 bytes, got (missing)")
        );
        assert_eq!(
            check(None, Some(0)).as_deref(),
            Some("extracted cover.jpg: expected a file, got (empty)")
        );
        assert_eq!(check(None, Some(1)), None, "any size when none is known");
    }

    #[test]
    fn an_extracted_metadata_file_holds_one_entry_per_frame() {
        let Track::Video(mut source) = dolby_vision_7(0) else {
            unreachable!()
        };
        source.common.frames = Some(100);
        let first = source.rpu.unwrap();
        let rpus = |count| Ok(HdrMetadataFile::Rpu { count, first });
        let check = |name: &str, read, intents: Option<&Intents>| -> Vec<String> {
            metadata_check(name, read, Some(&source), intents, &HdrMetadataFiles::new())
                .iter()
                .map(ToString::to_string)
                .collect()
        };

        assert_eq!(check("in.rpu.bin", rpus(100), None), Vec::<String>::new());
        assert_eq!(
            check("in.rpu.bin", rpus(98), None),
            ["extracted in.rpu.bin RPUs: expected 100, got 98"]
        );
        assert_eq!(
            check(
                "in.json",
                Ok(HdrMetadataFile::Hdr10Plus {
                    count: 101,
                    scenes_cover_frames: true,
                }),
                None
            ),
            ["extracted in.json entries: expected 100, got 101"]
        );
        assert_eq!(
            check("in.json", Err("(missing)"), None),
            ["extracted in.json: expected a file, got (missing)"]
        );

        // the first RPU is the converted track's
        let to81 = Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            encode: None,
        });
        assert_eq!(
            check("in.rpu.bin", rpus(100), Some(&to81)),
            ["extracted in.rpu.bin RPU profile: expected 8, got 7"]
        );
    }

    #[test]
    fn the_metadata_file_of_an_encoded_track_may_lack_its_leading_frames() {
        let Track::Video(mut source) = crate::testing::hdr10(0) else {
            unreachable!()
        };
        source.common.frames = Some(100);
        let encoded = Intents::Video(VideoIntents {
            encode: Some(x265_encode()),
            ..VideoIntents::default()
        });
        let check = |count: u64| -> Vec<String> {
            let read = Ok(HdrMetadataFile::Hdr10Plus {
                count,
                scenes_cover_frames: true,
            });
            let files = HdrMetadataFiles::new();
            metadata_check("in.json", read, Some(&source), Some(&encoded), &files)
                .iter()
                .map(ToString::to_string)
                .collect()
        };

        assert_eq!(check(100), Vec::<String>::new());
        assert_eq!(check(98), Vec::<String>::new(), "two leading frames");
        assert_eq!(check(84), Vec::<String>::new(), "as many as are reordered");
        assert_eq!(
            check(83),
            ["extracted in.json entries: expected 100, got 83"]
        );
        assert_eq!(
            check(101),
            ["extracted in.json entries: expected 100, got 101"]
        );
    }

    /// Verify reports a time before 0 in an SRT, an IVF or a VobSub index
    /// file. A minus sign in a cue's text is no time, nor is an arrow in it
    #[test]
    fn an_extracted_file_of_a_time_before_0_diverges() {
        let dir = tempfile::tempdir().unwrap();
        let written = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let found =
            |format, path: &Path| time_before_0_check("out", format, path).map(|d| d.actual);

        let early = b"1\r\n00:00:00,-332 --> 00:00:00,068\r\nCue\r\n\r\n";
        let line = "00:00:00,-332 --> 00:00:00,068".to_owned();
        assert_eq!(found("srt", &written("early.srt", early)), Some(line));
        let dashed = b"1\n00:00:00,000 --> 00:00:00,068\n- Cue -\n\n";
        assert_eq!(found("srt", &written("dashed.srt", dashed)), None);
        let arrow = b"1\n00:00:00,000 --> 00:00:00,068\n- Exit --> left\n\n";
        assert_eq!(found("srt", &written("arrow.srt", arrow)), None);
        let placed = b"1\n00:00:-1,-500 --> 00:00:00,068 X1:10 X2:90\nCue\n\n";
        let line = "00:00:-1,-500 --> 00:00:00,068 X1:10 X2:90".to_owned();
        assert_eq!(found("srt", &written("placed.srt", placed)), Some(line));

        let index = b"id: en, index: 0\ntimestamp: 00:00:00:-83, filepos: 000000000\n";
        let line = "timestamp: 00:00:00:-83, filepos: 000000000".to_owned();
        assert_eq!(found("idx", &written("early.idx", index)), Some(line));

        // two frames, numbered -7 and -6, then 0 and 1
        let ivf = |name: &str, numbers: [i64; 2]| {
            let path = dir.path().join(name);
            let header = IvfHeader {
                width: 64,
                height: 48,
                rate: 25,
                scale: 1,
            };
            let numbers = numbers.map(i64::cast_unsigned);
            write_ivf_at(&path, header, &[vec![0; 4], vec![0; 4]], &numbers);
            path
        };
        let line = "frame number -7".to_owned();
        assert_eq!(found("ivf", &ivf("early.ivf", [-7, -6])), Some(line));
        assert_eq!(found("ivf", &ivf("plain.ivf", [0, 1])), None);
    }
}
