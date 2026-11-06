use crate::backends::mkvmerge::nearest_signed;
use crate::mp4::Move;
use crate::probe::{ContainerInfo, MediaInfo, Mp4Facts, TrackCommon};
use crate::spec::RemuxSpec;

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
/// edit lists (`r_qtmp4.cpp:363-406`). A kept track that mkvmerge does not
/// read takes no part. When the reader does not time a kept track, the
/// move comes from ffprobe's starts, as an MPEG-TS's does.
///
/// mkvmerge also moves an MP4's first audio track earlier by the encoder
/// delay of the file's `iTunSMPB` (`r_qtmp4.cpp:409-415`). That delay
/// takes no part in the move
pub(crate) fn mkvmerge_move_nanos(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> i64 {
    if probe.container.is_matroska() {
        return 0;
    }

    if let Some(moved) = reader_move(spec, probe, source) {
        return moved.nanos;
    }

    ffprobe_move_of(&kept_tracks(spec, probe, source), &probe.container)
}

/// Whether `mkvmerge_move_nanos` of MP4 file `source` comes from ffprobe's
/// starts. It does when remuxkit's reader does not time a track the move
/// counts. `probe` is the probe of the file. `false` for a file of another
/// container
pub(crate) fn moves_by_ffprobe_starts(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> bool {
    probe.container.is_mp4() && reader_move(spec, probe, source).is_none()
}

/// The move by remuxkit's reader of the tracks `spec` keeps from MP4 file
/// `source`, or of all its tracks when it keeps none. `probe` is the probe
/// of the file. `None` as `mp4_reader_move` gives it
fn reader_move(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> Option<Move> {
    let kept = kept_tracks(spec, probe, source);
    if kept.is_empty() {
        let all = probe.selectable().map(|(_, common)| common);
        return mp4_reader_move(all, &probe.container);
    }

    mp4_reader_move(kept.iter().copied(), &probe.container)
}

/// How far mkvmerge moves the times of the tracks `spec` keeps from file
/// `source`, by ffprobe's starts of them, in nanoseconds. `probe` is the
/// probe of the file. It is `mkvmerge_move_nanos` without remuxkit's MP4
/// reader. A kept track that mkvmerge does not read takes no part
pub(crate) fn ffprobe_move_nanos(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> i64 {
    if probe.container.is_matroska() {
        return 0;
    }

    ffprobe_move_of(&kept_tracks(spec, probe, source), &probe.container)
}

/// The move of `kept`, tracks of a file in `container`, by ffprobe's
/// starts of them, in nanoseconds. The file's own start stands in when no
/// track has one
fn ffprobe_move_of(kept: &[&TrackCommon], container: &ContainerInfo) -> i64 {
    let starts = (kept.iter())
        .filter(|common| (common.mp4).is_none_or(|facts| facts.unread_by_mkvmerge.is_none()))
        .filter_map(|common| common.start_secs);
    let earliest = starts.reduce(f64::min).or(container.start_secs);

    -nanos_of_secs(earliest.unwrap_or(0.0))
}

/// Whether remuxkit's reader gives a start to every track of MP4 file
/// `source` that `spec` keeps and mkvmerge reads. `probe` is the probe of
/// the file. The move of those tracks is then the reader's. So is the move
/// of any of them. `false` for a file of another container, and when
/// `spec` keeps no track of the file
pub(crate) fn reader_starts_kept_tracks(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
) -> bool {
    let kept = kept_tracks(spec, probe, source);
    let started = |common: &&TrackCommon| match common.mp4 {
        Some(facts) => facts.unread_by_mkvmerge.is_some() || facts.start_nanos.is_some(),
        None => false,
    };

    probe.container.is_mp4() && !kept.is_empty() && kept.iter().all(started)
}

/// The tracks of file `source` that `spec` keeps, as `probe`, the probe of
/// the file, gives them
fn kept_tracks<'a>(spec: &RemuxSpec, probe: &'a MediaInfo, source: usize) -> Vec<&'a TrackCommon> {
    (spec.tracks.iter())
        .filter(|t| t.source == source)
        .filter_map(|t| Some(probe.track(t.id)?.1))
        .collect()
}

/// The move of `tracks`, tracks of an MP4 file in `container`, by the
/// starts remuxkit's reader gives them. `None` for a file of another
/// container, and for a file the reader did not read. `None` too when the
/// reader does not time one of `tracks`.
///
/// A track that mkvmerge does not read takes no part. Nor does a track of
/// no blocks. mkvmerge's move passes over a track whose index is empty
/// (`r_qtmp4.cpp:2551-2559`)
fn mp4_reader_move<'a>(
    tracks: impl IntoIterator<Item = &'a TrackCommon>,
    container: &ContainerInfo,
) -> Option<Move> {
    if !container.is_mp4() {
        return None;
    }

    let mut starts = Vec::new();
    for common in tracks {
        let facts = common.mp4?;
        if facts.unread_by_mkvmerge.is_some() {
            continue;
        }

        if !facts.timed {
            return None;
        }

        starts.extend(facts.start_nanos);
    }

    Some(Move::of_starts(starts))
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
/// `encode_offset_micros` at the move of `move_from_0_nanos`. The encode
/// then starts at 0 or later.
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
    let moved = move_from_0_nanos(moved, common, &probe.container);
    let start = ffprobe_start_nanos(&probe.container);

    nearest_signed(start.saturating_add(moved), NANOS_PER_MICROSECOND)
}

/// `moved_nanos`, the move of the tracks of a file in `container`, made
/// longer where it leaves `common`, a track of the file, before 0. That is
/// the move that starts the track at 0. A track the output keeps is at 0 or
/// later under the move. A track it does not keep can start before 0.
/// `moved_nanos` as it is for a file that is no MP4, and for a track the
/// reader does not start
pub(crate) fn move_from_0_nanos(
    moved_nanos: i64,
    common: &TrackCommon,
    container: &ContainerInfo,
) -> i64 {
    let start = mp4_facts(common, container).and_then(|facts| facts.start_nanos);

    start.map_or(moved_nanos, |start| moved_nanos.max(start.saturating_neg()))
}

/// The nanoseconds the bake of `common`, a video track of file `source`
/// that `spec` bakes, adds to the times remuxkit's MP4 reader gives it.
/// `probe` is the probe of the file. It is mkvmerge's move of the file's
/// kept tracks, made longer where that leaves the track before 0
/// (`move_from_0_nanos`). The carry of the bake's RPUs reads the track at
/// that move too. 0 for a track of a file that is no MP4
pub(crate) fn bake_move_nanos(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    common: &TrackCommon,
) -> i64 {
    if !probe.container.is_mp4() {
        return 0;
    }

    let moved = mkvmerge_move_nanos(spec, probe, source);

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
/// frame keeps the reader's time. 0 for a file of another container, and
/// for a track the reader does not time
pub(crate) fn ffmpeg_first_frame_shift_nanos(
    common: &TrackCommon,
    container: &ContainerInfo,
) -> i64 {
    let reader = mp4_facts(common, container).and_then(|facts| facts.start_nanos);
    let ffmpeg = common.start_secs.map(nanos_of_secs);

    match reader.zip(ffmpeg) {
        Some((reader, ffmpeg)) => reader.saturating_sub(ffmpeg).max(0),
        None => 0,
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
/// the file's tracks, and the sync that takes back ffmpeg's shift of the
/// track's frames (`ffmpeg_first_frame_shift_nanos`)
pub(crate) fn encoded_video_moved_secs(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    common: &TrackCommon,
) -> f64 {
    let shift = ffmpeg_first_frame_shift_nanos(common, &probe.container);

    secs_of_nanos(mkvmerge_move_nanos(spec, probe, source).saturating_add(shift))
}

/// How far the output of `spec` moves the bake of `common`, a video track
/// of file `source`, from the times remuxkit's MP4 reader gives the track,
/// in seconds. `probe` is the probe of the file. It is `bake_move_nanos`.
/// ffmpeg reads none of a baked track, so no shift of ffmpeg's frames is
/// taken back (`encoded_video_moved_secs`)
pub(crate) fn baked_video_moved_secs(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    common: &TrackCommon,
) -> f64 {
    secs_of_nanos(bake_move_nanos(spec, probe, source, common))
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
