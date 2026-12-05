//! The file a bake read, as the mux reads it for the bake's stream: the
//! move of that file's reader, the entry of the track that is not the
//! file's first, and the messages of a track the file no longer has

use std::fs;
use std::path::{Path, PathBuf};

use muxkit::id;
use tempfile::TempDir;

use super::baked_tests::{
    SOUND_UID, SOURCE_UID, baked, baked_stream, baking, hevc, in_nanos, kept, sound_before_0,
    times_file, times_of,
};
use super::encoded_mp4_tests::fed_carry;
use super::encoded_tests::{entry_of, job, picture_and_sound};
use super::tests::{self, run, text};
use super::{Baking, Mux, Source};
use crate::testing::{Element, cluster, ffmpeg_to_file, matroska, simple_block, with_track_edits};

/// The UID of the input's kept track
const INPUT_UID: u64 = 0x1A;

/// The times file `baked.txt` in `dir` of `baked_stream`'s 48 frames, 40
/// ms apart from 0
fn listed_40_ms_apart(dir: &Path) -> PathBuf {
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();

    times_file(dir, "baked.txt", &in_nanos(&listed))
}

/// An MP4 file in `dir` of a tone of AAC as track 1, in English, and a
/// picture of 128 by 72 as track 2, in French, two seconds each
fn sound_then_video_mp4(dir: &Path) -> PathBuf {
    #[rustfmt::skip]
    let args = [
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2",
        "-f", "lavfi", "-i", "testsrc2=size=128x72:rate=24:duration=2",
        "-map", "0:a", "-map", "1:v", "-c:a", "aac", "-c:v", "libx265", "-preset", "ultrafast",
        "-x265-params", "bframes=3:log-level=error", "-pix_fmt", "yuv420p",
        "-metadata:s:a:0", "language=eng", "-metadata:s:v:0", "language=fre",
    ];

    ffmpeg_to_file(dir, "sound-then-video.mp4", &args)
}

/// A Matroska source in `dir` whose track 1 is a sound, named and in
/// English, and whose track 2 is a video of 128x72 shown at 256x72, named
/// and in French. Each has a frame
fn sound_then_video_matroska(dir: &Path) -> PathBuf {
    let video = Element::Master(
        id::VIDEO,
        vec![
            Element::uint(id::PIXEL_WIDTH, 128),
            Element::uint(id::PIXEL_HEIGHT, 72),
            Element::uint(id::DISPLAY_WIDTH, 256),
            Element::uint(id::DISPLAY_HEIGHT, 72),
        ],
    );
    let sound = vec![text(id::NAME, "Commentary"), text(id::LANGUAGE, "eng")];
    let picture = vec![text(id::NAME, "Feature"), text(id::LANGUAGE, "fre"), video];
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            tests::entry(1, SOUND_UID, 2, "A_AC3", sound),
            tests::entry(2, SOURCE_UID, 1, "V_MPEGH/ISO/HEVC", picture),
        ],
    );
    let blocks = vec![
        simple_block(1, 0, b"a sound"),
        simple_block(2, 0, b"a frame"),
    ];
    let path = dir.join("sound-then-video.mkv");
    let file = matroska(vec![tests::info(None), tracks, cluster(0, blocks)]);
    fs::write(&path, file).unwrap();

    path
}

/// The bake of a Matroska extra whose sound starts 40 ms before 0 lies
/// where the plain remux of the extra puts the extra's video: 40 ms later.
/// The job keeps the extra's sound, so a reader reads the extra. The input
/// beside it, an MP4 file or a Matroska file that starts at 0, has a reader
/// of its own, which moves nothing of the extra
#[test]
fn a_bakes_stream_takes_the_move_of_its_own_files_reader() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let extra = sound_before_0(dir.path(), b"a frame");
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let times = listed_40_ms_apart(dir.path());
    let plain = Mux {
        output: at("plain.mkv"),
        ..job(
            dir.path(),
            vec![Source::Matroska(extra.clone())],
            vec![kept(0, 1, SOURCE_UID), kept(0, 2, SOUND_UID)],
        )
    };
    run(&plain).unwrap();
    let plainly = times_of(&plain.output, 1);
    assert_eq!(plainly[0], 40);

    let inputs = [
        (
            "an MP4 input",
            Source::Mp4(sound_then_video_mp4(dir.path())),
        ),
        (
            "a Matroska input",
            Source::Matroska(picture_and_sound(dir.path(), 2, 2, 0)),
        ),
    ];
    for (n, (shape, input)) in inputs.into_iter().enumerate() {
        let bake = baking(1, 1, &extra, hevc(stream.clone(), times.clone()));
        let sources = vec![
            input,
            Source::Matroska(extra.clone()),
            Source::Baked(Box::new(bake)),
        ];
        let tracks = vec![kept(0, 1, INPUT_UID), baked(2), kept(1, 2, SOUND_UID)];
        let job = Mux {
            output: at(&format!("baked-{n}.mkv")),
            ..job(dir.path(), sources, tracks)
        };
        run(&job).unwrap_or_else(|error| panic!("{shape}: {error}"));

        assert_eq!(times_of(&job.output, 2), plainly, "{shape}");
    }
}

/// A bake without a carry reads the entry of its track of the file, though
/// the file's first track is another. Its picture is the second track of a
/// Matroska file and of an MP4 file, after a sound. The baked track has the
/// picture's name, language and display size, and not the sound's
#[test]
fn a_baked_entry_is_its_own_tracks_and_not_the_files_first() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let times = listed_40_ms_apart(dir.path());
    let matroska = sound_then_video_matroska(dir.path());
    let mp4 = sound_then_video_mp4(dir.path());
    let sources = [
        ("Matroska", Source::Matroska(matroska.clone()), matroska),
        ("MP4", Source::Mp4(mp4.clone()), mp4),
    ];
    for (n, (shape, source, path)) in sources.into_iter().enumerate() {
        let bake = baking(0, 2, &path, hevc(stream.clone(), times.clone()));
        let job = Mux {
            output: at(&format!("baked-{n}.mkv")),
            ..job(
                dir.path(),
                vec![source, Source::Baked(Box::new(bake))],
                vec![baked(1)],
            )
        };
        run(&job).unwrap_or_else(|error| panic!("{shape}: {error}"));

        let entry = entry_of(&job.output, 1);
        assert_eq!(entry.child(id::LANGUAGE), Some(&b"fre"[..]), "{shape}");
        if shape == "Matroska" {
            assert_eq!(entry.child(id::NAME), Some(&b"Feature"[..]));
            let video = muxkit::ebml::children(entry.child(id::VIDEO).unwrap()).unwrap();
            let shown = muxkit::ebml::uint_child(&video, id::DISPLAY_WIDTH).unwrap();
            assert_eq!(shown, Some(256));
        }
    }
}

/// The message of the mux of `bake` from `source`, which keeps the baked
/// track alone and fails
fn failure_of(dir: &TempDir, source: Source, bake: Baking) -> String {
    let job = job(
        dir.path(),
        vec![source, Source::Baked(Box::new(bake))],
        vec![baked(1)],
    );

    match run(&job) {
        Ok(warnings) => panic!("the mux wrote its output: {warnings:?}"),
        Err(error) => error.to_string(),
    }
}

/// A track a bake read that its file no longer has fails the mux by the
/// name a message gives the bake's track: from a Matroska file, and from
/// an MP4 file whose track the mux reads for the carry. A track the MP4
/// reader cannot time fails the mux so too
#[test]
fn a_track_of_a_bake_that_the_file_no_longer_has_fails_the_mux_by_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let times = listed_40_ms_apart(dir.path());
    let baked_from = |path: &Path, number: u64, carried: bool| Baking {
        carry: carried.then(|| fed_carry(&dir, path, number)),
        ..baking(0, number, path, hevc(stream.clone(), times.clone()))
    };

    let matroska = picture_and_sound(dir.path(), 2, 2, 0);
    let gone = failure_of(
        &dir,
        Source::Matroska(matroska.clone()),
        baked_from(&matroska, 7, false),
    );
    assert_eq!(gone, "the source no longer has video #0");

    let mp4 = sound_then_video_mp4(dir.path());
    let gone = failure_of(&dir, Source::Mp4(mp4.clone()), baked_from(&mp4, 7, true));
    assert_eq!(gone, "the source no longer has video #0");

    let bytes = fs::read(&mp4).unwrap();
    let two_edits = at("two-edits.mp4");
    fs::write(
        &two_edits,
        with_track_edits(&bytes, 1, &[(500, 0), (500, 0)]),
    )
    .unwrap();
    let unread = failure_of(
        &dir,
        Source::Mp4(two_edits.clone()),
        baked_from(&two_edits, 2, true),
    );
    assert!(unread.starts_with("video #0 cannot be read: "), "{unread}");
}
