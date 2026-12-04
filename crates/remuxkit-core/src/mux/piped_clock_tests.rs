//! The guards on the clock of a file that ffmpeg reads. A program stream
//! whose clock steps ahead is held against the times the test wrote into a
//! copy of a program stream. A step of more than half the period of a
//! clock of 33 bits fails a file whose times libavformat wraps, and no
//! other

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::ebml::write_uint;
use muxkit::{TrackEntry, id};

use super::piped_clock::StepsAhead;
use super::piped_picture_tests::fixture_in;
use super::piped_tests::{AC3_FRAME, ac3_frames, ac3_stream, of_track, packets, piped_job};
use super::tests::run;
use super::{Mux, MuxError, PipedClock, PipedSubtitles, Source};
use crate::testing::{TS_TICKS_PER_SECOND, mpeg_ts};

/// The ticks of a second of a program stream's times
const TICKS_PER_SECOND: u64 = 90_000;

/// The 33 bits of a time, from the five bytes that hold them with their
/// markers (ISO/IEC 13818-1, 2.4.3.7)
fn time_of(bytes: &[u8]) -> u64 {
    let high = u64::from((bytes[0] >> 1) & 0x07);
    let middle = u64::from(u16::from_be_bytes([bytes[1], bytes[2]]) >> 1);
    let low = u64::from(u16::from_be_bytes([bytes[3], bytes[4]]) >> 1);

    high << 30 | middle << 15 | low
}

/// Writes `time` into the five bytes that hold a time, with the four bits
/// ahead of it and the markers kept
fn write_time(bytes: &mut [u8], time: u64) {
    bytes[0] = bytes[0] & 0xF1 | (((time >> 30) & 0x07) as u8) << 1;
    let middle = ((time >> 15) & 0x7FFF) as u16;
    let low = (time & 0x7FFF) as u16;
    bytes[1..3].copy_from_slice(&(middle << 1 | 1).to_be_bytes());
    bytes[3..5].copy_from_slice(&(low << 1 | 1).to_be_bytes());
}

/// `vob`, an MPEG-2 program stream, with the PTS and the DTS of each PES
/// packet `ticks` of 90 kHz later. A PES header's second flags byte starts
/// with PTS_DTS_flags, and the PTS and the DTS follow its length byte
/// (ISO/IEC 13818-1, 2.4.3.7). A pack header's stuffing length is the low
/// three bits of its 14th byte (2.5.3). The system header, the padding
/// stream and the second private stream have no PES header. ffmpeg's reader
/// passes over a pack header, and so reads no SCR (`libavformat/mpeg.c`)
pub(super) fn later(vob: &[u8], ticks: u64) -> Vec<u8> {
    let mut moved = vob.to_vec();
    let mut at = 0;
    while at + 4 <= moved.len() {
        assert_eq!(moved[at..at + 3], [0, 0, 1], "a start code at {at}");
        let stream = moved[at + 3];
        match stream {
            0xBA => at += 14 + usize::from(moved[at + 13] & 0x07),
            0xB9 => at += 4,
            _ => {
                let length = usize::from(u16::from_be_bytes([moved[at + 4], moved[at + 5]]));
                let flags = moved[at + 7] >> 6;
                if !matches!(stream, 0xBB | 0xBE | 0xBF) && flags & 0b10 != 0 {
                    let times = if flags == 0b11 { 2 } else { 1 };
                    for nth in 0..times {
                        let time = &mut moved[at + 9 + 5 * nth..at + 14 + 5 * nth];
                        write_time(time, time_of(time) + ticks);
                    }
                }
                at += 6 + length;
            }
        }
    }

    moved
}

/// The fixture's program stream of a second of MPEG-2, AC-3 and MP2 moved
/// `first` later, then a copy of the fixture moved `copy` later, written as
/// `in.vob` in `dir`
pub(super) fn joined_program_stream(dir: &Path, first: Duration, copy: Duration) -> PathBuf {
    let vob = std::fs::read(fixture_in(dir, "program-stream.vob")).unwrap();
    let ticks = |later: Duration| later.as_millis() as u64 * TICKS_PER_SECOND / 1000;
    let path = dir.join("in.vob");
    let joined = [later(&vob, ticks(first)), later(&vob, ticks(copy))].concat();
    std::fs::write(&path, joined).unwrap();

    path
}

/// The fixture's program stream, and a copy of it that starts `step` later
fn stepping_program_stream(dir: &Path, step: Duration) -> PathBuf {
    joined_program_stream(dir, Duration::ZERO, step)
}

/// The mux of each track of the program stream at `path`, read as the
/// plan reads a program stream, at its own times
fn program_stream_job(path: PathBuf) -> Mux {
    let mut job = piped_job(path, 0, &[0, 1, 2]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.input_options = ["-fflags", "+genpts"].map(str::to_owned).to_vec();
    remuxing.clock = PipedClock::ProgramStream;

    job
}

/// The fixture lasts a second, and the copy of it starts 4 s after it does.
/// Each track then steps about 3 s ahead. The fixture's sound ends more than
/// a frame of its picture before the picture does, so the tracks' steps
/// differ by more than a frame, and the step is not closed
#[test]
fn a_program_stream_whose_tracks_step_ahead_by_lengths_a_frame_apart_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = stepping_program_stream(dir.path(), Duration::from_secs(4));

    match run(&program_stream_job(path)) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("another track steps"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// The copy of the fixture starts 1.5 s after it does, and each track steps
/// about half a second ahead. Each packet of the copy goes out 1.5 s after
/// the one it copies, at the file's own times.
///
/// Most of the fixture's pictures have no PES packet of their own that
/// states a time. ffmpeg's read with `+genpts` times such a picture by the
/// pictures after it. The first part's last picture is then timed by the
/// copy's first pictures, after the step [measured, ffmpeg n8.1]
#[test]
fn a_program_stream_whose_clock_steps_a_second_or_less_ahead_keeps_the_step() {
    let dir = tempfile::tempdir().unwrap();
    let step = Duration::from_millis(1500);
    let path = stepping_program_stream(dir.path(), step);
    let job = program_stream_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let out = packets(&job);
    for number in 1..=3 {
        let own: Vec<&(u64, Duration, Vec<u8>)> =
            out.iter().filter(|(of, ..)| *of == number).collect();
        let (first, copy) = own.split_at(own.len() / 2);
        assert_eq!(first.len(), copy.len(), "track {number}");
        let timed_by_the_copy = usize::from(number == 1);
        for (nth, ((_, time, bytes), (_, copied_time, copied))) in
            first.iter().zip(copy).enumerate()
        {
            assert!(bytes == copied, "track {number} at {time:?}");
            if nth + timed_by_the_copy < first.len() {
                assert_eq!(*copied_time, *time + step, "track {number}");
            }
        }
    }
}

/// A SubRip file's times are no clock that libavformat wraps. mkvmerge
/// writes a cue 14 hours after the one before it [measured, mkvmerge v100]
#[test]
fn a_subrip_file_with_14_hours_between_two_cues_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.srt");
    let cues = "1\n00:00:01,000 --> 00:00:02,000\nFirst\n\n\
                2\n14:00:03,000 --> 14:00:04,500\nSecond\n";
    std::fs::write(&path, cues).unwrap();
    let mut job = piped_job(path, 0, &[0]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.subtitles = Some(PipedSubtitles::SubRip {
        windows_1252: false,
    });
    remuxing.clock = PipedClock::Own;

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let times: Vec<Duration> = packets(&job).iter().map(|(_, time, _)| *time).collect();
    let later = Duration::from_secs(14 * 3600 + 3);
    assert_eq!(times, [Duration::from_secs(1), later]);
}

/// A transport stream's clock that steps 14 hours ahead, more than half its
/// period of 2^33 ticks. libavformat takes a step back of the clock for a
/// wrap, and gives what follows such a step later
#[test]
fn a_transport_stream_whose_clock_steps_14_hours_ahead_fails() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path());
    let mut stepping = ac3_stream(0x100, TS_TICKS_PER_SECOND, &frames);
    let after_the_step = ac3_stream(0x100, (14 * 3600 + 1) * TS_TICKS_PER_SECOND, &frames);
    stepping.units.extend(after_the_step.units);
    let path = dir.path().join("in.ts");
    std::fs::write(&path, mpeg_ts(&[stepping])).unwrap();
    let job = piped_job(path, -1_000_000_000, &[0]);

    match run(&job) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("times step back"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// A program stream's clock counts 33 bits of 90 kHz ticks too. The fixture
/// moved 100 s later, then the fixture itself: the clock steps back 100 s.
/// libavformat takes the step for a wrap, and gives what follows 2^33 ticks
/// later
#[test]
fn a_program_stream_whose_clock_steps_back_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let path = joined_program_stream(dir.path(), Duration::from_secs(100), Duration::ZERO);

    match run(&program_stream_job(path)) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("times step back"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// mkvmerge keeps a step of a transport stream's clock ahead [measured].
/// The frames after a step of 3 s go out at the stream's own times
#[test]
fn a_transport_stream_whose_clock_steps_ahead_keeps_the_step() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path());
    let mut stepping = ac3_stream(0x100, TS_TICKS_PER_SECOND, &frames);
    let after_the_step = ac3_stream(0x100, 5 * TS_TICKS_PER_SECOND, &frames);
    stepping.units.extend(after_the_step.units);
    let path = dir.path().join("in.ts");
    std::fs::write(&path, mpeg_ts(&[stepping])).unwrap();
    let job = piped_job(path, -1_000_000_000, &[0]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let at = |start: Duration| (0..frames.len() as u32).map(move |n| start + AC3_FRAME * n);
    let expected: Vec<(Duration, Vec<u8>)> = (at(Duration::ZERO).chain(at(Duration::from_secs(4))))
        .zip(frames.iter().chain(&frames).cloned())
        .collect();
    assert!(of_track(&job, 1) == expected, "the frames differ");
}

/// An entry of a track of `track_type`: 1 is video, 2 audio and 17
/// subtitles (RFC 9559, 5.1.4.1.3)
fn entry_of(track_type: u64) -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, track_type);

    TrackEntry::from_source(&data).unwrap()
}

/// In a program stream, a packet of sound or picture more than a second
/// after the latest packet of its track fails the read where the track
/// states no frame length. One a second after it does not. A subtitle
/// track is not held to a step, and nor is a track of a file on another
/// clock
#[test]
fn a_program_streams_sound_or_picture_is_held_to_a_step_of_a_second() {
    let entries = [entry_of(1), entry_of(2), entry_of(17)];
    let at = Duration::from_secs;
    for clock in [
        PipedClock::ProgramStream,
        PipedClock::TransportStream,
        PipedClock::Own,
    ] {
        let mut steps = StepsAhead::new(clock, &entries, 0);
        for place in 0..entries.len() {
            let mut record = |time| steps.record_packet_time(place, time, "x");
            assert!(record(at(10)).is_ok());
            // a picture shown ahead of the one decoded before it
            assert!(record(at(9)).is_ok());
            assert!(record(at(11)).is_ok(), "{clock:?} {place}");

            let held = clock == PipedClock::ProgramStream && place < 2;
            let stepped = record(at(12) + Duration::from_nanos(1));
            assert_eq!(stepped.is_err(), held, "{clock:?} {place}");
        }
    }
}
