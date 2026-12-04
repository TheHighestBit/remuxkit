use std::num::NonZeroU64;
use std::path::Path;

use super::piped_dovi::{needs_a_record_not_made, records_made_of_rpus};
use super::piped_lpcm::{lpcm_encoders, lpcm_without_an_encoder};
use super::piped_ogg::ogg_file_carried;
use super::piped_picture::{carried_in_decode_order, shown_in_decode_order};
use super::piped_rewritten_text::ssa_events_cannot_be_put_in_ffmpegs_order;
use super::piped_sound::{frames_countable, sound_of, starts_without_a_frame};
use super::piped_subtitles::piped_subtitles;
use crate::mux::{PipedClock, Remuxing};
use crate::probe::{EndTag, FfprobeValue, MediaInfo, Track, TrackCommon, TrackKind, member};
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
    /// Whether the file keeps its own times. Such a file is never moved.
    /// Each sound frame of such a file lies at its count of frames from 0,
    /// as mkvmerge times a file of sound alone
    keeps_its_times: bool,
    /// The codecs of the picture tracks the pipe carries only where each
    /// frame is shown in the order it is decoded in
    codecs_in_decode_order: &'static [&'static str],
    /// ffmpeg's options for the read of the file
    input_options: &'static [&'static str],
    /// The clock of the file's times
    clock: PipedClock,
    /// Whether the file is a bare MPEG-1 or MPEG-2 video stream, whose
    /// frames the read times by their headers
    bare_mpeg_video: bool,
}

impl PipedKind {
    /// A kind whose file is moved to start with its earliest kept track of
    /// sound or picture
    const fn moved(format: &'static str, codecs: &'static [&'static str]) -> PipedKind {
        PipedKind {
            format,
            codecs,
            keeps_its_times: false,
            codecs_in_decode_order: &[],
            input_options: &[],
            clock: PipedClock::Own,
            bare_mpeg_video: false,
        }
    }

    /// A kind whose file keeps its own times
    const fn at_its_own_times(format: &'static str, codecs: &'static [&'static str]) -> PipedKind {
        PipedKind {
            keeps_its_times: true,
            ..PipedKind::moved(format, codecs)
        }
    }
}

/// The codecs the pipe carries of a transport stream
const OF_A_TRANSPORT_STREAM: &[&str] = &[
    "h264",
    "hevc",
    "mpeg2video",
    // at decode times (`DecodeTimes`)
    "vc1",
    "ac3",
    "eac3",
    "dts",
    "truehd",
    "mp2",
    "hdmv_pgs_subtitle",
    "dvb_subtitle",
    // in ADTS, through a scratch file (`adts::written_through_scratch`)
    "aac",
    // decoded and written as PCM (`piped_lpcm`)
    "pcm_bluray",
];

/// ffmpeg's options for the read of a bare AC-3, E-AC-3 or DTS file.
/// ffmpeg's raw reader reads 1 KiB at a time otherwise. A read of 64 KiB at
/// a time makes the read of a large file a fifth faster, and gives the same
/// packets [measured]. A bare TrueHD or MLP file is read no faster so
const READ_64_KIB_AT_A_TIME: &[&str] = &["-raw_packet_size", "65536"];

// TODO: the other kinds of docs/design/native-muxer.md's table, each once
// it is tested on a file. Some take options for ffmpeg's read
const KINDS: &[PipedKind] = &[
    PipedKind {
        clock: PipedClock::TransportStream,
        ..PipedKind::moved("mpegts", OF_A_TRANSPORT_STREAM)
    },
    PipedKind::at_its_own_times("sup", &["hdmv_pgs_subtitle"]),
    PipedKind {
        input_options: READ_64_KIB_AT_A_TIME,
        ..PipedKind::at_its_own_times("ac3", &["ac3"])
    },
    PipedKind {
        input_options: READ_64_KIB_AT_A_TIME,
        ..PipedKind::at_its_own_times("eac3", &["eac3"])
    },
    PipedKind {
        input_options: READ_64_KIB_AT_A_TIME,
        ..PipedKind::at_its_own_times("dts", &["dts"])
    },
    PipedKind::at_its_own_times("truehd", &["truehd"]),
    PipedKind::at_its_own_times("mlp", &["mlp"]),
    PipedKind::at_its_own_times("flac", &["flac"]),
    PipedKind::at_its_own_times("mp3", &["mp2", "mp3"]),
    PipedKind::at_its_own_times("tta", &["tta"]),
    PipedKind::at_its_own_times("caf", &["alac"]),
    PipedKind::at_its_own_times("wv", &["wavpack"]),
    // TODO: DTS in a WAV file. ffmpeg reads the DTS of IEC 61937 bursts in
    // PCM as DTS, where mkvmerge writes the PCM
    PipedKind::at_its_own_times(
        "wav",
        &[
            "pcm_s16le",
            "pcm_s24le",
            "pcm_u8",
            "pcm_s32le",
            "pcm_f32le",
            "pcm_f64le",
            "ac3",
        ],
    ),
    PipedKind {
        clock: PipedClock::OggGranules,
        ..PipedKind::at_its_own_times("ogg", &["opus", "flac", "vorbis"])
    },
    PipedKind::at_its_own_times("srt", &["subrip"]),
    PipedKind::at_its_own_times("ass", &["ass"]),
    PipedKind::at_its_own_times("vobsub", &["dvd_subtitle"]),
    // Without `+genpts` ffmpeg's Matroska muxer stops at the first frame
    // whose PES packet states no time
    // TODO: DVD LPCM, which ffmpeg's Matroska muxer has no tag for, and DVD
    // subpictures, which mkvmerge does not read from a program stream
    PipedKind {
        input_options: &["-fflags", "+genpts"],
        clock: PipedClock::ProgramStream,
        ..PipedKind::moved("mpeg", &["mpeg2video", "mpeg1video", "ac3", "mp2"])
    },
    // An AVI file gives each frame the time it is decoded at. With `+genpts`
    // ffmpeg puts frames of a packed MPEG-4 bitstream 40 ms off, and gives
    // H.264's frames their decode times. A picture whose frames are shown in
    // the order they are decoded in needs no option
    // TODO: MPEG-2 and MP2, each once a test carries it
    PipedKind {
        codecs_in_decode_order: &["mpeg4", "h264"],
        ..PipedKind::moved("avi", &["ac3", "mp3"])
    },
    // TODO: VP6, of which no file was at hand
    PipedKind::moved("flv", &["h264", "aac", "mp3", "flv1"]),
    // The read times a bare stream's frames by their headers. ffmpeg's
    // Matroska muxer stops at the first frame without `+genpts`
    PipedKind {
        input_options: &["-fflags", "+genpts"],
        bare_mpeg_video: true,
        ..PipedKind::at_its_own_times("mpegvideo", &["mpeg2video", "mpeg1video"])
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
/// Vision RPUs and no declared record, where the track's first RPU names
/// no profile of one layer. ffmpeg's stream has a record only where the
/// file's program table declares one. mkvmerge makes one from the first
/// RPU, and the plan makes one of profile 5 or 8 so too
/// (`records_made_of_rpus`).
///
/// Nor is an SSA or ASS script whose events cannot be put into the order
/// ffmpeg reads them in (`ssa_events_cannot_be_put_in_ffmpegs_order`).
///
/// Nor is a SubRip file or a script in which the probe found a thing that
/// ffmpeg's reader reads unlike mkvmerge's
/// (`ContainerInfo::text_read_unlike_mkvmerge`).
///
/// Nor is a WavPack file with a correction file beside it. mkvmerge writes
/// each block of the correction file as a BlockAddition of the block it
/// corrects. ffmpeg's stream holds the file alone.
///
/// Nor is a WavPack file that ends with an ID3v1 tag. ffmpeg's read fails
/// at the tag [measured].
///
/// Nor is a FLAC file that ends with a tag whose length the file's end
/// does not state. ffmpeg's stream holds the tags at a FLAC file's end in
/// the file's last frame [measured]. The read cuts off only tags whose
/// length the probe read (`ContainerInfo::end_tag_bytes`).
///
/// Nor is a bare TrueHD file with AC-3 frames among its units
/// (`ContainerInfo::truehd_with_ac3`). ffmpeg's parser loses most of its
/// units [measured]. mkvmerge writes the AC-3 frames as a track of their
/// own.
///
/// Nor is an Ogg file of more than one stream, one with a hole, one that
/// starts late, one with a cover picture, or one whose comments name
/// chapters or a language that is no code (`ogg_file_carried`).
///
/// Nor is a bare MPEG-1 or MPEG-2 video stream that does not start with a
/// sequence header and an I picture. ffmpeg's stream leaves out each
/// picture ahead of the first I picture. mkvmerge leaves out such a P
/// picture and keeps such a B picture [measured]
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

    let rpus_without_a_record = |track: &Track| match track {
        Track::Video(video) => needs_a_record_not_made(video, container),
        _ => false,
    };
    if probe.tracks.iter().any(rpus_without_a_record) {
        return None;
    }

    if ssa_events_cannot_be_put_in_ffmpegs_order(probe) {
        return None;
    }

    // TODO: text that ffmpeg's reader reads unlike mkvmerge's, once remuxkit reads the text itself
    if container.text_read_unlike_mkvmerge.is_some() {
        return None;
    }

    // TODO: WavPack with a correction file, once the muxer writes the
    // correction file's blocks as BlockAdditions
    if kind.format == "wv" && container.correction_file {
        return None;
    }

    // TODO: WavPack that ends with an ID3v1 tag, once ffmpeg reads the
    // file without the tag
    if kind.format == "wv" && container.end_tag == Some(EndTag::Id3v1) {
        return None;
    }

    // TODO: FLAC that ends with a tag of no stated length, once the read
    // finds where the file's last frame ends
    let end_tag_unsized = container.end_tag.is_some() && container.end_tag_bytes.is_none();
    if kind.format == "flac" && end_tag_unsized {
        return None;
    }

    // TODO: TrueHD with AC-3 frames among its units, once the read writes
    // them as a track of their own
    if kind.format == "truehd" && container.truehd_with_ac3 {
        return None;
    }

    if kind.format == "ogg" && !ogg_file_carried(probe) {
        return None;
    }

    // TODO: a bare MPEG-1 or MPEG-2 stream that starts ahead of its first I
    // picture. ffmpeg's stream leaves out the pictures ahead of it, and
    // mkvmerge keeps the B pictures among them
    if kind.bare_mpeg_video && !container.mpeg_video_starts_at_an_i_picture {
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
    let carried = |kind: &PipedKind| {
        let in_decode_order = kind.codecs_in_decode_order.contains(&codec);
        kind.codecs.contains(&codec) || (in_decode_order && shown_in_decode_order(common))
    };
    // each frame of a file that keeps its times lies at its count of frames
    let counted = kind_of(probe).is_some_and(|kind| kind.keeps_its_times);
    let countable = !counted || frames_countable(probe, common);

    kind_of(probe).is_some_and(carried)
        && starts_from_0
        && countable
        && !starts_without_a_frame(probe, common)
        && !lpcm_without_an_encoder(common)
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
/// A file without either keeps its times, as a SUP file does. A file of a
/// kind that keeps its times is not moved.
///
/// The move is a whole number of milliseconds. ffmpeg's stream counts in
/// them, and a finer move would round each time again
pub(super) fn moved_nanos(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> i64 {
    if kind_of(probe).is_some_and(|kind| kind.keeps_its_times) {
        return 0;
    }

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
    let counted = kind_of(probe).is_some_and(|kind| kind.keeps_its_times);
    let options = kind_of(probe).map_or(&[][..], |kind| kind.input_options);
    let in_decode_order = kind_of(probe).map_or_else(Vec::new, |kind| {
        carried_in_decode_order(spec, probe, source, kind.codecs_in_decode_order)
    });

    Remuxing {
        path: path.to_owned(),
        input_options: options.iter().map(|option| (*option).to_owned()).collect(),
        codecs: lpcm_encoders(spec, probe, source),
        moved_nanos: moved_nanos(spec, probe, source),
        starts_nanos: nanos(starts),
        ends_nanos: lasts.map(|lasts| nanos(starts + lasts)),
        sound: sound_of(spec, probe, source, counted),
        subtitles: piped_subtitles(probe),
        scratch: None,
        dolby_vision: records_made_of_rpus(spec, probe, source),
        clock: kind_of(probe).map_or(PipedClock::Own, |kind| kind.clock),
        in_decode_order,
        text_copy: None,
        bare_mpeg_video: kind_of(probe).is_some_and(|kind| kind.bare_mpeg_video),
        ogg_packets: container.ogg.and_then(|ogg| NonZeroU64::new(ogg.packets)),
    }
}
