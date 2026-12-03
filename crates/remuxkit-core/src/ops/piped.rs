use std::path::Path;

use crate::mux::Remuxing;
use crate::probe::{FfprobeValue, MediaInfo, Mismatch, Track, TrackCommon, TrackKind, member};
use crate::spec::RemuxSpec;

/// The nanoseconds of a millisecond
const NANOS_PER_MILLISECOND: i64 = 1_000_000;

/// The nanoseconds of a second
const NANOS_PER_SECOND: f64 = 1e9;

/// A kind of file that ffmpeg's pipe carries into remuxkit's muxer
struct PipedKind {
    /// The name ffprobe gives the format
    format: &'static str,
    /// The codecs of the tracks the pipe carries, as ffprobe names them.
    /// Each is one a build step tested on a file
    codecs: &'static [&'static str],
}

// TODO: the other kinds of docs/design/native-muxer.md's table, each once
// it is tested on a file. Some take options for ffmpeg's read, and a kind
// of sound alone keeps its times
const KINDS: &[PipedKind] = &[
    PipedKind {
        format: "mpegts",
        // TODO: VC-1. ffmpeg's Matroska muxer writes it at its decode
        // times, and the move is a presentation time
        codecs: &[
            "h264",
            "hevc",
            "mpeg2video",
            "ac3",
            "eac3",
            "dts",
            "truehd",
            "mp2",
            "hdmv_pgs_subtitle",
            "dvb_subtitle",
        ],
    },
    PipedKind {
        format: "sup",
        codecs: &["hdmv_pgs_subtitle"],
    },
];

/// The kind of the file of `probe`, where ffmpeg's pipe carries it.
///
/// A file that starts before 0 is not carried. ffmpeg's Matroska muxer
/// has no time before 0 to give a block.
///
/// Nor is a file with a Dolby Vision enhancement layer in a track of its
/// own, as a UHD Blu-ray has it. mkvmerge writes that layer into the base
/// layer's track, and the pipe would give two tracks.
///
/// Nor is a file with a picture track in which the probe found Dolby
/// Vision RPUs and no declared record. ffmpeg's stream has a record only
/// where the file's program table declares one. mkvmerge makes one from
/// the first RPU
fn kind_of(probe: &MediaInfo) -> Option<&'static PipedKind> {
    let container = &probe.container;
    let names = container.format.as_deref()?;
    let mut kinds = KINDS.iter();
    let kind = kinds.find(|kind| names.split(',').any(|name| name == kind.format))?;
    let enhancement_layer = |track: &Track| match track {
        Track::Video(video) => video.dovi.as_ref().is_some_and(|dovi| dovi.profile == 7),
        _ => false,
    };
    let pictures = probe
        .tracks
        .iter()
        .filter(|track| track.kind() == Some(TrackKind::Video));
    if pictures.count() > 1 && probe.tracks.iter().any(enhancement_layer) {
        return None;
    }

    // TODO: a Dolby Vision record made from the track's first RPU
    let rpus_without_a_record = |track: &Track| match track {
        Track::Video(video) => video
            .mismatches(container)
            .contains(&Mismatch::RpuWithoutConfigRecord),
        _ => false,
    };
    if probe.tracks.iter().any(rpus_without_a_record) {
        return None;
    }

    let starts_from_0 = container.start_secs.is_none_or(|start| start >= 0.0);

    starts_from_0.then_some(kind)
}

/// Whether ffmpeg's pipe carries the file of `probe` into the muxer
pub(super) fn carries_file(probe: &MediaInfo) -> bool {
    kind_of(probe).is_some()
}

/// Whether ffmpeg's pipe carries `common`, a track of the file of `probe`,
/// into the muxer
pub(super) fn carries(probe: &MediaInfo, common: &TrackCommon) -> bool {
    let codec = common.codec.as_str();
    let starts_from_0 = common.start_secs.is_none_or(|start| start >= 0.0);

    kind_of(probe).is_some_and(|kind| kind.codecs.contains(&codec)) && starts_from_0
}

/// `ticks` of `num`/`den` seconds each in whole milliseconds, to the
/// nearest, and a half away from 0. ffmpeg rounds a packet's time to its
/// Matroska's milliseconds so (`av_rescale_q`, `libavutil/mathematics.c`)
fn millis_of_ticks(ticks: i64, num: i64, den: i64) -> Option<i64> {
    if num <= 0 || den <= 0 {
        return None;
    }

    let scaled = i128::from(ticks) * 1000 * i128::from(num);
    let den = i128::from(den);
    let nearest = (2 * scaled.abs() + den) / (2 * den);

    i64::try_from(nearest * scaled.signum()).ok()
}

/// Where ffmpeg's stream has the first packet of `common`, in whole
/// milliseconds.
///
/// It is the start ffprobe gives the track in the ticks of its time base,
/// rounded as ffmpeg rounds the packet's time. The start in seconds has
/// six digits, and rounds another way at a half. A move that is a
/// millisecond too long would put the first packet before 0.
///
/// Where ffprobe printed no ticks, the start in seconds is cut to a
/// millisecond, which is never past where the packet lies
fn start_millis(common: &TrackCommon) -> Option<i64> {
    let printed = common.ffprobe.as_deref();
    let scalar = |key: &str| match member(printed?, key)? {
        FfprobeValue::Scalar(value) => Some(value),
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => None,
    };
    let ticks = scalar("start_pts").and_then(serde_json::Value::as_i64);
    let time_base = scalar("time_base").and_then(serde_json::Value::as_str);
    let fraction = time_base.and_then(|text| text.split_once('/'));
    let fraction = fraction.and_then(|(num, den)| Some((num.parse().ok()?, den.parse().ok()?)));
    let exact = ticks
        .zip(fraction)
        .and_then(|(ticks, (num, den))| millis_of_ticks(ticks, num, den));

    exact.or_else(|| common.start_secs.map(|secs| (secs * 1000.0).floor() as i64))
}

/// The move of the tracks `spec` keeps of file `source`, in nanoseconds.
/// `probe` is the probe of the file, which ffmpeg's pipe carries.
///
/// A file of sound or picture starts where the earliest of its kept tracks
/// of them does. A job that keeps none of them starts where the earliest
/// of all of them does, so that a subtitle stays where the picture has it.
/// A file without either keeps its times, as a SUP file does.
///
/// The move is a whole number of milliseconds. ffmpeg's stream counts in
/// them, and a finer move would round each time again
pub(super) fn moved_nanos(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> i64 {
    let timed = |kind: TrackKind| matches!(kind, TrackKind::Video | TrackKind::Audio);
    let kept = |common: &TrackCommon| {
        let mut tracks = spec.tracks.iter().filter(|track| track.source == source);
        tracks.any(|track| track.id == u64::from(common.index))
    };
    let starts = |only_kept: bool| {
        let tracks = probe.selectable().filter(|(kind, _)| timed(*kind));
        let tracks = tracks.filter(move |(_, common)| !only_kept || kept(common));

        tracks.filter_map(|(_, common)| start_millis(common)).min()
    };
    let earliest = starts(true).or_else(|| starts(false)).unwrap_or(0);

    earliest.saturating_mul(-NANOS_PER_MILLISECOND)
}

/// What ffmpeg's pipe of the file at `path` takes for the tracks `spec`
/// keeps of it. The file is `source` of the job, and `probe` its probe
pub(super) fn remuxing(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    path: &Path,
) -> Remuxing {
    let container = &probe.container;
    let starts = container.start_secs.unwrap_or(0.0).max(0.0);
    let lasts = container.duration_secs.filter(|secs| *secs > 0.0);
    let nanos = |secs: f64| (secs * NANOS_PER_SECOND) as u64;

    Remuxing {
        path: path.to_owned(),
        input_options: Vec::new(),
        codecs: Vec::new(),
        moved_nanos: moved_nanos(spec, probe, source),
        starts_nanos: nanos(starts),
        ends_nanos: lasts.map(|lasts| nanos(starts + lasts)),
    }
}
