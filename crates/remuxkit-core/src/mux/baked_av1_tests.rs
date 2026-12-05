//! A bake into AV1 on a GPU, whose frames the mux patches with the static
//! HDR10 values: the patch made for AV1, the rate of the track's file, and
//! the time base of a file that no rate fits

use std::fs::File;
use std::path::{Path, PathBuf};

use super::baked_tests::{baked, baking, in_nanos, times_file};
use super::encoded_tests::{job, picture_and_sound};
use super::tests::run;
use super::{BakedStream, Baking, IvfFile, Mux, MuxedTrack, Source};
use crate::dovi::IvfReader;
use crate::gpu_stream::tests::P3_1000_PATCH;
use crate::static_hdr10::tests::P3_1000_PROBED;
use crate::testing::av1::plain_av1_ivf;
use crate::testing::{self, AV1_PATTERN_FRAMES, probed};

/// The bake of track 1 of `input` on a GPU into the AV1 IVF file `ivf`,
/// timed by `times`, whose frames the mux patches with `P3_1000_PATCH`.
/// The track's file has the rate `ivf_rate`
fn patched_av1(input: &Path, ivf: &Path, times: PathBuf, ivf_rate: (u32, u32)) -> Baking {
    let stream = BakedStream::Av1(IvfFile {
        path: ivf.to_owned(),
        frame_rate: Some(ivf_rate),
        mappings: Vec::new(),
        times: Some(times),
    });

    Baking {
        gpu_stream_patch: Some(P3_1000_PATCH),
        ivf_rate: Some(ivf_rate),
        ..baking(0, 1, input, stream)
    }
}

/// The job of `bake` from `input`, which keeps the baked track, as track
/// 0 of the plan, and writes its file to `tapped`
fn tapped_job(dir: &Path, input: &Path, bake: Baking, tapped: &Path) -> Mux {
    let track = MuxedTrack {
        label: "0".to_owned(),
        tap: Some(tapped.to_owned()),
        ..baked(1)
    };

    job(
        dir,
        vec![
            Source::Matroska(input.to_owned()),
            Source::Baked(Box::new(bake)),
        ],
        vec![track],
    )
}

/// The times of `AV1_PATTERN_FRAMES` frames at 12 frames a second, in
/// nanoseconds
fn at_12_fps() -> Vec<u64> {
    (0..AV1_PATTERN_FRAMES as u64)
        .map(|frame| frame * 1_000_000_000 / 12)
        .collect()
}

/// A bake into AV1 on a GPU at 12 frames a second takes the patch's static
/// values in its first frame, as the probe reads them from the output and
/// from the track's file. The track's file counts the frames at the bake's
/// rate, which no common rate fits
#[test]
fn a_patched_av1_bake_and_its_file_hold_the_static_values_at_the_bakes_rate() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let ivf = plain_av1_ivf(&testing::ffmpeg(), dir.path());
    let times = times_file(dir.path(), "baked.txt", &at_12_fps());
    let bake = patched_av1(&input, &ivf, times, (12, 1));
    let tapped = at("tapped.ivf");
    let job = tapped_job(dir.path(), &input, bake, &tapped);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let header = IvfReader::new(File::open(&tapped).unwrap())
        .unwrap()
        .header();
    assert_eq!((header.rate, header.scale), (12, 1));
    for file in [&job.output, &tapped] {
        let video = probed(file).video(0).cloned().expect("a video track");
        let first_frame = video.bitstream.and_then(|frame| frame.hdr10);
        let first_frame = first_frame.expect("the first frame's static values");
        let light = (first_frame.max_cll, first_frame.max_fall);
        assert_eq!(light, (P3_1000_PROBED.max_cll, P3_1000_PROBED.max_fall));
        assert_eq!(first_frame.max_luminance, P3_1000_PROBED.max_luminance);
        assert!(first_frame.mastering_primaries.is_some(), "{file:?}");
    }
}

/// A bake into AV1 on a GPU whose frames lie on no frame rate has its file
/// written with a time base of a millisecond, each frame at its own time
/// in the output. The job warns of the file from the first frame off 25
/// fps on
#[test]
fn a_patched_av1_bake_whose_file_fits_no_rate_is_written_in_milliseconds_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let ivf = plain_av1_ivf(&testing::ffmpeg(), dir.path());
    // 25 frames a second, but for the fifth frame at 177 ms
    let listed: Vec<u64> = (0..AV1_PATTERN_FRAMES as u64)
        .map(|frame| if frame == 4 { 177 } else { 40 * frame })
        .collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let bake = patched_av1(&input, &ivf, times, (25, 1));
    let tapped = at("tapped.ivf");
    let job = tapped_job(dir.path(), &input, bake, &tapped);

    assert_eq!(
        run(&job).unwrap(),
        [
            "the frames of tapped.ivf lie at no steady frame rate from 0:00:00.177 on: the file \
             holds each frame's own time, which a mkvmerge mux of it does not read"
        ]
    );
    let mut reader = IvfReader::new(File::open(&tapped).unwrap()).unwrap();
    let header = reader.header();
    assert_eq!((header.rate, header.scale), (1000, 1));
    let mut millis = Vec::new();
    while let Some(frame) = reader.next_frame().unwrap() {
        millis.push(frame.time);
    }
    assert_eq!(millis, listed);
}
