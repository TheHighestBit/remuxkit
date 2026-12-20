//! A VC-1 track of a transport stream, which ffmpeg's pipe has at the times
//! its frames are decoded at. The stream is written by hand, its frames at
//! times the test chose, and the output is held against those times and
//! the move the job names. The rule against a decode time that does not
//! rise is held on its own

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::ebml::{write_element, write_uint};
use muxkit::{TrackEntry, id};

use super::MuxError;
use super::piped_decode_times::DecodeTimes;
use super::piped_tests::{AC3_FRAME, AC3_FRAME_TICKS, ac3_frames, of_track, piped_job};
use super::tests::run;
use crate::testing::{
    TS_AC3, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TS_VC1, TS_VIDEO_STREAM, TsStream, TsUnit,
    Vc1Picture, mpeg_ts, vc1_entry_point, vc1_frame, vc1_sequence_header,
};

/// The ticks of 90 kHz of a frame at 25 frames a second
const FRAME_TICKS: u64 = 3600;

/// What a frame at 25 frames a second lasts
const FRAME: Duration = Duration::from_millis(40);

/// Where the stream's first frame is decoded, in ticks of 90 kHz
const START: u64 = 10 * TS_TICKS_PER_SECOND;

/// The frames of a group of pictures with B pictures, in the order they
/// are decoded in: each picture, and the frames it is decoded after and
/// shown after the first frame's decode time. I0 P3 B1 B2 P6 B4 B5, shown
/// as I0 B1 B2 P3 B4 B5 P6. A picture with B pictures ahead of it in the
/// order shown is decoded a frame before it is shown
const GROUP: [(Vc1Picture, u64, u64); 7] = [
    (Vc1Picture::I, 0, 1),
    (Vc1Picture::P, 1, 4),
    (Vc1Picture::B, 2, 2),
    (Vc1Picture::B, 3, 3),
    (Vc1Picture::P, 4, 7),
    (Vc1Picture::B, 5, 5),
    (Vc1Picture::B, 6, 6),
];

/// The frames of `group`, the first behind a sequence header and an entry
/// point. Each frame's payload has a length of its own
fn vc1_frames(group: &[(Vc1Picture, u64, u64)]) -> Vec<Vec<u8>> {
    let pictures = group.iter().enumerate();
    let mut frames: Vec<Vec<u8>> = pictures
        .map(|(n, (picture, ..))| vc1_frame(*picture, 40 + n))
        .collect();
    frames[0] = [
        vc1_sequence_header(64, 48),
        vc1_entry_point(),
        frames[0].clone(),
    ]
    .concat();

    frames
}

/// A transport stream of `GROUP` in VC-1 and of a second of AC-3 whose
/// first frame is presented `sound_ahead` ticks before the first picture
/// is, written as `in.ts` in `dir`
pub(super) fn vc1_and_ac3(dir: &Path, sound_ahead: u64) -> (PathBuf, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    vc1_of_group_and_ac3(dir, &GROUP, sound_ahead)
}

/// `vc1_and_ac3`, of the frames of `group`
fn vc1_of_group_and_ac3(
    dir: &Path,
    group: &[(Vc1Picture, u64, u64)],
    sound_ahead: u64,
) -> (PathBuf, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let pictures = vc1_frames(group);
    let units = (group.iter().zip(&pictures))
        .map(|((_, decoded, shown), frame)| TsUnit {
            pts: Some(START + shown * FRAME_TICKS),
            dts: Some(START + decoded * FRAME_TICKS),
            bytes: frame.clone(),
        })
        .collect();
    let picture = TsStream {
        pid: 0x1011,
        stream_type: TS_VC1,
        stream_id: TS_VIDEO_STREAM,
        language: None,
        units,
    };
    let sound = ac3_frames(dir);
    let sound_starts = START + FRAME_TICKS - sound_ahead;
    let timed = sound.iter().enumerate();
    let sound_stream = TsStream {
        pid: 0x1100,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: timed
            .map(|(n, frame)| TsUnit::at(sound_starts + n as u64 * AC3_FRAME_TICKS, frame.clone()))
            .collect(),
    };
    let path = dir.join("in.ts");
    std::fs::write(&path, mpeg_ts(&[picture, sound_stream])).unwrap();

    (path, pictures, sound)
}

/// The file's move puts the first picture where it is shown. Each VC-1
/// frame goes out at its decode time under the move. The first frame is
/// decoded a frame before 0, and goes out at 0, as mkvmerge writes it
/// [measured, mkvmerge v100]. The frames that follow keep their decode
/// times. The sound keeps its place against the picture, as the file has
/// it, and its frame that the move puts before 0 is left out with the
/// warning of any other track
#[test]
fn a_vc1_frame_goes_out_at_its_decode_time_and_at_0_where_the_move_puts_it_before() {
    let dir = tempfile::tempdir().unwrap();
    // two frames of AC-3, 64 ms, ahead of the first picture shown
    let (path, pictures, sound) = vc1_and_ac3(dir.path(), 2 * AC3_FRAME_TICKS);
    let moved = Duration::from_secs(10) + FRAME;
    let job = piped_job(path, -(moved.as_nanos() as i64), &[0, 1]);

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        ["track 1: 2 packets before the output's start left out"]
    );
    let decoded_at = [0, 0, 1, 2, 3, 4, 5].map(|frames| FRAME * frames);
    let expected: Vec<(Duration, Vec<u8>)> = decoded_at.into_iter().zip(pictures).collect();
    assert!(of_track(&job, 1) == expected, "{:?}", of_track(&job, 1));
    // the third frame of AC-3 is presented at the first picture's time
    let sound_at = (2..sound.len()).map(|n| AC3_FRAME * (n as u32 - 2));
    let expected: Vec<(Duration, Vec<u8>)> = sound_at.zip(sound[2..].iter().cloned()).collect();
    assert!(of_track(&job, 2) == expected, "the sound differs");
}

/// A move that puts no frame before 0 leaves each VC-1 frame at its
/// decode time under the move. The sound starts 5 frames of AC-3 ahead of
/// the first picture shown, and the move starts the file with the sound
#[test]
fn a_vc1_track_after_the_files_start_keeps_each_frames_decode_time() {
    let dir = tempfile::tempdir().unwrap();
    let (path, pictures, sound) = vc1_and_ac3(dir.path(), 5 * AC3_FRAME_TICKS);
    // the sound's first frame, 160 ms ahead of the picture's first shown
    let moved = Duration::from_secs(10) + FRAME - AC3_FRAME * 5;
    let job = piped_job(path, -(moved.as_nanos() as i64), &[0, 1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    // the first frame is decoded 200 ms after the sound's first is shown
    let first = AC3_FRAME * 5 - FRAME;
    let decoded_at = (0..7).map(|frames| first + FRAME * frames);
    let expected: Vec<(Duration, Vec<u8>)> = decoded_at.zip(pictures).collect();
    assert!(of_track(&job, 1) == expected, "{:?}", of_track(&job, 1));
    let sound_at = (0..sound.len()).map(|n| AC3_FRAME * n as u32);
    let expected: Vec<(Duration, Vec<u8>)> = sound_at.zip(sound).collect();
    assert!(of_track(&job, 2) == expected, "the sound differs");
}

/// An entry of `codec_id`
fn entry_of(codec_id: &str) -> TrackEntry {
    let mut data = Vec::new();
    write_uint(&mut data, id::TRACK_NUMBER, 1);
    write_uint(&mut data, id::TRACK_TYPE, 1);
    write_element(&mut data, id::CODEC_ID, codec_id.as_bytes());

    TrackEntry::from_source(&data).unwrap()
}

/// Each frame is decoded after the frame before it (ISO/IEC 13818-1,
/// 2.4.3.7). ffmpeg makes the decode time of a VC-1 frame up where its PES
/// packet states none: the presentation time of the frame before. A stream
/// of I and P pictures whose packets state presentation times alone has
/// its first two frames at one time in ffmpeg's stream, and each later one
/// a frame before mkvmerge's [measured, ffmpeg n8.1 and mkvmerge v100]. A
/// track at decode times whose time does not rise fails the read by name.
/// A track of another codec is not held to it
#[test]
fn a_vc1_frame_at_the_decode_time_of_the_frame_before_fails_the_read() {
    let entries = [entry_of("V_MS/VFW/FOURCC"), entry_of("V_MPEG2")];
    let mut times = DecodeTimes::new(&entries);
    let at = Duration::from_millis;
    for place in 0..2 {
        assert!(times.record_packet_time(place, at(40), "x").is_ok());
        assert!(times.record_packet_time(place, at(80), "x").is_ok());
    }

    let again = times.record_packet_time(0, at(80), "x");
    assert!(
        matches!(again, Err(MuxError::Failed(reason)) if reason.contains("the same decode time"))
    );
    assert!(times.record_packet_time(1, at(80), "x").is_ok());
    assert!(times.record_packet_time(1, at(60), "x").is_ok());
}

/// The read holds each VC-1 frame of ffmpeg's stream to the rule: two
/// frames of a transport stream whose PES packets state one decode time
/// fail the job by name
#[test]
fn a_piped_vc1_track_with_two_frames_at_one_decode_time_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    // `GROUP`, its first P picture decoded at the time of the I picture
    let mut group = GROUP;
    group[1].1 = 0;
    let (path, ..) = vc1_of_group_and_ac3(dir.path(), &group, 0);
    let job = piped_job(path, -10_040_000_000, &[0, 1]);

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("the same decode time"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
}
