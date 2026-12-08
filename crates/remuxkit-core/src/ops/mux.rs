use std::collections::HashSet;
use std::path::{Path, PathBuf};

use muxkit::AddedAttachment;

use super::extract::output_codec_id;
use super::graph::{Graph, Node};
use super::remux_refusals::{FileRefusal, TrackRefusal};
use super::transform::EncodePass;
use super::{
    Step, adts, bare_h264, bare_hevc, header_edits, ivf, mux_bakes, mux_encodes, piped,
    piped_rewritten_text,
};
use crate::changes::changes;
use crate::dovi::Conversion;
use crate::extract::{Route, files_written, route};
use crate::languages::LanguageTag;
use crate::mux::{BAKED_TRACK_NUMBER, Baking, Mux, MuxedChapters, MuxedTrack, Source};
use crate::plan::PlanContext;
use crate::probe::{
    LeftOut, MediaInfo, Mp4Refusal, SourceChapters, TrackCommon, TrackKind, Unnumbered,
};
use crate::spec::{
    Destination, Encode, ExtractRef, Extraction, Intents, OutputChapters, RemuxSpec, TrackFlag,
    TrackRef, TrackSelection, TrackSync, attachment_name, kept_values, wants_webm,
};

/// Why none of the muxer's readers reads the file of `probe`. `None` for a
/// file one of them reads: a Matroska file, an MP4 file that remuxkit's MP4
/// reader reads, flat or fragmented, a bare ADTS file, a bare H.264 or HEVC
/// stream, an IVF file of AV1, VP8 or VP9, or a file of a kind that
/// ffmpeg's pipe carries. A file of a kind that none of them takes is
/// named by ffprobe's long name of its format
pub(crate) fn file_refusal(probe: &MediaInfo) -> Option<FileRefusal> {
    let container = &probe.container;
    if container.is_matroska() {
        return (container.matroska_entries_unread).then_some(FileRefusal::MatroskaEntriesUnread);
    }
    if container.is_mp4() {
        let reason = container.mp4_reader_failure.clone();
        return reason.map(|reason| FileRefusal::Mp4Unread { reason });
    }
    if adts::reads_file(probe) {
        return None;
    }

    let piped = || piped::carried_or_refused(probe).map(|read| read.map_err(FileRefusal::Piped));
    let read = (bare_h264::read_or_refused(probe))
        .or_else(|| bare_hevc::read_or_refused(probe))
        .or_else(|| ivf::read_or_refused(probe))
        .or_else(piped);

    match read {
        Some(read) => read.err(),
        None => Some(FileRefusal::NoReader {
            format: container.format_long_name.clone(),
        }),
    }
}

/// Whether one of the muxer's readers reads the file of `probe`
/// (`file_refusal`)
fn read_by_the_muxer(probe: &MediaInfo) -> bool {
    file_refusal(probe).is_none()
}

/// Whether a reader of remuxkit's own reads the file of `probe` as a file
/// of one track: a bare ADTS file, a bare H.264 or HEVC stream, or an IVF
/// file
fn read_as_one_track(probe: &MediaInfo) -> bool {
    adts::reads_file(probe)
        || bare_h264::reads_file(probe)
        || bare_hevc::reads_file(probe)
        || ivf::reads_file(probe)
}

/// Whether the file of `probe` says of none of its tracks whether it is a
/// default track: a file of a kind that ffmpeg's pipe carries, a bare ADTS
/// file, a bare H.264 or HEVC stream, or an IVF file
fn says_of_no_track(probe: &MediaInfo) -> bool {
    piped::carries_file(probe) || read_as_one_track(probe)
}

/// Whether the muxer writes `track`, a kept track of the file of `probe`,
/// as a default track where the job leaves its flag as it is, though the
/// probe does not say it is one. A track of a file that says of none of its
/// tracks whether it is one is a default track, as mkvmerge writes it
/// (`says_of_no_track`). So is the encode that takes such a track's place.
/// A derived track takes the flags of its baseline, which is no default
/// track
pub(crate) fn default_unless_set(probe: &MediaInfo, track: TrackRef) -> bool {
    !track.is_derived() && says_of_no_track(probe)
}

/// The number the muxer takes `common` by, a track of the file of `probe`,
/// which one of its readers reads: the TrackNumber of a Matroska file's
/// entry, the track_ID of an MP4 file's track, and the stream's index in a
/// file that ffmpeg's pipe carries, in a bare ADTS file, in a bare H.264 or
/// HEVC stream or in an IVF file
pub(super) fn number_in_its_file(probe: &MediaInfo, common: &TrackCommon) -> Option<u64> {
    if piped::carries_file(probe) || read_as_one_track(probe) {
        return Some(common.index.into());
    }

    let of_fragmented = common.fragmented.map(|track| track.track_id.into());

    common.number.or(of_fragmented)
}

/// Why the muxer does not take `common`, a kept track of the file of
/// `probe`, from the file, where one of its readers reads the file
/// (`file_refusal`). `None` for a track it takes. `encoded` says that the
/// mux feeds the track to an encode.
///
/// It takes a Matroska file's track by the TrackNumber of its entry, and
/// an MP4 file's by its track_ID, which the probe gives as the number too.
///
/// Of an MP4 file it takes a track that remuxkit's MP4 reader serves, and
/// whose tables agree. It writes the track under the reader's own entry.
/// The output leaves out a track the reader gives no block of
/// (`left_out_of_the_output`), and an encode of such a track is refused
/// (`Mp4Facts::encode_refusal`).
///
/// Of a file that ffmpeg's pipe carries it takes each track of a codec the
/// pipe was tested with (`piped::track_refusal`)
pub(super) fn track_refusal(
    probe: &MediaInfo,
    common: &TrackCommon,
    encoded: bool,
) -> Option<TrackRefusal> {
    if piped::carries_file(probe) {
        return piped::track_refusal(probe, common).map(TrackRefusal::Piped);
    }
    if read_as_one_track(probe) {
        return None;
    }
    if probe.container.is_mp4() {
        let facts = (common.reader_facts()).filter(|_| number_in_its_file(probe, common).is_some());
        let refusal = match (facts, encoded) {
            (Some(facts), true) => facts.encode_refusal(),
            (Some(facts), false) => facts.remux_refusal(),
            (None, _) => Some(Mp4Refusal::NoTrack),
        };
        return refusal.map(TrackRefusal::Mp4);
    }

    let unnumbered = (common.unnumbered.clone()).unwrap_or(Unnumbered::NoNumber);

    common
        .number
        .is_none()
        .then_some(TrackRefusal::Unnumbered(unnumbered))
}

/// Why the output of `spec` leaves out `track`, a track of the MP4 file of
/// `probe` that it keeps as the file has it (`Mp4Facts::left_out_of_a_remux`).
/// The job warns of such a track, and verify does not look for it. `None`
/// for a track the output writes. `None` too for an encoded track and for
/// a derived one. Validate refuses an encode of a track that the mux cannot
/// feed
pub(crate) fn left_out_of_the_output(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    track: TrackRef,
) -> Option<LeftOut> {
    let encoded = spec.transform(track).and_then(Intents::encode).is_some();
    if encoded || track.is_derived() || !spec.new_file_keeps(track) || !probe.container.is_mp4() {
        return None;
    }

    let (_, common) = probe.track(track.id)?;

    common.reader_facts()?.left_out_of_a_remux()
}

/// Whether the mux of `spec` feeds `track`, a kept track, to an encode: an
/// encoded track, and a derived track, which is fed its base track
fn fed_to_an_encode(spec: &RemuxSpec, track: TrackRef) -> bool {
    track.is_derived() || spec.transform(track).and_then(Intents::encode).is_some()
}

/// Why the remux of `spec` refuses `track`, a track of the MP4 file of
/// `probe` that it keeps (`track_refusal`). `None` for a track the remux
/// writes or leaves out
pub(crate) fn mp4_remux_refusal(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    track: TrackRef,
) -> Option<Mp4Refusal> {
    if !spec.new_file_keeps(track) || !probe.container.is_mp4() {
        return None;
    }

    let (_, common) = probe.track(track.id)?;

    match track_refusal(probe, common, fed_to_an_encode(spec, track))? {
        TrackRefusal::Mp4(refusal) => Some(refusal),
        TrackRefusal::Unnumbered(_) | TrackRefusal::Piped(_) => None,
    }
}

/// Whether the mux of `spec` converts the frames of `track` as a stage of
/// its packets: a video track that one pass converts, with no encode, of a
/// file one of the muxer's own readers reads. Validate refuses a converted
/// track of a file that ffmpeg's pipe carries
pub(crate) fn converts(spec: &RemuxSpec, probes: &[MediaInfo], track: TrackRef) -> bool {
    let set = spec.transform(track).and_then(Intents::video);
    let one_pass = set.is_some_and(|set| set.encode.is_none() && set.asks_metadata_pass());
    let probe = probes.get(track.source);
    let own_reader =
        probe.is_some_and(|probe| read_by_the_muxer(probe) && !piped::carries_file(probe));

    one_pass && own_reader
}

/// Whether the mux of `spec` reads the RPUs or the HDR10+ metadata that the
/// job extracts of `track` out of the track's frames, as it writes them. It
/// does for a track that the output keeps as its file has it, of a Matroska
/// file or a bare HEVC stream. Its pass changes neither the frames nor the
/// entry.
///
/// Where the reader of such a file leaves a frame out, the mux warns. The
/// files it reads out hold an entry for each frame the output holds. A read
/// of a Matroska file of its own does so too. A read of a bare stream of
/// its own fails there. An extraction of a track of an MP4 or an IVF file
/// is a read of its own. So is one of a track that the output drops, and
/// one of a track of a file that ffmpeg's pipe carries
pub(crate) fn reads_metadata_out_as_it_writes(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    track: TrackRef,
) -> bool {
    let of_track =
        |subject| matches!(subject, ExtractRef::Rpu(t) | ExtractRef::Hdr10Plus(t) if t == track);
    let extracted = spec.extracts.iter().any(|e| of_track(e.subject()));
    let as_it_is = spec.transform(track).is_none_or(Intents::is_empty);
    let matroska_or_bare_hevc = (probes.get(track.source))
        .is_some_and(|probe| probe.container.is_matroska() || bare_hevc::reads_file(probe));
    let kept_by_the_mux = spec.new_file_keeps(track) && muxes(spec, probes);

    extracted && as_it_is && matroska_or_bare_hevc && kept_by_the_mux
}

/// What keeps a job from remuxkit's muxer (`kept_from_the_muxer`)
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum NotForTheMuxer {
    /// The job writes no new file
    NoNewFile,
    /// A file that none of the muxer's readers reads: the input, which gives
    /// the output its title, its chapters and its attachments, a file a kept
    /// track is of, or a file the mux would feed an encode from
    File { path: PathBuf, refusal: FileRefusal },
    /// A kept track that the muxer does not take from its file. An encoded
    /// or a derived track that the mux does not feed to its encode
    Track {
        track: TrackRef,
        refusal: TrackRefusal,
    },
    /// A track the output does not keep, whose sound encode the job
    /// extracts, and which the mux does not feed to the encode. The mux
    /// feeds such a track where it runs the job's other encodes
    Encode {
        track: TrackRef,
        refusal: TrackRefusal,
    },
    /// A kept track that the mux does not write as the spec asks, where
    /// validate refuses the spec by an error of its own: a track that no
    /// file holds (`SpecError::UnknownTrack`, `SpecError::UnknownSource`), a
    /// derived track without an
    /// encode (`SpecError::DerivedWithoutEncode`), or a change of the Dolby
    /// Vision or the HDR10+ of a track of a file that ffmpeg's pipe carries
    /// (`SpecError::TransformContainerUnread`). No job that validate passes
    /// holds one
    SpecRefused { track: TrackRef },
}

/// What keeps the muxer from taking `track`, a track of the sources of
/// `spec`, from its file: the file's refusal, else the track's
/// (`track_refusal`). `fed` says that the mux feeds the track to an
/// encode. A derived track is fed its base track. `None` for a track the
/// muxer takes
pub(super) fn not_taken(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    track: TrackRef,
    fed: bool,
) -> Option<NotForTheMuxer> {
    let spec_refused = Some(NotForTheMuxer::SpecRefused { track });
    let Some(probe) = probes.get(track.source) else {
        return spec_refused;
    };
    if let Some(refusal) = file_refusal(probe) {
        let path = spec.source_path(track.source).map(Path::to_owned);
        return path.map_or(spec_refused, |path| {
            Some(NotForTheMuxer::File { path, refusal })
        });
    }
    let Some((_, common)) = probe.track(track.id) else {
        return spec_refused;
    };

    let refusal = track_refusal(probe, common, fed || track.is_derived())?;

    Some(NotForTheMuxer::Track { track, refusal })
}

/// Each thing that keeps the output of `spec` from remuxkit's own muxer, in
/// the order of the job: the input, then each kept track. Empty where the
/// muxer writes the output (`muxes`).
///
/// The muxer writes a new Matroska or WebM file whose every kept track is
/// a Matroska or an MP4 file's own, a bare ADTS file's, a bare H.264 or
/// HEVC stream's or an IVF file's, or one of a file that ffmpeg's pipe
/// carries, the input's or an extra's, as the file has it, with its times
/// corrected, or with its frames converted (`converts`). It writes an
/// encoded track where it runs the job's encodes (`mux_encodes`), and a
/// baked one there, whose stream it reads (`mux_bakes`). A kept track that
/// the output leaves out does not count (`left_out_of_the_output`).
///
/// A file is named once, by its first reason, and none of its tracks is
/// named. A track and the tracks derived from it are named once
pub(crate) fn kept_from_the_muxer(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<NotForTheMuxer> {
    if !matches!(spec.destination, Destination::NewFile { .. }) {
        return vec![NotForTheMuxer::NoNewFile];
    }

    // a sync and a conversion are the transforms the muxer makes itself
    let only_synced = |intents: &Intents| intents.clone().with_sync(None).is_empty();
    let made_by_the_mux = |track: TrackRef| {
        spec.transform(track).is_none_or(only_synced) || converts(spec, probes, track)
    };
    // the input gives the output's title, chapters and attachments
    let input = (probes.first().and_then(file_refusal)).map(|refusal| NotForTheMuxer::File {
        path: spec.input.clone(),
        refusal,
    });
    let mut found: Vec<NotForTheMuxer> = input.into_iter().collect();
    // the mux runs every encode of the job, or none
    let mut encodes = Some(mux_encodes::unfed_encodes(spec, probes));
    for track in spec.tracks.iter().map(TrackSelection::track_ref) {
        let probe = probes.get(track.source);
        if probe.is_some_and(|probe| left_out_of_the_output(spec, probe, track).is_some()) {
            continue;
        }
        if spec.transform(track).and_then(Intents::encode).is_some() {
            found.extend(encodes.take().into_iter().flatten());
            continue;
        }

        let not_taken = not_taken(spec, probes, track, false);
        let spec_refused = track.is_derived() || !made_by_the_mux(track);
        if not_taken.is_some() {
            found.extend(not_taken);
        } else if spec_refused {
            found.push(NotForTheMuxer::SpecRefused { track });
        }
    }

    named_once(found)
}

/// `found` with each file named once. A track and the tracks derived from
/// it are named once
fn named_once(found: Vec<NotForTheMuxer>) -> Vec<NotForTheMuxer> {
    let mut files: HashSet<PathBuf> = HashSet::new();
    let mut tracks: HashSet<TrackRef> = HashSet::new();
    let first = |not_for_it: &NotForTheMuxer| match not_for_it {
        NotForTheMuxer::NoNewFile => true,
        NotForTheMuxer::File { path, .. } => files.insert(path.clone()),
        NotForTheMuxer::Track { track, .. }
        | NotForTheMuxer::Encode { track, .. }
        | NotForTheMuxer::SpecRefused { track } => tracks.insert(track.base()),
    };

    found.into_iter().filter(first).collect()
}

/// The first thing that keeps the output of `spec` from remuxkit's own
/// muxer (`kept_from_the_muxer`). `None` where the muxer writes the output
pub(crate) fn not_for_the_muxer(spec: &RemuxSpec, probes: &[MediaInfo]) -> Option<NotForTheMuxer> {
    kept_from_the_muxer(spec, probes).into_iter().next()
}

/// Whether remuxkit's own muxer writes the output of `spec`: nothing keeps
/// the job from it (`kept_from_the_muxer`)
pub(crate) fn muxes(spec: &RemuxSpec, probes: &[MediaInfo]) -> bool {
    kept_from_the_muxer(spec, probes).is_empty()
}

/// The most bytes of a file's packets the plan expects the mux to hold for
/// the file's shifted tracks, by the tracks' average rates. A track whose
/// shift would hold more is read by a reader of its own
const HELD_BUDGET: u64 = 256 << 20;

/// The most bytes of one file's packets the mux holds before it fails:
/// four times what the plan expects, which leaves a file's busiest scenes
/// room over its average
pub(super) const MOST_HELD_BYTES: u64 = 4 * HELD_BUDGET;

/// The bytes a second of a track whose rate nothing tells: a UHD Blu-ray's
/// at its most
const UNTOLD_BYTES_A_SECOND: f64 = 12_500_000.0;

/// The most bytes a second a subtitle track that states no size is counted
/// for: a megabit, which is several times what a track of pictures takes.
/// At its file's rate, a shift of the subtitles of a film without
/// statistics by a few minutes would take a second read of the film
const UNTOLD_SUBTITLE_BYTES_A_SECOND: f64 = 125_000.0;

/// A length in seconds that a rate can be counted by
fn seconds(secs: Option<f64>) -> Option<f64> {
    secs.filter(|secs| secs.is_finite() && *secs > 0.0)
}

/// How many bytes a second of its file `track` takes, by its size and its
/// length. `None` for a track that states no size
fn bytes_a_second(probe: &MediaInfo, track: &TrackCommon) -> Option<f64> {
    let lasts = seconds(track.duration_secs).or(seconds(probe.container.duration_secs));
    let sized = probe.track_size(track).zip(lasts);

    sized.map(|(bytes, secs)| bytes as f64 / secs)
}

/// How many bytes a second the file of `probe` takes
fn bytes_a_second_of_file(probe: &MediaInfo) -> f64 {
    let container = &probe.container;
    let sized = container.size_bytes.zip(seconds(container.duration_secs));

    sized.map_or(UNTOLD_BYTES_A_SECOND, |(bytes, secs)| bytes as f64 / secs)
}

/// Says which of `tracks`, the kept tracks of one file, the mux reads by
/// themselves. `rates` holds the bytes a second of each that states its
/// size, and `of_file` the bytes a second of the file.
///
/// The one read of a file gives its tracks in the file's order, and the
/// mux holds a shifted track's packets, or the others', until their turn
/// comes. A track waits for as long as it is moved later than the track
/// that is moved the earliest. So a shift of an audio track by a second
/// holds a second of the film, and one by ten minutes would hold ten.
///
/// A stretched track drifts from where its file has it for as long as the
/// file runs, so it is always read by itself. So is the track that is
/// shifted the furthest, while the others would wait for more than
/// `HELD_BUDGET` bytes.
///
/// The tracks that state no size take what the others leave of their
/// file's rate between them. They are counted once, for as long as the
/// one of them waits that waits the longest: counted at the file's rate
/// each, the subtitles of a film without statistics would be read by
/// themselves for a shift of a few seconds
fn read_far_synced_tracks_alone(
    tracks: &mut [&mut MuxedTrack],
    rates: &[Option<f64>],
    of_file: f64,
) {
    for track in tracks.iter_mut() {
        track.alone = track.sync.is_some_and(|sync| sync.stretch.is_some());
    }

    let stated: f64 = rates.iter().flatten().sum();
    let of_the_rest = (of_file - stated).max(0.0);
    let shift_ms = |track: &MuxedTrack| track.sync.map_or(0, |sync| sync.shift_ms);
    loop {
        let shared = || tracks.iter().zip(rates).filter(|(track, _)| !track.alone);
        let Some(earliest) = shared().map(|(track, _)| shift_ms(track)).min() else {
            return;
        };
        let waits = |track: &MuxedTrack| (shift_ms(track) - earliest) as f64 / 1000.0;
        let of_sized: f64 = shared()
            .filter_map(|(track, rate)| Some(waits(track) * (*rate)?))
            .sum();
        let unsized_wait = shared()
            .filter(|(_, rate)| rate.is_none())
            .map(|(track, _)| waits(track))
            .fold(0.0, f64::max);
        let held = of_sized + unsized_wait * of_the_rest;
        if held <= HELD_BUDGET as f64 {
            return;
        }

        let shifted = shared().filter(|(track, _)| track.sync.is_some());
        let furthest = shifted.max_by_key(|(track, _)| shift_ms(track).unsigned_abs());
        let Some(sync) = furthest.map(|(track, _)| track.sync) else {
            return;
        };
        for track in tracks.iter_mut().filter(|track| track.sync == sync) {
            track.alone = true;
        }
    }
}

/// The correction the mux of `spec` makes of the times of `track`. `None`
/// for a track that keeps its times, as one does whose sync moves nothing
fn sync_of(spec: &RemuxSpec, track: TrackRef) -> Option<TrackSync> {
    let sync = spec.transform(track).and_then(Intents::sync);

    sync.filter(|sync| !sync.asks_nothing())
}

/// The tracks whose extraction the mux of `spec` writes itself, each with
/// the path of its file: a kept track whose times the mux corrects, whose
/// frames it converts, or whose picture it encodes, where remuxkit writes
/// the file of its codec. The file then holds the times and the frames the
/// output has. ffmpeg writes the file of a sound encode beside the stream
/// it encodes for the mux. A bake whose frames the mux does not change
/// writes the file itself. An extraction of any other track is a read of
/// its source, whose bytes are the same either way. Empty where the muxer
/// does not write the output
pub(crate) fn tapped(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<(TrackRef, PathBuf)> {
    if !muxes(spec, probes) {
        return Vec::new();
    }

    let tapped = spec.extracts.iter().filter_map(|extraction| {
        let Extraction::Track { track, path } = extraction else {
            return None;
        };
        let kept = spec.tracks.iter().any(|t| t.track_ref() == *track);
        let probe = probes.get(track.source)?;
        let (_, common) = probe.track(track.id)?;
        let in_process = output_codec_id(spec, *track, common).and_then(route);
        let made_by_the_mux = match spec.transform(*track).and_then(Intents::encode) {
            Some(Encode::Video(_)) if mux_bakes::bakes(spec, probes, *track) => {
                mux_bakes::bake_changed_by_a_pass(spec, probe, *track)
            }
            Some(Encode::Video(_)) => true,
            Some(Encode::Audio(_)) => false,
            None => sync_of(spec, *track).is_some() || converts(spec, probes, *track),
        };
        let written = kept && made_by_the_mux;

        (written && in_process == Some(Route::InProcess)).then(|| (*track, path.clone()))
    });

    tapped.collect()
}

/// A TrackUID that `taken` does not hold: drawn at random, or the lowest
/// number that is free where the system gives no random bytes
fn draw_uid(taken: &dyn Fn(u64) -> bool) -> u64 {
    for _ in 0..64 {
        match getrandom::u64() {
            Ok(uid) if uid != 0 && !taken(uid) => return uid,
            Ok(_) => {}
            Err(_) => break,
        }
    }

    (1..).find(|uid| !taken(*uid)).unwrap_or(u64::MAX)
}

/// The tracks the output of `spec` keeps, in its order, each with the UID
/// the output gives it. A track keeps its UID. One without a UID, or with
/// the UID of an earlier track of the output, gets one drawn here, so that
/// verify knows which to expect. So does an extra's track that has the UID
/// of a track of the input the output drops.
///
/// An encoded track is read from the source of its encode, after the files,
/// by its place in the encode's stream (`fed_tracks`). One that takes its
/// fed track's place keeps that track's UID. A derived track gets one
/// drawn. A baked track is read from the stream of its bake, after the
/// encodes (`mux_bakes::baked_tracks`), and keeps its track's UID
fn tracks(spec: &RemuxSpec, context: &PlanContext) -> Vec<MuxedTrack> {
    let probes = &context.sources;
    let mut entries = header_edits::entry_edits(&changes(spec, context));
    let tapped = tapped(spec, probes);
    let fed = mux_encodes::fed_tracks(spec, probes);
    let baked_tracks = mux_bakes::baked_tracks(spec, probes);
    let files = spec.sources().count();
    // the source of the encode of `track`, by its place among the sources
    // of the mux
    let encoded_from = |track: TrackRef| {
        let encoded = spec.transform(track).and_then(Intents::encode).is_some();
        let at = fed.iter().position(|fed| *fed == track.base());

        at.filter(|_| encoded).map(|at| files + at)
    };
    let baked_from = |track: TrackRef| {
        let at = baked_tracks.iter().position(|baked| *baked == track);
        at.map(|at| files + fed.len() + at)
    };
    // a drawn UID is no track's of any source, kept or not: a tag or a
    // chapter of a source names its tracks by theirs
    let of_sources: HashSet<u64> = (probes.iter())
        .flat_map(|probe| probe.tracks.iter())
        .filter_map(|track| track.common()?.uid)
        .collect();
    let mut given: HashSet<u64> = HashSet::new();
    // each UID that names a kept track of a source, with the source
    let mut naming: HashSet<(usize, u64)> = HashSet::new();
    // the input's chapters keep the ChapterTrackUID of a track the output
    // drops. An extra's track that kept such a UID would be the one those
    // chapters name
    let kept_of_input: HashSet<u64> = (spec.tracks.iter())
        .map(|selection| selection.track_ref())
        .filter(|track| track.source == 0)
        .map(|track| track.id)
        .collect();
    let dropped_of_input: HashSet<u64> = (probes.first().into_iter())
        .flat_map(|probe| probe.tracks.iter())
        .filter_map(|track| track.common())
        .filter(|common| !kept_of_input.contains(&u64::from(common.index)))
        .filter_map(|common| common.uid)
        .collect();

    let mut tracks = Vec::with_capacity(spec.tracks.len());
    let mut rates = Vec::with_capacity(spec.tracks.len());
    for selection in &spec.tracks {
        let track = selection.track_ref();
        let Some(probe) = probes.get(track.source) else {
            continue;
        };
        let Some((kind, common)) = probe.track(selection.id) else {
            continue;
        };
        if left_out_of_the_output(spec, probe, track).is_some() {
            continue;
        }
        let encoded = encoded_from(track);
        let baked = baked_from(track);
        let place = match (encoded, baked) {
            (Some(source), _) => Some((source, mux_encodes::place_in_its_encode(spec, track))),
            (None, Some(source)) => Some((source, BAKED_TRACK_NUMBER)),
            (None, None) => number_in_its_file(probe, common).map(|number| (track.source, number)),
        };
        let Some((source, number)) = place else {
            continue;
        };
        let of_untold_subtitles = || {
            let most = UNTOLD_SUBTITLE_BYTES_A_SECOND.min(bytes_a_second_of_file(probe));
            (kind == TrackKind::Subtitle).then_some(most)
        };
        rates.push(bytes_a_second(probe, common).or_else(of_untold_subtitles));

        // what a file names a track by is the UID of the first kept track
        // that has it. A UID of 0 is none (RFC 9559, 5.1.4.1.2). A derived
        // track is none of its file's
        let named = common.uid.filter(|uid| *uid != 0 && !track.is_derived());
        let named = named.filter(|uid| naming.insert((track.source, *uid)));
        let of_a_dropped_track = |uid: &u64| track.source > 0 && dropped_of_input.contains(uid);
        let own = named.filter(|uid| !given.contains(uid) && !of_a_dropped_track(uid));
        let uid = own
            .unwrap_or_else(|| draw_uid(&|uid| given.contains(&uid) || of_sources.contains(&uid)));
        given.insert(uid);
        let tap = tapped.iter().find(|(tapped, _)| *tapped == track);
        // the changes tell a class's default tracks from the input's own.
        // An extra's track that is one in its file, and is none in the
        // output, is no change by that count. Each flag the spec sets
        // against the track's own is an edit of its entry all the same
        let mut entry = entries.remove(&track).unwrap_or_default();
        // the entry the MP4 reader makes of a track states no flag, so
        // each of the track's reads as its default there: a default track
        // that is nothing else. So does the entry of a track of ffmpeg's
        // pipe, of a bare ADTS file, of a bare H.264 or HEVC stream and of
        // an IVF file
        let states_no_flag = probe.container.is_mp4() || says_of_no_track(probe);
        // the entry of a derived track's encode has the flags of its
        // baseline: no default track, and the rest of its fed track's
        let flagged = kept_values(track, common);
        for flag in TrackFlag::ALL {
            let unset_default = flag == TrackFlag::Default && default_unless_set(probe, track);
            let own = flag.of(&flagged) || unset_default;
            let wanted = selection.flag(flag).unwrap_or(own);
            let in_its_entry = match states_no_flag {
                true => flag == TrackFlag::Default,
                false => flag.of(&flagged),
            };
            if wanted != in_its_entry {
                entry.flags.insert(flag.into(), wanted);
            }
        }
        // an MP4 file's track whose entry states no language states the
        // language the probe gives the track, which the plan shows and
        // verify expects. The MP4 reader's entry has none for a Macintosh
        // language code. So does an encode or a bake of the track
        let remade = encoded.is_some() || baked.is_some();
        let unstated = common.reader_facts().is_none_or(|f| !f.language_stated);
        if (remade || unstated) && probe.container.is_mp4() && entry.language.is_none() {
            let own = (flagged.language_ietf.as_deref()).or(flagged.language.as_deref());
            let tag = own.and_then(|own| LanguageTag::parse(own).ok());
            entry.language = tag.map(|tag| (&tag).into());
        }
        tracks.push(MuxedTrack {
            source,
            number,
            label: track.to_string(),
            uid,
            named,
            entry,
            sync: sync_of(spec, track),
            alone: false,
            tap: tap.map(|(_, path)| path.clone()),
            conversion: None,
        });
    }

    for (source, probe) in probes.iter().enumerate() {
        let of_source = tracks.iter_mut().zip(&rates);
        let (mut of_source, rates): (Vec<&mut MuxedTrack>, Vec<Option<f64>>) = of_source
            .filter(|(track, _)| track.source == source)
            .map(|(track, rate)| (track, *rate))
            .unzip();
        read_far_synced_tracks_alone(&mut of_source, &rates, bytes_a_second_of_file(probe));
    }

    tracks
}

/// Adds to `graph` the mux of the sources of `spec` into `output`.
/// `converted` holds the conversion of each kept track that the mux
/// converts (`converts`), or reads metadata out of
/// (`reads_metadata_out_as_it_writes`). `encode_passes` holds the carry or
/// the GPU encode's patch of each video track whose encode the mux runs
/// and that has one. `baked` holds the bake of each track whose bake's stream
/// the mux reads (`mux_bakes::baked_tracks`)
pub(crate) fn add(
    graph: &mut Graph,
    spec: &RemuxSpec,
    context: &PlanContext,
    converted: Vec<(TrackRef, Conversion)>,
    encode_passes: Vec<(TrackRef, EncodePass)>,
    baked: Vec<(TrackRef, Baking)>,
    output: &Path,
) {
    let fed = mux_encodes::fed_tracks(spec, &context.sources);
    let mut tracks = tracks(spec, context);
    // each converted track by its number in its file
    for (track, conversion) in converted {
        let Some(probe) = context.sources.get(track.source) else {
            continue;
        };
        let number = probe
            .track(track.id)
            .and_then(|(_, common)| number_in_its_file(probe, common));
        let of_track =
            |kept: &&mut MuxedTrack| kept.source == track.source && Some(kept.number) == number;
        if let Some(kept) = tracks.iter_mut().find(of_track) {
            kept.conversion = Some(conversion);
        }
    }
    // the input, and each extra a kept track is read from or a track is fed
    // to an encode from. A bake's track is read for its carry and its move
    let read = |source: &usize| {
        let kept = tracks.iter().any(|t| t.source == *source);
        let of_a_bake = baked.iter().any(|(t, _)| t.source == *source);
        *source == 0 || kept || of_a_bake || fed.iter().any(|t| t.source == *source)
    };
    let sources = spec
        .sources()
        .enumerate()
        .filter(|(source, _)| read(source));
    let mut reads: Vec<PathBuf> = sources.map(|(_, path)| path.to_owned()).collect();
    reads.extend(spec.attached_files().map(|(path, _)| path.to_owned()));
    let attached = spec.attached_files().map(|(path, name)| AddedAttachment {
        path: path.to_owned(),
        name: attachment_name(path, name),
    });
    // the file of each track the mux also writes by itself
    let mut writes = vec![output.to_owned()];
    // the metadata files each conversion writes into the frames, and those
    // it writes of them
    for conversion in tracks.iter().filter_map(|track| track.conversion.as_ref()) {
        let taken = [&conversion.rpu_in, &conversion.hdr10plus_in];
        reads.extend(taken.into_iter().flatten().cloned());
        let made = [&conversion.rpu_out, &conversion.hdr10plus_out];
        writes.extend(made.into_iter().flatten().cloned());
    }
    // the metadata files each carry writes into the encoded frames, and
    // those it writes of them
    for (taken, made) in encode_passes.iter().map(|(_, pass)| pass.metadata_files()) {
        reads.extend(taken.into_iter().flatten().cloned());
        writes.extend(made.into_iter().flatten().cloned());
    }
    // the stream and the times each bake wrote, and its carry's files
    let (of_bakes, made_of_bakes) = mux_bakes::files_of_bakes(&baked);
    reads.extend(of_bakes);
    writes.extend(made_of_bakes);

    let by_ffmpeg = mux_encodes::extracted_by_ffmpeg(spec, &fed);
    writes.extend(by_ffmpeg.map(Path::to_owned));
    for (track, path) in tapped(spec, &context.sources) {
        let probed = context.sources.get(track.source);
        let common = probed.and_then(|probe| probe.track(track.id));
        let codec_id = common.and_then(|(_, common)| output_codec_id(spec, track, common));
        writes.extend(files_written(&path, codec_id));
    }

    let kind_of = |(source, path): (usize, &Path)| match context.sources.get(source) {
        Some(probe) if piped::carries_file(probe) => {
            Source::Remuxed(Box::new(piped::remuxing(spec, probe, source, path, &fed)))
        }
        Some(probe) if probe.container.is_mp4() => Source::Mp4(path.to_owned()),
        Some(probe) if adts::reads_file(probe) => Source::Adts(path.to_owned()),
        Some(probe) if bare_h264::reads_file(probe) => Source::BareH264(path.to_owned()),
        Some(probe) if bare_hevc::reads_file(probe) => {
            Source::BareHevc(bare_hevc::bare_hevc(probe, path))
        }
        Some(probe) if ivf::reads_file(probe) => ivf::ivf_source(probe, context, path),
        _ => Source::Matroska(path.to_owned()),
    };
    let mut sources: Vec<Source> = spec.sources().enumerate().map(kind_of).collect();
    // the scratch file ffmpeg writes a transport stream's kept or fed AAC
    // into, which the mux writes and removes
    for (source, file) in sources.iter_mut().enumerate() {
        let probe = context.sources.get(source);
        let read = piped::read_of_file(spec, source, &fed);
        if let (Source::Remuxed(remuxing), Some(probe)) = (file, probe)
            && adts::written_through_scratch(probe, &read)
        {
            let scratch = graph.scratch_path(&format!("{source}.mkv"));
            writes.push(scratch.clone());
            remuxing.scratch = Some(scratch);
        }
    }
    // the copy of a text file that ffmpeg reads in place of the file, which
    // the mux writes and removes
    for (source, file) in sources.iter_mut().enumerate() {
        let probe = context.sources.get(source);
        if let (Source::Remuxed(remuxing), Some(probe)) = (file, probe)
            && let Some(copy) = piped_rewritten_text::text_copy_of(probe, source, graph)
        {
            writes.push(copy.path.clone());
            remuxing.text_copy = Some(copy);
        }
    }
    let encodings = mux_encodes::encodings(spec, context, &fed, &encode_passes);
    sources.extend(encodings.into_iter().map(|e| Source::Encoded(Box::new(e))));
    sources.extend(mux_bakes::baked_sources(spec, &context.sources, baked));
    let mux = Mux {
        sources,
        output: output.to_owned(),
        webm: wants_webm(spec.target()),
        tracks,
        title: header_edits::title_edit(&changes(spec, context)),
        chapters: muxed_chapters(spec, context),
        attached: attached.collect(),
        kept_attachments: spec.kept_attachments().collect(),
        most_held_bytes: MOST_HELD_BYTES,
    };
    graph.add(Node {
        step: Step::Mux(Box::new(mux)),
        reads,
        writes,
        rewrites: None,
    });
}

/// What the mux of `spec` writes of chapters. A chapter file's chapters
/// travel with the job as they were read
fn muxed_chapters(spec: &RemuxSpec, context: &PlanContext) -> MuxedChapters {
    let none = SourceChapters::None;
    let input = context.sources.first();
    let of_input = input.map_or(&none, |input| &input.chapters);
    match (spec.chapters).of_output(of_input, &context.chapter_files) {
        OutputChapters::OfInput => MuxedChapters::Keep,
        OutputChapters::None => MuxedChapters::Drop,
        OutputChapters::Rows(rows) => MuxedChapters::List(rows.to_vec()),
        OutputChapters::OfFile(file) => MuxedChapters::Element(file.chapters.clone()),
    }
}

/// The TrackUID the plan gives a track of the output whose UID the source
/// does not show, by the track's place in the output, where a mux among
/// `steps` writes the output `output`. That is a drawn UID, and the UID of
/// an encoded or a baked track. Verify expects each. A mux of another file
/// writes a bake's stream into scratch
pub(crate) fn planned_uids<'a>(
    mut steps: impl Iterator<Item = &'a Step>,
    output: &Path,
) -> Vec<(usize, u64)> {
    let mux = steps.find_map(|step| match step {
        Step::Mux(mux) if mux.output == output => Some(mux),
        _ => None,
    });
    let Some(mux) = mux else {
        return Vec::new();
    };
    let remade = |track: &MuxedTrack| {
        let source = mux.sources.get(track.source);
        matches!(source, Some(Source::Encoded(_) | Source::Baked(_)))
    };
    let planned = mux.tracks.iter().enumerate();
    let planned = planned.filter(|(_, track)| track.drawn() || remade(track));

    planned.map(|(place, track)| (place, track.uid)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::SampleCountMismatch;
    use crate::ops::compile;
    use crate::ops::graph::anchor;
    use crate::probe::{Mp4Answer, Mp4Facts, Uncarried};
    use crate::spec::{
        AudioCodec, AudioEncode, AudioIntents, ChapterPlan, ChapterRow, DolbyVision, DvTarget,
        Edit, Intents, TrackSelection, TrackSync, TrackTransform, VideoIntents,
    };
    use crate::testing::{
        audio, dolby_vision_7, info, matroska_info, mp4_extraction_facts, numbered_chapters,
        plan_context, subtitle, video,
    };

    /// A video, two audio tracks and a subtitle track, numbered 1 to 4 with
    /// the UIDs 101 to 104
    fn film() -> MediaInfo {
        matroska_info(vec![dolby_vision_7(0), audio(1), audio(2), subtitle(3)])
    }

    fn synced(track: TrackRef) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Audio(AudioIntents {
                sync: Some(TrackSync {
                    shift_ms: 40,
                    stretch: None,
                }),
                encode: None,
            }),
        }
    }

    fn to_profile_81(track: TrackRef) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        }
    }

    /// The muxer writes a new Matroska file of the tracks of Matroska
    /// files, as they are, with their times corrected, with a video track
    /// converted, or encoded. Whatever else a job asks for keeps the route
    /// it has
    #[test]
    fn the_muxer_takes_a_new_matroska_file_of_matroska_tracks_as_they_are_synced_or_converted() {
        let probe = film();
        let plain = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let edited = |edit: &dyn Fn(&mut RemuxSpec)| {
            let mut spec = plain.clone();
            edit(&mut spec);
            spec
        };
        let taken = |spec: &RemuxSpec, probes: &[MediaInfo]| muxes(spec, probes);
        let probes = [probe.clone()];

        assert!(taken(&plain, &probes));
        let reordered = edited(&|s| {
            s.tracks.reverse();
            s.tracks.pop();
            s.title = Edit::Set("Film".to_owned());
            s.chapters = ChapterPlan::Drop;
        });
        assert!(taken(&reordered, &probes), "drops, an order and edits");
        // a pass over a dropped track writes nothing into the file
        let dropped = edited(&|s| {
            s.tracks.remove(0);
            s.transforms.push(to_profile_81(TrackRef::input(0)));
        });
        assert!(taken(&dropped, &probes), "a transform of a dropped track");

        let webm = edited(&|s| s.destination = Destination::new_file("out.webm"));
        assert!(taken(&webm, &probes), "a WebM output");
        let in_place = edited(&|s| s.destination = Destination::InPlace);
        assert!(!taken(&in_place, &probes), "an edit in place");
        let sync = edited(&|s| s.transforms.push(synced(TrackRef::input(1))));
        assert!(taken(&sync, &probes), "a synced track");
        let converted = edited(&|s| s.transforms.push(to_profile_81(TrackRef::input(0))));
        assert!(taken(&converted, &probes), "a converted track");
        // ffmpeg encodes the track, and the mux syncs what it returns
        let synced_encode = edited(&|s| {
            let mut transform = synced(TrackRef::input(1));
            if let Intents::Audio(audio) = &mut transform.intents {
                audio.encode = Some(AudioEncode {
                    codec: AudioCodec::Flac,
                    bitrate_kbps: None,
                    downmix: None,
                });
            }
            s.transforms.push(transform);
        });
        assert!(taken(&synced_encode, &probes), "a synced and encoded track");

        let borrowing = |extra: &MediaInfo| {
            edited(&|s| {
                s.extras.push("extra.mka".into());
                let track = TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap();
                s.tracks.push(track);
            })
        };
        let extra = matroska_info(vec![audio(0)]);
        let with_extra = [probe.clone(), extra.clone()];
        assert!(
            taken(&borrowing(&extra), &with_extra),
            "a track of an extra"
        );
        let synced_extra = {
            let mut spec = borrowing(&extra);
            spec.transforms.push(synced(TrackRef::new(1, 0)));
            spec
        };
        assert!(
            taken(&synced_extra, &with_extra),
            "a synced track of an extra"
        );
        // the muxer takes no track of a file of no format it knows
        let bare = info(vec![audio(0)]);
        let with_bare = [probe.clone(), bare.clone()];
        assert!(
            !taken(&borrowing(&bare), &with_bare),
            "a track of a bare stream"
        );

        let mut mp4 = film();
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        assert!(!taken(&plain, &[mp4]), "an MP4 input");
        // the muxer takes a track by its entry's TrackNumber
        let mut unnumbered = film();
        unnumbered.tracks[2].common_mut().unwrap().number = None;
        assert!(!taken(&plain, &[unnumbered]), "a track without an entry");
    }

    /// A track keeps its UID. One without a UID, or with the UID of an
    /// earlier track of the output, gets one drawn: not 0, and no track's
    /// of the input, since the input's tags and chapters name its tracks
    /// by theirs
    #[test]
    fn a_track_keeps_its_uid_and_one_that_cannot_gets_one_drawn() {
        let mut probe = matroska_info(vec![video(0), audio(1), audio(2), subtitle(3)]);
        probe.tracks[1].common_mut().unwrap().uid = None;
        probe.tracks[2].common_mut().unwrap().uid = Some(0);
        probe.tracks[3].common_mut().unwrap().uid = Some(101);
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");

        let tracks = tracks(&spec, &plan_context(&probe));
        let numbers: Vec<u64> = tracks.iter().map(|track| track.number).collect();
        assert_eq!(numbers, [1, 2, 3, 4]);
        let drawn: Vec<bool> = tracks.iter().map(MuxedTrack::drawn).collect();
        assert_eq!(drawn, [false, true, true, true]);
        assert_eq!(tracks[0].uid, 101);
        let uids: HashSet<u64> = tracks.iter().map(|track| track.uid).collect();
        assert_eq!(uids.len(), 4, "each track has a UID of its own");
        assert!(!uids.contains(&0));

        // the second of two tracks with one UID keeps it once the first
        // is dropped
        let mut alone = spec.clone();
        alone.tracks.remove(0);
        let tracks = super::tracks(&alone, &plan_context(&probe));
        assert_eq!((tracks[2].uid, tracks[2].drawn()), (101, false));
    }

    /// A TrackUID is one track's in a file (RFC 9559, 5.1.4.1.2). Of two
    /// kept tracks of two files that have one UID, the first in the output
    /// keeps it and the other gets one drawn, which is no track's of
    /// either file. Each is still named by its own UID in its own file
    #[test]
    fn of_two_files_tracks_with_one_uid_the_later_in_the_output_gets_one_drawn() {
        let probe = film();
        // the extra's track has the UID of the input's video track
        let extra = matroska_info(vec![audio(0)]);
        let context = PlanContext {
            sources: vec![probe.clone(), extra.clone()],
            ..plan_context(&probe)
        };
        let borrowed = TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap();
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extras.push("extra.mka".into());
        spec.tracks.push(borrowed.clone());

        let planned = tracks(&spec, &context);
        let (video, of_extra) = (&planned[0], &planned[4]);
        assert_eq!((video.uid, video.drawn()), (101, false));
        assert!(of_extra.drawn());
        assert_eq!(of_extra.named, Some(101));
        assert!(![0, 101, 102, 103, 104].contains(&of_extra.uid));

        // the extra's track ahead of the input's in the output
        spec.tracks.rotate_right(1);
        let planned = tracks(&spec, &context);
        let (of_extra, video) = (&planned[0], &planned[1]);
        assert_eq!((of_extra.source, of_extra.uid), (1, 101));
        assert!(!of_extra.drawn());
        assert!(video.drawn());
        assert_eq!((video.source, video.named), (0, Some(101)));
        assert!(![0, 101, 102, 103, 104].contains(&video.uid));
    }

    /// The input's chapters may list the tracks a chapter is for, by their
    /// UIDs, and a ChapterTrack of a dropped track stays as it is. An
    /// extra's track with that UID would come to be the one the chapter
    /// names, so it gets a UID drawn. A TagTrackUID or a ChapterTrackUID
    /// names the track of its own file (RFC 9559, 5.1.8.1.1.3, 5.1.7.1.4.9)
    #[test]
    fn an_extras_track_does_not_keep_the_uid_of_a_dropped_track_of_the_input() {
        let probe = film();
        let extra = matroska_info(vec![audio(0)]);
        let context = PlanContext {
            sources: vec![probe.clone(), extra.clone()],
            ..plan_context(&probe)
        };
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extras.push("extra.mka".into());
        // the input's video track, which has the UID 101, is dropped
        spec.tracks.remove(0);
        let borrowed = TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap();
        spec.tracks.push(borrowed);

        let planned = tracks(&spec, &context);
        let of_extra = planned.last().unwrap();
        assert_eq!((of_extra.source, of_extra.named), (1, Some(101)));
        assert!(of_extra.drawn());
        assert!(![0, 101, 102, 103, 104].contains(&of_extra.uid));

        // an input's track keeps the UID of a dropped track of an extra:
        // nothing of an extra comes along that names a track it does not
        // give
        let two_dubs = matroska_info(vec![audio(0), audio(1)]);
        let context = PlanContext {
            sources: vec![probe.clone(), two_dubs.clone()],
            ..plan_context(&probe)
        };
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extras.push("extra.mka".into());
        let second = TrackSelection::keeping_from(1, &two_dubs.tracks[1]).unwrap();
        spec.tracks.push(second);
        let planned = tracks(&spec, &context);
        assert_eq!((planned[0].uid, planned[0].drawn()), (101, false));
    }

    /// A file has one default track of a class where the user picks one.
    /// An extra's track that is the default in its own file, and is not
    /// in the output, has the flag cleared in its entry: the spec says so,
    /// and verify holds the output to the spec
    #[test]
    fn an_extras_track_takes_the_flags_the_spec_gives_it() {
        let probe = film();
        let mut extra = matroska_info(vec![audio(0)]);
        extra.tracks[0].common_mut().unwrap().default = true;
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extras.push("extra.mka".into());
        let mut borrowed = TrackSelection::keeping_from(1, &extra.tracks[0]).unwrap();
        borrowed.default = Some(false);
        spec.tracks.push(borrowed);
        let context = PlanContext {
            sources: vec![probe, extra],
            ..plan_context(&film())
        };

        let tracks = tracks(&spec, &context);
        let of_extra = tracks.last().unwrap();
        assert_eq!((of_extra.source, of_extra.label.as_str()), (1, "A0"));
        let flags: Vec<(muxkit::TrackFlag, bool)> =
            (of_extra.entry.flags.iter().map(|(flag, set)| (*flag, *set))).collect();
        assert_eq!(flags, [(muxkit::TrackFlag::Default, false)]);
        // the input's own tracks keep the flags they have
        assert!(tracks[..4].iter().all(|track| track.entry.flags.is_empty()));
    }

    /// A shifted track shares the one read of its file while the mux has
    /// few bytes to hold for it: a track waits for as long as it is moved
    /// later than the earliest one. A stretched track, and one whose shift
    /// would hold more than a quarter of a gibibyte of the others, is read
    /// by itself
    #[test]
    fn a_stretched_or_a_far_shifted_track_is_read_by_itself() {
        // two hours of video at 10 MB a second, two audio tracks at 80 kB
        // a second, and subtitles
        let mut probe = film();
        probe.container.duration_secs = Some(7200.0);
        let sizes = [72_000_000_000u64, 576_000_000, 576_000_000, 50_000];
        for (track, size) in probe.tracks.iter_mut().zip(sizes) {
            track.common_mut().unwrap().size_bytes = Some(size);
        }
        let shifted = |id: u64, shift_ms: i64, stretch: Option<&str>| {
            let sync = Some(TrackSync {
                shift_ms,
                stretch: stretch.map(|ratio| ratio.parse().unwrap()),
            });
            let kind = probe.track(id).unwrap().0;
            TrackTransform {
                track: TrackRef::input(id),
                intents: Intents::of(kind).with_sync(sync),
            }
        };
        let alone = |transforms: Vec<TrackTransform>| -> Vec<bool> {
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
            spec.transforms = transforms;
            let tracks = tracks(&spec, &plan_context(&probe));
            tracks.iter().map(|track| track.alone).collect()
        };
        let shared = [false; 4];

        // 80 ms of the film wait for the audio
        assert_eq!(alone(vec![shifted(1, -80, None)]), shared);
        // ten minutes of subtitles wait, which are a few kB
        assert_eq!(alone(vec![shifted(3, 600_000, None)]), shared);
        // half an hour of an audio track waits, 144 MB
        assert_eq!(alone(vec![shifted(1, 1_800_000, None)]), shared);
        // two minutes of the film would wait for the audio, 1.2 GB
        assert_eq!(
            alone(vec![shifted(1, -120_000, None)]),
            [false, true, false, false]
        );
        // with the far one read by itself, the near one shares the read
        assert_eq!(
            alone(vec![shifted(1, -120_000, None), shifted(2, -80, None)]),
            [false, true, false, false]
        );
        assert_eq!(
            alone(vec![shifted(3, 250, Some("25/24"))]),
            [false, false, false, true]
        );
    }

    /// An extraction holds what the output holds. The mux corrects a synced
    /// track's times, so it writes that track's file itself, from the
    /// packets the output gets, and no read of the source writes it again.
    /// The file of a track whose times stay is a read of its source
    #[test]
    fn the_mux_writes_the_file_of_a_track_whose_times_it_corrects() {
        let mut probe = film();
        for (track, codec_id) in [(1, "A_AC3"), (3, "S_TEXT/UTF8")] {
            probe.tracks[track].common_mut().unwrap().codec_id = Some(codec_id.to_owned());
        }
        let probes = [probe.clone()];
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts = vec![
            Extraction::Track {
                track: TrackRef::input(3),
                path: "lines.srt".into(),
            },
            Extraction::Track {
                track: TrackRef::input(1),
                path: "audio.ac3".into(),
            },
        ];
        assert_eq!(tapped(&spec, &probes), []);

        let later = TrackSync {
            shift_ms: 250,
            stretch: None,
        };
        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(3),
            intents: Intents::of(probe.track(3).unwrap().0).with_sync(Some(later)),
        }];
        let lines = (TrackRef::input(3), PathBuf::from("lines.srt"));
        assert_eq!(tapped(&spec, &probes), [lines]);

        // what each step of the job writes of the tracks: the mux the
        // lines beside the output, and the read of the source the audio
        let steps_of = |spec: &RemuxSpec| {
            let graph = compile(spec, &plan_context(&probe), anchor(spec)).unwrap();
            let order = graph.order().unwrap().into_iter();
            let (mut by_the_mux, mut by_a_read) = (Vec::new(), Vec::new());
            for step in order.map(|ix| &graph[ix].step) {
                match step {
                    Step::Mux(mux) => {
                        let taps = mux.tracks.iter().map(|track| track.tap.clone());
                        by_the_mux = taps.collect();
                    }
                    Step::Extract(extraction) => {
                        let tracks = extraction.tracks.iter();
                        by_a_read.extend(tracks.map(|track| track.path.clone()));
                    }
                    _ => {}
                }
            }

            (by_the_mux, by_a_read)
        };
        let (by_the_mux, by_a_read) = steps_of(&spec);
        assert_eq!(
            by_the_mux,
            [None, None, None, Some(PathBuf::from("lines.srt"))]
        );
        assert_eq!(by_a_read, [PathBuf::from("audio.ac3")]);

        // a synced track the output drops is read from its source: nothing
        // corrects its times
        spec.tracks.pop();
        assert_eq!(tapped(&spec, &probes), []);
        let (by_the_mux, by_a_read) = steps_of(&spec);
        assert_eq!(by_the_mux, [None, None, None]);
        assert_eq!(by_a_read.len(), 2);
    }

    /// A file without statistics states no size of a track, and its tracks
    /// take its bytes between them. A shift that makes the others wait is
    /// counted once at the file's rate, not once for each track that waits
    #[test]
    fn the_tracks_of_a_file_without_sizes_wait_at_the_files_rate_between_them() {
        // two hours at 8 MB a second
        let mut probe = film();
        probe.container.duration_secs = Some(7200.0);
        probe.container.size_bytes = Some(57_600_000_000);
        for track in &mut probe.tracks {
            let common = track.common_mut().unwrap();
            (common.size_bytes, common.bit_rate) = (None, None);
        }
        let alone = |id: u64, shift_ms: i64| -> Vec<bool> {
            let sync = Some(TrackSync {
                shift_ms,
                stretch: None,
            });
            let kind = probe.track(id).unwrap().0;
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
            spec.transforms = vec![TrackTransform {
                track: TrackRef::input(id),
                intents: Intents::of(kind).with_sync(sync),
            }];
            let tracks = tracks(&spec, &plan_context(&probe));
            tracks.iter().map(|track| track.alone).collect()
        };

        // the other three tracks wait for 12 seconds: 96 MB of the file,
        // and 288 MB were each of them counted at the file's rate
        assert_eq!(alone(3, -12_000), [false; 4]);
        // a minute of the file is 480 MB
        assert_eq!(alone(3, -60_000), [false, false, false, true]);
        // the subtitles themselves wait. A megabit a second is the most
        // they are counted for, so ten minutes of them are 75 MB
        assert_eq!(alone(3, 600_000), [false; 4]);
        // an audio track that waits may be most of the file
        assert_eq!(alone(1, 12_000), [false; 4]);
        assert_eq!(alone(1, 60_000), [false, true, false, false]);
    }

    /// The mux fails once it holds four times what the plan expects it to
    #[test]
    fn the_mux_holds_four_times_what_the_plan_expects_at_the_most() {
        let probe = film();
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let context = plan_context(&probe);
        let graph = compile(&spec, &context, anchor(&spec)).unwrap();
        let muxes = graph.order().unwrap().into_iter();
        let bounds: Vec<u64> = muxes
            .filter_map(|ix| match &graph[ix].step {
                Step::Mux(mux) => Some(mux.most_held_bytes),
                _ => None,
            })
            .collect();
        assert_eq!(bounds, [4 * HELD_BUDGET]);
    }

    /// The probe of an MP4 file of a video and two audio tracks, each
    /// under its track_ID as its number. remuxkit's MP4 reader serves each
    fn mp4_film() -> MediaInfo {
        let mut probe = info(vec![video(0), audio(1), audio(2)]);
        probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        for track in &mut probe.tracks {
            let common = track.common_mut().unwrap();
            common.number = Some(u64::from(common.index) + 1);
            common.uid = None;
            common.mp4 = Some(mp4_extraction_facts(Mp4Answer::Served));
        }

        probe
    }

    /// The muxer takes each track of an MP4 file that remuxkit's MP4 reader
    /// serves, whatever its codec, as the input's or as an extra's. It does
    /// not take a file the reader does not read, a track the reader does not
    /// serve, or one whose tables disagree. Validate refuses such a job. The
    /// output leaves out a track the reader serves no block of, and a track
    /// of a kind it does not carry, and the muxer writes the rest
    #[test]
    fn the_muxer_takes_the_tracks_of_an_mp4_that_its_reader_serves() {
        let film = mp4_film();
        let spec = RemuxSpec::keeping_all(&film, "in.mp4", "out.mkv");
        let taken = |probe: &MediaInfo| muxes(&spec, std::slice::from_ref(probe));
        let with_facts = |change: &dyn Fn(&mut Mp4Facts)| {
            let mut probe = film.clone();
            change(probe.tracks[1].common_mut().unwrap().mp4.as_mut().unwrap());
            probe
        };
        for codec_id in [
            "A_TRUEHD",
            "A_PCM/INT/LIT",
            "A_PCM/FLOAT/IEEE",
            "V_MPEG4/ISO/AVC",
            "V_AV1",
            "V_MJPEG",
            "A_MS/ACM",
            "S_TEXT/UTF8",
        ] {
            let mut probe = film.clone();
            probe.tracks[1].common_mut().unwrap().codec_id = Some(codec_id.to_owned());
            assert!(taken(&probe), "{codec_id}");
        }

        let refused = Mp4Answer::Refused(Mp4Refusal::NoTrack);
        let disagreeing = SampleCountMismatch {
            sized: 3,
            timed: 2,
            chunked: 3,
        };
        type Change<'c> = &'c dyn Fn(&mut Mp4Facts);
        let not_taken: [(&str, Change); 2] = [
            ("the reader refuses it", &|facts| facts.extraction = refused),
            ("its tables disagree", &|facts| {
                facts.table_mismatch = Some(disagreeing)
            }),
        ];
        for (why, change) in not_taken {
            assert!(!taken(&with_facts(change)), "{why}");
        }

        type LeftOutBy<'c> = (&'c str, Change<'c>, LeftOut);
        let webvtt = Uncarried::WebVtt;
        let left_out: [LeftOutBy; 2] = [
            (
                "it has no block",
                &|facts| facts.first_block_nanos = None,
                LeftOut::NoSamples,
            ),
            (
                "it is WebVTT",
                &|facts| {
                    facts.extraction = refused;
                    facts.uncarried = Some(webvtt);
                },
                LeftOut::Uncarried(webvtt),
            ),
        ];
        for (why, change, reason) in left_out {
            let probe = with_facts(change);
            assert!(taken(&probe), "{why}");
            let left_out = left_out_of_the_output(&spec, &probe, TrackRef::input(1));
            assert_eq!(left_out, Some(reason), "{why}");
            let numbers: Vec<u64> = (tracks(&spec, &plan_context(&probe)).iter())
                .map(|track| track.number)
                .collect();
            assert_eq!(numbers, [1, 3], "{why}");
        }

        let mut unread = film.clone();
        unread.container.mp4_reader_failure = Some("the file has no moov box".to_owned());
        assert!(!taken(&unread));

        // an MP4 extra of a Matroska input, and a Matroska extra of an MP4
        let matroska = self::film();
        for (input, extra) in [(&matroska, &film), (&film, &matroska)] {
            let mut spec = RemuxSpec::keeping_all(input, "in", "out.mkv");
            spec.extras.push("extra".into());
            spec.tracks
                .push(TrackSelection::keeping_from(1, &extra.tracks[1]).unwrap());
            let probes = [input.clone(), extra.clone()];
            assert!(muxes(&spec, &probes));

            let context = PlanContext {
                sources: probes.to_vec(),
                ..plan_context(input)
            };
            let graph = compile(&spec, &context, anchor(&spec)).unwrap();
            let mut steps = graph.order().unwrap().into_iter();
            let kinds = steps.find_map(|ix| match &graph[ix].step {
                Step::Mux(mux) => Some(mux.sources.clone()),
                _ => None,
            });
            let of_mp4 = |probe: &MediaInfo, path: &str| match probe.container.is_mp4() {
                true => Source::Mp4(path.into()),
                false => Source::Matroska(path.into()),
            };
            assert_eq!(
                kinds.unwrap(),
                [of_mp4(input, "in"), of_mp4(extra, "extra")]
            );
        }
    }

    /// `mp4_film` as the probe gives a fragmented file: the reader's facts
    /// of each track apart, under its track_ID
    fn fragmented_mp4_film() -> MediaInfo {
        let mut probe = mp4_film();
        probe.container.mp4_fragmented = true;
        for track in &mut probe.tracks {
            let common = track.common_mut().unwrap();
            let track_id = common.number.take().unwrap() as u32;
            let facts = common.mp4.take().unwrap();
            common.fragmented = Some(crate::probe::FragmentedTrack {
                track_id,
                codec_id: None,
                facts,
            });
        }

        probe
    }

    /// The muxer takes the tracks of a fragmented MP4 file as it takes a
    /// flat file's: each that the reader serves, by its track_ID
    #[test]
    fn the_muxer_takes_a_fragmented_mp4_as_it_takes_a_flat_one() {
        let film = fragmented_mp4_film();
        let spec = RemuxSpec::keeping_all(&film, "in.mp4", "out.mkv");
        assert!(muxes(&spec, std::slice::from_ref(&film)));
        let tracks = super::tracks(&spec, &plan_context(&film));
        let numbers: Vec<u64> = tracks.iter().map(|track| track.number).collect();
        assert_eq!(numbers, [1, 2, 3]);

        // a track the reader does not serve keeps the job from the muxer
        let mut refused = film.clone();
        let facts = &mut refused.tracks[1].common_mut().unwrap().fragmented;
        let encrypted = Mp4Refusal::Track(crate::mp4::Refusal::Encrypted);
        facts.as_mut().unwrap().facts.extraction = Mp4Answer::Refused(encrypted);
        assert!(!muxes(&spec, std::slice::from_ref(&refused)));

        // the file as the probe gave it before the reader read fragments:
        // one that the reader did not read
        let mut before = film.clone();
        before.container.mp4_fragmented = false;
        before.container.mp4_reader_failure = Some("the reader read no fragments".to_owned());
        for track in &mut before.tracks {
            track.common_mut().unwrap().fragmented = None;
        }
        assert!(!muxes(&spec, std::slice::from_ref(&before)));

        // the mux feeds an encode of a fragmented file's track as the
        // reader reads it
        let mut encoded = spec.clone();
        encoded.transforms.push(TrackTransform {
            track: TrackRef::input(1),
            intents: Intents::Audio(AudioIntents {
                sync: None,
                encode: Some(AudioEncode {
                    codec: AudioCodec::Flac,
                    bitrate_kbps: None,
                    downmix: None,
                }),
            }),
        });
        assert!(muxes(&encoded, std::slice::from_ref(&film)));
        // by its track_ID, and every track of the mux names a source it has
        let graph = compile(&encoded, &plan_context(&film), anchor(&encoded)).unwrap();
        let mut steps = graph.order().unwrap().into_iter();
        let mux = steps
            .find_map(|ix| match &graph[ix].step {
                Step::Mux(mux) => Some(mux.clone()),
                _ => None,
            })
            .unwrap();
        let fed: Vec<(usize, u64)> = (mux.encodings())
            .map(|encoding| (encoding.fed_source, encoding.fed_number))
            .collect();
        assert_eq!(fed, [(0, 2)]);
        let sources = mux.sources.len();
        assert!(mux.tracks.iter().all(|track| track.source < sources));
    }

    /// A fragmented MP4 file's video, of static values, encoded on a GPU:
    /// the mux feeds it by its track_ID, and the encode takes the patch of
    /// the static values the GPU's stream lacks
    #[test]
    fn the_gpu_encode_of_a_fragmented_mp4s_video_is_patched_by_the_mux() {
        let mut film = fragmented_mp4_film();
        if let crate::probe::Track::Video(video) = &mut film.tracks[0] {
            video.hdr10 = Some(crate::static_hdr10::tests::P3_1000_PROBED);
        }
        let mut spec = RemuxSpec::keeping_all(&film, "in.mp4", "out.mkv");
        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                encode: Some(crate::testing::nvenc_encode()),
                ..VideoIntents::default()
            }),
        }];

        let graph = compile(&spec, &plan_context(&film), anchor(&spec)).unwrap();
        let mut steps = graph.order().unwrap().into_iter();
        let mux = steps
            .find_map(|ix| match &graph[ix].step {
                Step::Mux(mux) => Some(mux.clone()),
                _ => None,
            })
            .unwrap();
        let fed: Vec<_> = (mux.encodings())
            .map(|encoding| (encoding.fed_number, encoding.gpu_stream_patch.is_some()))
            .collect();
        assert_eq!(fed, [(1, true)]);
    }

    /// The entry remuxkit's MP4 reader makes of a track states no flag, so
    /// each flag reads as its default there: a default track, and nothing
    /// else. The plan sets each flag that the output has otherwise, whether
    /// the file has it so or the job asks for it. A drawn UID stands in for
    /// the one an MP4 track does not have
    #[test]
    fn the_plan_sets_each_flag_of_an_mp4_track_that_is_not_its_entrys_default() {
        let mut probe = mp4_film();
        // the second audio track: not a default track, and a commentary
        let common = probe.tracks[2].common_mut().unwrap();
        common.default = false;
        common.commentary = true;
        probe.tracks[0].common_mut().unwrap().default = true;
        probe.tracks[1].common_mut().unwrap().default = true;
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
        // the job makes the first audio track a forced one that is no default
        spec.tracks[1].forced = Some(true);
        spec.tracks[1].default = Some(false);

        let tracks = super::tracks(&spec, &plan_context(&probe));
        let flags: Vec<Vec<(muxkit::TrackFlag, bool)>> = (tracks.iter())
            .map(|track| {
                let mut flags: Vec<_> = track
                    .entry
                    .flags
                    .iter()
                    .map(|(f, set)| (*f, *set))
                    .collect();
                flags.sort_by_key(|(flag, _)| format!("{flag:?}"));
                flags
            })
            .collect();
        use muxkit::TrackFlag as Entry;
        assert_eq!(
            flags,
            [
                vec![],
                vec![(Entry::Default, false), (Entry::Forced, true)],
                vec![(Entry::Commentary, true), (Entry::Default, false)],
            ]
        );
        let numbers: Vec<u64> = tracks.iter().map(|track| track.number).collect();
        assert_eq!(numbers, [1, 2, 3]);
        assert!(tracks.iter().all(|track| track.drawn() && track.uid != 0));
    }

    /// The name of the output says which kind of file the mux writes: a
    /// WebM file for `.webm` in any case, and a Matroska file for the rest
    #[test]
    fn the_mux_of_a_webm_name_writes_a_webm_file() {
        let probe = film();
        let context = plan_context(&probe);
        let webm_of = |output: &str| -> Vec<bool> {
            let spec = RemuxSpec::keeping_all(&probe, "in.mkv", output);
            let graph = compile(&spec, &context, anchor(&spec)).unwrap();
            let steps = graph.order().unwrap().into_iter();
            steps
                .filter_map(|ix| match &graph[ix].step {
                    Step::Mux(mux) => Some(mux.webm),
                    _ => None,
                })
                .collect()
        };

        assert_eq!(webm_of("out.webm"), [true]);
        assert_eq!(webm_of("out.WebM"), [true]);
        assert_eq!(webm_of("out.mkv"), [false]);
        assert_eq!(webm_of("out.webm.mkv"), [false]);

        // the plan's debug print says which kind, on the line after the
        // tracks
        let lines_of = |output: &str| {
            let spec = RemuxSpec::keeping_all(&probe, "in.mkv", output);
            let graph = compile(&spec, &context, anchor(&spec)).unwrap();
            let mut muxes = graph.order().unwrap().into_iter();
            let mux = muxes.find_map(|ix| match &graph[ix].step {
                Step::Mux(mux) => Some(crate::ops::graph::mux_lines(mux)),
                _ => None,
            });
            mux.unwrap()
        };
        assert_eq!(
            lines_of("out.webm"),
            ["tracks 1 2 3 4", "as WebM, each track read by itself"]
        );
        assert_eq!(lines_of("out.mkv"), ["tracks 1 2 3 4"]);
    }

    #[test]
    fn the_mux_writes_a_plans_list_of_chapters_unless_it_states_the_inputs_own() {
        let mut probe = matroska_info(vec![video(0), audio(1)]);
        probe.chapters = numbered_chapters(2);
        let muxed = |plan: ChapterPlan| {
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
            spec.chapters = plan;
            let graph = compile(&spec, &plan_context(&probe), anchor(&spec)).unwrap();
            let steps = graph.order().unwrap().into_iter();
            let mut muxes = steps.filter_map(|ix| match &graph[ix].step {
                Step::Mux(mux) => Some(mux.chapters.clone()),
                _ => None,
            });

            muxes.next().unwrap()
        };
        let row = |uid: Option<u64>, secs: u64, name: &str| ChapterRow {
            uid,
            start: std::time::Duration::from_secs(secs),
            name: name.to_owned(),
        };

        assert_eq!(muxed(ChapterPlan::Keep), MuxedChapters::Keep);
        assert_eq!(muxed(ChapterPlan::Drop), MuxedChapters::Drop);
        assert_eq!(muxed(ChapterPlan::List(Vec::new())), MuxedChapters::Drop);

        let own = vec![
            row(Some(1), 0, "Chapter 01"),
            row(Some(2), 60, "Chapter 02"),
        ];
        assert_eq!(muxed(ChapterPlan::List(own)), MuxedChapters::Keep);

        let edited = vec![row(Some(1), 0, "Start"), row(None, 30, "New")];
        assert_eq!(
            muxed(ChapterPlan::List(edited.clone())),
            MuxedChapters::List(edited)
        );
    }

    /// A chapter file's chapters travel with the job as they were read,
    /// the UIDs the read drew among them
    #[test]
    fn the_mux_writes_the_chapters_a_plans_chapter_file_states() {
        let mut probe = matroska_info(vec![video(0), audio(1)]);
        probe.chapters = numbered_chapters(2);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.chapters = ChapterPlan::File("list.txt".into());
        let of_file = crate::testing::chapter_file(&[(0, "Start"), (90, "End")]);
        let context = PlanContext {
            chapter_files: [("list.txt".into(), Ok(of_file.clone()))].into(),
            ..plan_context(&probe)
        };

        let graph = compile(&spec, &context, anchor(&spec)).unwrap();
        let steps = graph.order().unwrap().into_iter();
        let mut muxes = steps.filter_map(|ix| match &graph[ix].step {
            Step::Mux(mux) => Some(mux.chapters.clone()),
            _ => None,
        });

        assert_eq!(muxes.next(), Some(MuxedChapters::Element(of_file.chapters)));
    }

    /// Verify expects the UID the plan drew for a track, at the track's
    /// place in the output
    #[test]
    fn verify_expects_each_uid_the_plan_drew() {
        let mut probe = matroska_info(vec![video(0), audio(1)]);
        probe.tracks[1].common_mut().unwrap().uid = None;
        let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let context = plan_context(&probe);
        let graph = compile(&spec, &context, anchor(&spec)).unwrap();
        let steps: Vec<&Step> = (graph.order().unwrap().into_iter())
            .map(|ix| &graph[ix].step)
            .collect();
        let [Step::Mux(mux)] = &steps[..] else {
            panic!("a plain remux is one step of the muxer");
        };
        let drawn = planned_uids(steps.iter().copied(), Path::new("out.mkv"));
        assert_eq!(drawn, [(1, mux.tracks[1].uid)]);
        let verified =
            |output: &MediaInfo| crate::ops::remux::verify(&spec, &context, output, &drawn);

        let mut output = probe.clone();
        output.tracks[1].common_mut().unwrap().uid = Some(drawn[0].1);
        assert_eq!(verified(&output), Vec::new());

        output.tracks[1].common_mut().unwrap().uid = Some(drawn[0].1 ^ 1);
        let found = verified(&output);
        let [divergence] = &found[..] else {
            panic!("one divergence, got {found:?}");
        };
        assert_eq!(
            (divergence.track, divergence.field.as_str()),
            (Some(1), "uid")
        );
        assert_eq!(divergence.expected, drawn[0].1.to_string());
    }
}
