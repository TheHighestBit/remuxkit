//! Bare files of sound with bytes ahead of their first frame: zeros, text,
//! the end of a frame that the file's start cut, and an ID3v2 tag. mkvmerge
//! leaves the bytes out and starts the count of frames at the first whole
//! frame, at 0 [measured]. ffmpeg gives the bytes ahead of an AC-3 or
//! E-AC-3 file's first frame as a packet of their own, and passes over
//! those of a DTS, TrueHD or MLP file [measured]

use std::path::Path;
use std::time::Duration;

use super::piped_sound_tests::{
    FrameBytes, ac3_frame_bytes, assert_counted, assert_frames, dts_core_bytes, encoded_tone,
    fixture, frames_of, frames_of_stream, sound_alone_job, truehd_unit_bytes, written,
};
use super::piped_sound_ticks_tests::{ac3_frame_bytes_at_44_1, ticked_job};
use super::tests::run;

/// An ID3v2.4 tag of one frame, without a footer: 28 bytes
fn id3v2() -> Vec<u8> {
    let frame = [&b"TIT2"[..], &[0, 0, 0, 8], &[0, 0], b"\0A title"].concat();
    let size = [0, 0, 0, frame.len() as u8];

    [&b"ID3"[..], &[4, 0, 0], &size, &frame].concat()
}

/// Bytes ahead of a stream's frames: what they are, their bytes, and the
/// whole frames that follow them
type Ahead = (&'static str, Vec<u8>, Vec<Vec<u8>>);

/// The bytes that may stand ahead of `frames`, a stream's frames: zeros,
/// text, the second half of the first frame, and an ID3v2 tag
fn ahead_of(frames: &[Vec<u8>]) -> [Ahead; 4] {
    let half = &frames[0][frames[0].len() / 2..];

    [
        ("zeros", vec![0; 1000], frames.to_vec()),
        ("text", b"no frame here, ".repeat(67), frames.to_vec()),
        ("a cut frame", half.to_vec(), frames[1..].to_vec()),
        ("an ID3v2 tag", id3v2(), frames.to_vec()),
    ]
}

/// A file of `frames` with `ahead` ahead of them, written to `name` in
/// `dir`
fn behind(dir: &Path, name: &str, ahead: &[u8], frames: &[Vec<u8>]) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, [ahead.to_vec(), frames.concat()].concat()).unwrap();

    path
}

/// A bare AC-3 or E-AC-3 file goes out from its first whole frame, at 0,
/// each frame at its count of frames from there. The bytes ahead are left
/// out, and the job warns once of their count. An AC-3 frame and an
/// E-AC-3 frame of six blocks hold 1536 samples (ATSC A/52), at 48 kHz and
/// at 44.1 kHz
#[test]
fn the_bytes_ahead_of_a_bare_ac3_files_first_frame_are_left_out_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let at_48 = encoded_tone(dir.path(), "48.ac3", 48_000, &["-c:a", "ac3"], "ac3");
    let at_44 = encoded_tone(dir.path(), "44.ac3", 44_100, &["-c:a", "ac3"], "ac3");
    let eac3 = encoded_tone(dir.path(), "48.eac3", 48_000, &["-c:a", "eac3"], "eac3");
    let cases = [
        (at_48, 48_000, ac3_frame_bytes as FrameBytes),
        (at_44, 44_100, ac3_frame_bytes_at_44_1),
        (eac3, 48_000, ac3_frame_bytes),
    ];

    for (path, rate, frame_bytes) in cases {
        let stream = std::fs::read(&path).unwrap();
        let frames = frames_of_stream(&stream, frame_bytes);
        assert_eq!(frames.concat(), stream, "{path:?}: the file is its frames");
        for (what, ahead, kept) in ahead_of(&frames) {
            let name = format!("{path:?} behind {what}");
            let ext = path.extension().unwrap().to_string_lossy();
            let file = behind(dir.path(), &format!("behind.{ext}"), &ahead, &kept);
            let job = ticked_job(file, frames_of(1536, rate));

            let warnings = run(&job).unwrap();

            let count = format!(" {} bytes ", ahead.len());
            assert_eq!(warnings.len(), 1, "{name}: {warnings:?}");
            assert!(warnings[0].contains(&count), "{name}: {warnings:?}");
            let (_, scale, packets) = written(&job);
            assert_frames(&packets, &kept, &name);
            assert_counted(&packets, 1536, rate.into(), scale, Duration::ZERO);
        }
    }
}

/// A bare DTS, TrueHD or MLP file goes out from its first whole frame, at
/// 0. ffmpeg passes over the bytes ahead, so the job does not see them,
/// and mkvmerge does not warn of them either [measured]. A DTS frame of the
/// fixture holds 512 samples (ETSI TS 102 114). A TrueHD or MLP access
/// unit at 48 kHz holds 40
#[test]
fn a_bare_dts_or_truehd_file_starts_at_its_first_whole_frame() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        ("tone.dts", 512, dts_core_bytes as FrameBytes),
        ("tone.thd", 40, truehd_unit_bytes),
        ("tone.mlp", 40, truehd_unit_bytes),
    ];

    for (name, samples, frame_bytes) in cases {
        let stream = std::fs::read(fixture(dir.path(), name)).unwrap();
        let frames = frames_of_stream(&stream, frame_bytes);
        assert_eq!(frames.concat(), stream, "{name}: the file is its frames");
        // ffmpeg starts a file cut inside a TrueHD unit at the next unit
        // that has a major sync [measured]
        let whole = ahead_of(&frames).into_iter();
        for (what, ahead, kept) in whole.filter(|(what, ..)| *what != "a cut frame") {
            let file = behind(dir.path(), &format!("behind-{name}"), &ahead, &kept);
            let job = match name.ends_with(".dts") {
                true => ticked_job(file, frames_of(512, 48_000)),
                false => sound_alone_job(file, None),
            };

            assert_eq!(
                run(&job).unwrap(),
                Vec::<String>::new(),
                "{name} behind {what}"
            );

            let (_, scale, packets) = written(&job);
            assert_frames(&packets, &kept, &format!("{name} behind {what}"));
            assert_counted(&packets, samples, 48_000, scale, Duration::ZERO);
        }
    }
}
