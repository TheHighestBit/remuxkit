use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use super::{ffmpeg_to_file, with_track_edits};
use crate::mp4::{EditList, Movie};

/// MP4 files of the shapes of a video track's edit list on which ffmpeg's
/// encode times are pinned (`mp4/ffmpeg_encode_times_tests.rs`). Each holds
/// the video of one MP4 file, which ffmpeg copies
pub struct Mp4EditShapes {
    /// The video without an edit list
    pub no_edits: PathBuf,
    /// The video in one edit from its first shown frame, as ffmpeg writes it
    pub from_first_frame: PathBuf,
    /// `from_first_frame` beside AAC at 48 kHz, whose edit skips its priming
    pub primed: PathBuf,
    /// `from_first_frame` beside AAC at 44.1 kHz. Its 1024 samples of
    /// priming are no whole number of microseconds, so an encode's offset
    /// rounds up
    pub primed_44100: PathBuf,
    /// A lossless cut of `from_first_frame` past its first frame. Its edit
    /// starts the media past that frame
    pub cut: PathBuf,
    /// `from_first_frame` with its edit ended at two thirds of the media
    pub end_trimmed: PathBuf,
    /// `from_first_frame` with an empty edit of half a second ahead of its
    /// media edit
    pub delayed: PathBuf,
    /// `primed` with an empty edit of half a second ahead of the video's
    /// media edit
    pub delayed_beside_aac: PathBuf,
}

impl Mp4EditShapes {
    /// The shapes of `video`, ffmpeg's MP4 of one video track in one edit
    /// from its first shown frame, written into `dir`. `copied` are the
    /// options of each copy ffmpeg makes of the video. A tone of AAC lasts
    /// `tone_secs`. The cut starts `cut_secs` seconds in
    pub fn write(
        dir: &Path,
        video: &Path,
        copied: &[&str],
        tone_secs: u32,
        cut_secs: &str,
    ) -> Mp4EditShapes {
        let text = video.to_string_lossy().into_owned();
        let copy = |name: &str, args: &[&str]| {
            ffmpeg_to_file(dir, name, &[args, &["-c", "copy"], copied].concat())
        };
        let no_edits = copy("no-edits.mp4", &["-i", &text, "-use_editlist", "0"]);
        let cut = copy("cut.mp4", &["-ss", cut_secs, "-i", &text]);
        let primed_at =
            |rate, name: &str| beside_primed_aac(dir, name, video, rate, tone_secs, copied);
        let (primed, primed_44100) = (
            primed_at(48_000, "primed.mp4"),
            primed_at(44_100, "primed-44100.mp4"),
        );

        // the video's trak comes first
        let written = |name: &str, file: &Path, edits: &[(u32, i32)]| {
            let path = dir.join(name);
            let rewritten = with_track_edits(&fs::read(file).unwrap(), 0, edits);
            fs::write(&path, rewritten).unwrap();
            path
        };
        // ffmpeg counts a movie's ticks by its tracks' timescales, so each
        // file has its own
        let delayed = |name: &str, file: &Path| {
            let (movie_timescale, edit) = video_edit_of(file);
            written(name, file, &[(movie_timescale / 2, -1), edit])
        };
        let (_, (duration, media_time)) = video_edit_of(video);
        let end_trim = [(duration * 2 / 3, media_time)];

        Mp4EditShapes {
            no_edits,
            end_trimmed: written("end-trimmed.mp4", video, &end_trim),
            delayed: delayed("delayed.mp4", video),
            delayed_beside_aac: delayed("delayed-beside-aac.mp4", &primed),
            from_first_frame: video.to_owned(),
            primed,
            primed_44100,
            cut,
        }
    }
}

/// The movie timescale of the MP4 file `file`, and the one media edit of
/// its first track: its duration in movie ticks and its media time
fn video_edit_of(file: &Path) -> (u32, (u32, i32)) {
    let bytes = fs::read(file).unwrap();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    let EditList::Media(edit) = movie.tracks[0].edits else {
        panic!("one media edit: {:?}", movie.tracks[0].edits)
    };
    let duration = u32::try_from(edit.segment_duration).unwrap();
    let media_time = i32::try_from(edit.media_time).unwrap();

    (movie.timescale, (duration, media_time))
}

/// ffmpeg's MP4 `name` in `dir` of the video of `video`, an MP4 file, beside
/// a tone of `tone_secs` in AAC at `rate`. ffmpeg's edit of the AAC skips
/// its priming. `copied` are further options of the copy
pub fn beside_primed_aac(
    dir: &Path,
    name: &str,
    video: &Path,
    rate: u32,
    tone_secs: u32,
    copied: &[&str],
) -> PathBuf {
    let video = video.to_string_lossy().into_owned();
    let tone = format!("sine=frequency=440:sample_rate={rate}:duration={tone_secs}");
    let args = [
        "-i", &video, "-f", "lavfi", "-i", &tone, "-map", "0:v", "-map", "1:a", "-c:v", "copy",
        "-c:a", "aac",
    ];

    ffmpeg_to_file(dir, name, &[&args[..], copied].concat())
}
