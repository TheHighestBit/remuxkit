use crate::mux::PipedSound;
use crate::probe::{MediaInfo, Track, TrackCommon};
use crate::spec::RemuxSpec;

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

/// The formats, as ffprobe names them, of the bare files whose bytes ahead
/// of the first frame the read of ffmpeg's stream leaves out
const BYTES_AHEAD_LEFT_OUT: [&str; 2] = ["ac3", "eac3"];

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

/// Whether the probe read the start of `common`, a track of the file of
/// `probe`, and found no whole frame of its codec there, where the read of
/// ffmpeg's stream does not leave such a start out.
///
/// ffmpeg's stream of such a track does not hold mkvmerge's frames. ffmpeg
/// times the first AC-3 frames after such a start of a program stream one
/// frame late [measured].
///
/// ffmpeg gives the bytes ahead of the first frame of a bare AC-3 or E-AC-3
/// file as a packet of their own, which it times as a frame [measured].
/// The read leaves that packet out with a warning. It starts the file's
/// count of frames at the first whole frame, as mkvmerge does
pub(super) fn starts_without_a_frame(probe: &MediaInfo, common: &TrackCommon) -> bool {
    let format = probe.container.format.as_deref().unwrap_or_default();
    if BYTES_AHEAD_LEFT_OUT.contains(&format) {
        return false;
    }

    match sound_track(probe, common) {
        Some(Track::Audio(audio)) => audio.starts_with_a_frame == Some(false),
        _ => false,
    }
}

/// What the read of `source` by ffmpeg's pipe needs to know of each sound
/// track of the file that `spec` keeps. `probe` is the file's probe.
/// `counted` says that each frame lies at its count of frames from 0
pub(super) fn sound_of(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    counted: bool,
) -> Vec<PipedSound> {
    let format = probe.container.format.as_deref().unwrap_or_default();
    let ticked = counted && TIMED_IN_90_KHZ.contains(&format);
    let kept = spec.tracks.iter().filter(|track| track.source == source);
    let sound = kept.filter_map(|track| {
        let (_, common) = probe.track(track.id)?;
        let Track::Audio(audio) = sound_track(probe, common)? else {
            return None;
        };
        Some(PipedSound {
            stream: common.index.into(),
            first_frame: audio.first_frame,
            counted,
            ffmpeg_ticks_a_second: ticked.then_some(TICKS_A_SECOND),
        })
    });

    sound.collect()
}
