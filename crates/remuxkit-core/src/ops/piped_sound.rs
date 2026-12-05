use crate::mux::{PipedSound, PipedStart};
use crate::probe::{MediaInfo, Track, TrackCommon};

/// The codecs whose frame length the header of each frame states, by
/// ffprobe's names. The probe reads the first frame's header
const FRAME_LENGTH_IN_THE_HEADER: [&str; 3] = ["eac3", "dts", "wavpack"];

/// The formats, as ffprobe names them, of the bare files that ffmpeg times
/// in ticks of 90 kHz. Its raw reader sets no clock of its own
/// (`libavformat/rawdec.c`). ffmpeg cuts each frame's length down to a
/// whole tick (`parse_packet`, `libavformat/demux.c`)
const TIMED_IN_90_KHZ: [&str; 3] = ["ac3", "eac3", "dts"];

/// The ticks a second of ffmpeg's clock for a bare AC-3, E-AC-3 or DTS file
const TICKS_A_SECOND: u64 = 90_000;

/// The formats, as ffprobe names them, of the files whose sound the read
/// of ffmpeg's stream takes where it starts inside a frame: a bare AC-3 or
/// E-AC-3 file, a transport stream and a program stream. The read leaves
/// out the bytes ahead of the first whole frame
const START_INSIDE_A_FRAME_READ: [&str; 4] = ["ac3", "eac3", "mpegts", "mpeg"];

/// The formats, as ffprobe names them, of a transport stream and a program
/// stream
const PES_STREAMS: [&str; 2] = ["mpegts", "mpeg"];

/// The bitstream filter that drops a stream's first packet. ffmpeg's
/// Matroska muxer reads the configuration of AAC in ADTS from the first
/// packet, and fails where that holds no whole frame [measured]
const DROPS_THE_FIRST_PACKET: &str = r"noise=drop=eq(n\,0)";

/// The probe's sound track of `common`, a track of the file of `probe`
fn sound_track<'a>(probe: &'a MediaInfo, common: &TrackCommon) -> Option<&'a Track> {
    let of_index = |track: &&Track| track.common().map(|own| own.index) == Some(common.index);

    probe
        .tracks
        .iter()
        .find(of_index)
        .filter(|track| matches!(track, Track::Audio(_)))
}

/// Whether the read of `common`, a sound track of the file of `probe`, can
/// count its frames anew. A track that is not of sound can. The frame
/// length is known ahead of the read. A codec whose frame header states
/// it needs the probe's read of the first frame. A DTS track without a
/// core has none
pub(super) fn frames_countable(probe: &MediaInfo, common: &TrackCommon) -> bool {
    let Some(Track::Audio(audio)) = sound_track(probe, common) else {
        return true;
    };

    let codec = common.codec.as_str();

    !FRAME_LENGTH_IN_THE_HEADER.contains(&codec) || audio.first_frame.is_some()
}

/// Whether `common`, a track of the file of `probe`, is a sound track whose
/// sample rate ffprobe gives as 0. ffmpeg's Matroska muxer refuses such a
/// track before its first packet: "sample rate not set" [measured, ffmpeg
/// n8.1]. ffprobe gives a program stream's sound that starts past the part
/// of the file ffmpeg reads to find the tracks so, and a transport stream's
/// sound of no packet [measured]
pub(super) fn rate_unknown(probe: &MediaInfo, common: &TrackCommon) -> bool {
    match sound_track(probe, common) {
        Some(Track::Audio(audio)) => audio.sample_rate == Some(0),
        _ => false,
    }
}

/// Whether the probe read the start of `common`, a track of the file of
/// `probe`, and found no whole frame of its codec there, where the read of
/// ffmpeg's stream does not take such a start.
///
/// ffmpeg's stream of such a track of another kind of file does not hold
/// mkvmerge's frames.
///
/// ffmpeg gives the bytes ahead of the first frame of a bare AC-3 or E-AC-3
/// file as a packet of their own, which it times as a frame [measured].
/// The read leaves that packet out with a warning. It starts the file's
/// count of frames at the first whole frame, as mkvmerge does.
///
/// ffmpeg gives the part of a frame that a transport stream's or a program
/// stream's track starts with as a packet of its own [measured]. The read
/// leaves it out with a warning, and puts the frames after it where the
/// file's times put them (`start_of`)
pub(super) fn starts_without_a_frame(probe: &MediaInfo, common: &TrackCommon) -> bool {
    let format = probe.container.format.as_deref().unwrap_or_default();
    if START_INSIDE_A_FRAME_READ.contains(&format) {
        return false;
    }

    starts_inside_a_frame(probe, common)
}

/// Whether the probe read the start of `common`, a track of the file of
/// `probe`, and found no whole frame of its codec there
fn starts_inside_a_frame(probe: &MediaInfo, common: &TrackCommon) -> bool {
    match sound_track(probe, common) {
        Some(Track::Audio(audio)) => audio.starts_with_a_frame == Some(false),
        _ => false,
    }
}

/// Whether the plan has ffmpeg drop the first packet of `common`, a track
/// of the file of `probe`. That is AAC of a transport stream that starts
/// inside an ADTS frame
fn first_packet_dropped(probe: &MediaInfo, common: &TrackCommon) -> bool {
    let format = probe.container.format.as_deref().unwrap_or_default();

    format == "mpegts" && common.codec == "aac" && starts_inside_a_frame(probe, common)
}

/// How ffmpeg's stream times the first frames of `common`, a track of the
/// file of `probe`.
///
/// Where a transport stream's or a program stream's AC-3 or AAC starts
/// inside a frame, ffmpeg's stream has the whole frames of the first PES
/// packet a frame late [measured]. E-AC-3, DTS and MPEG audio that start
/// so lie at the file's times in ffmpeg's stream [measured]. A transport
/// stream's TrueHD may have its first unit too early there [measured]
fn start_of(probe: &MediaInfo, common: &TrackCommon) -> PipedStart {
    let format = probe.container.format.as_deref().unwrap_or_default();
    let codec = common.codec.as_str();
    let pes_stream = PES_STREAMS.contains(&format);
    match codec {
        "ac3" | "aac" if pes_stream && starts_inside_a_frame(probe, common) => {
            PipedStart::InsideAFrame {
                first_packet_dropped: first_packet_dropped(probe, common),
            }
        }
        "truehd" if format == "mpegts" => PipedStart::TrueHdOfATransportStream,
        _ => PipedStart::AsTheFile,
    }
}

/// The filter of each AAC stream of `read` that starts inside an ADTS
/// frame, by the stream's index. `read` holds the indexes of the streams
/// that ffmpeg's pipe reads of the file of `probe`. The filter drops the
/// stream's first packet, which holds the part of a frame
/// (`first_packet_dropped`)
pub(super) fn first_packets_dropped(probe: &MediaInfo, read: &[u64]) -> Vec<(u64, &'static str)> {
    let dropped = read.iter().filter_map(|id| {
        let (_, common) = probe.track(*id)?;
        let dropped = first_packet_dropped(probe, common);
        dropped.then_some((u64::from(common.index), DROPS_THE_FIRST_PACKET))
    });

    dropped.collect()
}

/// What the read of a file by ffmpeg's pipe needs to know of each sound
/// stream of `read`. `read` holds the indexes of the streams that the pipe
/// reads of the file of `probe`. `counted` says that each frame lies at its
/// count of frames from 0
pub(super) fn sound_of(probe: &MediaInfo, read: &[u64], counted: bool) -> Vec<PipedSound> {
    let format = probe.container.format.as_deref().unwrap_or_default();
    let ticked = counted && TIMED_IN_90_KHZ.contains(&format);
    let sound = read.iter().filter_map(|id| {
        let (_, common) = probe.track(*id)?;
        let Track::Audio(audio) = sound_track(probe, common)? else {
            return None;
        };
        Some(PipedSound {
            stream: common.index.into(),
            first_frame: audio.first_frame,
            counted,
            ffmpeg_ticks_a_second: ticked.then_some(TICKS_A_SECOND),
            start: start_of(probe, common),
            bytes_dropped_ahead: audio.bytes_ahead_of_a_frame.unwrap_or(0),
        })
    });

    sound.collect()
}
