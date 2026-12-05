use std::path::{Path, PathBuf};

use super::mkvmerge_mislabels::{
    ScratchPlacement, left_out_by_mkvmerge, passed_through_check, relabelled_check,
    relabelled_codec_id, relabelled_video_check,
};
use super::mkvmerge_move::{
    baked_video_moved_secs, copy_start_secs, encoded_video_moved_secs, fed_moved_secs,
    mkvmerge_move_secs, reader_start_and_length_secs,
};
use super::source_of_encode::source_of_encode;
use super::{
    STAGING_SUFFIX, audio_encode_check, encode, mux, rewrite, transform, video_encode_check,
};
use crate::job::Divergence;
use crate::languages;
use crate::plan::PlanContext;
use crate::probe::{Attachment, ContainerInfo, HeaderElement, MediaInfo, TrackHeader, TrackKind};
use crate::spec::{
    Destination, Edit, Intents, RemuxSpec, TrackFlag, TrackRef, TrackSelection, attachment_name,
    bakes_fel, kept_values,
};

/// How much shorter than its source a copied track may run. An audio
/// track's priming and an MP4 edit list move its end by a few frames
const COPY_SHORTFALL_SECS: f64 = 0.25;

/// `out.mkv` is written as `out.mkv.remuxkit-tmp` until it is complete
pub(crate) fn staging_path(output: &Path) -> PathBuf {
    let mut os = output.as_os_str().to_owned();
    os.push(STAGING_SUFFIX);
    PathBuf::from(os)
}

/// Whether remuxkit writes the Dolby Vision record of `track`, a converted
/// or encoded track that the output of `spec` keeps: the copy writes every
/// kept track's, and the mux a track's it converts or encodes. Each writes
/// the record of `dovi::mapping_edits`, whose compatibility id is the
/// colour's. mkvmerge writes the record of any other
pub(super) fn record_by_remuxkit(spec: &RemuxSpec, probes: &[MediaInfo], track: TrackRef) -> bool {
    let muxed = mux::muxes(spec, probes);
    let encoded = spec.transform(track).and_then(Intents::encode).is_some();
    let by_the_mux = muxed && (encoded || mux::converts(spec, probes, track));

    (!muxed && rewrite::copies(spec, probes)) || by_the_mux
}

/// Check a probe of the produced output against the spec that produced
/// it: track count, order, kinds, every explicitly requested edit, and the
/// attachment set item by item. `context` is what the job read before it
/// ran. A kept track that mkvmerge leaves out of a file it writes is not
/// looked for (`left_out_by_mkvmerge`). `planned` holds the TrackUID that
/// the plan of remuxkit's muxer drew for a track or gave an encoded one, by
/// the track's place in the output (`mux::planned_uids`): that track is
/// expected under it
pub(crate) fn verify(
    spec: &RemuxSpec,
    context: &PlanContext,
    output: &MediaInfo,
    planned: &[(usize, u64)],
) -> Vec<Divergence> {
    let context = &*super::as_the_mux_feeds(spec, context);
    let PlanContext {
        sources: probes,
        files,
    } = context;
    let mut out = Vec::new();

    match &spec.title {
        Edit::Keep => {}
        Edit::Set(title) => {
            if output.container.title.as_deref() != Some(title) {
                out.push(Divergence {
                    track: None,
                    field: "title".to_owned(),
                    expected: format!("{title:?}"),
                    actual: show(output.container.title.as_deref()),
                });
            }
        }
        Edit::Clear => {
            if has_value(output.container.title.as_deref()) {
                out.push(Divergence {
                    track: None,
                    field: "title".to_owned(),
                    expected: "(none)".to_owned(),
                    actual: show(output.container.title.as_deref()),
                });
            }
        }
    }

    let actual: Vec<_> = output.selectable().collect();
    // remuxkit's muxer writes every kept track
    let muxed = super::mux::muxes(spec, probes);
    let left_out = |kept: &TrackSelection| {
        let probe = probes.get(kept.source);
        !muxed && probe.is_some_and(|probe| left_out_by_mkvmerge(spec, probe, kept.track_ref()))
    };
    let expected: Vec<&TrackSelection> = spec.tracks.iter().filter(|t| !left_out(t)).collect();

    // only a container written anew carries a transformed track. In place
    // it keeps its own, and the transform goes only to an extraction
    let written_anew = matches!(spec.destination, Destination::NewFile { .. });

    // where the first video track starts: where its source file puts it in
    // the output, and where the output has it. An encoded track's start is
    // measured from there on both sides, since its distance from the
    // picture is what a viewer hears as sync. A job that keeps no video
    // measures from 0
    let is_video = |kind: TrackKind| kind == TrackKind::Video;
    let video_starts = match expected.iter().find(|t| is_video(t.kind)) {
        None => Some((0.0, 0.0)),
        Some(selection) => {
            let transform = spec.transform(selection.track_ref());
            let encoded = transform.and_then(Intents::video_encode).is_some();
            let source = probes.get(selection.source).and_then(|p| {
                let common = p.track(selection.id)?.1;
                if !encoded {
                    return copy_start_secs(spec, p, selection.source, common);
                }

                let moved_secs = encoded_video_moved_secs(spec, p, selection.source, common);
                Some(common.start_secs? + moved_secs)
            });
            // an encode may leave out a cut's first frames, and the rest
            // keep their times. The others are measured from where the
            // picture was, and the encode's own start is checked apart
            let written = if encoded {
                source
            } else {
                let written = actual.iter().find(|(kind, _)| is_video(*kind));
                written.and_then(|(_, common)| common.start_secs)
            };
            source.zip(written)
        }
    };

    if actual.len() != expected.len() {
        out.push(Divergence {
            track: None,
            field: "track count".to_owned(),
            expected: expected.len().to_string(),
            actual: actual.len().to_string(),
        });
    }

    for (position, (&selected, (kind, common))) in expected.iter().zip(&actual).enumerate() {
        let diverged = |field: &str, expected: String, actual: String| Divergence {
            track: Some(position),
            field: field.to_owned(),
            expected,
            actual,
        };

        if *kind != selected.kind {
            out.push(diverged(
                "kind",
                selected.kind.to_string(),
                kind.to_string(),
            ));

            continue; // the per-field checks would only cascade
        }

        // a converted or an encoded track is new to mkvmerge, so its UID
        // is new too where mkvmerge writes the output. remuxkit's muxer
        // keeps a converted track's UID, or draws one, which `planned`
        // holds. It holds an encoded or a baked track's UID too. The
        // lowering resolved its edits from the source track, or from the
        // baseline of a derived track. The output is expected to hold those
        // resolved values
        let probe = probes.get(selected.source);
        let intents = spec
            .transform(selected.track_ref())
            .filter(|_| written_anew);
        let converted = intents
            .zip(probe)
            .and_then(|(intents, probe)| Some((intents, probe.video(selected.id)?, probe)));
        let encode = intents.and_then(Intents::audio_encode);
        let encoded = encode.zip(probe.and_then(|p| p.audio(selected.id)));
        let remade = (converted.map(|(_, source, _)| &source.common))
            .or(encoded.map(|(_, source)| &source.common));
        let resolved = remade.zip(probe).map(|(source, probe)| {
            let mut selection = selected.clone();
            let kept = kept_values(selected.track_ref(), source);
            transform::resolve(&mut selection, &kept, &probe.container);
            selection
        });
        let selected = resolved.as_ref().unwrap_or(selected);

        // a track keeps its UID. A UID of 0 is none (RFC 9559,
        // 5.1.4.1.2), and no output has it. Where the muxer's plan gave
        // one, the output has that one
        let planned_uid = planned.iter().find(|(place, _)| *place == position);
        let unmet = match planned_uid {
            Some((_, planned)) => (common.uid != Some(*planned)).then_some(*planned),
            None => {
                let own = selected.uid.filter(|uid| *uid != 0 && remade.is_none());
                own.filter(|own| common.uid.is_some_and(|written| written != *own))
            }
        };
        if let Some(expected) = unmet {
            let actual = common
                .uid
                .map_or_else(|| "(none)".to_owned(), |uid| uid.to_string());
            out.push(diverged("uid", expected.to_string(), actual));
            continue;
        }

        // a copy holds every frame of its source. A Matroska source counts
        // them in its statistics, which a stale length tag does not
        // mislead. remuxkit's reader counts the blocks of an MP4 track
        // whose sample entry it reads. mkvmerge writes each of them. A
        // video that mkvmerge reads beside other tracks of its MP4 can lose
        // its last GOP. mkvmerge drops a cut-off last frame and repacks
        // PCM, so a frame or a short run of them may go. Without a count,
        // the stored length is checked. A pass writes each block of an MP4
        // video it converts, and those frames are counted as a copy's.
        // remuxkit's muxer gives a pass each frame of a track it converts.
        // The pass gives one frame back for each it takes. Such a track is
        // counted as a copy, by its frames or by its length.
        //
        // A track whose times a sync alone corrects is a copy too, but for
        // the frames the sync moves before the start, which are left out:
        // those of as long as the track is moved earlier
        let copied = written_anew && intents.is_none();
        let converted_by_the_mux = muxed && mux::converts(spec, probes, selected.track_ref());
        let kept_whole = copied || converted_by_the_mux;
        let synced = intents.filter(|intents| (*intents).clone().with_sync(None).is_empty());
        let synced = synced.and_then(Intents::sync).filter(|_| written_anew);
        let moved_earlier_secs = synced.map_or(0.0, |sync| -sync.shift_ms.min(0) as f64 / 1000.0);
        let converted_mp4 = converted.is_some()
            && probe.is_some_and(|probe| {
                transform::converts_mp4_video(spec, probe, selected.track_ref())
            });
        let source = probe.and_then(|p| p.track(selected.id)).map(|(_, c)| c);
        let container = probe.map(|p| &p.container);
        let media = matches!(kind, TrackKind::Video | TrackKind::Audio);
        let matroska = container.is_some_and(ContainerInfo::is_matroska);
        let mp4 = container.is_some_and(ContainerInfo::is_mp4);
        let mp4_entry = mp4 && source.is_some_and(|c| c.codec_id.is_some());
        let pcm = source
            .and_then(|c| c.codec_id.as_deref())
            .is_some_and(|id| id.starts_with("A_PCM/"));
        let counted = (source.and_then(|c| c.frames)).zip(common.frames);
        let every_frame = kept_whole || synced.is_some() || converted_mp4;
        match counted {
            Some((frames, actual)) if every_frame && media && (matroska || mp4_entry) && !pcm => {
                let missing = frames.saturating_sub(actual);
                let missing_secs = source
                    .and_then(|c| c.duration_secs)
                    .map(|secs| secs * missing as f64 / frames.max(1) as f64);
                // without a length nothing tells how many frames lie in the
                // time a sync leaves out
                let short = match missing_secs {
                    Some(secs) => secs > COPY_SHORTFALL_SECS + moved_earlier_secs,
                    None => moved_earlier_secs == 0.0,
                };
                if missing > 1 && short {
                    out.push(diverged("frames", frames.to_string(), actual.to_string()));
                }
            }
            _ if kept_whole && media && (matroska || mp4) => {
                if let Some((shortest, _)) = source.and_then(encode::length_bounds)
                    && let Some(actual) = common.duration_secs
                    && shortest - actual > COPY_SHORTFALL_SECS
                {
                    out.push(diverged(
                        "duration",
                        format!("{shortest:.3} s"),
                        format!("{actual:.3} s"),
                    ));
                }
            }
            _ => {}
        }

        // the muxer drops what a sync moves before the start, so a track
        // can come out empty
        if written_anew
            && !copied
            && let Some(frames) = source.and_then(|c| c.frames).filter(|n| *n > 0)
            && common.frames == Some(0)
        {
            out.push(diverged("frames", frames.to_string(), "0".to_owned()));
        }

        for f in TrackFlag::ALL {
            if let Some(expected) = selected.flag(f)
                && f.of(common) != expected
            {
                out.push(diverged(flag_field(f), flag(expected), flag(f.of(common))));
            }
        }

        if let Some(language) = &selected.language {
            // either the 639-2 or the BCP-47 form may carry what the
            // spec asked for
            let is = |v: Option<&str>| v.is_some_and(|v| languages::is_same(v, language));
            let matches = is(common.language.as_deref()) || is(common.language_ietf.as_deref());

            if !matches {
                out.push(diverged(
                    "language",
                    format!("{language:?}"),
                    show(
                        common
                            .language_ietf
                            .as_deref()
                            .or(common.language.as_deref()),
                    ),
                ));
            }
        }

        match &selected.name {
            Edit::Keep => {}
            Edit::Set(name) => {
                if common.title.as_deref() != Some(name) {
                    out.push(diverged(
                        "name",
                        format!("{name:?}"),
                        show(common.title.as_deref()),
                    ));
                }
            }
            Edit::Clear => {
                if has_value(common.title.as_deref()) {
                    out.push(diverged(
                        "name",
                        "(none)".to_owned(),
                        show(common.title.as_deref()),
                    ));
                }
            }
        }

        if let Some((intents, source, source_probe)) = converted
            && let Some(video) = output.video(u64::from(common.index))
        {
            let into_webm = spec.keeps_in_webm(selected.track_ref());
            let record_by_remuxkit = record_by_remuxkit(spec, probes, selected.track_ref());
            let mut encoded_from =
                source_of_encode(intents, source, &source_probe.container, into_webm);
            // the mux feeds an MP4 track's blocks at the times remuxkit's
            // reader gives them, as a bake reads them. The encode states
            // the frame duration of the reader's entry, as the plain remux
            // does, which the probe does not give
            let fed = super::fed_by_the_mux(spec, probes, selected.track_ref());
            let fed_by_the_reader = fed && source_probe.container.is_mp4();
            if fed_by_the_reader {
                let container = &source_probe.container;
                if let Some((start, length)) =
                    reader_start_and_length_secs(&source.common, container)
                {
                    let common = &mut encoded_from.to_mut().common;
                    (common.start_secs, common.duration_secs) = (Some(start), Some(length));
                }
                encoded_from.to_mut().frame_rate = None;
            }
            // each header element the lowering passed on must be back.
            // The lowering does not pass on an encoded track's
            // DefaultDuration. `video_encode_check::check` checks its
            // frame rate instead
            let video_encode = intents.video_encode();
            let unchecked: &[HeaderElement] = match video_encode {
                Some(_) => &[HeaderElement::DefaultDuration],
                None => &[],
            };
            out.extend(header_check(
                position,
                encoded_from.header.as_ref(),
                video.header.as_ref(),
                unchecked,
            ));

            // a bake reads the track at remuxkit's MP4 reader's times, and
            // so does the mux. ffmpeg's encode of a file reads it at its own
            let common = &source.common;
            let baked = video_encode
                .is_some_and(|encode| bakes_fel(encode, source, &source_probe.container));
            let moved_secs = match baked || fed_by_the_reader {
                true => baked_video_moved_secs(spec, probes, selected.source, common),
                false => encoded_video_moved_secs(spec, source_probe, selected.source, common),
            };
            let mut short = video_encode
                .map(|encode| {
                    video_encode_check::check(&encode, &encoded_from, video, Some(moved_secs))
                })
                .unwrap_or_default();
            short.extend(transform::check(
                intents,
                source,
                &source_probe.container,
                video,
                &output.container,
                files,
                into_webm,
                record_by_remuxkit,
            ));
            out.extend(short.into_iter().map(|d| Divergence {
                track: Some(position),
                ..d
            }));
        }

        // an AV1 track of an IVF file kept without an encode lies at its
        // frames' times. remuxkit's muxer reads the file, or mkvmerge's mux
        // and a pass write it
        if let Some(source_probe) = probe
            && transform::keeps_av1_of_ivf(spec, source_probe, selected.track_ref())
            && let Some(source) = source_probe.video(selected.id)
            && let Some(video) = output.video(u64::from(common.index))
        {
            let short = transform::muxed_ivf_check(source, video);
            out.extend(short.into_iter().map(|d| Divergence {
                track: Some(position),
                ..d
            }));
        }

        // mkvmerge reads a track it would write mislabelled from its MP4
        // out of the scratch file the reader wrote of it. Any other track
        // mkvmerge passes through as QuickTime is no copy of its source,
        // unless mkvmerge passes that track through so
        // (`left_mislabelled`). The plan warns of that passthrough where
        // mkvmerge writes the job. The reader's own CodecID of DNxHR is
        // `V_QUICKTIME` too
        let relabelled = probe.and_then(|source_probe| {
            let codec_id = relabelled_codec_id(spec, source_probe, selected.track_ref())?;
            Some((source_probe, codec_id))
        });
        let written_at = u64::from(common.index);
        let relabelled_video = relabelled.and_then(|(source_probe, codec_id)| {
            Some((
                codec_id,
                source_probe.video(selected.id)?,
                output.video(written_at)?,
            ))
        });
        let relabelled_audio = relabelled.and_then(|(source_probe, codec_id)| {
            let tracks = (source_probe.audio(selected.id)?, output.audio(written_at)?);
            Some((source_probe, codec_id, tracks))
        });
        if let Some((codec_id, source, video)) = relabelled_video {
            out.extend(relabelled_video_check(codec_id, position, source, video));
        } else if let Some((source_probe, codec_id, (source, audio))) = relabelled_audio {
            let sync = intents.and_then(Intents::sync);
            let sync_secs = sync.map_or(0.0, |sync| sync.shift_ms as f64 / 1000.0);
            let start = copy_start_secs(spec, source_probe, selected.source, &source.common);
            let placement = start
                .zip(video_starts)
                .map(|(start, video_starts)| ScratchPlacement {
                    start_secs: start + sync_secs,
                    video_starts,
                });
            out.extend(relabelled_check(
                codec_id,
                position,
                source,
                audio,
                placement.as_ref(),
            ));
        } else if let Some(source_probe) = probe
            && let Some(passed_through) =
                passed_through_check(spec, source_probe, selected.track_ref(), position, common)
        {
            out.push(passed_through);
        }

        if let Some((encode, source)) = encoded
            && let Some(audio) = output.audio(u64::from(common.index))
        {
            let sync = intents.and_then(Intents::sync);
            let sync_secs = sync.map_or(0.0, |sync| sync.shift_ms as f64 / 1000.0);
            let fed = super::fed_by_the_mux(spec, probes, selected.track_ref());
            let moved_secs = probe.map_or(0.0, |p| match fed {
                true => fed_moved_secs(spec, p, selected.source, &source.common),
                false => mkvmerge_move_secs(spec, p, selected.source),
            });
            let placement = audio_encode_check::Placement {
                shift_secs: sync_secs + moved_secs,
                video_starts,
            };
            let short = audio_encode_check::check(&encode, source, audio, Some(&placement));
            out.extend(short.into_iter().map(|d| Divergence {
                track: Some(position),
                ..d
            }));
        }
    }

    if let Some(input) = probes.first() {
        out.extend(attachments(spec, input, output));
    }

    out
}

/// Every kept and added attachment present, every dropped one gone, and
/// nothing else there. Compared using filename and size, not the mkvmerge-assigned id,
/// since we don't know it in advance for new attachments.
/// What `written`, the header of the output's track at `position`, lacks
/// of `expected`: each element of `expected` whose value it does not hold.
/// The elements of `unchecked` are not checked
pub(super) fn header_check(
    position: usize,
    expected: Option<&TrackHeader>,
    written: Option<&TrackHeader>,
    unchecked: &[HeaderElement],
) -> Vec<Divergence> {
    let elements = |header: Option<&TrackHeader>| header.map(TrackHeader::elements);
    let found = elements(written).unwrap_or_default();
    let checked = (elements(expected).unwrap_or_default().into_iter())
        .filter(|(element, _)| !unchecked.contains(element));

    checked
        .filter_map(|(element, expected)| {
            let actual = found.iter().find(|(e, _)| *e == element).map(|(_, v)| v);
            (actual != Some(&expected)).then(|| Divergence {
                track: Some(position),
                field: element.name().to_owned(),
                expected: expected.to_string(),
                actual: actual.map_or_else(|| "(none)".to_owned(), ToString::to_string),
            })
        })
        .collect()
}

fn attachments(spec: &RemuxSpec, input: &MediaInfo, output: &MediaInfo) -> Vec<Divergence> {
    let mut out = Vec::new();
    let mut present: Vec<Identity> = output.attachments.iter().map(identity).collect();

    let (kept, dropped): (Vec<&Attachment>, Vec<&Attachment>) = input
        .attachments
        .iter()
        .partition(|a| spec.kept_attachments().any(|id| id == a.id));
    for a in &kept {
        if !take(&mut present, identity(a)) {
            out.push(missing("kept attachment", identity(a)));
        }
    }

    for (path, name) in spec.attached_files() {
        let name = attachment_name(path, name);
        let size = std::fs::metadata(path).ok().map(|m| m.len());
        // mkvmerge stores a file once when a kept attachment has its name
        // and its bytes
        let merged = || kept.iter().any(|a| same(identity(a), (Some(&name), size)));
        if !take(&mut present, (Some(&name), size)) && !merged() {
            out.push(missing("added attachment", (Some(&name), size)));
        }
    }

    // whatever is left either survived its drop or was never asked for
    for extra in present {
        let survived = dropped.iter().any(|a| same(identity(a), extra));
        out.push(Divergence {
            track: None,
            field: if survived {
                "dropped attachment"
            } else {
                "attachment"
            }
            .to_owned(),
            expected: "(none)".to_owned(),
            actual: describe(extra),
        });
    }

    out
}

/// How verify tells attachments apart: filename and size
type Identity<'a> = (Option<&'a str>, Option<u64>);

/// An attachment without a FileName is written with an empty one, since
/// an AttachedFile has to have one (RFC 9559, 5.1.6.1.2). So an empty name
/// is none
fn identity(a: &Attachment) -> Identity<'_> {
    let name = a.filename.as_deref().filter(|name| !name.is_empty());

    (name, a.size)
}

/// Sizes compare only when both are known
fn same(a: Identity, b: Identity) -> bool {
    a.0 == b.0 && (a.1.is_none() || b.1.is_none() || a.1 == b.1)
}

/// Remove one match for `wanted` from `present`
fn take(present: &mut Vec<Identity>, wanted: Identity) -> bool {
    match present.iter().position(|p| same(*p, wanted)) {
        Some(i) => {
            present.remove(i);
            true
        }
        None => false,
    }
}

fn missing(field: &str, wanted: Identity) -> Divergence {
    Divergence {
        track: None,
        field: field.to_owned(),
        expected: describe(wanted),
        actual: "(missing)".to_owned(),
    }
}

/// `"cover.jpg" (86513 bytes)`; either half may be unknown
fn describe((filename, size): Identity) -> String {
    let name = filename.map_or_else(|| "(unnamed)".to_owned(), |f| format!("{f:?}"));
    match size {
        Some(size) => format!("{name} ({size} bytes)"),
        None => name,
    }
}

/// A cleared value may come back as absent or as an empty string
fn has_value(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// `Divergence::field` for a flag
fn flag_field(f: TrackFlag) -> &'static str {
    match f {
        TrackFlag::Default => "default flag",
        TrackFlag::Forced => "forced flag",
        TrackFlag::HearingImpaired => "SDH flag",
        TrackFlag::VisualImpaired => "visual impaired flag",
        TrackFlag::Commentary => "commentary flag",
        TrackFlag::Original => "original flag",
        TrackFlag::TextDescriptions => "text descriptions flag",
    }
}

fn flag(set: bool) -> String {
    if set { "set" } else { "unset" }.to_owned()
}

fn show(value: Option<&str>) -> String {
    value.map_or_else(|| "(none)".to_owned(), |v| format!("{v:?}"))
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use super::*;
    use crate::probe::{
        Av1InBand, DoviInfo, DvProfile, Enhancement, Hdr10Info, HdrFormat, Rational, RpuInfo,
        Track, TrackCommon, TrackHeader, VideoTrack,
    };
    use crate::spec::{
        AttachmentSelection, AudioCodec, AudioEncode, AudioIntents, DolbyVision, DvTarget,
        Hdr10Plus, TrackRef, TrackSync, TrackTransform, VideoIntents,
    };
    use crate::testing::{as_av1_track, common, info, plan_context, subtitle, video};

    #[test]
    fn staging_path_is_a_sibling() {
        assert_eq!(
            staging_path(Path::new("a/out.mkv")),
            Path::new("a/out.mkv.remuxkit-tmp")
        );
    }

    fn audio(c: TrackCommon) -> Track {
        let mut track = crate::testing::audio(c.index);
        *track.common_mut().unwrap() = c;
        track
    }

    fn att(id: u64, filename: &str, size: u64) -> Attachment {
        Attachment {
            id,
            filename: Some(filename.to_owned()),
            mimetype: None,
            size: Some(size),
            description: None,
            uid: None,
        }
    }

    fn lines(divergences: &[Divergence]) -> Vec<String> {
        divergences.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn identity_is_clean() {
        let output = info(vec![video(0), audio(common(1)), subtitle(2)]);
        let spec = RemuxSpec::keeping_all(&output, "in.mkv", "out.mkv");
        assert_eq!(
            verify(&spec, &plan_context(&output), &output, &[]),
            Vec::new()
        );
    }

    #[test]
    fn a_copy_holds_every_frame_of_its_source() {
        let timed = |duration, start, frames| {
            let mut c = common(1);
            c.duration_secs = Some(duration);
            c.start_secs = Some(start);
            c.frames = frames;
            c
        };
        let mut source = info(vec![video(0), audio(timed(90.0, 0.4, Some(1875)))]);
        source.container.format = Some("matroska,webm".to_owned());
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        let check = |source: &MediaInfo, spec: &RemuxSpec, output_audio| {
            let output = info(vec![video(0), audio(output_audio)]);
            lines(&verify(spec, &plan_context(source), &output, &[]))
        };

        // a Matroska source counts its frames, whatever its length tag says
        let copy = timed(60.0, 0.4, Some(1875));
        assert_eq!(check(&source, &spec, copy), Vec::<String>::new());
        assert_eq!(
            check(&source, &spec, timed(59.0, 0.4, Some(1840))),
            ["track 1 frames: expected 1875, got 1840"]
        );
        // mkvmerge drops a cut-off last frame
        let one_short = timed(60.0, 0.4, Some(1874));
        assert_eq!(check(&source, &spec, one_short), Vec::<String>::new());

        // an MP4 stores the length, which may count from 0 or the start
        source.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        source.tracks[1] = audio(timed(60.0, 0.4, None));
        let spec = RemuxSpec::keeping_all(&source, "in.mp4", "out.mkv");
        assert_eq!(
            check(&source, &spec, timed(59.6, 0.4, None)),
            Vec::<String>::new()
        );
        assert_eq!(
            check(&source, &spec, timed(59.0, 0.4, None)),
            ["track 1 duration: expected 59.600 s, got 59.000 s"]
        );

        // a bare stream's length is the probe's guess
        source.container.format = Some("aac".to_owned());
        let spec = RemuxSpec::keeping_all(&source, "in.aac", "out.mkv");
        assert!(check(&source, &spec, timed(59.0, 0.4, None)).is_empty());
    }

    /// A sync moves a track's times and takes no frame of it, but for the
    /// frames it moves before the start, which the output leaves out. So a
    /// synced track holds every frame of its source that lies behind the
    /// time it is moved earlier by
    #[test]
    fn a_synced_track_holds_each_frame_its_sync_leaves_in() {
        use crate::spec::{AudioIntents, Intents, TrackSync, TrackTransform};

        // 1875 frames of 32 ms
        let of = |frames: u64| TrackCommon {
            duration_secs: Some(60.0),
            start_secs: Some(0.0),
            frames: Some(frames),
            ..common(1)
        };
        let mut source = info(vec![video(0), audio(of(1875))]);
        source.container.format = Some("matroska,webm".to_owned());
        let check = |shift_ms: i64, frames: u64| {
            let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
            spec.transforms.push(TrackTransform {
                track: TrackRef::input(1),
                intents: Intents::Audio(AudioIntents {
                    sync: Some(TrackSync {
                        shift_ms,
                        stretch: None,
                    }),
                    encode: None,
                }),
            });
            let output = info(vec![video(0), audio(of(frames))]);
            lines(&verify(&spec, &plan_context(&source), &output, &[]))
        };

        // moved later, the track loses nothing
        assert_eq!(check(250, 1875), Vec::<String>::new());
        assert_eq!(
            check(250, 1840),
            ["track 1 frames: expected 1875, got 1840"]
        );
        // moved two seconds earlier, it loses the 63 frames of those
        assert_eq!(check(-2000, 1812), Vec::<String>::new());
        assert_eq!(
            check(-2000, 1775),
            ["track 1 frames: expected 1875, got 1775"]
        );
    }

    /// A track of `index` that lasts `duration` seconds from 0, of `frames`
    fn lasting(index: u32, duration: f64, frames: Option<u64>) -> TrackCommon {
        TrackCommon {
            duration_secs: Some(duration),
            start_secs: Some(0.0),
            frames,
            ..common(index)
        }
    }

    /// `lasting`, with the CodecID remuxkit's MP4 reader gives the track's
    /// sample entry
    fn read_entry(index: u32, codec_id: &str, duration: f64, frames: u64) -> TrackCommon {
        TrackCommon {
            codec_id: Some(codec_id.to_owned()),
            ..lasting(index, duration, Some(frames))
        }
    }

    /// A video track of `video_common` and an audio track of
    /// `audio_common`
    fn video_and_audio(video_common: TrackCommon, audio_common: TrackCommon) -> Vec<Track> {
        let mut video_track = video(0);
        *video_track.common_mut().unwrap() = video_common;

        vec![video_track, audio(audio_common)]
    }

    /// What verify finds in a copy of the tracks `source` of an MP4 file,
    /// when the copy holds `output`
    fn mp4_copy_divergences(source: Vec<Track>, output: Vec<Track>) -> Vec<String> {
        let mut source = info(source);
        source.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let spec = RemuxSpec::keeping_all(&source, "in.mp4", "out.mkv");

        lines(&verify(&spec, &plan_context(&source), &info(output), &[]))
    }

    /// remuxkit's reader counts the blocks of an MP4 track whose sample
    /// entry it reads. mkvmerge writes them all
    #[test]
    fn an_mp4_copy_holds_every_frame_its_reader_counts() {
        let source = || {
            video_and_audio(
                read_entry(0, "V_MPEGH/ISO/HEVC", 3.0, 72),
                read_entry(1, "A_AAC", 3.0, 142),
            )
        };
        let copy = |video_frames, audio_frames| {
            video_and_audio(
                lasting(0, 3.0, Some(video_frames)),
                lasting(1, 3.0, Some(audio_frames)),
            )
        };

        assert_eq!(
            mp4_copy_divergences(source(), copy(72, 142)),
            Vec::<String>::new()
        );
        // mkvmerge's MP4 reader loses the frames after the last keyframe of a
        // video read beside a track that ends first
        assert_eq!(
            mp4_copy_divergences(source(), copy(45, 142)),
            ["track 0 frames: expected 72, got 45"]
        );
        assert_eq!(
            mp4_copy_divergences(source(), copy(72, 94)),
            ["track 1 frames: expected 142, got 94"]
        );
    }

    /// The reader counts no block of a track it does not time
    #[test]
    fn an_mp4_track_without_the_readers_count_is_checked_by_its_length() {
        let source = video_and_audio(lasting(0, 3.0, None), lasting(1, 3.0, None));
        let output = video_and_audio(lasting(0, 1.9, Some(45)), lasting(1, 3.0, Some(142)));

        assert_eq!(
            mp4_copy_divergences(source, output),
            ["track 0 duration: expected 3.000 s, got 1.900 s"]
        );
    }

    /// The reader refuses the audio's sample entry. mkvmerge may write such
    /// a track in other blocks than those the reader counts
    #[test]
    fn an_mp4_track_whose_entry_the_reader_refuses_is_checked_by_its_length() {
        let hevc = || read_entry(0, "V_MPEGH/ISO/HEVC", 3.0, 72);
        let source = || video_and_audio(hevc(), lasting(1, 3.0, Some(24_064)));
        let copy = |audio_duration| {
            video_and_audio(
                lasting(0, 3.0, Some(72)),
                lasting(1, audio_duration, Some(70)),
            )
        };

        assert_eq!(
            mp4_copy_divergences(source(), copy(3.0)),
            Vec::<String>::new()
        );
        assert_eq!(
            mp4_copy_divergences(source(), copy(2.0)),
            ["track 1 duration: expected 3.000 s, got 2.000 s"]
        );
    }

    #[test]
    fn explicit_edits_are_checked() {
        let source = info(vec![video(0), audio(common(1))]);
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.tracks[1].default = Some(true);
        spec.tracks[1].name = Edit::Set("Main".to_owned());
        spec.title = Edit::Set("New Title".to_owned());

        // an output where mkvmerge did everything we asked
        let mut done = common(1);
        done.default = true;
        done.title = Some("Main".to_owned());
        let mut output = info(vec![video(0), audio(done)]);
        output.container.title = Some("New Title".to_owned());
        assert_eq!(
            verify(&spec, &plan_context(&source), &output, &[]),
            Vec::new()
        );

        // ...and one where nothing was applied
        let untouched = info(vec![video(0), audio(common(1))]);
        let fields: Vec<String> = verify(&spec, &plan_context(&source), &untouched, &[])
            .into_iter()
            .map(|d| d.field)
            .collect();
        assert_eq!(fields, ["title", "default flag", "name"]);
    }

    #[test]
    fn count_and_kind_diverge() {
        let source = info(vec![video(0), audio(common(1))]);
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");

        let short = info(vec![video(0)]);
        let divergences = verify(&spec, &plan_context(&source), &short, &[]);
        assert_eq!(divergences.len(), 1);
        assert_eq!(
            divergences[0],
            Divergence {
                track: None,
                field: "track count".to_owned(),
                expected: "2".to_owned(),
                actual: "1".to_owned(),
            }
        );

        let swapped = info(vec![video(0), subtitle(1)]);
        let divergences = verify(&spec, &plan_context(&source), &swapped, &[]);
        assert_eq!(divergences.len(), 1);
        assert_eq!(divergences[0].field, "kind");
        assert_eq!(
            divergences[0].to_string(),
            "track 1 kind: expected audio, got subtitle"
        );
    }

    /// A TrackUID is not 0 (RFC 9559, 5.1.4.1.2), so no output has a
    /// source's 0. Where the muxer's plan drew a UID, the output's track
    /// is held to that one, at its place in the output
    #[test]
    fn a_uid_of_0_is_none_and_a_drawn_uid_is_expected() {
        let with_uid = |index: u32, uid: u64| {
            let mut c = common(index);
            c.uid = Some(uid);
            c
        };
        let source = info(vec![audio(with_uid(0, 111)), audio(with_uid(1, 0))]);
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        let written = info(vec![audio(with_uid(0, 111)), audio(with_uid(1, 999))]);
        let context = plan_context(&source);

        assert_eq!(verify(&spec, &context, &written, &[]), Vec::new());
        assert_eq!(verify(&spec, &context, &written, &[(1, 999)]), Vec::new());
        assert_eq!(
            lines(&verify(&spec, &context, &written, &[(1, 555)])),
            ["track 1 uid: expected 555, got 999"]
        );
    }

    #[test]
    fn swapped_same_class_tracks_diverge_by_uid() {
        let with_uid = |index: u32, uid: u64| {
            let mut c = common(index);
            c.uid = Some(uid);
            c
        };

        let source = info(vec![audio(with_uid(0, 111)), audio(with_uid(1, 222))]);
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");

        // the same tracks in the same order verify clean
        assert_eq!(
            verify(&spec, &plan_context(&source), &source, &[]),
            Vec::new()
        );

        // ...but swapped within the class, every per-field check would
        // pass; only the UID identity betrays the wrong order
        let swapped = info(vec![audio(with_uid(0, 222)), audio(with_uid(1, 111))]);
        let fields: Vec<String> = verify(&spec, &plan_context(&source), &swapped, &[])
            .into_iter()
            .map(|d| d.field)
            .collect();
        assert_eq!(fields, ["uid", "uid"]);
    }

    #[test]
    fn language_matches_either_form() {
        let source = info(vec![audio(common(0))]);
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.tracks[0].language = Some("en".to_owned());

        // mkvmerge normalized "en" into 639-2 "eng" + BCP-47 "en"
        let mut normalized = common(0);
        normalized.language = Some("eng".to_owned());
        normalized.language_ietf = Some("en".to_owned());
        assert_eq!(
            verify(
                &spec,
                &plan_context(&source),
                &info(vec![audio(normalized)]),
                &[]
            ),
            Vec::new()
        );

        // BCP-47 case normalization ("en-us" comes back as "en-US")
        let mut cased = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        cased.tracks[0].language = Some("en-us".to_owned());
        let mut canonical = common(0);
        canonical.language = Some("eng".to_owned());
        canonical.language_ietf = Some("en-US".to_owned());
        assert_eq!(
            verify(
                &cased,
                &plan_context(&source),
                &info(vec![audio(canonical)]),
                &[]
            ),
            Vec::new()
        );

        // an output carrying only the 639-2 form of the same language
        let mut german = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        german.tracks[0].language = Some("de".to_owned());
        let mut legacy = common(0);
        legacy.language = Some("ger".to_owned());
        assert_eq!(
            verify(
                &german,
                &plan_context(&source),
                &info(vec![audio(legacy)]),
                &[]
            ),
            Vec::new()
        );

        let mut wrong = common(0);
        wrong.language = Some("ger".to_owned());
        wrong.language_ietf = Some("de".to_owned());
        let divergences = verify(
            &spec,
            &plan_context(&source),
            &info(vec![audio(wrong)]),
            &[],
        );
        assert_eq!(divergences.len(), 1);
        assert_eq!(
            divergences[0].to_string(),
            "track 0 language: expected \"en\", got \"de\""
        );
    }

    #[test]
    fn cleared_values_accept_empty_or_absent() {
        let source = info(vec![audio(common(0))]);
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.tracks[0].name = Edit::Clear;
        spec.title = Edit::Clear;

        let mut empty = common(0);
        empty.title = Some(String::new());
        let output = info(vec![audio(empty)]);
        assert_eq!(
            verify(&spec, &plan_context(&source), &output, &[]),
            Vec::new()
        );

        let mut kept = common(0);
        kept.title = Some("still here".to_owned());
        let mut output = info(vec![audio(kept)]);
        output.container.title = Some("still titled".to_owned());
        let fields: Vec<String> = verify(&spec, &plan_context(&source), &output, &[])
            .into_iter()
            .map(|d| d.field)
            .collect();
        assert_eq!(fields, ["title", "name"]);
    }

    #[test]
    fn attachments_match_by_filename_and_size_not_id() {
        // twins among them: the multiset tells one kept from one dropped
        let mut source = info(vec![video(0)]);
        source.attachments = vec![
            att(1, "cover.jpg", 100),
            att(2, "a.ttf", 50),
            att(3, "a.ttf", 50),
        ];
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");

        // mkvmerge renumbered and reordered them
        let mut output = info(vec![video(0)]);
        output.attachments = vec![
            att(1, "a.ttf", 50),
            att(2, "a.ttf", 50),
            att(3, "cover.jpg", 100),
        ];
        assert_eq!(
            verify(&spec, &plan_context(&source), &output, &[]),
            Vec::new()
        );

        let mut one_twin = spec.clone();
        one_twin
            .attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(3)));
        assert_eq!(
            lines(&verify(&one_twin, &plan_context(&source), &output, &[])),
            ["dropped attachment: expected (none), got \"a.ttf\" (50 bytes)"]
        );
    }

    #[test]
    fn an_attachment_without_a_name_comes_out_with_an_empty_one() {
        let mut source = info(vec![video(0)]);
        let mut unnamed = att(1, "", 100);
        unnamed.filename = None;
        source.attachments = vec![unnamed];
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");

        let mut output = info(vec![video(0)]);
        output.attachments = vec![att(1, "", 100)];
        assert_eq!(
            verify(&spec, &plan_context(&source), &output, &[]),
            Vec::new()
        );
    }

    #[test]
    fn kept_and_added_attachments_must_be_present() {
        let mut source = info(vec![video(0)]);
        source.attachments = vec![att(1, "cover.jpg", 100), att(2, "a.ttf", 50)];
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.attachments = vec![
            AttachmentSelection::Keep(2),
            AttachmentSelection::Attach {
                path: "art/new.png".into(),
                name: Some("cover.png".to_owned()),
            },
        ];

        // the font came through at a new id, the new cover under its name;
        // no file behind art/new.png, so its size is unknown and uncompared
        let mut output = info(vec![video(0)]);
        output.attachments = vec![att(1, "a.ttf", 50), att(2, "cover.png", 200)];
        assert_eq!(
            verify(&spec, &plan_context(&source), &output, &[]),
            Vec::new()
        );

        // the font shrank, the cover never arrived
        let mut output = info(vec![video(0)]);
        output.attachments = vec![att(1, "a.ttf", 49)];
        assert_eq!(
            lines(&verify(&spec, &plan_context(&source), &output, &[])),
            [
                "kept attachment: expected \"a.ttf\" (50 bytes), got (missing)",
                "added attachment: expected \"cover.png\", got (missing)",
                "attachment: expected (none), got \"a.ttf\" (49 bytes)",
            ]
        );
    }

    #[test]
    fn dropped_attachments_must_be_gone() {
        let mut source = info(vec![video(0), audio(common(1))]);
        source.attachments.push(att(1, "font.ttf", 50));
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.attachments.clear();

        assert_eq!(
            lines(&verify(&spec, &plan_context(&source), &source, &[])),
            ["dropped attachment: expected (none), got \"font.ttf\" (50 bytes)"]
        );

        let clean = info(vec![video(0), audio(common(1))]);
        assert_eq!(
            verify(&spec, &plan_context(&source), &clean, &[]),
            Vec::new()
        );
    }

    #[test]
    fn a_converted_track_is_checked_against_its_source_and_its_intent() {
        let dovi = |profile: u8, el_present: bool| DoviInfo {
            profile,
            level: 6,
            rpu_present: true,
            el_present,
            bl_present: true,
            compat_id: if profile == 8 { 1 } else { 0 },
        };
        let rpu = |profile: u8| RpuInfo {
            profile,
            enhancement: (profile == 7).then_some(Enhancement::Fel),
            dm_version: 1,
            active_area: None,
            level6: None,
            mapped: profile == 7,
            el_units: false,
            rpus_in_access_unit: 1,
        };
        let set = |file: &mut MediaInfo, edit: &dyn Fn(&mut VideoTrack)| {
            let Track::Video(v) = &mut file.tracks[0] else {
                unreachable!()
            };
            edit(v);
        };

        let mut source = info(vec![video(0), audio(common(1))]);
        set(&mut source, &|v| {
            v.common.uid = Some(111);
            v.common.language = Some("eng".to_owned());
            v.hdr = HdrFormat::DolbyVision(DvProfile::P7);
            v.dovi = Some(dovi(7, true));
            v.rpu = Some(rpu(7));
            v.header = Some(TrackHeader {
                color_primaries: Some(9),
                ..TrackHeader::default()
            });
        });
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });

        // the converted stream as mkvmerge wrote it, with a UID of its own
        let mut done = source.clone();
        set(&mut done, &|v| {
            v.common.uid = Some(999);
            v.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
            v.dovi = Some(dovi(8, false));
            v.rpu = Some(rpu(8));
        });
        assert_eq!(
            verify(&spec, &plan_context(&source), &done, &[]),
            Vec::new()
        );

        // the stream as it was: the record and the RPU both say so
        assert_eq!(
            lines(&verify(&spec, &plan_context(&source), &source, &[])),
            [
                "track 0 Dolby Vision: expected P8.1, got P7",
                "track 0 RPU profile: expected 8, got 7",
            ]
        );

        let mut layered = done.clone();
        set(&mut layered, &|v| v.dovi = Some(dovi(8, true)));
        assert_eq!(
            lines(&verify(&spec, &plan_context(&source), &layered, &[])),
            ["track 0 Dolby Vision layers: expected BL+RPU, got BL+EL+RPU"]
        );

        let mut no_rpu = done.clone();
        set(&mut no_rpu, &|v| v.rpu = None);
        assert_eq!(
            lines(&verify(&spec, &plan_context(&source), &no_rpu, &[])),
            ["track 0 RPU profile: expected 8, got (none)"]
        );

        // what the lowering should have passed on, and did not
        let mut stripped = done.clone();
        set(&mut stripped, &|v| {
            v.common.language = None;
            v.header = Some(TrackHeader::default());
        });
        assert_eq!(
            lines(&verify(&spec, &plan_context(&source), &stripped, &[])),
            [
                "track 0 language: expected \"eng\", got (none)",
                "track 0 colour primaries: expected 9, got (none)",
            ]
        );
    }

    #[test]
    fn a_track_muxed_from_an_ivf_file_keeps_its_frame_rate() {
        let rate = |num, den| Some(Rational { num, den });
        let with_rate = |file: &MediaInfo, format: &str, frame_rate| {
            let mut file = file.clone();
            file.container.format = Some(format.to_owned());
            let Track::Video(video) = &mut file.tracks[0] else {
                unreachable!("track 0 is the video")
            };
            video.frame_rate = frame_rate;

            file
        };
        let mut av1 = info(vec![video(0)]);
        let Track::Video(v) = &mut av1.tracks[0] else {
            unreachable!("track 0 is the video")
        };
        as_av1_track(v);
        let source = with_rate(&av1, "ivf", rate(24000, 1001));
        let mut spec = RemuxSpec::keeping_all(&source, "in.ivf", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                hdr10plus: Some(Hdr10Plus::Drop),
                ..VideoIntents::default()
            }),
        });
        let fields = |spec: &RemuxSpec, frame_rate| -> Vec<String> {
            let output = with_rate(&source, "matroska,webm", frame_rate);
            let checked = verify(spec, &plan_context(&source), &output, &[]);

            checked.into_iter().map(|d| d.field).collect()
        };

        let mut stale = with_rate(&source, "matroska,webm", rate(24000, 1001));
        let Track::Video(v) = &mut stale.tracks[0] else {
            unreachable!("track 0 is the video")
        };
        v.av1_in_band = Some(Av1InBand {
            chroma_sample_position: 0,
            hdr10: Hdr10Info::default(),
            dynamic_metadata_in_av1c: true,
        });
        let stale_fields = |spec: &RemuxSpec| -> Vec<String> {
            let checked = verify(spec, &plan_context(&source), &stale, &[]);

            checked.into_iter().map(|d| d.field).collect()
        };

        assert_eq!(fields(&spec, rate(24000, 1001)), Vec::<String>::new());
        // mkvmerge numbers the frames at the rate of a header that counts
        // milliseconds
        assert_eq!(fields(&spec, rate(1000, 1)), ["frame rate"]);
        assert_eq!(stale_fields(&spec), ["av1C"]);

        // a plain remux of the file is checked the same way, whoever writes
        // it. Its av1C holds no copy of the first unit's metadata
        spec.transforms.clear();
        assert_eq!(fields(&spec, rate(24000, 1001)), Vec::<String>::new());
        assert_eq!(fields(&spec, rate(1000, 1)), ["frame rate"]);
        assert_eq!(stale_fields(&spec), ["av1C"]);

        // mkvmerge takes the frames of a VP9 track of IVF at their times, and
        // gives the track the header's rate. No pass writes it
        let mut vp9 = info(vec![video(0)]);
        let Track::Video(v) = &mut vp9.tracks[0] else {
            unreachable!("track 0 is the video")
        };
        (v.common.codec, v.common.codec_id) = ("vp9".to_owned(), None);
        let vp9 = with_rate(&vp9, "ivf", rate(24000, 1001));
        let plain = RemuxSpec::keeping_all(&vp9, "in.ivf", "out.mkv");
        let muxed = with_rate(&vp9, "matroska,webm", rate(1000, 1));
        assert_eq!(verify(&plain, &plan_context(&vp9), &muxed, &[]), []);
    }

    #[test]
    fn a_converted_bare_streams_track_keeps_the_flags_mkvmerge_gives_it() {
        // ffprobe gives a bare stream's track no flag, and mkvmerge gives it
        // the default flag, as in a plain remux
        for format in ["hevc", "ivf"] {
            let mut source = info(vec![video(0)]);
            source.container.format = Some(format.to_owned());
            let mut spec = RemuxSpec::keeping_all(&source, "in.video", "out.mkv");
            spec.transforms.push(TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(VideoIntents {
                    hdr10plus: Some(Hdr10Plus::Drop),
                    ..VideoIntents::default()
                }),
            });
            let mut output = source.clone();
            output.container.format = Some("matroska,webm".to_owned());
            let Track::Video(v) = &mut output.tracks[0] else {
                unreachable!("track 0 is the video")
            };
            v.common.default = true;

            let checked = verify(&spec, &plan_context(&source), &output, &[]);
            assert_eq!(checked, [], "{format}");
        }
    }

    #[test]
    fn a_derived_track_is_checked_against_its_baseline() {
        let mut main = common(1);
        main.codec = "truehd".to_owned();
        main.uid = Some(222);
        main.language = Some("eng".to_owned());
        main.title = Some("Main".to_owned());
        main.default = true;
        main.start_secs = Some(0.0);
        main.duration_secs = Some(100.0);
        let mut source = info(vec![video(0), audio(main.clone())]);
        source.tracks[0].common_mut().unwrap().start_secs = Some(0.0);

        let derived = TrackRef::input(1).nth_derived(1);
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.keep_derived(derived, from_ref(&source)).unwrap();
        spec.transforms = vec![TrackTransform {
            track: derived,
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec: AudioCodec::Ac3,
                    bitrate_kbps: Some(640),
                    downmix: None,
                }),
                sync: None,
            }),
        }];
        let checked = |made: TrackCommon| {
            let mut output = info(vec![video(0), audio(main.clone()), audio(made)]);
            output.tracks[0].common_mut().unwrap().start_secs = Some(0.0);
            lines(&verify(&spec, &plan_context(&source), &output, &[]))
        };

        // the AC-3 as mkvmerge wrote it: ffmpeg's UID, the language of its
        // source track, no name and no default flag
        let made = TrackCommon {
            index: 2,
            codec: "ac3".to_owned(),
            uid: Some(999),
            title: None,
            default: false,
            bit_rate: Some(640_000),
            ..main.clone()
        };
        assert_eq!(checked(made.clone()), Vec::<String>::new());

        // the default flag of the source track is not the derived track's
        let flagged = TrackCommon {
            default: true,
            ..made.clone()
        };
        assert_eq!(
            checked(flagged),
            ["track 2 default flag: expected unset, got set"]
        );

        // the source track in its place is not the encode
        let copied = TrackCommon {
            index: 2,
            default: false,
            ..main.clone()
        };
        assert_eq!(checked(copied), ["track 2 codec: expected ac3, got truehd"]);
    }

    #[test]
    fn an_encoded_track_is_checked_against_its_source_and_its_encode() {
        let sound = |file: &mut MediaInfo, edit: &dyn Fn(&mut crate::probe::AudioTrack)| {
            let Track::Audio(a) = &mut file.tracks[1] else {
                unreachable!()
            };
            edit(a);
        };
        let mut source = info(vec![video(0), audio(common(1))]);
        source.tracks[0].common_mut().unwrap().start_secs = Some(0.0);
        sound(&mut source, &|a| {
            a.common.codec = "truehd".to_owned();
            a.common.uid = Some(222);
            a.common.language = Some("eng".to_owned());
            a.common.title = Some("Main".to_owned());
            a.common.default = true;
            a.common.start_secs = Some(0.0);
            a.common.duration_secs = Some(100.0);
            a.channels = Some(8);
        });
        let encoding = |sync: Option<TrackSync>| TrackTransform {
            track: TrackRef::input(1),
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec: AudioCodec::Flac,
                    bitrate_kbps: None,
                    downmix: None,
                }),
                sync,
            }),
        };
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.transforms = vec![encoding(None)];
        let checked = |spec: &RemuxSpec, output: &MediaInfo| {
            lines(&verify(spec, &plan_context(&source), output, &[]))
        };

        // the FLAC as mkvmerge wrote it, with the UID ffmpeg drew and the
        // edits the lowering passed on
        let mut done = source.clone();
        sound(&mut done, &|a| {
            a.common.codec = "flac".to_owned();
            a.common.uid = Some(999);
        });
        assert_eq!(checked(&spec, &done), Vec::<String>::new());

        // the track as it was
        assert_eq!(
            checked(&spec, &source),
            ["track 1 codec: expected flac, got truehd"]
        );

        // what ffmpeg leaves out and the lowering should have passed on
        let mut stripped = done.clone();
        sound(&mut stripped, &|a| {
            a.common.language = None;
            a.common.title = None;
            a.common.default = false;
            a.channels = Some(6);
        });
        assert_eq!(
            checked(&spec, &stripped),
            [
                "track 1 default flag: expected set, got unset",
                "track 1 language: expected \"eng\", got (none)",
                "track 1 name: expected \"Main\", got (none)",
                "track 1 channels: expected 8, got 6",
            ]
        );

        // a sync moves the start the encode is expected at
        let later = Some(TrackSync {
            shift_ms: 1500,
            stretch: None,
        });
        spec.transforms = vec![encoding(later)];
        assert_eq!(
            checked(&spec, &done),
            ["track 1 start: expected 1.500 s, got 0.000 s"]
        );
        let mut moved = done.clone();
        sound(&mut moved, &|a| a.common.start_secs = Some(1.5));
        assert_eq!(checked(&spec, &moved), Vec::<String>::new());

        // a track that is only synced is mkvmerge's own copy, UID and all
        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(1),
            intents: Intents::Audio(AudioIntents {
                encode: None,
                sync: later,
            }),
        }];
        assert_eq!(
            checked(&spec, &done),
            ["track 1 uid: expected 222, got 999"]
        );
    }
}
