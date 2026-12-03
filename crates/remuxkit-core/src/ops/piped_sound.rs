use crate::mux::PipedSound;
use crate::probe::{MediaInfo, Track, TrackCommon};
use crate::spec::RemuxSpec;

/// The codecs whose frame length the header of each frame states, by
/// ffprobe's names. The probe reads the first frame's header
const FRAME_LENGTH_IN_THE_HEADER: [&str; 3] = ["eac3", "dts", "wavpack"];

/// The codecs whose bare files ffmpeg times in ticks of 90 kHz. Its raw
/// reader sets no clock of its own (`libavformat/rawdec.c`), and cuts each
/// frame's length down to a whole tick
const TIMED_IN_90_KHZ: [&str; 3] = ["ac3", "eac3", "dts"];

/// The ticks a second of ffmpeg's clock for a bare AC-3, E-AC-3 or DTS file
const TICKS_A_SECOND: u64 = 90_000;

/// The samples of each channel in an AC-3 frame (ATSC A/52)
const AC3_FRAME_SAMPLES: u64 = 1536;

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
/// core has none.
///
/// ffmpeg's time of each frame of a bare AC-3, E-AC-3 or DTS file lies
/// within a millisecond of the frame's count only where the frame lasts a
/// whole number of ffmpeg's ticks. Its times drift from the count by 27 ms
/// over 120 s of AC-3 at 44.1 kHz [measured]
// TODO: AC-3, E-AC-3 and DTS at 44.1 kHz, whose times in ffmpeg's stream
// drift from the frames' count
pub(super) fn frames_countable(probe: &MediaInfo, common: &TrackCommon) -> bool {
    let Some(Track::Audio(audio)) = sound_track(probe, common) else {
        return true;
    };

    let codec = common.codec.as_str();
    if FRAME_LENGTH_IN_THE_HEADER.contains(&codec) && audio.first_frame.is_none() {
        return false;
    }
    if !TIMED_IN_90_KHZ.contains(&codec) {
        return true;
    }

    let of_ac3 = || Some((AC3_FRAME_SAMPLES, u64::from(audio.sample_rate?)));
    let first_frame = (audio.first_frame).map(|frame| (frame.samples.into(), frame.rate.into()));
    let whole_ticks =
        |(samples, rate): (u64, u64)| rate > 0 && (samples * TICKS_A_SECOND).is_multiple_of(rate);

    first_frame.or_else(of_ac3).is_some_and(whole_ticks)
}

/// Whether the probe read the start of `common`, a track of the file of
/// `probe`, and found no whole frame of its codec there.
///
/// ffmpeg's stream of such a track does not hold mkvmerge's frames.
/// ffmpeg's parser loses most units of a TrueHD file with AC-3 frames
/// between its units. ffmpeg times the first AC-3 frames after such a
/// start of a program stream one frame late [measured]
pub(super) fn starts_without_a_frame(probe: &MediaInfo, common: &TrackCommon) -> bool {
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
        })
    });

    sound.collect()
}
