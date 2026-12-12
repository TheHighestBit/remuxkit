use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;

use super::encode::Encodes;
use super::mux::{NotForTheMuxer, muxes, not_taken, number_in_its_file};
use super::piped;
use super::transform::EncodePass;
use crate::backends::ffmpeg::fed_encode::EncodeRun;
use crate::backends::ffmpeg::{
    DecodedStream, EncodeInput, EncodeOutput, EncodedTrack, encode_args, stdout_rewrap_args,
};
use crate::dovi::frame_rate_fraction;
use crate::extract::divisor::gcd;
use crate::gpu_stream::GpuStreamPatch;
use crate::mux::{Encoding, ReadAlone};
use crate::plan::PlanContext;
use crate::probe::{AudioTrack, MediaInfo, Mp4Answer, Mp4Refusal, Track, TrackKind, VideoTrack};
use crate::spec::{
    CodecEncoder, ExtractRef, Extraction, Intents, RemuxSpec, TrackRef, TrackSelection,
    TrackTransform, VideoCodec, VideoEncode,
};

/// The nanoseconds of a second
const NANOS_PER_SECOND: f64 = 1e9;

/// Whether remuxkit's muxer runs the encodes of `spec`, where it writes
/// the output (`unfed_encodes`)
pub(super) fn runs_encodes(spec: &RemuxSpec, probes: &[MediaInfo]) -> bool {
    unfed_encodes(spec, probes).is_empty()
}

/// Whether the refusals of a new file of `spec` that the muxer does not
/// write leave no encode untold (`mux::kept_from_the_muxer`). They name
/// each encode that the mux does not run where the output keeps an encode.
/// Where it keeps none they name no encode, and there is none to name
/// where the mux runs every encode of the job
pub(crate) fn new_file_refusals_tell_of_unfed_encodes(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
) -> bool {
    let keeps_an_encode = (spec.tracks.iter().map(TrackSelection::track_ref))
        .any(|track| spec.transform(track).and_then(Intents::encode).is_some());

    keeps_an_encode || runs_encodes(spec, probes)
}

/// What keeps remuxkit's muxer from running each encode of `spec` that it
/// does not run, where it writes the output, in the order of the
/// transforms. `probes` holds the probe of each source. Empty where the
/// muxer runs every encode of the job.
///
/// The mux feeds each fed track to its ffmpeg as the reader of the track's
/// file reads it. It feeds the track of every kept encode, and of every
/// sound encode that is only extracted. A picture encode that is only
/// extracted runs as a step of its own.
///
/// It feeds a track that the muxer takes from its file, of every file one
/// of its readers reads (`mux::not_taken`). A derived track is fed its base
/// track. A fed track it does not take keeps every encode of its job from
/// the mux. The mux runs every encode of the job in one step, which opens
/// one GPU encoder. Validate refuses GPU encodes of two encoders in one
/// job. A bake encodes in a step of its own, and the mux reads its stream
/// (`mux_bakes`). The mux reads the track of a kept bake too, for the
/// bake's carry and its move. So the track's file counts as a fed track's
pub(super) fn unfed_encodes(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<NotForTheMuxer> {
    let encoded = spec
        .transforms
        .iter()
        .filter(|t| t.intents.encode().is_some());
    let mut unfed = Vec::new();
    for t in encoded {
        let sound = t.intents.audio_encode().is_some();
        let kept = spec.new_file_keeps(t.track);
        if !kept && !(sound && extracted(spec, t.track)) {
            continue;
        }

        let not_taken = not_taken(spec, probes, t.track, true);
        unfed.extend(not_taken.map(|not_taken| match not_taken {
            NotForTheMuxer::Track { track, refusal } if !kept => {
                NotForTheMuxer::Encode { track, refusal }
            }
            not_taken => not_taken,
        }));
    }

    unfed
}

/// Whether `spec` extracts `track` as a file of its own
fn extracted(spec: &RemuxSpec, track: TrackRef) -> bool {
    let own_file = ExtractRef::Track(track);

    spec.extracts.iter().any(|e| e.subject() == own_file)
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

/// `source`, the probe's sound track `track` of a job of `spec`, as the mux
/// feeds it to its encode. Verify checks the encode against it. The read of
/// a program stream closes each jump of the file's clock
/// (`piped::closes_clock_jumps`), and the probe gives each track of such a
/// file the file's span. So a track that the mux feeds from such a file has
/// no length the probe knows. Any other track is as the probe has it.
/// `probes` holds the probe of each source
pub(crate) fn as_fed_to_its_encode<'a>(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    track: TrackRef,
    source: &'a AudioTrack,
) -> Cow<'a, AudioTrack> {
    let spans_jumps = (probes.get(track.source)).is_some_and(piped::closes_clock_jumps);
    if !spans_jumps || !fed_by_the_mux(spec, probes, track) {
        return Cow::Borrowed(source);
    }

    let mut fed = source.clone();
    fed.common.duration_secs = None;

    Cow::Owned(fed)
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
/// of a job in place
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
/// order. `context` holds the probe of each source. `encode_passes` holds
/// the carry or the GPU encode's patch of each fed video track that has
/// one
pub(super) fn encodings(
    spec: &RemuxSpec,
    context: &PlanContext,
    fed: &[TrackRef],
    encode_passes: &[(TrackRef, EncodePass)],
) -> Vec<Encoding> {
    let sources: BTreeSet<usize> = fed.iter().map(|track| track.source).collect();
    let mut encodings = Vec::with_capacity(fed.len());
    for source in sources {
        let (Some(probe), Some(path)) = (context.sources.get(source), spec.source_path(source))
        else {
            continue;
        };
        let fed_from = with_fed_starts(spec, probe, source, fed);
        let encodes = run_by_the_mux(spec, &fed_from, source);
        let of_source = || {
            encode_passes
                .iter()
                .filter(move |(track, _)| track.source == source)
        };
        let patch_by_track: Vec<(u64, GpuStreamPatch)> = of_source()
            .filter_map(|(_, made)| match made {
                EncodePass::GpuStreamPatch { track, patch } => Some((*track, *patch)),
                EncodePass::Carry(_) => None,
            })
            .collect();

        for ffmpeg in fed_encodings(&encodes, &fed_from, source, &patch_by_track) {
            let carry = of_source().find_map(|(track, made)| match made {
                EncodePass::Carry(carry) if *track == ffmpeg.track => Some((**carry).clone()),
                EncodePass::Carry(_) | EncodePass::GpuStreamPatch { .. } => None,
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
                recorded_zones: ffmpeg.recorded_zones,
                ivf_rate: ivf_rate(spec, probe, ffmpeg.track),
                shown_aspect: shown_aspect(spec, probe, ffmpeg.track),
                read_alone: read_alone(spec, probe, ffmpeg.track),
                settings_tag: ffmpeg.settings_tag,
            });
        }
    }

    encodings
}

/// The move of a read of `fed` alone, a track of the file of `probe` that
/// the mux of `spec` feeds an encode (`piped::read_alone`). The read of a
/// file that ffmpeg's pipe carries leaves out what lies ahead of its kept
/// tracks. A track the output keeps no track of may start there. `None`
/// for a track the read of its file feeds
fn read_alone(spec: &RemuxSpec, probe: &MediaInfo, fed: TrackRef) -> Option<ReadAlone> {
    let of_fed = |kept: &TrackSelection| kept.track_ref().base() == fed;
    let unkept = !spec.tracks.iter().any(of_fed);

    (unkept && piped::carries_file(probe))
        .then(|| piped::read_alone(probe, fed.id))
        .flatten()
}

/// `probe`, the probe of file `source`, with each track of `fed` of the
/// file started where the mux feeds its first packet. `fed` holds the
/// tracks the mux of `spec` feeds an encode. ffmpeg starts the file of an
/// encode's extraction at 0 from that start. The read of a file that
/// ffmpeg's pipe carries moves the file's times, by the move of the kept
/// tracks or by that of a track read alone. The probe of any other file
/// stays as it is
fn with_fed_starts<'p>(
    spec: &RemuxSpec,
    probe: &'p MediaInfo,
    source: usize,
    fed: &[TrackRef],
) -> Cow<'p, MediaInfo> {
    if !piped::carries_file(probe) {
        return Cow::Borrowed(probe);
    }

    let file_moved = piped::file_moved_nanos(spec, probe, source);
    let mut moved = probe.clone();
    for track in fed.iter().filter(|track| track.source == source) {
        let alone = read_alone(spec, probe, *track);
        let nanos = alone.map_or(file_moved, |alone| alone.moved_nanos);
        let of_track = moved.tracks.iter_mut().filter_map(Track::common_mut);
        for common in of_track.filter(|common| u64::from(common.index) == track.id) {
            if let Some(start) = &mut common.start_secs {
                *start += nanos as f64 / NANOS_PER_SECOND;
            }
        }
    }

    Cow::Owned(moved)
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

    shown_aspect_of_encode(video, &encode)
}

/// The aspect that `encode` of `video` is shown at, a width over a height.
/// It is the shape the probe gives the track's pixels, over the picture
/// left once the container's crop and the encode's crop are off. A scale
/// keeps it. It is in its lowest terms. `None` where the probe gives the
/// pixels no shape
pub(super) fn shown_aspect_of_encode(
    video: &VideoTrack,
    encode: &VideoEncode,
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

/// One ffmpeg that the mux feeds one source track on its stdin. It writes
/// the track's kept encodes on its stdout as one stream: Matroska, or NUT
/// that the ffmpeg of `rewrap` turns into Matroska. It writes each encoded
/// extraction of the track to a file
#[derive(Debug, Clone)]
struct FedEncoding {
    /// The number of the track ffmpeg is fed, in its file
    fed: u64,
    /// The track ffmpeg is fed
    track: TrackRef,
    kind: TrackKind,
    /// ffmpeg's arguments after the global ones
    args: Vec<OsString>,
    /// The track of each output stream, by output then by stream. A
    /// warning names a stream by its track
    tracks: Vec<Vec<TrackRef>>,
    /// The arguments of a second ffmpeg that rewraps the first one's stdout
    /// into Matroska, after the global ones. `None` when the first ffmpeg
    /// writes Matroska itself
    rewrap: Option<Vec<OsString>>,
    /// What is written into the frames of the fed track's GPU encode, when
    /// it carries nothing dynamic
    gpu_stream_patch: Option<GpuStreamPatch>,
    /// What encodes the fed track's picture. `None` for an audio track
    encoder: Option<CodecEncoder>,
    /// The fed track's stream, which a video encode decodes. `None` for an
    /// audio track
    decoded: Option<DecodedStream>,
    /// The bytes the zones of the kept encodes' lines take in their entries
    recorded_zones: u64,
    /// The line of the kept video encode's parameters, for its track's tag
    /// (`VideoEncode::settings_tag`)
    settings_tag: Option<String>,
}

impl FedEncoding {
    /// The run of the ffmpeg fed the track. Its messages name the fed track
    /// as `video #0`
    fn encode_run(&self) -> EncodeRun {
        EncodeRun {
            label: format!("{} #{}", self.kind, self.track),
            kind: self.kind,
            args: self.args.clone(),
            log_tracks: self.tracks.clone(),
            rewrap: self.rewrap.clone(),
            encoder: self.encoder,
            decoded: self.decoded,
        }
    }
}

/// The ffmpegs that make `encodes`, the encodes of tracks of file `source`,
/// fed by the mux. `probe` is the probe of the file. Each track with an
/// encode is fed to an ffmpeg of its own. That ffmpeg writes the track's
/// kept encodes to its stdout as one stream. A second ffmpeg rewraps that
/// stream into Matroska where an encoder writes its header late. The first
/// ffmpeg writes each encoded extraction of the track to a file.
/// `patch_by_track` holds the patch of a GPU encode by the number of its
/// track in the file
fn fed_encodings(
    encodes: &Encodes,
    probe: &MediaInfo,
    source: usize,
    patch_by_track: &[(u64, GpuStreamPatch)],
) -> Vec<FedEncoding> {
    let kept_ids = encodes.kept.iter().map(|(track, _)| track.id);
    let extracted_ids = encodes.extracted.iter().map(|(_, track, _)| track.id);
    let fed: BTreeSet<u64> = kept_ids.chain(extracted_ids).collect();

    let mut ffmpegs = Vec::new();
    for id in fed {
        let Some((kind, common)) = probe.track(id) else {
            continue;
        };
        // a fragmented MP4 file's track by its track_ID
        let Some(number) = number_in_its_file(probe, common) else {
            continue;
        };
        let kept = encodes.kept.iter().filter(|(track, _)| track.id == id);
        let extracted = encodes
            .extracted
            .iter()
            .filter(|(_, track, _)| track.id == id);
        let made =
            (kept.clone().map(|(_, made)| made)).chain(extracted.clone().map(|(.., made)| made));
        let decoded = (made.clone()).find_map(|made| reading_the_feed(made).decoded_stream());
        let video_encoders = made.filter_map(EncodedTrack::video_encoder);
        let encoder = CodecEncoder::of_step(video_encoders);

        let mut outputs = Vec::new();
        let mut tracks = Vec::new();
        let (kept_tracks, kept_encodes): (Vec<TrackRef>, Vec<EncodedTrack>) = kept
            .map(|(track, made)| (*track, reading_the_feed(made)))
            .unzip();
        let rewrap = stdout_rewrap_args(&kept_encodes);
        let recorded_zones = (kept_encodes.iter())
            .map(EncodedTrack::recorded_zones_bytes)
            .sum();
        let settings_tag = kept_encodes.iter().find_map(EncodedTrack::settings_tag);
        if !kept_tracks.is_empty() {
            outputs.push(EncodeOutput::Stdout {
                tracks: kept_encodes,
            });
            tracks.push(kept_tracks);
        }

        for (path, track, made) in extracted {
            let made = reading_the_feed(made);
            outputs.push(EncodeOutput::Extraction { path, track: made });
            tracks.push(vec![*track]);
        }

        ffmpegs.push(FedEncoding {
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
            recorded_zones,
            settings_tag,
        });
    }

    ffmpegs
}

/// The encode `made`, reading its track from the mux's feed. The feed
/// holds one track. ffmpeg numbers that track 0
fn reading_the_feed<'a>(made: &EncodedTrack<'a>) -> EncodedTrack<'a> {
    made.reading_stream(0)
}
