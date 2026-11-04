use std::fs::{self, File};
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};

use matroska_demuxer::{Frame, MatroskaFile};

use super::clock::{CarryEditRefusal, Move, TrackClock, rescaled_to_nearest, truncated_nanos};
use super::entry::{MatroskaEntry, MediaFacts};
use super::movie::Movie;
use crate::testing::{self, ffmpeg_to_file, mp4_box, mp4_full_box, run_tool};

/// The nanoseconds of a millisecond, the scale of ffmpeg's Matroska
const MILLISECOND: i64 = 1_000_000;

/// The nanoseconds of a microsecond. ffmpeg takes `-output_ts_offset` in
/// whole microseconds
const MICROSECOND: i64 = 1_000;

/// The microseconds of a second, ffmpeg's unit of a file's start
const MICROS_PER_SECOND: u32 = 1_000_000;

/// A file of a video track of one shape of edit list, the carry's answer
/// for that track, and whether ffmpeg's encode keeps the reader's times
pub(super) struct EditShape {
    pub(super) name: &'static str,
    pub(super) file: PathBuf,
    pub(super) refusal: Option<CarryEditRefusal>,
    pub(super) ffmpeg_agrees: bool,
}

/// The boxes of `body` from its start: each one's type and its whole bytes
fn boxes(body: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut found = Vec::new();
    let mut rest = body;
    while rest.len() >= 8 {
        let size = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        let kind = rest[4..8].try_into().unwrap();
        found.push((kind, &rest[..size]));
        rest = &rest[size..];
    }

    found
}

/// `whole`, a box, with its child of `kind` replaced by what `replace`
/// makes of it
fn with_child(whole: &[u8], kind: &[u8; 4], replace: impl FnOnce(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut replace = Some(replace);
    let mut children = Vec::new();
    for (child_kind, child) in boxes(&whole[8..]) {
        match replace.take_if(|_| &child_kind == kind) {
            Some(replace) => children.extend(replace(child)),
            None => children.extend_from_slice(child),
        }
    }

    mp4_box(whole[4..8].try_into().unwrap(), &children)
}

/// The MP4 `file` of one track, its `moov` last, with an edit list of
/// `edits`: each a segment duration and a media time
fn with_edits(file: &[u8], edits: &[(u32, i32)]) -> Vec<u8> {
    let top = boxes(file);
    let moov_at = file.len() - top.last().unwrap().1.len();
    assert_eq!(&top.last().unwrap().0, b"moov", "the moov comes last");
    let mut elst = (edits.len() as u32).to_be_bytes().to_vec();
    for &(duration, media_time) in edits {
        elst.extend(duration.to_be_bytes());
        elst.extend(media_time.to_be_bytes());
        elst.extend(0x1_0000u32.to_be_bytes());
    }

    let edts = mp4_box(b"edts", &mp4_full_box(b"elst", 0, 0, &elst));
    let moov = with_child(&file[moov_at..], b"trak", |trak| {
        with_child(trak, b"edts", |_| edts)
    });

    [&file[..moov_at], &moov].concat()
}

/// Files of the shapes of a video track's edit list that the carry takes
/// and refuses, written into `dir` from HEVC with B-frames and AAC that
/// the linked ffmpeg writes
pub(super) fn edit_shapes(dir: &Path) -> Vec<EditShape> {
    let video = "testsrc2=size=128x72:rate=24000/1001";
    let audio = "sine=frequency=440:sample_rate=48000:duration=3";
    let source = [
        "-f",
        "lavfi",
        "-i",
        video,
        "-f",
        "lavfi",
        "-i",
        audio,
        "-frames:v",
        "72",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "log-level=error:keyint=24:min-keyint=24:bframes=3",
        "-c:a",
        "aac",
    ];
    // ffmpeg's default: the video's edit starts at its first frame, and
    // the audio's skips the AAC priming
    let primed = ffmpeg_to_file(dir, "primed.mp4", &source);
    let primed_text = primed.to_string_lossy().into_owned();
    let video_only = ffmpeg_to_file(
        dir,
        "video.mp4",
        &["-i", &primed_text, "-map", "0:v", "-c", "copy"],
    );
    let no_edits = [
        "-i",
        &primed_text,
        "-map",
        "0:v",
        "-c",
        "copy",
        "-use_editlist",
        "0",
    ];
    let no_edits = ffmpeg_to_file(dir, "no-edits.mp4", &no_edits);
    let cut = [
        "-ss",
        "0.5",
        "-i",
        &primed_text,
        "-map",
        "0:v",
        "-c",
        "copy",
    ];
    let cut = ffmpeg_to_file(dir, "cut.mp4", &cut);

    let bytes = fs::read(&video_only).unwrap();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    let super::EditList::Media(edit) = movie.tracks[0].edits else {
        panic!("{:?}", movie.tracks[0].edits)
    };
    let (duration, media_time) = (edit.segment_duration as u32, edit.media_time as i32);
    let end_trimmed = dir.join("end-trimmed.mp4");
    fs::write(
        &end_trimmed,
        with_edits(&bytes, &[(duration * 2 / 3, media_time)]),
    )
    .unwrap();
    let delay = [(500, -1), (duration, media_time)];
    let delayed = dir.join("delayed.mp4");
    fs::write(&delayed, with_edits(&bytes, &delay)).unwrap();
    // AAC at 44.1 kHz primes 1024 samples, which are no whole number of
    // microseconds. The encode's offset rounds up
    let video_only_text = video_only.to_string_lossy().into_owned();
    let audio_44100 = "sine=frequency=440:sample_rate=44100:duration=3";
    let primed_44100 = [
        "-i",
        &video_only_text,
        "-f",
        "lavfi",
        "-i",
        audio_44100,
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-c:v",
        "copy",
        "-c:a",
        "aac",
    ];
    let primed_44100 = ffmpeg_to_file(dir, "primed-44100.mp4", &primed_44100);
    // the video's trak comes first
    let delayed_beside_audio = dir.join("delayed-beside-audio.mp4");
    let primed_bytes = fs::read(&primed).unwrap();
    fs::write(&delayed_beside_audio, with_edits(&primed_bytes, &delay)).unwrap();

    let shape = |name, file, refusal: Option<CarryEditRefusal>| EditShape {
        name,
        file,
        refusal,
        ffmpeg_agrees: refusal.is_none(),
    };
    let empty_edit = Some(CarryEditRefusal::EmptyEdit);
    vec![
        shape("no edit list", no_edits, None),
        shape("one edit from the first frame", video_only, None),
        shape(
            "one edit from the first frame, beside primed AAC",
            primed,
            None,
        ),
        shape(
            "one edit from the first frame, beside primed AAC at 44.1 kHz",
            primed_44100,
            None,
        ),
        shape("a lossless cut", cut, Some(CarryEditRefusal::MovedStart)),
        shape(
            "an end trim",
            end_trimmed,
            Some(CarryEditRefusal::TrimmedEnd),
        ),
        // alone, the move takes the empty edit out again, and ffmpeg keeps
        // the reader's times. Beside another track, ffmpeg's encoder puts
        // the frames on its grid of frames from 0, which an empty edit of
        // 500 ms is no step of. Each frame comes out half a millisecond
        // late
        EditShape {
            ffmpeg_agrees: true,
            ..shape("an empty edit, then the media", delayed, empty_edit)
        },
        shape(
            "an empty edit, then the media, beside primed AAC",
            delayed_beside_audio,
            empty_edit,
        ),
    ]
}

/// The video track of a file on the reader's clock
struct ReaderVideo {
    /// The times of its frames, in display order and in nanoseconds,
    /// after its edit and before the move
    times: Vec<i64>,
    /// The move of every track of the file
    moved: Move,
    /// The `mdhd` timescale
    timescale: u32,
    /// The carry's answer for the track
    refusal: Option<CarryEditRefusal>,
}

/// The video track of `file` on the reader's clock
fn reader_video(file: &Path) -> ReaderVideo {
    let bytes = fs::read(file).unwrap();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    let entries: Vec<MatroskaEntry> = (movie.tracks.iter())
        .map(|track| MatroskaEntry::read(&movie, track, &mut Cursor::new(&bytes)).unwrap())
        .collect();
    let clocks: Vec<TrackClock> = (movie.tracks.iter().zip(&entries))
        .map(|(track, entry)| TrackClock::of(track, movie.timescale, entry.packing).unwrap())
        .collect();
    let moved = Move::of(&clocks);
    let video = (entries.iter())
        .position(|entry| matches!(entry.media, MediaFacts::Video(_)))
        .unwrap();
    let mut times: Vec<i64> = clocks[video]
        .blocks(Move::default())
        .map(|block| block.time)
        .collect();
    times.sort_unstable();

    ReaderVideo {
        times,
        moved,
        timescale: movie.tracks[video].media.timescale,
        refusal: clocks[video].carry_edit_refusal(),
    }
}

/// The start of `file` as ffprobe gives it, in whole microseconds
fn ffprobe_start_micros(file: &Path) -> i64 {
    let text = file.to_string_lossy().into_owned();
    let start_of = [
        "-v",
        "error",
        "-show_entries",
        "format=start_time",
        "-of",
        "csv=p=0",
    ];
    let (start, _) = run_tool(&testing::ffprobe(), &[&start_of[..], &[&text]].concat());
    let start: f64 = start.trim().parse().unwrap();

    (start * f64::from(MICROS_PER_SECOND)).round() as i64
}

/// The offset of an encode of a file that starts at `start_micros`, in
/// nanoseconds: that start, with `moved` added. ffmpeg starts the file's
/// times at 0. The offset puts them back at the file's start, then moves
/// them as the reader moves the file's tracks.
///
/// The offset is rounded to whole microseconds. ffmpeg reads
/// `-output_ts_offset` as a duration of whole microseconds and drops the
/// digits past them (`parseutils.c:685-696`)
fn encode_offset(start_micros: i64, moved: Move) -> i64 {
    let offset = start_micros * MICROSECOND + moved.nanos;

    nearest(offset, MICROSECOND) * MICROSECOND
}

/// The file's start that ffmpeg takes off a frame of a track of
/// `timescale`, in nanoseconds: `start_micros` rounded to a tick of the
/// track, as `av_rescale_q` rounds it. Truncated to the nanosecond, as the
/// reader truncates a frame's time
fn start_in_ticks(start_micros: i64, timescale: u32) -> i64 {
    let micros = u64::try_from(start_micros).expect("a file that starts at 0 or later");
    let ticks = rescaled_to_nearest(micros, timescale, MICROS_PER_SECOND);

    truncated_nanos(ticks, timescale)
}

/// `nanos` in whole units of `unit` nanoseconds, to the nearest
fn nearest(nanos: i64, unit: i64) -> i64 {
    (nanos as f64 / unit as f64).round() as i64
}

/// The millisecond the encode writes a frame at whose time on the
/// reader's clock is `time`, before the move. ffmpeg rounds the frame's
/// time from `start`, the file's start in the track's ticks, and the
/// encode's `offset`, each on its own. All three are in nanoseconds. The
/// carry pairs them so (`dovi/carry/mod.rs`, `encoded_millis`), when the
/// source frame's time is `time` with `offset` added and `start` taken off.
///
/// A frame's time moved by the reader's move, less the offset, is not the
/// frame's time from the start. The offset rounds the moved start to the
/// microsecond. When it rounds up, a frame half a millisecond from the
/// start rounds down where ffmpeg rounds it up
fn expected_millis(time: i64, start: i64, offset: i64) -> i64 {
    nearest(time - start, MILLISECOND) + nearest(offset, MILLISECOND)
}

/// The times of the frames of the encode of the video track of `file` as
/// remuxkit's encode runs it, in milliseconds and in display order. The
/// encode's times are moved by `offset` nanoseconds
fn encode_times(file: &Path, offset: i64, dir: &Path) -> Vec<i64> {
    let text = file.to_string_lossy().into_owned();
    let offset = (offset as f64 / 1e9).to_string();
    let mut args = vec![
        "-drc_scale",
        "0",
        "-i",
        &text,
        "-map",
        "0:v:0",
        "-c:v:0",
        "mpeg4",
    ];
    args.extend(["-map_metadata", "-1", "-map_chapters", "-1"]);
    if offset != "0" {
        args.extend(["-output_ts_offset", &offset]);
    }

    args.extend(["-f", "matroska"]);
    let encoded = ffmpeg_to_file(dir, "encoded.mkv", &args);
    let mut demuxer = MatroskaFile::open(BufReader::new(File::open(&encoded).unwrap())).unwrap();
    assert_eq!(demuxer.info().timestamp_scale().get(), MILLISECOND as u64);
    let mut times = Vec::new();
    let mut frame = Frame::default();
    while demuxer.next_frame(&mut frame).unwrap() {
        times.push(frame.timestamp as i64);
    }

    times.sort_unstable();
    times
}

/// The linked ffmpeg's encode of each shape keeps the reader's times to
/// the millisecond where the carry takes the shape. ffmpeg drops the
/// frames outside an edit and starts the first kept frame at the edit, so
/// the times differ where the carry refuses the shape
#[test]
fn ffmpegs_encode_keeps_the_readers_times_where_the_carry_takes_the_shape() {
    let dir = tempfile::tempdir().unwrap();
    for shape in edit_shapes(dir.path()) {
        let video = reader_video(&shape.file);
        assert_eq!(video.refusal, shape.refusal, "{}", shape.name);
        let start_micros = ffprobe_start_micros(&shape.file);
        let offset = encode_offset(start_micros, video.moved);
        let start = start_in_ticks(start_micros, video.timescale);
        let encoded = encode_times(&shape.file, offset, dir.path());
        let expected: Vec<i64> = (video.times.iter())
            .map(|&time| expected_millis(time, start, offset))
            .collect();
        let name = shape.name;
        assert_eq!(
            expected == encoded,
            shape.ffmpeg_agrees,
            "{name}: {expected:?} against {encoded:?}"
        );
    }
}
