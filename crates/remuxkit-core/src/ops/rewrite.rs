use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use muxkit::copy::CopyEdits;
use muxkit::{
    AddedAttachment, AttachmentEdits, CodecPrivateEdit, EntryEdits, KeptTrack, MappingEdits,
    OutputTrack, SplicedTrack,
};

use super::Step;
use super::encode::Encodes;
use super::graph::{Graph, Node};
use super::transform::Rewritten;
use crate::backends::ffmpeg::{
    EncodeInput, EncodeOutput, EncodedTrack, encode_args, stdout_rewrap_args,
};
use crate::backends::mkvmerge;
use crate::changes::{Change, changes};
use crate::copy::{Encoding, Rewrite};
use crate::gpu_stream::GpuStreamPatch;
use crate::languages::LanguageTag;
use crate::plan::PlanContext;
use crate::probe::MediaInfo;
use crate::spec::{
    CodecEncoder, Destination, Edit, ExtractRef, RemuxSpec, TrackFlag, TrackRef, TrackTransform,
    VideoCodec, VideoIntents, attachment_name, bakes_fel,
};

/// Whether the Matroska copy can write the output of `spec`, in place of
/// the scratch files and mkvmerge. `probes` holds one probe per source. It
/// can for a new Matroska file of the input's tracks, when a track is
/// encoded. The copy then also converts each kept track that a pass
/// converts. The plan asks it of a job that remuxkit's muxer does not
/// write (`mux::muxes`)
pub(crate) fn copies(spec: &RemuxSpec, probes: &[MediaInfo]) -> bool {
    let (Destination::NewFile { path }, Some(input)) = (&spec.destination, probes.first()) else {
        return false;
    };
    // the copy writes Matroska, from a WebM input too
    if mkvmerge::wants_webm(path) || !input.container.is_matroska() {
        return false;
    }

    // the input's track `track` names. A track of an extra is none
    let of_input = |track: TrackRef| {
        let found = (track.source == 0).then(|| input.track(track.id));
        found.flatten().map(|(_, common)| common)
    };

    // the copy checks each entry by its number and UID, and a tag names a
    // track by UID
    let numbered = |track| of_input(track).is_some_and(|c| c.number.is_some() && c.uid.is_some());
    // a derived track has no entry in the input to check, and no UID yet
    let copied = || spec.tracks.iter().filter(|t| !t.track_ref().is_derived());
    let uids: HashSet<u64> = copied().filter_map(|t| input.track(t.id)?.1.uid).collect();
    if !copied().all(|t| numbered(t.track_ref())) || uids.len() < copied().count() {
        return false;
    }

    // mkvmerge moves a synced track's times, and the copy moves none
    if spec.transforms.iter().any(|t| t.intents.sync().is_some()) {
        return false;
    }

    // the copy keeps an attachment by its UID
    let without_uid = |id| (input.attachments.iter()).any(|a| a.id == id && a.uid.is_none());
    if edits_attachments(spec, input) && spec.kept_attachments().any(without_uid) {
        return false;
    }

    // the video track `track` names, as its probe has it, with the file it
    // is in
    let probed = |track: TrackRef| {
        let probe = probes.get(track.source)?;
        Some((probe.video(track.id)?, &probe.container))
    };

    // a bake composes and encodes its track in a step of its own
    let bakes = |t: &TrackTransform| {
        let encode = t.intents.video_encode();
        let baked = encode.zip(probed(t.track));
        baked.is_some_and(|(encode, (video, container))| bakes_fel(encode, video, container))
    };
    if spec.transforms.iter().any(bakes) {
        return false;
    }

    // an extracted video encode is a bare stream. The copy's ffmpeg writes
    // no bare stream beside its Matroska stream
    let extracted = |track| (spec.extracts.iter()).any(|e| e.subject() == ExtractRef::Track(track));
    let extracted_video_encode =
        |t: &TrackTransform| t.intents.video_encode().is_some() && extracted(t.track);
    if spec.transforms.iter().any(extracted_video_encode) {
        return false;
    }

    // the copy feeds ffmpeg from the input, by the track's number
    let fed = |track| of_input(track).is_some_and(|c| c.number.is_some());
    let encoded: Vec<TrackRef> = (spec.transforms.iter())
        .filter(|t| t.intents.encode().is_some())
        .map(|t| t.track)
        .collect();
    if !encoded.iter().all(|&track| fed(track)) {
        return false;
    }

    // the tracks a pass converts without an encode. Each has one pass
    let converted: Vec<TrackRef> = (spec.transforms.iter())
        .filter(|t| {
            let set = t.intents.video();
            let asks = set.is_some_and(VideoIntents::asks_metadata_pass);
            asks && t.intents.encode().is_none() && probed(t.track).is_some()
        })
        .map(|t| t.track)
        .collect();
    // with its own extraction, a chain writes no scratch for the copy to save
    if converted.iter().any(|&track| extracted(track)) {
        return false;
    }

    // an encode that is only extracted is enough. The feed spares ffmpeg
    // a read of the input of its own
    !encoded.is_empty()
}

/// Adds to `graph` the copy of the input of `spec` into `output`. The
/// copy also runs the encodes of the input's tracks. `rewritten` holds a
/// conversion, a carry or a GPU encode's patch for each kept track with a
/// chain
pub(crate) fn add(
    graph: &mut Graph,
    spec: &RemuxSpec,
    context: &PlanContext,
    rewritten: Vec<Rewritten>,
    output: &Path,
) {
    let mut reads = vec![spec.input.clone()];
    reads.extend(spec.attached_files().map(|(path, _)| path.to_owned()));
    let mut writes = vec![output.to_owned()];
    for (taken, made) in rewritten.iter().map(Rewritten::metadata_files) {
        reads.extend(taken.into_iter().flatten().cloned());
        writes.extend(made.into_iter().flatten().cloned());
    }

    let (mut conversions, mut carries) = (Vec::new(), Vec::new());
    let mut patch_by_track = Vec::new();
    for made_by_the_copy in rewritten {
        match made_by_the_copy {
            Rewritten::Conversion(conversion) => conversions.push(*conversion),
            Rewritten::Carry(carry) => carries.push(*carry),
            Rewritten::GpuStreamPatch { track, patch } => patch_by_track.push((track, patch)),
        }
    }

    let input = &context.sources[0];
    let encodes = Encodes::of(spec, input, 0);
    let changes = changes(spec, context);
    let mut entries = entry_edits(&changes);
    let mut tracks = Vec::new();
    for selection in &spec.tracks {
        let track = selection.track_ref();
        let Some((_, common)) = input.track(selection.id) else {
            continue;
        };
        let Some(number) = common.number else {
            continue;
        };
        let entry = entries.remove(&track).unwrap_or_default();

        // ffmpeg numbers the tracks of its stream from 1, in the order of
        // the kept encodes of the fed track
        let derived = track.is_derived();
        let mut kept_of_fed_track = (encodes.kept.iter())
            .filter(|(kept, _)| kept.id == track.id)
            .enumerate();
        if let Some((index, _)) = kept_of_fed_track.find(|(_, (kept, _))| *kept == track) {
            // the Dolby Vision record of the RPUs a carry writes. An audio
            // track has no carry
            let carry = carries.iter().find(|carry| carry.track == number);
            tracks.push(OutputTrack::Spliced(SplicedTrack {
                from: number,
                number: index as u64 + 1,
                uid: if derived { None } else { common.uid },
                derived,
                mappings: carry.map_or_else(Vec::new, |carry| carry.mappings.clone()),
                entry,
            }));
            continue;
        }

        // validate refuses a derived track without an encode
        if derived {
            continue;
        }
        let Some(uid) = common.uid else {
            continue;
        };

        let conversion = conversions.iter().find(|c| c.track == Some(number));
        let video = input.video(selection.id);
        let av1 = video.and_then(VideoCodec::of) == Some(VideoCodec::Av1);
        let codec_private = match conversion {
            Some(c) if av1 => c.av1c_edit(),
            _ => CodecPrivateEdit::Keep,
        };
        tracks.push(OutputTrack::Kept(KeptTrack {
            number,
            uid,
            rewritten: conversion.is_some(),
            mappings: conversion.map_or_else(MappingEdits::default, |c| c.mappings.clone()),
            codec_private,
            entry,
        }));
    }

    let extractions = encodes
        .extracted
        .iter()
        .map(|(path, ..)| path.to_path_buf());
    writes.extend(extractions);

    let ffmpegs = fed_encodings(&encodes, input, 0, &patch_by_track);
    let rewrite = Rewrite {
        input: spec.input.clone(),
        output: output.to_owned(),
        conversions,
        edits: CopyEdits {
            tracks,
            fed: ffmpegs.iter().map(|encoding| encoding.fed).collect(),
            names: (ffmpegs.iter())
                .map(|encoding| (encoding.fed, encoding.name()))
                .collect(),
            carried: carries.iter().map(|carry| carry.track).collect(),
            drop_chapters: !spec.keep_chapters,
            title: title_edit(&changes),
            attachments: attachment_edits(spec, input),
        },
        carries,
        encodes: ffmpegs,
    };
    graph.add(Node {
        step: Step::Rewrite(Box::new(rewrite)),
        reads,
        writes,
        rewrites: None,
    });
}

/// The edits `changes` makes to each track's entry
pub(super) fn entry_edits(changes: &[Change]) -> HashMap<TrackRef, EntryEdits> {
    let mut entries: HashMap<TrackRef, EntryEdits> = HashMap::new();
    for change in changes {
        match change {
            Change::Flag {
                track, flag, set, ..
            } => {
                let flags = &mut entries.entry(*track).or_default().flags;
                flags.insert((*flag).into(), *set);
            }
            Change::Default { .. } => {
                for (track, set) in change.default_flag_edits() {
                    let flags = &mut entries.entry(track).or_default().flags;
                    flags.insert(TrackFlag::Default.into(), set);
                }
            }
            Change::Language { track, to, .. } => {
                // the plan compiles a spec before validate refuses a tag
                // that does not parse
                if let Ok(tag) = LanguageTag::parse(to) {
                    entries.entry(*track).or_default().language = Some((&tag).into());
                }
            }
            Change::Name { track, to, .. } => {
                let name = to.clone().map_or(Edit::Clear, Edit::Set);
                entries.entry(*track).or_default().name = name;
            }
            _ => {}
        }
    }

    entries
}

/// The title `changes` sets or removes
pub(super) fn title_edit(changes: &[Change]) -> Edit<String> {
    let edit = changes.iter().find_map(|change| match change {
        Change::Title { to, .. } => Some(to.clone().map_or(Edit::Clear, Edit::Set)),
        _ => None,
    });

    edit.unwrap_or(Edit::Keep)
}

/// Whether `spec` drops an attachment of `input` or adds one
fn edits_attachments(spec: &RemuxSpec, input: &MediaInfo) -> bool {
    let kept = |id| spec.kept_attachments().any(|kept| kept == id);
    let dropped = input.attachments.iter().any(|a| !kept(a.id));

    dropped || spec.attached_files().next().is_some()
}

/// The attachments the output of `spec` has, when they differ from
/// `input`'s. `copies` makes sure each kept attachment has a UID
fn attachment_edits(spec: &RemuxSpec, input: &MediaInfo) -> Option<AttachmentEdits> {
    if !edits_attachments(spec, input) {
        return None;
    }

    let uid = |id| input.attachments.iter().find(|a| a.id == id)?.uid;
    let added = spec.attached_files().map(|(path, name)| AddedAttachment {
        path: path.to_owned(),
        name: attachment_name(path, name),
    });

    Some(AttachmentEdits {
        kept: spec.kept_attachments().filter_map(uid).collect(),
        added: added.collect(),
    })
}

/// The ffmpegs that make `encodes`, the encodes of tracks of file `source`,
/// fed by the copy or the mux. `probe` is the probe of the file. Each track
/// with an encode is fed to an ffmpeg of its own. That ffmpeg writes the
/// track's kept encodes to its stdout as one stream. A second ffmpeg
/// rewraps that stream into Matroska where an encoder writes its header
/// late. The first ffmpeg writes each encoded extraction of the track to a
/// file. `patch_by_track` holds the patch of a GPU encode by the number of
/// its track in the file
pub(super) fn fed_encodings(
    encodes: &Encodes,
    probe: &MediaInfo,
    source: usize,
    patch_by_track: &[(u64, GpuStreamPatch)],
) -> Vec<Encoding> {
    let kept_ids = encodes.kept.iter().map(|(track, _)| track.id);
    let extracted_ids = encodes.extracted.iter().map(|(_, track, _)| track.id);
    let fed: BTreeSet<u64> = kept_ids.chain(extracted_ids).collect();

    let mut ffmpegs = Vec::new();
    for id in fed {
        let Some((kind, common)) = probe.track(id) else {
            continue;
        };
        // a fragmented MP4 file's track by its track_ID
        let Some(number) = super::mux::number_in_its_file(probe, common) else {
            continue;
        };
        let kept = encodes.kept.iter().filter(|(track, _)| track.id == id);
        let extracted = encodes
            .extracted
            .iter()
            .filter(|(_, track, _)| track.id == id);
        let made =
            (kept.clone().map(|(_, made)| made)).chain(extracted.clone().map(|(.., made)| made));
        let decoded = (made.clone()).find_map(|made| reading_the_feed(*made).decoded_stream());
        let video_encoders = made.filter_map(EncodedTrack::video_encoder);
        let encoder = CodecEncoder::of_step(video_encoders);

        let mut outputs = Vec::new();
        let mut tracks = Vec::new();
        let (kept_tracks, kept_encodes): (Vec<TrackRef>, Vec<EncodedTrack>) = kept
            .map(|(track, made)| (*track, reading_the_feed(*made)))
            .unzip();
        let rewrap = stdout_rewrap_args(&kept_encodes);
        if !kept_tracks.is_empty() {
            outputs.push(EncodeOutput::Stdout {
                tracks: kept_encodes,
            });
            tracks.push(kept_tracks);
        }

        let mut ivfs = Vec::new();
        for (path, track, made) in extracted {
            let made = reading_the_feed(*made);
            ivfs.extend(made.ffmpeg_ivf(path));
            outputs.push(EncodeOutput::Extraction { path, track: made });
            tracks.push(vec![*track]);
        }

        ffmpegs.push(Encoding {
            fed: number,
            track: TrackRef::new(source, id),
            kind,
            args: encode_args(&EncodeInput::Feed, &outputs),
            tracks,
            rewrap,
            gpu_stream_patch: (patch_by_track.iter())
                .find(|(track, _)| *track == number)
                .map(|&(_, patch)| patch),
            encoder,
            decoded,
            ivfs,
        });
    }

    ffmpegs
}

/// The encode `made`, reading its track from the copy's feed. The feed
/// holds one track. ffmpeg numbers that track 0
fn reading_the_feed(made: EncodedTrack) -> EncodedTrack {
    made.reading_stream(0)
}
