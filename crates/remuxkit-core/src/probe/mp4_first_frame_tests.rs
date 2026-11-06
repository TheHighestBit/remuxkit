use std::fs;
use std::path::{Path, PathBuf};

use super::{Mp4Answer, Mp4Refusal, Track, VideoTrack};
use crate::mp4::CarryEditRefusal;
use crate::testing::{self, PQ_COLOUR, ffmpeg_to_file, hevc_source, probed, with_track_edits};

/// A frame of 24000/1001 a second, in ticks of 24000 a second
const FRAME: i32 = 1001;

/// An empty edit, then the media from frame 60 for 1.5 s. Frame 48 is the
/// key sample at or before frame 60. The durations are in ticks of the
/// movie's 1000 a second
const PAST_A_LATER_KEY_SAMPLE: [(u32, i32); 2] = [(500, -1), (1500, 60 * FRAME)];

/// One edit of the media from frame 48, a key sample, for 2 s
const ON_A_LATER_KEY_SAMPLE: [(u32, i32); 1] = [(2000, 48 * FRAME)];

/// Writes an MP4 of one HEVC track of 96 frames at 24000/1001 a second into
/// `dir`. Its media runs in one edit from its first frame. Every 24th frame
/// is a key sample. The SEI of the first 48 frames says a MaxCLL of 1000.
/// The SEI of the others says 500
fn two_light_levels_mp4(dir: &Path) -> PathBuf {
    let ffmpeg = testing::ffmpeg();
    let segment = |name: &str, light: &str| {
        let path = dir.join(name);
        let params = format!("max-cll={light}:keyint=24:min-keyint=24:bframes=0");
        hevc_source(&ffmpeg, &[PQ_COLOUR], &["-x265-params", &params], &path);
        fs::read(path).unwrap()
    };
    let stream = dir.join("two.hevc");
    let segments = [
        segment("bright.hevc", "1000,400"),
        segment("dim.hevc", "500,100"),
    ];
    fs::write(&stream, segments.concat()).unwrap();
    let input = stream.to_string_lossy().into_owned();
    let args = [
        "-framerate",
        "24000/1001",
        "-i",
        &input,
        "-c",
        "copy",
        "-video_track_timescale",
        "24000",
    ];

    ffmpeg_to_file(dir, "two.mp4", &args)
}

/// `file` with the edit list of its track at `place` made `edits`, written
/// beside it as `name`
fn with_edits(file: &Path, name: &str, place: usize, edits: &[(u32, i32)]) -> PathBuf {
    let path = file.with_file_name(name);
    let edited = with_track_edits(&fs::read(file).unwrap(), place, edits);
    fs::write(&path, edited).unwrap();

    path
}

/// The MaxCLL of the first frame of each video track of `file`. Asserts
/// that each is the MaxCLL of the reader's first block of the track
fn first_frame_light_levels(file: &Path) -> Vec<u32> {
    let info = probed(file);
    let videos = info.tracks.iter().filter_map(|track| match track {
        Track::Video(video) => Some(video.as_ref()),
        _ => None,
    });
    let max_cll = |video: &VideoTrack| {
        let frame = video.bitstream.as_ref().and_then(|frame| frame.hdr10);
        let block = video.coded.as_ref().and_then(|coded| coded.hdr10);
        (
            frame.and_then(|hdr10| hdr10.max_cll),
            block.and_then(|hdr10| hdr10.max_cll),
        )
    };

    (videos.map(max_cll))
        .map(|(frame, block)| {
            assert_eq!(frame, block, "the frame of the reader's first block");
            frame.expect("the first frame's MaxCLL")
        })
        .collect()
}

/// A lossless cut of an MP4 keeps the sync sample ahead of its edit.
/// ffmpeg drops that sample's frame. The probe reads the frame of the
/// sample, and the HDR10 values of its SEI
#[test]
fn a_cut_mp4_has_the_first_frame_of_its_first_sample() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("pq.mkv");
    testing::pq_source(&testing::ffmpeg(), &[], &source);
    let source_text = source.to_string_lossy().into_owned();
    let args = ["-ss", "0.5", "-i", &source_text, "-c", "copy"];
    let path = ffmpeg_to_file(dir.path(), "cut.mp4", &args);

    let info = probed(&path);
    let video = info.video(0).expect("a video track");
    let facts = video.common.mp4.expect("the reader's facts");
    let moved = Mp4Refusal::CarryEdit(CarryEditRefusal::MovedStart);
    assert_eq!(facts.carry, Mp4Answer::Refused(moved), "a cut");
    let hdr10 = video.hdr10.expect("the first frame's HDR10 values");
    assert_eq!((hdr10.max_cll, hdr10.max_fall), (Some(1000), Some(400)));
}

/// The reader keeps an empty edit's media from the key sample at or before
/// its media time. ffmpeg starts there too, but drops that sample's frame
#[test]
fn an_mp4_delayed_past_a_key_sample_has_the_first_frame_of_that_sample() {
    let dir = tempfile::tempdir().unwrap();
    let source = two_light_levels_mp4(dir.path());

    let delayed = with_edits(&source, "delayed.mp4", 0, &PAST_A_LATER_KEY_SAMPLE);
    assert_eq!(first_frame_light_levels(&delayed), [500]);
}

/// The reader keeps the whole media of one media edit. ffmpeg starts the
/// edit at the key sample of its media time
#[test]
fn an_mp4_edited_from_a_later_key_sample_has_the_first_frame_of_its_first_sample() {
    let dir = tempfile::tempdir().unwrap();
    let source = two_light_levels_mp4(dir.path());

    let at_key = with_edits(&source, "at-key.mp4", 0, &ON_A_LATER_KEY_SAMPLE);
    assert_eq!(first_frame_light_levels(&at_key), [1000]);
}

/// Each video track's first frame is of its own first block
#[test]
fn each_video_track_of_an_mp4_has_the_first_frame_of_its_own_first_block() {
    let dir = tempfile::tempdir().unwrap();
    let source = two_light_levels_mp4(dir.path());
    let input = source.to_string_lossy().into_owned();
    let args = [
        "-i", &input, "-i", &input, "-map", "0:v", "-map", "1:v", "-c", "copy",
    ];
    let two_videos = ffmpeg_to_file(dir.path(), "two-videos.mp4", &args);

    let second_delayed = with_edits(&two_videos, "delayed.mp4", 1, &PAST_A_LATER_KEY_SAMPLE);
    assert_eq!(first_frame_light_levels(&second_delayed), [1000, 500]);
    let second_at_key = with_edits(&two_videos, "at-key.mp4", 1, &ON_A_LATER_KEY_SAMPLE);
    assert_eq!(first_frame_light_levels(&second_at_key), [1000, 1000]);
}
