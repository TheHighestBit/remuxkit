use super::mkvmerge_mislabels::{encoded_or_converted, taken_from_scratch};
use crate::backends::mkvmerge::nearest_signed;
use crate::mp4::{Move, lengthened_to_start_at_0};
use crate::probe::{ContainerInfo, MediaInfo, Mp4Facts, TrackCommon};
use crate::spec::{Destination, RemuxSpec, TrackRef};

/// The nanoseconds of a microsecond
const NANOS_PER_MICROSECOND: i64 = 1_000;

/// The nanoseconds of a second
const NANOS_PER_SECOND: f64 = 1e9;

/// How far mkvmerge moves the times of the tracks `spec` keeps from file
/// `source`, in nanoseconds. `probe` is the probe of the file.
///
/// mkvmerge keeps a Matroska file's times. It moves an MP4's and an
/// MPEG-TS's so that the earliest track it reads starts at 0. A job that
/// keeps no track of the file takes the move of all the file's tracks.
///
/// An MP4's tracks start where remuxkit's reader times them, after their
/// edit lists (`r_qtmp4.cpp:363-406`). The move counts the tracks of
/// `counted_tracks`. When the reader does not time one of them, the move
/// comes from ffprobe's starts, as an MPEG-TS's does. The move is then made
/// longer where it would leave a counted track the reader times before 0.
/// mkvmerge's move leaves no track it reads before 0. ffprobe's start of a
/// cut track hides the frames ahead of its edit.
///
/// mkvmerge also moves an MP4's first audio track earlier by the encoder
/// delay of the file's `iTunSMPB` (`r_qtmp4.cpp:409-415`). That delay
/// takes no part in the move
pub(crate) fn mkvmerge_move_nanos(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> i64 {
    if probe.container.is_matroska() {
        return 0;
    }

    let counted = counted_tracks(spec, probe, source);
    if let Some(moved) = mp4_reader_move(&counted, &probe.container) {
        return moved.nanos;
    }

    let by_ffprobe = ffprobe_move_of(&counted, &probe.container);
    let timed_starts = (counted.iter())
        .filter_map(|common| mp4_facts(common, &probe.container))
        .filter(|facts| facts.timed)
        .filter_map(|facts| facts.start_nanos);

    lengthened_to_start_at_0(by_ffprobe, timed_starts.min())
}

/// How far the output of `spec` moves the tracks it keeps of file `source`,
/// in nanoseconds. `probes` holds the probe of each file.
///
/// remuxkit's muxer moves the kept tracks of an MP4 file so that the
/// earliest of them starts at 0 on the reader's clocks. Its move counts
/// every kept track, also one mkvmerge does not read, and no track it reads
/// for an extraction alone (`Mux::numbers_in_the_move`). It stands where the
/// muxer writes the job and the reader's facts time every kept track of
/// the file. `mkvmerge_move_nanos` stands for any other job and file.
///
/// A job that writes no new file takes the move of the same job with a
/// new Matroska file of its kept tracks. So its extractions lie where a
/// remux puts the tracks
pub(crate) fn output_move_nanos(spec: &RemuxSpec, probes: &[MediaInfo], source: usize) -> i64 {
    let Some(probe) = probes.get(source) else {
        return 0;
    };
    let with_new_file;
    let spec = match &spec.destination {
        Destination::NewFile { .. } => spec,
        Destination::InPlace | Destination::Untouched => {
            with_new_file = RemuxSpec {
                destination: Destination::new_file(spec.input.with_extension("mkv")),
                ..spec.clone()
            };
            &with_new_file
        }
    };

    let kept: Vec<&TrackCommon> = (spec.tracks.iter())
        .filter(|t| t.source == source)
        .filter_map(|t| Some(probe.track(t.id)?.1))
        .collect();
    let muxed = !kept.is_empty() && super::mux::muxes(spec, probes);

    match mp4_reader_move(&kept, &probe.container).filter(|_| muxed) {
        Some(moved) => moved.nanos,
        None => mkvmerge_move_nanos(spec, probe, source),
    }
}

/// Whether `mkvmerge_move_nanos` of MP4 file `source` comes from ffprobe's
/// starts. It does when remuxkit's reader does not time a track the move
/// counts. `probe` is the probe of the file. `false` for a file of another
/// container.
///
/// The reader times every track the output relabels. So an untimed track
/// counts when mkvmerge reads it, or when the output encodes or converts
/// it (`encoded_or_converted`). `relabelled_codec_id` asks this of its
/// file, so this asks of no relabel
pub(crate) fn moves_by_ffprobe_starts(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> bool {
    let untimed = |&(track, common): &(TrackRef, &TrackCommon)| match common.mp4 {
        Some(facts) => {
            let counted =
                facts.unread_by_mkvmerge.is_none() || encoded_or_converted(spec, probe, track);
            !facts.timed && counted
        }
        None => true,
    };

    probe.container.is_mp4() && move_tracks(spec, probe, source).iter().any(untimed)
}

/// The move of `tracks`, tracks of a file in `container`, by ffprobe's
/// starts of them, in nanoseconds. The file's own start stands in when no
/// track has one
fn ffprobe_move_of(tracks: &[&TrackCommon], container: &ContainerInfo) -> i64 {
    let starts = tracks.iter().filter_map(|common| common.start_secs);
    let earliest = starts.reduce(f64::min).or(container.start_secs);

    -nanos_of_secs(earliest.unwrap_or(0.0))
}

/// Whether remuxkit's reader gives a start to every track of MP4 file
/// `source` that `spec` keeps and the move counts. `probe` is the probe of
/// the file. The move of those tracks is then the reader's. So is the move
/// of any of them. `false` for a file of another container, and when
/// `spec` keeps no track of the file
pub(crate) fn reader_starts_kept_tracks(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
) -> bool {
    let keeps = spec.tracks.iter().any(|t| t.source == source);
    let started = |common: &&TrackCommon| (common.mp4).is_some_and(|f| f.start_nanos.is_some());

    probe.container.is_mp4() && keeps && counted_tracks(spec, probe, source).iter().all(started)
}

/// The tracks of file `source` that the move of `spec` takes up, as
/// `probe`, the probe of the file, gives them: the tracks `spec` keeps, or
/// all the file's tracks when it keeps none
fn move_tracks<'a>(
    spec: &RemuxSpec,
    probe: &'a MediaInfo,
    source: usize,
) -> Vec<(TrackRef, &'a TrackCommon)> {
    let kept: Vec<(TrackRef, &TrackCommon)> = (spec.tracks.iter())
        .filter(|t| t.source == source)
        .filter_map(|t| Some((t.track_ref(), probe.track(t.id)?.1)))
        .collect();
    if !kept.is_empty() {
        return kept;
    }

    let all = probe.selectable().map(|(_, common)| {
        let track = TrackRef::new(source, u64::from(common.index));
        (track, common)
    });

    all.collect()
}

/// The tracks of `move_tracks` whose starts the move of `spec` counts
/// (`counts_in_move`)
fn counted_tracks<'a>(
    spec: &RemuxSpec,
    probe: &'a MediaInfo,
    source: usize,
) -> Vec<&'a TrackCommon> {
    let counted = |&(track, common): &(TrackRef, &TrackCommon)| {
        (common.mp4).is_none_or(|facts| counts_in_move(spec, probe, track, facts))
    };

    (move_tracks(spec, probe, source).into_iter())
        .filter(counted)
        .map(|(_, common)| common)
        .collect()
}

/// Whether the move of `spec` counts `track`, a track of MP4 file `probe`
/// of which remuxkit's reader says `facts`. mkvmerge's move passes over a
/// track it does not read. The move counts such a track when the output
/// takes it from a scratch file in place of mkvmerge's read
/// (`taken_from_scratch`)
fn counts_in_move(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef, facts: Mp4Facts) -> bool {
    facts.unread_by_mkvmerge.is_none() || taken_from_scratch(spec, probe, track)
}

/// The move of `tracks`, tracks of an MP4 file in `container`, by the
/// starts remuxkit's reader gives them. `None` for a file of another
/// container, and for a file the reader did not read. `None` too when the
/// reader does not time one of `tracks`.
///
/// A track of no blocks takes no part. mkvmerge's move passes over a track
/// whose index is empty (`r_qtmp4.cpp:2551-2559`)
fn mp4_reader_move(tracks: &[&TrackCommon], container: &ContainerInfo) -> Option<Move> {
    if !container.is_mp4() {
        return None;
    }

    let mut starts = Vec::new();
    for common in tracks {
        let facts = common.mp4?;
        if !facts.timed {
            return None;
        }

        starts.extend(facts.start_nanos);
    }

    Some(Move::of_starts(starts))
}

/// Where remuxkit's reader starts `common`, a track of a file in
/// `container`, after its edit and before the move, in nanoseconds. `None`
/// for a file of another container, and for a track the reader does not
/// start
fn reader_start_nanos(common: &TrackCommon, container: &ContainerInfo) -> Option<i64> {
    mp4_facts(common, container).and_then(|facts| facts.start_nanos)
}

/// What remuxkit's reader says of `common`, a track of a file in
/// `container`. `None` for a file of another container
fn mp4_facts(common: &TrackCommon, container: &ContainerInfo) -> Option<Mp4Facts> {
    container.is_mp4().then_some(common.mp4).flatten()
}

/// The `-output_ts_offset` of the encode of tracks of file `source` into a
/// scratch file, in whole microseconds. ffmpeg starts the file's times at
/// 0. The offset puts them back at the file's start as ffprobe gives it,
/// moved as mkvmerge moves the file's kept tracks. The scratch's times
/// then lie where mkvmerge puts the tracks it copies of the file.
///
/// ffmpeg reads the offset in whole microseconds, and drops the digits
/// past them (`parseutils.c:685-696`). So the offset is rounded to them
/// here. The carry pairs frames by the same value
pub(crate) fn encode_offset_micros(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> i64 {
    let start = ffprobe_start_nanos(&probe.container);
    let moved = start.saturating_add(mkvmerge_move_nanos(spec, probe, source));

    nearest_signed(moved, NANOS_PER_MICROSECOND)
}

/// The `-output_ts_offset` of the encode of `common`, a video track of file
/// `source` that `spec` does not keep, into a scratch file of its own, in
/// whole microseconds. `probe` is the probe of the file. It is
/// `encode_offset_micros` at the move made longer to start the encode's
/// first frame at 0 (`ffmpeg_first_frame_nanos`).
///
/// ffmpeg's Matroska muxer moves every track of a file whose first frame
/// lies before 0 (`mux.c`, `handle_avoid_negative_ts`). So such an encode
/// shares no file with the encodes the output keeps
pub(crate) fn unkept_encode_offset_micros(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    common: &TrackCommon,
) -> i64 {
    let moved = mkvmerge_move_nanos(spec, probe, source);
    let first_frame = ffmpeg_first_frame_nanos(common, &probe.container);
    let moved = lengthened_to_start_at_0(moved, first_frame);
    let start = ffprobe_start_nanos(&probe.container);

    nearest_signed(start.saturating_add(moved), NANOS_PER_MICROSECOND)
}

/// `moved_nanos`, the move of the tracks of a file in `container`, made
/// longer where it leaves `common`, a track of the file, before 0
/// (`lengthened_to_start_at_0`). The track starts where remuxkit's reader
/// starts it. A track the output keeps is at 0 or later under the move. A
/// track it does not keep can start before 0. `moved_nanos` as it is for a
/// file that is no MP4, and for a track the reader does not start
pub(crate) fn move_from_0_nanos(
    moved_nanos: i64,
    common: &TrackCommon,
    container: &ContainerInfo,
) -> i64 {
    lengthened_to_start_at_0(moved_nanos, reader_start_nanos(common, container))
}

/// The nanoseconds the bake of `common`, a video track of file `source`
/// that `spec` bakes, adds to the times remuxkit's MP4 reader gives it.
/// `probes` holds the probe of each file. It is the output's move of the
/// file's kept tracks (`output_move_nanos`), made longer where that leaves
/// the track before 0 (`move_from_0_nanos`). The carry of the bake's RPUs
/// reads the track at that move too. 0 for a track of a file that is no MP4
pub(crate) fn bake_move_nanos(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    source: usize,
    common: &TrackCommon,
) -> i64 {
    let Some(probe) = probes.get(source).filter(|probe| probe.container.is_mp4()) else {
        return 0;
    };
    let moved = output_move_nanos(spec, probes, source);

    move_from_0_nanos(moved, common, &probe.container)
}

/// Where remuxkit's MP4 reader starts `common`, a track of a file in
/// `container`, and how long its kept blocks last, in seconds. Both are
/// after the track's edit and before the move. `None` for a file of
/// another container, and for a track the reader gives no start or no end
pub(crate) fn reader_start_and_length_secs(
    common: &TrackCommon,
    container: &ContainerInfo,
) -> Option<(f64, f64)> {
    let facts = mp4_facts(common, container)?;
    let (start, end) = facts.start_nanos.zip(facts.end_nanos)?;

    Some((
        secs_of_nanos(start),
        secs_of_nanos(end.saturating_sub(start)),
    ))
}

/// The start of a file in `container` as ffprobe gives it, in whole
/// microseconds. ffmpeg's encode of the file takes it off each time it
/// reads
pub(crate) fn file_start_micros(container: &ContainerInfo) -> i64 {
    nearest_signed(ffprobe_start_nanos(container), NANOS_PER_MICROSECOND)
}

/// The start of a file in `container` as ffprobe gives it, in nanoseconds.
/// 0 when ffprobe gives none
fn ffprobe_start_nanos(container: &ContainerInfo) -> i64 {
    nanos_of_secs(container.start_secs.unwrap_or(0.0))
}

/// How much earlier ffmpeg's encode times the frames of `common`, a video
/// track of a file in `container`, than mkvmerge times its copy, in
/// nanoseconds.
///
/// ffmpeg starts the first shown frame of an MP4 video track at the start
/// ffprobe gives the track, when its edit list starts the media before
/// that frame (`mov.c:4543-4551`). mkvmerge starts it at the reader's
/// start, later. A track whose reader's start is before ffprobe's has
/// frames ahead of its edit. The encode leaves them out, and its first
/// frame keeps the reader's time. ffprobe gives a start to the microsecond,
/// so a shift under one is its rounding, and no shift. 0 for a file of
/// another container, and for a track the reader does not time
pub(crate) fn ffmpeg_first_frame_shift_nanos(
    common: &TrackCommon,
    container: &ContainerInfo,
) -> i64 {
    let reader = reader_start_nanos(common, container);
    let ffmpeg = common.start_secs.map(nanos_of_secs);
    let shift = match reader.zip(ffmpeg) {
        Some((reader, ffmpeg)) => reader.saturating_sub(ffmpeg),
        None => 0,
    };

    if shift < NANOS_PER_MICROSECOND {
        0
    } else {
        shift
    }
}

/// Where ffmpeg's encode of `common`, a video track of an MP4 file in
/// `container`, puts its first frame before the move, in nanoseconds. That
/// is ffprobe's start of the track, moved by the encode's filter
/// (`ffmpeg_first_frame_shift_nanos`). ffmpeg leaves out the frames a cut
/// keeps ahead of its edit. The reader's start stands in when ffprobe gives
/// none. `None` for a file of another container
pub(crate) fn ffmpeg_first_frame_nanos(
    common: &TrackCommon,
    container: &ContainerInfo,
) -> Option<i64> {
    if !container.is_mp4() {
        return None;
    }

    let shift = ffmpeg_first_frame_shift_nanos(common, container);
    match common.start_secs {
        Some(secs) => Some(nanos_of_secs(secs).saturating_add(shift)),
        None => reader_start_nanos(common, container),
    }
}

/// `mkvmerge_move_nanos` in seconds, as verify compares a probe's starts
pub(crate) fn mkvmerge_move_secs(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> f64 {
    secs_of_nanos(mkvmerge_move_nanos(spec, probe, source))
}

/// Where mkvmerge's copy of `common`, a track of file `source` that `spec`
/// keeps, starts as a probe of the output gives it, in seconds. `probe` is
/// the probe of the file.
///
/// The probe of a Matroska file starts a track at its first block.
/// mkvmerge writes the first block of an MP4 track at the time remuxkit's
/// reader gives it, moved. ffprobe's start of an MP4 track is where its
/// edit list starts the media, which a cut keeps frames ahead of. Any
/// other track starts at ffprobe's start, moved. `None` when the probe
/// gives the track no start
pub(crate) fn copy_start_secs(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    common: &TrackCommon,
) -> Option<f64> {
    copy_start_nanos(spec, probe, source, common).map(secs_of_nanos)
}

/// `copy_start_secs` in nanoseconds
pub(crate) fn copy_start_nanos(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    common: &TrackCommon,
) -> Option<i64> {
    let first_block = mp4_facts(common, &probe.container).and_then(|f| f.first_block_nanos);
    let start = match first_block {
        Some(start) => start,
        None => nanos_of_secs(common.start_secs?),
    };

    Some(start.saturating_add(mkvmerge_move_nanos(spec, probe, source)))
}

/// How far the output of `spec` moves the encode of `common`, a video
/// track of file `source`, from the times ffprobe gives the track, in
/// seconds. `probe` is the probe of the file. That is mkvmerge's move of
/// the file's tracks, and the filter of the encode that takes back
/// ffmpeg's shift of the track's frames (`ffmpeg_first_frame_shift_nanos`)
pub(crate) fn encoded_video_moved_secs(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    common: &TrackCommon,
) -> f64 {
    let shift = ffmpeg_first_frame_shift_nanos(common, &probe.container);

    secs_of_nanos(mkvmerge_move_nanos(spec, probe, source).saturating_add(shift))
}

/// How far the output of `spec` moves the encode of `common`, a track of
/// file `source` that the mux feeds its encode, from the times ffprobe
/// gives the track, in seconds. `probe` is the probe of the file. The mux
/// feeds the frames the reader of the file gives, at their times, so the
/// encode starts where the plain remux of the track starts
/// (`copy_start_secs`). 0 where the probe gives the track no start
pub(crate) fn fed_moved_secs(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    common: &TrackCommon,
) -> f64 {
    let copied = copy_start_secs(spec, probe, source, common);

    copied
        .zip(common.start_secs)
        .map_or(0.0, |(copied, start)| copied - start)
}

/// How far the output of `spec` moves the bake of `common`, a video track
/// of file `source`, from the times remuxkit's MP4 reader gives the track,
/// in seconds. `probes` holds the probe of each file. It is
/// `bake_move_nanos`. ffmpeg reads none of a baked track, so no shift of
/// ffmpeg's frames is taken back (`encoded_video_moved_secs`)
pub(crate) fn baked_video_moved_secs(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    source: usize,
    common: &TrackCommon,
) -> f64 {
    secs_of_nanos(bake_move_nanos(spec, probes, source, common))
}

/// `micros` microseconds in nanoseconds
pub(crate) fn nanos_of_micros(micros: i64) -> i64 {
    micros.saturating_mul(NANOS_PER_MICROSECOND)
}

/// `secs` in whole nanoseconds, to the nearest
fn nanos_of_secs(secs: f64) -> i64 {
    (secs * NANOS_PER_SECOND).round() as i64
}

/// `nanos` in seconds
fn secs_of_nanos(nanos: i64) -> f64 {
    nanos as f64 / NANOS_PER_SECOND
}
