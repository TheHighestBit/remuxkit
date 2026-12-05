use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;

use super::encode::Encodes;
use super::mux::{NotForTheMuxer, muxes, taken_from_its_file};
use super::mux_bakes::bakes;
use super::rewrite::fed_encodings;
use super::transform::Rewritten;
use crate::backends::ffmpeg::EncodedTrack;
use crate::dovi::frame_rate_fraction;
use crate::extract::divisor::gcd;
use crate::gpu_stream::GpuStreamPatch;
use crate::mux::Encoding;
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, Mp4Answer, Mp4Refusal, Track, VideoTrack};
use crate::spec::{
    CodecEncoder, ExtractRef, Extraction, Intents, RemuxSpec, TrackRef, TrackSelection,
    TrackTransform, VideoCodec, VideoEncode,
};

/// Whether remuxkit's muxer runs the encodes of `spec`, where it writes
/// the output (`encode_not_run`)
pub(super) fn runs_encodes(spec: &RemuxSpec, probes: &[MediaInfo]) -> bool {
    encode_not_run(spec, probes).is_none()
}

/// The first encode of `spec` that remuxkit's muxer does not run, where it
/// writes the output. `probes` holds the probe of each source. `None` where
/// the muxer runs every encode of the job.
///
/// The mux feeds each fed track to its ffmpeg as the reader of the track's
/// file reads it. It feeds the track of every kept encode, and of every
/// sound encode that is only extracted. A picture encode that is only
/// extracted runs as a step of its own.
///
/// It feeds a track of a Matroska or an MP4 file that the muxer takes from
/// its file (`taken_from_its_file`). A fed track of any other file keeps
/// every encode of its job on the route it has. So do GPU encodes that ask
/// for two encoders, since the mux runs every encode of the job in one
/// step. A bake encodes in a step of its own, and the mux reads its stream
/// (`mux_bakes`). The mux reads the track of a kept bake too, for the
/// bake's carry and its move. So the track's file counts as a fed track's
pub(super) fn encode_not_run(spec: &RemuxSpec, probes: &[MediaInfo]) -> Option<NotForTheMuxer> {
    let encoded = spec
        .transforms
        .iter()
        .filter(|t| t.intents.encode().is_some());
    for t in encoded {
        let sound = t.intents.audio_encode().is_some();
        let fed = spec.new_file_keeps(t.track) || (sound && extracted(spec, t.track));
        if fed && !fed_from_its_file(probes, t.track.base()) {
            return Some(NotForTheMuxer::Encode { track: t.track });
        }
    }

    (!one_gpu_encoder(spec, probes)).then_some(NotForTheMuxer::TwoGpuEncoders)
}

/// Whether `spec` extracts `track` as a file of its own
fn extracted(spec: &RemuxSpec, track: TrackRef) -> bool {
    let own_file = ExtractRef::Track(track);

    spec.extracts.iter().any(|e| e.subject() == own_file)
}

/// Whether the mux can feed `track` to an encode, as the reader of its
/// file reads it. It can feed a track of a Matroska or an MP4 file that the
/// muxer takes from the file. The muxer takes a Matroska file's track by
/// its TrackNumber, and an MP4 file's by its track_ID. `probes` holds the
/// probe of each source
fn fed_from_its_file(probes: &[MediaInfo], track: TrackRef) -> bool {
    let Some(probe) = probes.get(track.source) else {
        return false;
    };
    let Some((_, common)) = probe.track(track.id) else {
        return false;
    };
    let container = &probe.container;
    let read = container.is_matroska() || container.is_mp4();

    read && taken_from_its_file(probe, common)
}

/// Whether the GPU encodes of the kept video tracks of `spec` ask for one
/// encoder of one codec. The mux runs them in one step. The step opens one
/// GPU encoder, tried for one codec. A bake's encoder has ended when the
/// mux starts, so a bake asks for none. `probes` holds the probe of each
/// source
fn one_gpu_encoder(spec: &RemuxSpec, probes: &[MediaInfo]) -> bool {
    let kept = spec
        .transforms
        .iter()
        .filter(|t| spec.new_file_keeps(t.track) && !bakes(spec, probes, t.track));
    let encoders = kept.filter_map(|t| Some(t.intents.video_encode()?.codec_encoder()));
    let on_gpu: Vec<CodecEncoder> = encoders.filter(|encoder| encoder.on_gpu()).collect();

    on_gpu.windows(2).all(|pair| pair[0] == pair[1])
}

/// The tracks the mux of `spec` feeds an encode, by file and then by id.
/// The mux reads the encode of each as a source of its own, after the
/// files, in this order. `probes` holds the probe of each source. Empty
/// where the muxer does not write the output, and where it does not run the
/// job's encodes (`runs_encodes`)
pub(crate) fn fed_tracks(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<TrackRef> {
    if !muxes(spec, probes) || !runs_encodes(spec, probes) {
        return Vec::new();
    }

    let mut fed = Vec::new();
    for (source, probe) in probes.iter().enumerate().take(spec.sources().count()) {
        let Encodes { kept, extracted } = run_by_the_mux(spec, probe, source);
        let kept = kept.iter().map(|(track, _)| track.id);
        let extracted = extracted.iter().map(|(_, track, _)| track.id);
        let ids: BTreeSet<u64> = kept.chain(extracted).collect();
        fed.extend(ids.into_iter().map(|id| TrackRef::new(source, id)));
    }

    fed
}

/// Whether the mux of `spec` feeds `track` to an encode, as the reader of
/// its file reads it (`fed_tracks`). A derived track's encode is fed its
/// base track. `probes` holds the probe of each source
pub(crate) fn fed_by_the_mux(spec: &RemuxSpec, probes: &[MediaInfo], track: TrackRef) -> bool {
    fed_tracks(spec, probes).contains(&track.base())
}

/// `context` as the mux of `spec` reads its sources. The mux feeds an MP4
/// track to its encode as remuxkit's MP4 reader reads it, so ffmpeg
/// encodes the reader's frames at the reader's times. The carry's refusals
/// of an edit list's shape say that ffmpeg's own read of the file keeps
/// other frames, at other times. So the reader serves the carry of each MP4
/// track the mux feeds.
///
/// Validate, the plan and verify ask it alike. A track the mux does not
/// feed keeps every answer of its probe: one that is only extracted, one
/// of a job mkvmerge writes, one of a job in place
pub(crate) fn as_the_mux_feeds<'c>(
    spec: &RemuxSpec,
    context: &'c PlanContext,
) -> Cow<'c, PlanContext> {
    let refused_by_ffmpegs_read = |track: &TrackRef| {
        let probe = context.sources.get(track.source);
        let common = probe
            .and_then(|probe| probe.track(track.id))
            .map(|(_, common)| common);
        let carry = common
            .and_then(|common| common.mp4)
            .map(|facts| facts.carry);
        matches!(
            carry.and_then(Mp4Answer::refusal),
            Some(Mp4Refusal::CarryEdit(_))
        )
    };
    let lifted: Vec<TrackRef> = (fed_tracks(spec, &context.sources).into_iter())
        .filter(refused_by_ffmpegs_read)
        .collect();
    if lifted.is_empty() {
        return Cow::Borrowed(context);
    }

    let mut fed = context.clone();
    for track in lifted {
        let tracks = fed
            .sources
            .get_mut(track.source)
            .map(|probe| &mut probe.tracks);
        let of_track = tracks.into_iter().flatten().filter_map(Track::common_mut);
        for common in of_track.filter(|common| u64::from(common.index) == track.id) {
            if let Some(facts) = &mut common.mp4 {
                facts.carry = Mp4Answer::Served;
            }
        }
    }

    Cow::Owned(fed)
}

/// The probe of the file of `track` as the job of `spec` reads it, once
/// the track takes `intents`. The track's MP4 answers are those that
/// validate gives the job (`as_the_mux_feeds`). A front end asks them here
/// of a job on screen, and of a track's intents before they are set.
/// `None` where `context` has no probe of the file
pub fn probe_as_the_job_reads<'c>(
    spec: &RemuxSpec,
    context: &'c PlanContext,
    track: TrackRef,
    intents: Option<&Intents>,
) -> Option<Cow<'c, MediaInfo>> {
    let mut job = spec.clone();
    job.transforms.retain(|t| t.track != track);
    let set = intents.filter(|intents| !intents.is_empty()).cloned();
    job.transforms
        .extend(set.map(|intents| TrackTransform { track, intents }));

    match as_the_mux_feeds(&job, context) {
        Cow::Borrowed(context) => context.sources.get(track.source).map(Cow::Borrowed),
        Cow::Owned(mut fed) => (track.source < fed.sources.len())
            .then(|| Cow::Owned(fed.sources.swap_remove(track.source))),
    }
}

/// The encodes of the tracks of file `source` that the mux runs, where it
/// runs the job's encodes. `probe` is the probe of the file. They are every
/// kept encode, and every sound encode that is extracted. ffmpeg writes the
/// extraction of a sound encode beside the stream it writes to the mux. The
/// kept track's tap writes the extraction of a picture encode
fn run_by_the_mux<'a>(spec: &'a RemuxSpec, probe: &'a MediaInfo, source: usize) -> Encodes<'a> {
    let Encodes { kept, extracted } = Encodes::of(spec, probe, source);
    let sound = |made: &EncodedTrack| matches!(made, EncodedTrack::Audio { .. });

    Encodes {
        kept,
        extracted: (extracted.into_iter())
            .filter(|(_, _, made)| sound(made))
            .collect(),
    }
}

/// The place of `track`, a kept track of `spec` with an encode, in the
/// stream of its encode, from 1. ffmpeg writes the kept encodes of one fed
/// track in the output's order
pub(super) fn place_in_its_encode(spec: &RemuxSpec, track: TrackRef) -> u64 {
    let encoded = |kept: &TrackRef| spec.transform(*kept).and_then(Intents::encode).is_some();
    let of_its_track = (spec.tracks.iter().map(TrackSelection::track_ref))
        .filter(|kept| kept.base() == track.base() && encoded(kept));

    of_its_track.take_while(|kept| *kept != track).count() as u64 + 1
}

/// The encodes the mux of `spec` runs, one for each track of `fed`, in its
/// order. `context` holds the probe of each source. `rewritten` holds the
/// carry or the GPU encode's patch of each fed video track that has one.
/// Each encode's ffmpeg takes the arguments the copy gives it for the same
/// track
pub(super) fn encodings(
    spec: &RemuxSpec,
    context: &PlanContext,
    fed: &[TrackRef],
    rewritten: &[(TrackRef, Rewritten)],
) -> Vec<Encoding> {
    let sources: BTreeSet<usize> = fed.iter().map(|track| track.source).collect();
    let mut encodings = Vec::with_capacity(fed.len());
    for source in sources {
        let (Some(probe), Some(path)) = (context.sources.get(source), spec.source_path(source))
        else {
            continue;
        };
        let encodes = run_by_the_mux(spec, probe, source);
        let of_source = || {
            rewritten
                .iter()
                .filter(move |(track, _)| track.source == source)
        };
        let patch_by_track: Vec<(u64, GpuStreamPatch)> = of_source()
            .filter_map(|(_, made)| match made {
                Rewritten::GpuStreamPatch { track, patch } => Some((*track, *patch)),
                Rewritten::Conversion(_) | Rewritten::Carry(_) => None,
            })
            .collect();

        for ffmpeg in fed_encodings(&encodes, probe, source, &patch_by_track) {
            let carry = of_source().find_map(|(track, made)| match made {
                Rewritten::Carry(carry) if *track == ffmpeg.track => Some((**carry).clone()),
                Rewritten::Carry(_)
                | Rewritten::Conversion(_)
                | Rewritten::GpuStreamPatch { .. } => None,
            });
            let kept = (encodes.kept.iter())
                .map(|(track, _)| *track)
                .filter(|track| track.id == ffmpeg.track.id);
            let derived = (kept.zip(1..))
                .filter(|(track, _)| track.is_derived())
                .map(|(_, place)| place);

            encodings.push(Encoding {
                fed_source: source,
                fed_number: ffmpeg.fed,
                fed_path: path.to_owned(),
                derived: derived.collect(),
                carry,
                gpu_stream_patch: ffmpeg.gpu_stream_patch,
                run: ffmpeg.encode_run(),
                ivf_rate: ivf_rate(spec, probe, ffmpeg.track),
                shown_aspect: shown_aspect(spec, probe, ffmpeg.track),
            });
        }
    }

    encodings
}

/// The frame rate that `track`, a track of the file of `probe`, declares,
/// where `spec` keeps its encode into AV1 and extracts it. The tap's IVF
/// file takes the rate that fits its frames' times, this one first, as the
/// extraction of the encode alone does. `None` where the track declares
/// none, and for every other encode
fn ivf_rate(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> Option<(u32, u32)> {
    let encode = spec.transform(track).and_then(Intents::video_encode)?;
    let tapped = spec.new_file_keeps(track) && extracted(spec, track);
    let into_av1 = encode.codec == VideoCodec::Av1;

    (tapped && into_av1)
        .then(|| frame_rate_fraction(probe.video(track.id)?))
        .flatten()
}

/// The aspect the encode of `track`, a video track of the file of
/// `probe`, is shown at, where the file is an MP4 file
/// (`shown_aspect_of_encode`). `None` for a file of another kind. The mux
/// feeds the track of such a file to ffmpeg in Matroska, whose entry gives
/// the encode the shape of the track's pixels
fn shown_aspect(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> Option<(u64, u64)> {
    let encode = spec.transform(track).and_then(Intents::video_encode)?;
    let video = probe.video(track.id).filter(|_| probe.container.is_mp4())?;

    shown_aspect_of_encode(video, encode)
}

/// The aspect that `encode` of `video` is shown at, a width over a height.
/// It is the shape the probe gives the track's pixels, over the picture
/// left once the container's crop and the encode's crop are off. A scale
/// keeps it. It is in its lowest terms. `None` where the probe gives the
/// pixels no shape
pub(super) fn shown_aspect_of_encode(
    video: &VideoTrack,
    encode: VideoEncode,
) -> Option<(u64, u64)> {
    let pixel = video.sample_aspect?;
    let (width, height) = video.shown_size();
    let (width, height) = match encode.crop {
        Some(crop) => crop.cropped_size(width, height),
        None => (width, height),
    };
    let num = u64::try_from(pixel.num).ok()?;
    let den = u64::try_from(pixel.den).ok()?;

    let wide = u64::from(width).checked_mul(num)?;
    let high = u64::from(height).checked_mul(den)?;
    let shared = gcd(wide, high);

    (wide > 0 && high > 0).then(|| (wide / shared, high / shared))
}

/// The files ffmpeg writes beside the streams it encodes for the mux of
/// `spec`: the extraction of each sound encode of a track of `fed`
pub(super) fn extracted_by_ffmpeg<'a>(
    spec: &'a RemuxSpec,
    fed: &'a [TrackRef],
) -> impl Iterator<Item = &'a Path> + 'a {
    spec.extracts.iter().filter_map(move |extraction| {
        let Extraction::Track { track, path } = extraction else {
            return None;
        };
        let sound = spec.transform(*track).and_then(Intents::audio_encode);

        (fed.contains(&track.base()) && sound.is_some()).then_some(path.as_path())
    })
}
