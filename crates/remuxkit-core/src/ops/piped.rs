use std::num::NonZeroU64;
use std::path::Path;

use super::piped_avi::{avi_filters, avi_picture_refusal, avi_pictures};
use super::piped_dovi::{record_refusal, records_made_of_rpus};
use super::piped_lpcm::{lpcm_encoders, lpcm_without_an_encoder};
use super::piped_ogg::ogg_refusal;
use super::piped_sound::{
    first_packets_dropped, frames_countable, rate_unknown, sound_of, starts_without_a_frame,
};
use super::piped_subtitles::piped_subtitles;
use super::remux_refusals::{PipedFileRefusal, PipedTrackRefusal};
use crate::mux::{EXTENDED_STREAMS, MovedFrom, PipedClock, ReadAlone, Remuxing};
use crate::probe::{
    ContainerInfo, EndTag, FfprobeValue, MediaInfo, Track, TrackCommon, TrackKind, member,
};
use crate::spec::{RemuxSpec, TrackRef};

/// The nanoseconds of a millisecond
const NANOS_PER_MILLISECOND: i64 = 1_000_000;

/// The ticks of a second of a program stream's clock
const PROGRAM_STREAM_TICKS_PER_SECOND: i64 = 90_000;

/// The ticks of a period of a program stream's clock of 33 bits
const PROGRAM_STREAM_CLOCK_PERIOD: i64 = 1 << 33;

/// The nanoseconds of a second
const NANOS_PER_SECOND: f64 = 1e9;

/// A kind of file that ffmpeg's pipe carries into remuxkit's muxer
struct PipedKind {
    /// The name ffprobe gives the format
    format: &'static str,
    /// The kind of file in words, for a refusal: "a transport stream"
    named: &'static str,
    /// The codecs of the tracks the pipe carries, as ffprobe names them.
    /// Each is one a build step tested on a file
    codecs: &'static [&'static str],
    /// Whether the file keeps its own times. Such a file is never moved.
    /// Each sound frame of such a file lies at its count of frames from 0,
    /// as mkvmerge times a file of sound alone
    keeps_its_times: bool,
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
    const fn moved(
        format: &'static str,
        named: &'static str,
        codecs: &'static [&'static str],
    ) -> PipedKind {
        PipedKind {
            format,
            named,
            codecs,
            keeps_its_times: false,
            input_options: &[],
            clock: PipedClock::Own,
            bare_mpeg_video: false,
        }
    }

    /// A kind whose file keeps its own times
    const fn at_its_own_times(
        format: &'static str,
        named: &'static str,
        codecs: &'static [&'static str],
    ) -> PipedKind {
        PipedKind {
            keeps_its_times: true,
            ..PipedKind::moved(format, named, codecs)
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
        ..PipedKind::moved("mpegts", "a transport stream", OF_A_TRANSPORT_STREAM)
    },
    PipedKind::at_its_own_times("sup", "a SUP file", &["hdmv_pgs_subtitle"]),
    PipedKind {
        input_options: READ_64_KIB_AT_A_TIME,
        ..PipedKind::at_its_own_times("ac3", "an AC-3 file", &["ac3"])
    },
    PipedKind {
        input_options: READ_64_KIB_AT_A_TIME,
        ..PipedKind::at_its_own_times("eac3", "an E-AC-3 file", &["eac3"])
    },
    PipedKind {
        input_options: READ_64_KIB_AT_A_TIME,
        ..PipedKind::at_its_own_times("dts", "a DTS file", &["dts"])
    },
    PipedKind::at_its_own_times("truehd", "a TrueHD file", &["truehd"]),
    PipedKind::at_its_own_times("mlp", "an MLP file", &["mlp"]),
    PipedKind::at_its_own_times("flac", "a FLAC file", &["flac"]),
    PipedKind::at_its_own_times("mp3", "an MPEG audio file", &["mp2", "mp3"]),
    PipedKind::at_its_own_times("tta", "a TTA file", &["tta"]),
    PipedKind::at_its_own_times("caf", "a CAF file", &["alac"]),
    PipedKind::at_its_own_times("wv", "a WavPack file", &["wavpack"]),
    // TODO: DTS in a WAV file. ffmpeg reads the DTS of IEC 61937 bursts in
    // PCM as DTS, where mkvmerge writes the PCM
    PipedKind::at_its_own_times(
        "wav",
        "a WAV file",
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
        ..PipedKind::at_its_own_times("ogg", "an Ogg file", &["opus", "flac", "vorbis"])
    },
    PipedKind::at_its_own_times("srt", "a SubRip file", &["subrip"]),
    PipedKind::at_its_own_times("ass", "an SSA or ASS script", &["ass"]),
    PipedKind::at_its_own_times("vobsub", "a VobSub file", &["dvd_subtitle"]),
    // Without `+genpts` ffmpeg's Matroska muxer stops at the first frame
    // whose PES packet states no time
    // TODO: DVD LPCM, which ffmpeg's Matroska muxer has no tag for, and DVD
    // subpictures, which mkvmerge does not read from a program stream
    PipedKind {
        input_options: &["-fflags", "+genpts"],
        clock: PipedClock::ProgramStream,
        ..PipedKind::moved(
            "mpeg",
            "a program stream",
            &["mpeg2video", "mpeg1video", "ac3", "mp2", "dts"],
        )
    },
    // An AVI file gives each frame the place of its chunk. The read keeps
    // that place as the frame's time, as mkvmerge does (`piped_avi`)
    // TODO: MPEG-2 and MP2, each once a test carries it
    PipedKind::moved(
        "avi",
        "an AVI file",
        &["ac3", "mp3", "mpeg4", "msmpeg4v3", "h264"],
    ),
    // TODO: VP6, of which no file was at hand
    PipedKind::moved("flv", "an FLV file", &["h264", "aac", "mp3", "flv1"]),
    // The read times a bare stream's frames by their headers. ffmpeg's
    // Matroska muxer stops at the first frame without `+genpts`
    PipedKind {
        input_options: &["-fflags", "+genpts"],
        bare_mpeg_video: true,
        ..PipedKind::at_its_own_times(
            "mpegvideo",
            "a bare MPEG video stream",
            &["mpeg2video", "mpeg1video"],
        )
    },
];

/// The kind of a file of `container` by ffprobe's name of its format,
/// whether ffmpeg's pipe carries the file or not
fn kind_of_container(container: &ContainerInfo) -> Option<&'static PipedKind> {
    let names = container.format.as_deref()?;
    let mut kinds = KINDS.iter();

    kinds.find(|kind| names.split(',').any(|name| name == kind.format))
}

/// The kind of the file of `probe` by ffprobe's name of its format, whether
/// ffmpeg's pipe carries the file or not
fn kind_by_format(probe: &MediaInfo) -> Option<&'static PipedKind> {
    kind_of_container(&probe.container)
}

/// Whether a job's output takes the chapters of a file of `container` from
/// ffmpeg's stream of the file. It does of each kind of file the pipe
/// takes, but for an Ogg file, whose chapters the mux leaves out
/// (`PipedFile::chapters`). ffprobe lists the chapters ffmpeg's stream
/// holds [measured, ffmpeg n8.1, on an MP3 file with chapters in its ID3
/// tag]
pub(crate) fn takes_its_chapters_of_ffmpeg(container: &ContainerInfo) -> bool {
    kind_of_container(container).is_some_and(|kind| kind.clock != PipedClock::OggGranules)
}

/// Why ffmpeg's pipe does not carry the file of `probe`, a file of `kind`.
/// `None` for a file it carries.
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
/// Nor is a FLAC file whose STREAMINFO states a sample rate of 0
/// (`ContainerInfo::flac_rate_unstated`). ffmpeg's times of its frames do
/// not follow its samples [measured].
///
/// Nor is a bare TrueHD file with AC-3 frames among its units
/// (`ContainerInfo::truehd_with_ac3`). ffmpeg's parser loses most of its
/// units [measured]. mkvmerge writes the AC-3 frames as a track of their
/// own.
///
/// Nor is an Ogg file of more than one stream, one with a hole, one that
/// starts late, one with a cover picture, or one whose comments name
/// chapters or a language that is no code (`ogg_refusal`).
///
/// Nor is a bare MPEG-1 or MPEG-2 video stream that does not start with a
/// sequence header and an I picture. ffmpeg's stream leaves out each
/// picture ahead of the first I picture. mkvmerge leaves out such a P
/// picture and keeps such a B picture [measured]
fn refusal_of_file(probe: &MediaInfo, kind: &PipedKind) -> Option<PipedFileRefusal> {
    let container = &probe.container;
    let enhancement_layer = |track: &Track| match track {
        Track::Video(video) => video.dovi.as_ref().is_some_and(|dovi| dovi.profile == 7),
        _ => false,
    };
    let pictures = probe
        .tracks
        .iter()
        .filter(|track| track.kind() == Some(TrackKind::Video));
    if pictures.count() > 1 && probe.tracks.iter().any(enhancement_layer) {
        let kind = kind.named;
        return Some(PipedFileRefusal::EnhancementLayerTrack { kind });
    }

    let without_a_record = probe.tracks.iter().find_map(|track| match track {
        Track::Video(video) => record_refusal(video, container, kind.named),
        _ => None,
    });
    if without_a_record.is_some() {
        return without_a_record;
    }

    // TODO: WavPack with a correction file, once the muxer writes the
    // correction file's blocks as BlockAdditions
    if kind.format == "wv" && container.correction_file {
        return Some(PipedFileRefusal::WavPackCorrectionFile);
    }

    // TODO: WavPack that ends with an ID3v1 tag, once ffmpeg reads the
    // file without the tag
    if kind.format == "wv" && container.end_tag == Some(EndTag::Id3v1) {
        return Some(PipedFileRefusal::WavPackId3v1);
    }

    // TODO: FLAC that ends with a tag of no stated length, once the read
    // finds where the file's last frame ends
    let end_tag_unsized = container.end_tag.is_some() && container.end_tag_bytes.is_none();
    if kind.format == "flac" && end_tag_unsized {
        return Some(PipedFileRefusal::FlacEndTagUnsized);
    }

    if kind.format == "flac" && container.flac_rate_unstated {
        return Some(PipedFileRefusal::FlacRateUnstated);
    }

    // TODO: TrueHD with AC-3 frames among its units, once the read writes
    // them as a track of their own
    if kind.format == "truehd" && container.truehd_with_ac3 {
        return Some(PipedFileRefusal::TrueHdWithAc3);
    }

    if kind.format == "ogg"
        && let Some(refusal) = ogg_refusal(probe)
    {
        return Some(PipedFileRefusal::Ogg(refusal));
    }

    // TODO: a bare MPEG-1 or MPEG-2 stream that starts ahead of its first I
    // picture. ffmpeg's stream leaves out the pictures ahead of it, and
    // mkvmerge keeps the B pictures among them
    if kind.bare_mpeg_video && !container.mpeg_video_starts_at_an_i_picture {
        let mpeg_1 = (probe.tracks.iter()).any(|track| {
            let codec = track.common().map(|common| common.codec.as_str());
            codec == Some("mpeg1video")
        });
        let version = if mpeg_1 { 1 } else { 2 };
        return Some(PipedFileRefusal::MpegVideoNotAtAnIPicture { version });
    }

    let before_0 = container.start_secs.filter(|start| *start < 0.0);

    before_0.map(|start| PipedFileRefusal::StartsBeforeZero {
        kind: kind.named,
        millis: millis_down(start),
    })
}

/// `secs` in whole milliseconds, down to the next. A time just before 0
/// stays before 0
fn millis_down(secs: f64) -> i64 {
    (secs * 1000.0).floor() as i64
}

/// The kind of the file of `probe`, where ffmpeg's pipe carries it
fn kind_of(probe: &MediaInfo) -> Option<&'static PipedKind> {
    kind_by_format(probe).filter(|kind| refusal_of_file(probe, kind).is_none())
}

/// Whether ffmpeg's pipe carries the file of `probe` into the muxer. `None`
/// for a file of a kind the pipe does not take. The refusal of a file of a
/// kind it takes, which it does not carry (`refusal_of_file`)
pub(super) fn carried_or_refused(probe: &MediaInfo) -> Option<Result<(), PipedFileRefusal>> {
    let kind = kind_by_format(probe)?;

    Some(refusal_of_file(probe, kind).map_or(Ok(()), Err))
}

/// Whether ffmpeg's pipe carries the file of `probe` into the muxer
pub(super) fn carries_file(probe: &MediaInfo) -> bool {
    kind_of(probe).is_some()
}

/// Whether `common`, a track of the file of `probe`, is a picture whose
/// width or height ffprobe gives as 0. ffmpeg's Matroska muxer refuses such
/// a track before its first packet: "dimensions not set" [measured, ffmpeg
/// n8.1, on a transport stream whose program table changes]
fn size_unknown(probe: &MediaInfo, common: &TrackCommon) -> bool {
    let of_no_size = |track: &Track| match track {
        Track::Video(video) => {
            video.common.index == common.index && (video.width == 0 || video.height == 0)
        }
        _ => false,
    };

    probe.tracks.iter().any(of_no_size)
}

/// The words of a codec whose long name ffprobe gives reads as no name a
/// person knows it by, by ffprobe's short name of it. ffprobe gives a
/// DVD's LPCM as "PCM signed 20|24-bit big-endian"
const CODECS_IN_WORDS: [(&str, &str); 1] = [("pcm_dvd", "LPCM of a DVD")];

/// The codec of `common` in words: ffprobe's long name of it, else its
/// short name
fn codec_named(common: &TrackCommon) -> String {
    let mut in_words = CODECS_IN_WORDS.iter();
    if let Some((_, words)) = in_words.find(|(codec, _)| *codec == common.codec) {
        return (*words).to_owned();
    }

    let printed = common.ffprobe.as_deref();
    let long_name = printed.and_then(|printed| match member(printed, "codec_long_name")? {
        FfprobeValue::Scalar(value) => value.as_str(),
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => None,
    });

    long_name.unwrap_or(&common.codec).to_owned()
}

/// Why ffmpeg's pipe does not carry `common`, a track of the file of
/// `probe`, where the pipe carries the file (`carries_file`). `None` for a
/// track it carries.
///
/// It carries a track of a codec it was tested with in that kind of file,
/// which starts from 0. Each frame of a file that keeps its times lies at
/// its count of frames, so the length of each frame must be known
/// (`frames_countable`). It carries no sound whose sample rate the probe
/// does not know (`rate_unknown`), and no picture whose size it does not
/// know (`size_unknown`). Nor does it carry a picture of an AVI file that
/// the read does not take (`avi_picture_refusal`)
pub(super) fn track_refusal(probe: &MediaInfo, common: &TrackCommon) -> Option<PipedTrackRefusal> {
    let kind = kind_by_format(probe)?;
    if !kind.codecs.contains(&common.codec.as_str()) {
        let codec = codec_named(common);
        let kind = kind.named;
        return Some(PipedTrackRefusal::CodecNotCarried { codec, kind });
    }
    if let Some(start) = common.start_secs.filter(|start| *start < 0.0) {
        let millis = millis_down(start);
        return Some(PipedTrackRefusal::StartsBeforeZero { millis });
    }
    if kind.keeps_its_times && !frames_countable(probe, common) {
        let codec = codec_named(common);
        return Some(PipedTrackRefusal::FirstFrameUnread { codec });
    }
    if starts_without_a_frame(probe, common) {
        let kind = kind.named;
        return Some(PipedTrackRefusal::StartsInsideAFrame { kind });
    }
    if lpcm_without_an_encoder(common) {
        let bits = probe
            .audio(common.index.into())
            .and_then(|audio| audio.bit_depth);
        return Some(PipedTrackRefusal::BlurayLpcmUndecoded { bits });
    }
    if rate_unknown(probe, common) {
        return Some(PipedTrackRefusal::SampleRateUnknown);
    }
    if size_unknown(probe, common) {
        return Some(PipedTrackRefusal::PictureSizeUnknown);
    }

    avi_picture_refusal(probe, common).map(PipedTrackRefusal::AviPicture)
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

/// The start ffprobe gives `common` in the ticks of its time base, with
/// the seconds of a tick as a fraction: the ticks, the numerator and the
/// denominator. `None` where ffprobe printed no ticks
fn start_ticks(common: &TrackCommon) -> Option<(i64, i64, i64)> {
    let printed = common.ffprobe.as_deref();
    let scalar = |key: &str| match member(printed?, key)? {
        FfprobeValue::Scalar(value) => Some(value),
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => None,
    };
    let ticks = scalar("start_pts").and_then(serde_json::Value::as_i64)?;
    let time_base = scalar("time_base").and_then(serde_json::Value::as_str)?;
    let (num, den) = time_base.split_once('/')?;

    Some((ticks, num.parse().ok()?, den.parse().ok()?))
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
    let exact = start_ticks(common).and_then(|(ticks, num, den)| millis_of_ticks(ticks, num, den));

    exact.or_else(|| common.start_secs.map(|secs| (secs * 1000.0).floor() as i64))
}

/// Where the clock of a program stream has the first packet of `common`,
/// in whole milliseconds. The clock has 33 bits of 90 kHz. libavformat
/// takes a time that lies more than 60 s below the file's first time a
/// period of the clock later (`wrap_timestamp`, `libavformat/demux.c`),
/// and ffprobe prints the track's start so. `None` where ffprobe printed
/// no ticks of 90 kHz
fn start_millis_of_the_clock(common: &TrackCommon) -> Option<i64> {
    let (ticks, num, den) = start_ticks(common)?;
    if (num, den) != (1, PROGRAM_STREAM_TICKS_PER_SECOND) {
        return None;
    }

    millis_of_ticks(ticks.rem_euclid(PROGRAM_STREAM_CLOCK_PERIOD), num, den)
}

/// ffmpeg's name of the stream of `common`, a track of a program stream:
/// the `id` ffprobe prints. ffmpeg names a stream of the extended ids by its
/// extension. The walk of the stream's clock names them all one way
/// (`EXTENDED_STREAMS`)
fn stream_id(common: &TrackCommon) -> Option<u32> {
    let printed = common.ffprobe.as_deref();
    let id = match member(printed?, "id")? {
        FfprobeValue::Scalar(value) => value.as_str()?,
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => return None,
    };
    let id = u32::from_str_radix(id.strip_prefix("0x")?, 16).ok()?;

    match id >> 8 {
        0xFD => Some(EXTENDED_STREAMS),
        _ => Some(id),
    }
}

/// The starts of the tracks that the move of a read of a file is taken
/// from. `probe` is the probe of the file, which ffmpeg's pipe carries.
/// `counted` holds the indexes of the tracks whose starts the move counts.
///
/// A file of sound or picture starts where the earliest of its counted
/// tracks of them does. A read that counts none of them starts where the
/// earliest of all of them does, so that a subtitle stays where the picture
/// has it. A file without either keeps its times, as a SUP file does. A
/// file of a kind that keeps its times is not moved
fn moved_from(probe: &MediaInfo, counted: &[u64]) -> Vec<MovedFrom> {
    if kind_of(probe).is_some_and(|kind| kind.keeps_its_times) {
        return Vec::new();
    }

    let timed = |kind: TrackKind| matches!(kind, TrackKind::Video | TrackKind::Audio);
    let is_counted = |common: &TrackCommon| counted.contains(&u64::from(common.index));
    let starts = |only_counted: bool| -> Vec<MovedFrom> {
        let tracks = probe.selectable().filter(|(kind, _)| timed(*kind));
        let tracks = tracks.filter(move |(_, common)| !only_counted || is_counted(common));
        let starts = tracks.filter_map(|(_, common)| {
            let start_millis = start_millis(common)?;
            Some(MovedFrom {
                stream_id: stream_id(common),
                start_millis,
                start_millis_of_the_clock: start_millis_of_the_clock(common),
            })
        });

        starts.collect()
    };
    let of_counted = starts(true);

    match of_counted.is_empty() {
        true => starts(false),
        false => of_counted,
    }
}

/// The indexes of the tracks of file `source` that `spec` keeps. A track
/// and the tracks derived from it have one index
fn kept_of_file(spec: &RemuxSpec, source: usize) -> Vec<u64> {
    let kept = spec.tracks.iter().filter(|track| track.source == source);

    kept.map(|track| track.id).collect()
}

/// The move of a read of a file, in nanoseconds: the earliest start of
/// `moved_from` to 0.
///
/// The move is a whole number of milliseconds. ffmpeg's stream counts in
/// them, and a finer move would round each time again
fn moved_nanos(moved_from: &[MovedFrom]) -> i64 {
    let starts = moved_from.iter().map(|from| from.start_millis);

    starts
        .min()
        .unwrap_or(0)
        .saturating_mul(-NANOS_PER_MILLISECOND)
}

/// Whether the read of the file of `probe` closes each jump of the file's
/// clock: a program stream's (`ClockJumps`). The probe gives each track of
/// such a file the file's own span, which the output does not keep
pub(crate) fn closes_clock_jumps(probe: &MediaInfo) -> bool {
    kind_of(probe).is_some_and(|kind| kind.clock == PipedClock::ProgramStream)
}

/// The indexes of the streams of file `source` that ffmpeg's pipe reads for
/// the job of `spec`. They are the tracks the output keeps, in its order,
/// then each track of `fed` that the output does not keep. `fed` holds the
/// tracks the mux feeds an encode. A track and the tracks derived from it
/// are one stream
pub(super) fn read_of_file(spec: &RemuxSpec, source: usize, fed: &[TrackRef]) -> Vec<u64> {
    let fed = fed.iter().filter(|track| track.source == source);
    let mut read = Vec::new();
    for id in kept_of_file(spec, source)
        .into_iter()
        .chain(fed.map(|track| track.id))
    {
        if !read.contains(&id) {
            read.push(id);
        }
    }

    read
}

/// The move of the read of file `source` in a job of `spec`, in
/// nanoseconds: the move of the tracks the job keeps of it. `probe` is the
/// probe of the file, which ffmpeg's pipe carries
pub(super) fn file_moved_nanos(spec: &RemuxSpec, probe: &MediaInfo, source: usize) -> i64 {
    moved_nanos(&moved_from(probe, &kept_of_file(spec, source)))
}

/// The move of a read of `fed` alone, a track of the file of `probe` that
/// the mux feeds an encode that is only extracted. The read starts the
/// track at 0, as the remux of the track alone starts it. `None` for a
/// file of a kind that keeps its times, which no read moves
pub(super) fn read_alone(probe: &MediaInfo, fed: u64) -> Option<ReadAlone> {
    let moved_from = moved_from(probe, &[fed]);
    let moved = kind_of(probe).is_some_and(|kind| !kind.keeps_its_times);

    moved.then(|| ReadAlone {
        moved_nanos: moved_nanos(&moved_from),
        moved_from,
    })
}

/// What ffmpeg's pipe of the file at `path` takes for the tracks `spec`
/// keeps of it, and for the tracks of `fed` of it. `fed` holds the tracks
/// the mux feeds an encode. The file is `source` of the job, and `probe` its
/// probe. The move counts the kept tracks alone
pub(super) fn remuxing(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    path: &Path,
    fed: &[TrackRef],
) -> Remuxing {
    let container = &probe.container;
    let starts = container.start_secs.unwrap_or(0.0).max(0.0);
    let lasts = container.duration_secs.filter(|secs| *secs > 0.0);
    let nanos = |secs: f64| (secs * NANOS_PER_SECOND) as u64;
    let counted = kind_of(probe).is_some_and(|kind| kind.keeps_its_times);
    let options = kind_of(probe).map_or(&[][..], |kind| kind.input_options);
    let read = read_of_file(spec, source, fed);
    let moved_from = moved_from(probe, &kept_of_file(spec, source));

    Remuxing {
        path: path.to_owned(),
        input_options: options.iter().map(|option| (*option).to_owned()).collect(),
        codecs: lpcm_encoders(probe, &read),
        filters: avi_filters(spec, probe, source)
            .into_iter()
            .chain(first_packets_dropped(probe, &read))
            .collect(),
        moved_nanos: moved_nanos(&moved_from),
        moved_from,
        starts_nanos: nanos(starts),
        ends_nanos: lasts.map(|lasts| nanos(starts + lasts)),
        sound: sound_of(probe, &read, counted),
        subtitles: piped_subtitles(probe),
        scratch: None,
        dolby_vision: records_made_of_rpus(spec, probe, source),
        clock: kind_of(probe).map_or(PipedClock::Own, |kind| kind.clock),
        avi_pictures: avi_pictures(spec, probe, source),
        text_copy: None,
        bare_mpeg_video: kind_of(probe).is_some_and(|kind| kind.bare_mpeg_video),
        ogg_packets: container.ogg.and_then(|ogg| NonZeroU64::new(ogg.packets)),
    }
}
