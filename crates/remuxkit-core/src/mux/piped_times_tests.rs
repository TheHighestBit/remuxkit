//! The times of a file that ffmpeg reads, as the output has them: held
//! against the times the test wrote in its transport stream and the move
//! the job names

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::piped_tests::{
    AC3_FRAME, ac3_frames, ac3_stream, of_track, packets, piped_job, spanning,
};
use super::tests::{output, run};
use super::{Mux, MuxError};
use crate::testing::{
    TS_HEVC, TS_PGS, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TS_VIDEO_STREAM, TsStream, TsUnit,
    ffmpeg_to_file, hdmv_mpeg_ts, mpeg_ts, nals,
};

/// Writes `streams` as a transport stream `in.ts` in `dir`, and gives its
/// path
fn written_ts(dir: &Path, streams: &[TsStream]) -> PathBuf {
    let path = dir.join("in.ts");
    std::fs::write(&path, mpeg_ts(streams)).unwrap();

    path
}

/// A transport stream's clock that steps back from 101 s to 1 s.
/// libavformat takes the step for a wrap of the clock, and gives what
/// follows 2^33 ticks later
#[test]
fn a_clock_that_steps_back_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path());
    let mut stepping = ac3_stream(0x100, 101 * TS_TICKS_PER_SECOND, &frames);
    let after_the_step = ac3_stream(0x100, TS_TICKS_PER_SECOND, &frames);
    stepping.units.extend(after_the_step.units);
    let path = written_ts(dir.path(), &[stepping]);
    let job = piped_job(path, -101_000_000_000, &[0]);

    match run(&job) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("times step back"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// A transport stream's clock counts 33 bits of 90 kHz ticks, and wraps
/// to 0 (ISO/IEC 13818-1, 2.4.3.7). The file starts more than 60 s ahead
/// of the wrap. libavformat moves a file that starts nearer to it before 0,
/// and the pipe does not carry such a file
#[test]
fn a_clock_that_wraps_runs_on_across_the_wrap() {
    let dir = tempfile::tempdir().unwrap();
    let second = ac3_frames(dir.path());
    // 64 s of frames, the first 62 s ahead of the wrap, cut to a
    // millisecond
    let frames: Vec<Vec<u8>> = second.iter().cycle().take(2000).cloned().collect();
    let start = ((1 << 33) - 62 * TS_TICKS_PER_SECOND) / 90 * 90;
    let path = written_ts(dir.path(), &[ac3_stream(0x100, start, &frames)]);
    let job = piped_job(path, -(start as i64 / 90) * 1_000_000, &[0]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let expected: Vec<(Duration, Vec<u8>)> = (frames.iter().enumerate())
        .map(|(n, frame)| (AC3_FRAME * n as u32, frame.clone()))
        .collect();
    assert!(of_track(&job, 1) == expected, "the frames differ");
}

/// The ticks of 90 kHz that a frame at 25 frames a second lasts
const FRAME_TICKS: u64 = 3_600;

/// What a frame at 25 frames a second lasts
const FRAME: Duration = Duration::from_millis(40);

/// Where the picture's first frame is shown on the stream's clock
const PICTURE_STARTS: Duration = Duration::from_secs(10);

/// The NAL unit type of a trailing picture that no picture refers to
/// (H.265, table 7-1)
const TRAIL_N: u8 = 0;

/// The NAL unit type of a trailing picture that a picture refers to
/// (H.265, table 7-1)
const TRAIL_R: u8 = 1;

/// The NAL unit type of an IDR picture without leading pictures (H.265,
/// table 7-1)
const IDR_N_LP: u8 = 20;

/// The NAL unit type of an access unit delimiter (H.265, table 7-1)
const AUD_NUT: u8 = 35;

/// The type of `nal`, a NAL unit without its start code (H.265, 7.3.1.2)
fn nal_type(nal: &[u8]) -> u8 {
    (nal[0] >> 1) & 0x3F
}

/// Where the access unit that x265 writes `decoded`th is shown, in frames
/// from the first. x265 writes the IDR picture, then each P picture ahead
/// of the two B pictures shown before it: I0 P3 B1 B2 P6 B4 B5
fn shown_at(decoded: usize) -> usize {
    match decoded {
        0 => 0,
        _ => {
            let (group, place) = ((decoded - 1) / 3, (decoded - 1) % 3);
            [3 * group + 3, 3 * group + 1, 3 * group + 2][place]
        }
    }
}

/// The access units of `count` frames of HEVC at 25 frames a second that
/// x265 writes, in the order they are decoded. `count` is one more than a
/// multiple of 3, so that the last group of pictures is whole
fn hevc_frames(dir: &Path, count: usize) -> Vec<Vec<u8>> {
    assert_eq!(count % 3, 1);
    // a delimiter ahead of each access unit, the parameter sets ahead of
    // each keyframe, and two B pictures that no picture refers to after
    // each P picture
    let x265 = "aud=1:repeat-headers=1:bframes=2:b-adapt=0:b-pyramid=0:scenecut=0:open-gop=0:\
                keyint=1000:log-level=error";
    let count_text = count.to_string();
    let file = ffmpeg_to_file(
        dir,
        "picture.hevc",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=25",
            "-frames:v",
            &count_text,
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            x265,
            "-f",
            "hevc",
        ],
    );
    let stream = std::fs::read(file).unwrap();

    // each access unit starts with its delimiter's start code
    let starts: Vec<usize> = (0..stream.len() - 3)
        .filter(|&at| stream[at..at + 3] == [0, 0, 1] && nal_type(&stream[at + 3..]) == AUD_NUT)
        .map(|at| {
            if at > 0 && stream[at - 1] == 0 {
                at - 1
            } else {
                at
            }
        })
        .collect();
    let ends = starts.iter().skip(1).copied().chain([stream.len()]);
    let units: Vec<Vec<u8>> = (starts.iter().zip(ends))
        .map(|(start, end)| stream[*start..end].to_vec())
        .collect();
    assert_eq!(units.len(), count);

    // the IDR picture, each P picture referred to and each B picture not,
    // as `shown_at` has them
    let first_slice = |unit: &Vec<u8>| {
        let mut kinds = nals(unit).into_iter().map(nal_type);
        kinds.find(|kind| *kind < 32)
    };
    let kinds: Vec<Option<u8>> = units.iter().map(first_slice).collect();
    let ordered: Vec<Option<u8>> = (0..count)
        .map(|decoded| match decoded {
            0 => Some(IDR_N_LP),
            _ if decoded % 3 == 1 => Some(TRAIL_R),
            _ => Some(TRAIL_N),
        })
        .collect();
    assert_eq!(kinds, ordered);

    units
}

/// The ticks of `time`
fn ticks(time: Duration) -> u64 {
    (time.as_nanos() * u128::from(TS_TICKS_PER_SECOND) / 1_000_000_000) as u64
}

/// A stream of HEVC on PID 0x100 of `frames`, the access units of
/// `hevc_frames`. The first frame is shown at `PICTURE_STARTS`. Frame `n`
/// in the order of decoding is decoded `n - 1` frames after
/// `PICTURE_STARTS`. A PES packet states the time of decoding where it
/// differs from the time of showing (ISO/IEC 13818-1, 2.4.3.7). The frame
/// at `untimed` in the order of decoding has no time
fn hevc_stream(frames: &[Vec<u8>], untimed: Option<usize>) -> TsStream {
    let starts = ticks(PICTURE_STARTS);
    let unit = |(decoded, frame): (usize, &Vec<u8>)| {
        let shown = starts + shown_at(decoded) as u64 * FRAME_TICKS;
        let decoded_at = starts + decoded as u64 * FRAME_TICKS - FRAME_TICKS;
        let timed = Some(decoded) != untimed;
        TsUnit {
            pts: timed.then_some(shown),
            dts: (timed && decoded_at != shown).then_some(decoded_at),
            bytes: frame.clone(),
        }
    };

    TsStream {
        pid: 0x100,
        stream_type: TS_HEVC,
        stream_id: TS_VIDEO_STREAM,
        language: None,
        units: frames.iter().enumerate().map(unit).collect(),
    }
}

/// The NAL units of `frame`, a frame of a Matroska track of HEVC, each
/// behind a length of `length_bytes` (ISO/IEC 14496-15, 4.3.2)
fn by_length(frame: &[u8], length_bytes: usize) -> Vec<&[u8]> {
    let mut rest = frame;
    let mut units = Vec::new();
    while !rest.is_empty() {
        let (length, after) = rest.split_at(length_bytes);
        let length = length
            .iter()
            .fold(0, |sum, byte| sum << 8 | usize::from(*byte));
        units.push(&after[..length]);
        rest = &after[length..];
    }

    units
}

/// ffmpeg's stream holds HEVC as a Matroska file does: the parameter sets
/// in the CodecPrivate, and each NAL unit of a frame behind its length.
/// The frames go out in the order they are decoded, each at the time it is
/// shown under the move. The IDR picture is the one keyframe
#[test]
fn the_frames_of_a_piped_picture_go_out_at_the_times_they_are_shown_under_the_move() {
    let dir = tempfile::tempdir().unwrap();
    let frames = hevc_frames(dir.path(), 49);
    let path = written_ts(dir.path(), &[hevc_stream(&frames, None)]);
    let job = piped_job(path, -10_000_000_000, &[0]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut file = output(&job);
    // an HEVCDecoderConfigurationRecord: its version, and the bytes of a
    // length less one in the low two bits of its 22nd byte (ISO/IEC
    // 14496-15, 8.3.3.1.2)
    let record = file.tracks()[0].codec_private().unwrap().to_vec();
    assert_eq!(record[0], 1);
    let length_bytes = usize::from(record[21] & 3) + 1;
    let mut decoded = 0;
    while let Some((_, packet)) = file.next_packet().unwrap() {
        assert_eq!(packet.time, FRAME * shown_at(decoded) as u32, "{decoded}");
        assert_eq!(packet.keyframe, decoded == 0, "{decoded}");
        let frame = packet.frames.iter().collect::<Vec<_>>().concat();
        assert_eq!(
            by_length(&frame, length_bytes),
            nals(&frames[decoded]),
            "{decoded}"
        );
        decoded += 1;
    }
    assert_eq!(decoded, frames.len());
}

/// The mux of the picture `frames` of `hevc_frames`, the frame at
/// `untimed` without a time, keeping the picture alone. The file ends
/// where its last frame shown does
fn untimed_picture_job(dir: &Path, frames: &[Vec<u8>], untimed: usize) -> Mux {
    let path = written_ts(dir, &[hevc_stream(frames, Some(untimed))]);
    let ends = PICTURE_STARTS + FRAME * frames.len() as u32;

    spanning(piped_job(path, -10_000_000_000, &[0]), PICTURE_STARTS, ends)
}

/// The reason of the failed mux of `job`
fn failure(job: &Mux) -> String {
    match run(job) {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

/// A file cut inside its last frame ends with a frame without a time,
/// which ffmpeg's Matroska muxer refuses. The latest frame shown ahead of
/// it lies 40 ms before the file's end: within a second, and within a
/// twentieth of the file's length
#[test]
fn a_file_whose_last_frame_has_no_time_ends_ahead_of_that_frame_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let frames = hevc_frames(dir.path(), 49);
    let job = untimed_picture_job(dir.path(), &frames, 48);

    assert_eq!(
        run(&job).unwrap(),
        [
            "ffmpeg read the source to 40 ms before its end, where a frame has no time. Its \
             tracks end there"
        ]
    );

    let times: Vec<Duration> = packets(&job).iter().map(|(_, time, _)| *time).collect();
    let shown: Vec<Duration> = (0..48)
        .map(|decoded| FRAME * shown_at(decoded) as u32)
        .collect();
    assert_eq!(times, shown);
}

/// The frame decoded 37th of 49 has no time. The latest frame shown ahead
/// of it is the 37th shown, 0.52 s before the file's end: within a second,
/// and more than the twentieth of the file's 1.96 s
#[test]
fn a_frame_without_a_time_three_quarters_into_a_file_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let frames = hevc_frames(dir.path(), 49);

    let reason = failure(&untimed_picture_job(dir.path(), &frames, 36));

    assert!(reason.contains("unknown timestamp"), "{reason}");
}

/// The P picture decoded 743rd of 778 has no time. The latest frame shown
/// ahead of it is the 742nd shown, 1.48 s before the file's end: within a
/// twentieth of the file's 31.12 s, and more than a second
#[test]
fn a_frame_without_a_time_more_than_a_second_before_the_end_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let frames = hevc_frames(dir.path(), 778);

    let reason = failure(&untimed_picture_job(dir.path(), &frames, 742));

    assert!(reason.contains("unknown timestamp"), "{reason}");
}

/// The file's start and end are its own, and so is the time ffmpeg's
/// stream stopped at. A job that keeps the picture alone, beside sound
/// that starts a second earlier, ends as a job that keeps both
#[test]
fn a_file_that_ends_with_a_frame_without_a_time_ends_so_whichever_tracks_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let frames = hevc_frames(dir.path(), 49);
    let sound_starts = PICTURE_STARTS - Duration::from_secs(1);
    let sound = ac3_stream(0x101, ticks(sound_starts), &ac3_frames(dir.path()));
    let path = written_ts(dir.path(), &[hevc_stream(&frames, Some(48)), sound]);
    let ends = PICTURE_STARTS + FRAME * 49;
    let warned = |moved_nanos: i64, streams: &[u64]| {
        let job = piped_job(path.clone(), moved_nanos, streams);
        let job = spanning(job, sound_starts, ends);
        let warnings = run(&job).unwrap();
        let of_picture = packets(&job)
            .iter()
            .filter(|(number, ..)| *number == 1)
            .count();
        (warnings, of_picture)
    };

    let alone = warned(-10_000_000_000, &[0]);
    let both = warned(-9_000_000_000, &[0, 1]);

    assert_eq!(alone, both);
    assert_eq!(alone.1, 48);
    assert_eq!(alone.0.len(), 1, "{:?}", alone.0);
}

/// A segment of a PGS display set of `kind`, holding `data`
fn segment(kind: u8, data: &[u8]) -> Vec<u8> {
    [&[kind][..], &(data.len() as u16).to_be_bytes(), data].concat()
}

/// The segments of display set `number`. An even number shows an object
/// of 8 by 2 pixels: a presentation composition, a window, a palette, the
/// object and the end. An odd number takes it off: a composition without
/// an object, the window and the end
fn display_set(number: u16) -> Vec<Vec<u8>> {
    let shown = number.is_multiple_of(2);
    // 720 by 576, the code of its frame rate, its number, a start of an
    // epoch or a normal case, no palette update, palette 0, and its objects
    let mut composition = [&720u16.to_be_bytes()[..], &576u16.to_be_bytes(), &[0x10]].concat();
    composition.extend(number.to_be_bytes());
    composition.extend([if shown { 0x80 } else { 0 }, 0, 0, u8::from(shown)]);
    if shown {
        // object 0 in window 0, not cropped, at 100, 100
        composition.extend([0, 0, 0, 0, 0, 100, 0, 100]);
    }
    let window = [1, 0, 0, 100, 0, 100, 0, 8, 0, 2];
    let mut set = vec![segment(0x16, &composition), segment(0x17, &window)];
    if shown {
        // entry 1 of palette 0, white and opaque
        set.push(segment(0x14, &[0, 0, 1, 235, 128, 128, 255]));
        // two lines of 8 pixels of entry 1, each with its end
        let lines = [[1u8; 8].as_slice(), &[0, 0]].concat().repeat(2);
        let mut object = vec![0, 0, 0, 0xC0, 0, 0, 4 + lines.len() as u8, 0, 8, 0, 2];
        object.extend(lines);
        set.push(segment(0x15, &object));
    }
    set.push(segment(0x80, &[]));

    set
}

/// A stream of PGS whose display sets are shown at `shown`, each a time in
/// seconds. Each segment is in a PES packet of its own, as on a Blu-ray.
/// The composition and the window are decoded 20 ms ahead of the time
/// shown, the palette and the object 40 ms ahead, and the end at the time
/// shown. So the decode times fall within a set, and ffmpeg says of each
/// fall that it changed a time [measured]
fn pgs_stream(shown: &[f64]) -> TsStream {
    let mut units = Vec::new();
    for (number, time) in shown.iter().enumerate() {
        let at = ticks(Duration::from_secs_f64(*time));
        let set = display_set(number as u16);
        let last = set.len() - 1;
        for (place, segment) in set.into_iter().enumerate() {
            let ahead = match place {
                0 | 1 => 1_800,
                _ if place == last => 0,
                _ => 3_600,
            };
            units.push(TsUnit {
                pts: Some(at),
                dts: (ahead > 0).then_some(at - ahead),
                bytes: segment,
            });
        }
    }

    TsStream {
        pid: 0x1200,
        stream_type: TS_PGS,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units,
    }
}

/// The mux of the PGS of `pgs_stream(shown)` alone, moved 10 s earlier
fn pgs_job(dir: &Path, shown: &[f64]) -> Mux {
    let path = dir.join("in.ts");
    std::fs::write(&path, hdmv_mpeg_ts(&[pgs_stream(shown)])).unwrap();

    piped_job(path, -10_000_000_000, &[0])
}

/// The times of the display sets of `pgs_job`. Each is shown until the
/// next takes it off
const SHOWN: [f64; 8] = [10.5, 11.0, 12.0, 12.5, 14.0, 14.5, 16.0, 16.5];

/// ffmpeg's Matroska muxer writes a display set as one block, at the time
/// its composition is shown. ffmpeg says it changed the decode times
/// within each set, and the time each set is shown at rises
#[test]
fn the_pictures_of_piped_pgs_go_out_at_the_times_they_are_shown_under_the_move() {
    let dir = tempfile::tempdir().unwrap();
    let job = pgs_job(dir.path(), &SHOWN);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let expected: Vec<(Duration, Vec<u8>)> = (SHOWN.iter().enumerate())
        .map(|(number, time)| {
            let moved = Duration::from_secs_f64(time - 10.0);
            (moved, display_set(number as u16).concat())
        })
        .collect();
    assert_eq!(of_track(&job, 1), expected);
}

/// The last two display sets are shown from 3 s before the set that comes
/// ahead of them in the file. ffmpeg raises their times to the decode time
/// of the packet before them: the end of that set, decoded at the time it
/// is shown. So each lies at the time of the set before it
#[test]
fn pgs_pictures_whose_times_step_back_fail_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let mut shown = SHOWN;
    shown[6] = 11.5;
    shown[7] = 12.0;

    let reason = failure(&pgs_job(dir.path(), &shown));

    assert!(reason.contains("changed a time"), "{reason}");
}
