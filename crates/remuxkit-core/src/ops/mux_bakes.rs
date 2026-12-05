use std::collections::BTreeMap;
use std::path::PathBuf;

use super::bake::{FrameTimesReader, StreamTarget, baked_hdr10, written_level6};
use super::graph::Graph;
use super::mux::{muxes, number_in_its_file};
use super::mux_encodes::shown_aspect_of_encode;
use super::transform::{Chain, Rewritten};
use crate::dovi::{Carry, StreamFormat, frame_rate_fraction};
use crate::gpu_stream::gpu_stream_patch;
use crate::mux::{BakedStream, Baking, BareHevc, IvfFile, Source};
use crate::plan::PlanContext;
use crate::probe::MediaInfo;
use crate::spec::{
    Intents, RemuxSpec, TrackRef, TrackSelection, bakes_fel, carries_rpu_or_hdr10plus,
};

/// Whether the encode of `track` bakes its FEL. `probes` holds the probe of
/// each source
pub(super) fn bakes(spec: &RemuxSpec, probes: &[MediaInfo], track: TrackRef) -> bool {
    let encode = spec.transform(track).and_then(Intents::video_encode);
    let probe = probes.get(track.source);
    let video = probe.and_then(|probe| Some((probe.video(track.id)?, &probe.container)));

    (encode.zip(video))
        .is_some_and(|(encode, (video, container))| bakes_fel(encode, video, container))
}

/// The kept tracks of `spec` whose bakes the mux reads, in the output's
/// order. The mux reads the stream of each as a source of its own, after
/// the encodes it runs. Empty where the muxer does not write the output. A
/// kept bake beside a kept track or an encode that the muxer does not take
/// keeps mkvmerge's route. `probes` holds the probe of each source
// TODO: that route goes with mkvmerge at step 14
pub(crate) fn baked_tracks(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<TrackRef> {
    if !muxes(spec, probes) {
        return Vec::new();
    }

    let kept = spec.tracks.iter().map(TrackSelection::track_ref);

    kept.filter(|track| bakes(spec, probes, *track)).collect()
}

/// Whether a carry or a GPU's patch changes the frames of the bake of
/// `track`, a track of the file of `probe`, as the bake's chain has a pass
/// for either. The tap of the kept track then writes the track's
/// extraction. A bake that neither changes writes its extraction itself
pub(super) fn bake_rewritten(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> bool {
    let set = spec.transform(track).and_then(Intents::video);
    let encode = set.and_then(|set| set.encode);
    let (Some(encode), Some(video)) = (encode, probe.video(track.id)) else {
        return false;
    };
    let into_webm = spec.keeps_in_webm(track);
    let carried = carries_rpu_or_hdr10plus(video, set, &probe.container, into_webm);
    let baked_values = baked_hdr10(video, set.and_then(written_level6));

    carried || gpu_stream_patch(video, encode, Some(baked_values)).is_some()
}

/// The bake of the track of `chain` as a source of the mux of `spec`, with
/// the bake's step added to `graph`. `context` holds the probe of each
/// source. `None` for a chain whose bake the mux does not read
/// (`baked_tracks`).
///
/// The bake writes the times of its frames to the nanosecond. A bake whose
/// frames neither a carry nor a GPU's patch changes writes its stream to
/// the track's own extraction, where the job extracts the track. The mux
/// reads that file, and no tap writes it again. Any other bake writes its
/// stream to scratch
pub(super) fn baking(
    graph: &mut Graph,
    spec: &RemuxSpec,
    context: &PlanContext,
    chain: &Chain,
) -> Option<Baking> {
    let track = chain.track;
    let probes = &context.sources;
    let read_by_the_mux = baked_tracks(spec, probes).contains(&track);
    let bake = chain.bake.as_ref().filter(|_| read_by_the_mux)?;
    let probe = probes.get(track.source)?;
    let video = probe.video(track.id)?;
    let encode = spec.transform(track).and_then(Intents::video_encode);
    let fed_number = number_in_its_file(probe, &video.common)?;
    let fed_path = spec.source_path(track.source)?;
    // the chain's one pass is the carry or the patch
    let fed_format = StreamFormat::of(&probe.container).unwrap_or(StreamFormat::Matroska);
    let rewritten = (!chain.passes.is_empty())
        .then(|| chain.rewritten(graph, fed_path, fed_format, fed_number));
    let format = bake.stream_format();
    let into_extraction = (chain.extraction.clone()).filter(|_| rewritten.is_none());
    let stream = match &into_extraction {
        Some(extraction) => extraction.clone(),
        None => graph.scratch_path(format.extension()),
    };
    let label = chain.name();
    let target = StreamTarget {
        path: stream.clone(),
        is_extraction: into_extraction.is_some(),
        times_reader: FrameTimesReader::Mux,
    };
    let written = bake.add(graph, fed_path, Some(fed_number), label.clone(), target);
    let (carry, gpu_stream_patch) = match rewritten {
        Some(Rewritten::Carry(carry)) => {
            let carry = *carry;
            let carry = Carry {
                hdr10plus_in: written.hdr10plus.or(carry.hdr10plus_in),
                baked: true,
                ..carry
            };
            (Some(carry), None)
        }
        Some(Rewritten::GpuStreamPatch { patch, .. }) => (None, Some(patch)),
        Some(Rewritten::Conversion(_)) | None => (None, None),
    };
    let tapped = chain.extraction.is_some() && into_extraction.is_none();
    let times = Some(written.timestamps);
    let (stream, ivf_rate) = match format {
        StreamFormat::Ivf => {
            let ivf = IvfFile {
                path: stream,
                frame_rate: frame_rate_fraction(video),
                mappings: Vec::new(),
                times,
            };
            let rate = ivf.frame_rate.filter(|_| tapped);
            (BakedStream::Av1(ivf), rate)
        }
        StreamFormat::Raw | StreamFormat::Matroska | StreamFormat::Mp4 => {
            let stream = BareHevc {
                path: stream,
                dolby_vision_records: BTreeMap::new(),
                times,
            };
            (BakedStream::Hevc(stream), None)
        }
    };

    Some(Baking {
        fed_source: track.source,
        fed_number,
        fed_path: fed_path.to_owned(),
        label,
        stream,
        carry,
        gpu_stream_patch,
        static_hdr10: bake.hdr10(),
        ivf_rate,
        shown_aspect: encode.and_then(|encode| shown_aspect_of_encode(video, encode)),
    })
}

/// The sources of the mux that the bakes of `baked` are, in the order of
/// `baked_tracks` of `spec`. `probes` holds the probe of each source
pub(super) fn baked_sources(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    mut baked: Vec<(TrackRef, Baking)>,
) -> Vec<Source> {
    let order = baked_tracks(spec, probes);
    baked.sort_by_key(|(track, _)| order.iter().position(|kept| kept == track));

    (baked.into_iter())
        .map(|(_, baking)| Source::Baked(Box::new(baking)))
        .collect()
}

/// The files the mux reads for the bakes of `baked`, then the files it
/// writes of them: each bake's stream and the file of its times, and the
/// metadata files each carry reads and writes
pub(super) fn files_of_bakes(baked: &[(TrackRef, Baking)]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut reads, mut writes) = (Vec::new(), Vec::new());
    for (_, baking) in baked {
        let times = match &baking.stream {
            BakedStream::Hevc(stream) => &stream.times,
            BakedStream::Av1(ivf) => &ivf.times,
        };
        reads.push(baking.stream.path().to_owned());
        reads.extend(times.iter().cloned());
        if let Some(carry) = &baking.carry {
            let taken = [&carry.rpu_in, &carry.hdr10plus_in];
            reads.extend(taken.into_iter().flatten().cloned());
            let made = [&carry.rpu_out, &carry.hdr10plus_out];
            writes.extend(made.into_iter().flatten().cloned());
        }
    }

    (reads, writes)
}
