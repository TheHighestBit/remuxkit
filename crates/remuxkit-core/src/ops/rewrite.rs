use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use super::Step;
use super::encode::Encodes;
use super::graph::{Graph, Node};
use super::transform::{Chain, Rewritten};
use crate::backends::ffmpeg::{
    EncodeInput, EncodeOutput, EncodedTrack, encode_args, stdout_rewrap_args,
};
use crate::backends::{mkvmerge, mkvpropedit};
use crate::copy::{Encoding, Rewrite};
use crate::dovi::{Carry, carried_mappings, mapping_edits};
use crate::gpu_stream::GpuStreamPatch;
use crate::matroska::{
    BlockAdditionMapping, CopyEdits, KeptTrack, MappingEdits, OutputTrack, SplicedTrack,
};
use crate::plan::PlanContext;
use crate::probe::MediaInfo;
use crate::spec::{
    CodecEncoder, Destination, ExtractRef, HdrMetadataFiles, RemuxSpec, TrackRef, TrackTransform,
};

/// Whether the Matroska copy writes the output of `spec`, whose chains are
/// `chains`, in place of the scratch files and mkvmerge. It does for a new
/// Matroska file of the input's tracks, when a track is converted or
/// encoded
pub(crate) fn copies(spec: &RemuxSpec, context: &PlanContext, chains: &[Chain]) -> bool {
    let (Destination::NewFile { path }, Some(input)) = (&spec.destination, context.sources.first())
    else {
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

    // the copy checks each entry by its number and UID, and mkvpropedit
    // selects tracks by UID, the first with it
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

    // a bake composes and encodes its track in a step of its own
    if chains.iter().any(|c| c.bake.is_some()) {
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

    // with its own extraction, a chain writes no scratch for the copy to save
    let converted: Vec<&Chain> = chains.iter().filter(|c| c.changes_stream()).collect();
    if converted.iter().any(|c| c.extraction.is_some()) {
        return false;
    }

    // the copy runs one pass per track
    let kept = |track: TrackRef| spec.tracks.iter().any(|t| t.track_ref() == track);
    let converted: Vec<&Chain> = converted.into_iter().filter(|c| kept(c.track)).collect();
    if converted.iter().any(|c| c.passes.len() != 1) {
        return false;
    }

    // an encode that is only extracted is enough. The feed spares ffmpeg
    // a read of the input of its own
    !converted.is_empty() || !encoded.is_empty()
}

/// Adds to `graph` the copy of the input of `spec` into `output`. The
/// copy also runs the encodes of the input's tracks. `rewritten` holds a
/// conversion, a carry or a GPU encode's patch for each kept track with a
/// chain. An mkvpropedit
/// step is also added if the spec asks for edits that the copy does not
/// support
pub(crate) fn add(
    graph: &mut Graph,
    spec: &RemuxSpec,
    context: &PlanContext,
    rewritten: Vec<Rewritten>,
    output: &Path,
) {
    let mut reads = vec![spec.input.clone()];
    let mut writes = vec![output.to_owned()];
    for (taken, made) in rewritten.iter().map(Rewritten::metadata_files) {
        reads.extend(taken.into_iter().flatten().cloned());
        writes.extend(made.into_iter().flatten().cloned());
    }

    let (mut conversions, mut carries) = (Vec::new(), Vec::new());
    let mut patch_by_track = Vec::new();
    for made_by_the_copy in rewritten {
        match made_by_the_copy {
            Rewritten::Conversion(conversion) => conversions.push(conversion),
            Rewritten::Carry(carry) => carries.push(carry),
            Rewritten::GpuStreamPatch { track, patch } => patch_by_track.push((track, patch)),
        }
    }

    let input = &context.sources[0];
    let encodes = Encodes::of(spec, input, 0);
    let mut tracks = Vec::new();
    for selection in &spec.tracks {
        let track = selection.track_ref();
        let Some((_, common)) = input.track(selection.id) else {
            continue;
        };
        let Some(number) = common.number else {
            continue;
        };

        // ffmpeg numbers the tracks of its stream from 1, in the order of
        // the kept encodes of the fed track
        let derived = track.is_derived();
        let mut kept_of_fed_track = encodes.kept.iter().filter(|(kept, _)| kept.id == track.id);
        if let Some(index) = kept_of_fed_track.position(|(kept, _)| *kept == track) {
            let carry = carries.iter().find(|carry| carry.track == number);
            tracks.push(OutputTrack::Spliced(SplicedTrack {
                from: number,
                number: index as u64 + 1,
                uid: if derived { None } else { common.uid },
                derived,
                mappings: carried_track_mappings(carry, input, selection.id, &context.files),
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
        let mappings = match (conversion, input.video(selection.id)) {
            // an RPU file not read has no profile, and validate refuses it
            (Some(c), Some(video)) => {
                let (dolby_vision, hdr10plus) = (c.dolby_vision.as_ref(), c.hdr10plus.as_ref());
                mapping_edits(dolby_vision, hdr10plus, video, &context.files).unwrap_or_default()
            }
            _ => MappingEdits::default(),
        };
        tracks.push(OutputTrack::Kept(KeptTrack {
            number,
            uid,
            rewritten: conversion.is_some(),
            mappings,
        }));
    }

    let extractions = encodes
        .extracted
        .iter()
        .map(|(path, ..)| path.to_path_buf());
    writes.extend(extractions);

    let ffmpegs = fed_encodings(&encodes, input, &patch_by_track);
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

    // the copy can make drops, reorder tracks, drop chapters but the rest
    // of the edits are left to mkvpropedit if there are any
    let args = mkvpropedit::args(spec, context, output);
    if args.len() > 1 {
        let attached = spec.attached_files().map(|(path, _)| path.to_owned());
        graph.add(Node {
            step: Step::EditInPlace { args },
            reads: attached.collect(),
            writes: Vec::new(),
            rewrites: Some(output.to_owned()),
        });
    }
}

/// The block addition mappings of the spliced track that `carry` writes
/// RPUs into. They hold the Dolby Vision record of those RPUs. The track
/// is track `id` of `input`. Empty without a carry. Empty when the
/// profile of the RPUs is unknown. Validate refuses such a job
fn carried_track_mappings(
    carry: Option<&Carry>,
    input: &MediaInfo,
    id: u64,
    files: &HdrMetadataFiles,
) -> Vec<BlockAdditionMapping> {
    let (Some(carry), Some(video)) = (carry, input.video(id)) else {
        return Vec::new();
    };
    let dolby_vision = carry.dolby_vision.as_ref();
    let mappings = carried_mappings(dolby_vision, video, carry.picture.encoded, files);

    mappings.unwrap_or_default()
}

/// The ffmpegs that make `encodes` inside the copy of `input`. Each input
/// track with an encode is fed to an ffmpeg of its own. That ffmpeg writes
/// the track's kept encodes to its stdout as one stream. A second ffmpeg
/// rewraps that stream into Matroska where an encoder writes its header
/// late. The first ffmpeg writes each encoded extraction of the track to a
/// file
fn fed_encodings(
    encodes: &Encodes,
    input: &MediaInfo,
    patch_by_track: &[(u64, GpuStreamPatch)],
) -> Vec<Encoding> {
    let kept_ids = encodes.kept.iter().map(|(track, _)| track.id);
    let extracted_ids = encodes.extracted.iter().map(|(_, track, _)| track.id);
    let fed: BTreeSet<u64> = kept_ids.chain(extracted_ids).collect();

    let mut ffmpegs = Vec::new();
    for id in fed {
        let Some((kind, common)) = input.track(id) else {
            continue;
        };
        let Some(number) = common.number else {
            continue;
        };
        let kept = encodes.kept.iter().filter(|(track, _)| track.id == id);
        let extracted = encodes
            .extracted
            .iter()
            .filter(|(_, track, _)| track.id == id);
        let made =
            (kept.clone().map(|(_, made)| made)).chain(extracted.clone().map(|(.., made)| made));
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

        for (path, track, made) in extracted {
            outputs.push(EncodeOutput::Extraction {
                path,
                track: reading_the_feed(*made),
            });
            tracks.push(vec![*track]);
        }

        ffmpegs.push(Encoding {
            fed: number,
            track: TrackRef::input(id),
            kind,
            args: encode_args(&EncodeInput::Feed, &outputs),
            tracks,
            rewrap,
            gpu_stream_patch: (patch_by_track.iter())
                .find(|(track, _)| *track == number)
                .map(|&(_, patch)| patch),
            encoder,
        });
    }

    ffmpegs
}

/// The encode `made`, reading its track from the copy's feed. The feed
/// holds one track. ffmpeg numbers that track 0
fn reading_the_feed(made: EncodedTrack) -> EncodedTrack {
    made.reading_stream(0)
}
