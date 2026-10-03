use std::collections::HashSet;
use std::path::Path;

use super::Step;
use super::graph::{Graph, Node};
use super::transform::Chain;
use crate::backends::{mkvmerge, mkvpropedit};
use crate::copy::Rewrite;
use crate::dovi::{Conversion, mapping_edits};
use crate::matroska::{CopyEdits, KeptTrack, MappingEdits, OutputTrack};
use crate::plan::PlanContext;
use crate::spec::{Destination, Intents, RemuxSpec, TrackRef};

/// Whether the Matroska copy writes the output of `spec`, whose chains are
/// `chains`, in place of the chains' scratch and mkvmerge. It does for a
/// new Matroska file of the input's tracks, some of them converted
pub(crate) fn copies(spec: &RemuxSpec, context: &PlanContext, chains: &[Chain]) -> bool {
    let (Destination::NewFile { path }, Some(input)) = (&spec.destination, context.sources.first())
    else {
        return false;
    };
    // the probe cannot tell a WebM input from Matroska. No WebM file holds
    // HEVC, and the copy refuses one
    if mkvmerge::wants_webm(path) || !input.container.is_matroska() {
        return false;
    }

    // the copy checks each entry by its number and UID, and mkvpropedit
    // selects tracks by UID, the first with it
    let numbered = |track: TrackRef| {
        let common = input.track(track.id).map(|(_, common)| common);
        track.source == 0 && common.is_some_and(|c| c.number.is_some() && c.uid.is_some())
    };
    // a derived track has no entry in the input to check, and no UID yet
    let copied = || spec.tracks.iter().filter(|t| !t.track_ref().is_derived());
    let uids: HashSet<u64> = copied().filter_map(|t| input.track(t.id)?.1.uid).collect();
    if !copied().all(|t| numbered(t.track_ref())) || uids.len() < copied().count() {
        return false;
    }

    // a sync or an encode is mkvmerge's or ffmpeg's
    // TODO: the copy feeds the input's encoded tracks to ffmpeg itself
    let other = |intents: &Intents| intents.video().is_none() && !intents.is_empty();
    if spec.transforms.iter().any(|t| other(&t.intents)) {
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

    !converted.is_empty() && converted.iter().all(|c| c.passes.len() == 1)
}

/// Adds the copy of the input of `spec` into `output` to `graph`, with
/// `conversions` of the kept tracks. An mkvpropedit step is also added
/// if the spec asks for edits that the copy does not support.
pub(crate) fn add(
    graph: &mut Graph,
    spec: &RemuxSpec,
    context: &PlanContext,
    conversions: Vec<Conversion>,
    output: &Path,
) {
    let input = &context.sources[0];
    let mut tracks = Vec::new();
    for selection in &spec.tracks {
        // TODO: the copy writes a derived track
        if selection.track_ref().is_derived() {
            continue;
        }

        let Some((_, common)) = input.track(selection.id) else {
            continue;
        };
        let (Some(number), Some(uid)) = (common.number, common.uid) else {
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

    let mut reads = vec![spec.input.clone()];
    let mut writes = vec![output.to_owned()];
    for c in &conversions {
        let (taken, made) = ([&c.rpu_in, &c.hdr10plus_in], [&c.rpu_out, &c.hdr10plus_out]);
        reads.extend(taken.into_iter().flatten().cloned());
        writes.extend(made.into_iter().flatten().cloned());
    }

    let rewrite = Rewrite {
        input: spec.input.clone(),
        output: output.to_owned(),
        conversions,
        // TODO: one ffmpeg for each track the spec encodes
        encodes: Vec::new(),
        edits: CopyEdits {
            tracks,
            // TODO: the tracks the spec encodes
            fed: Vec::new(),
            drop_chapters: !spec.keep_chapters,
        },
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
