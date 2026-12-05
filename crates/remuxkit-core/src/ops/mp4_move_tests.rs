//! The move of an MP4 file's tracks: the plan's, which a bake, an
//! extraction and verify take, against the mux's own. Each is held on MP4
//! files that ffmpeg writes, and against the mux's plain remux

use std::fs::{self, File};
use std::path::Path;
use std::slice::from_ref;

use muxkit::MatroskaFile;

use super::bake_tests::{
    BAKED_AND_CARRIED, compiled, edit_video_intents, steps, the_bake, the_mux,
};
use super::graph::anchor;
use super::mkvmerge_move::output_move_nanos;
use super::mp4_bake_tests::baking_mp4;
use super::mux;
use super::mux_bakes_tests::context_of;
use super::tests::{run_clean, whole_job_tools};
use super::video_encode_tests::flac_audio;
use crate::fel::compose_track_tests::{DualLayerSource, ElParameterSets};
use crate::mp4::Movie;
use crate::mux::{Mux, mp4_move};
use crate::probe::{self, MediaInfo};
use crate::spec::{DvTarget, Extraction, FelUse, RemuxSpec, TrackRef, TrackTransform};
use crate::testing::{Mp4EditShapes, beside_primed_aac, ffmpeg_to_file};

const VIDEO: TrackRef = TrackRef::input(0);
const AUDIO: TrackRef = TrackRef::input(1);

/// The move the mux gives the tracks of MP4 file `path` in the job of
/// `mux`, the file being its input
fn moved_by_the_mux(mux: &Mux, path: &Path) -> i64 {
    let movie = Movie::read(&mut File::open(path).unwrap()).unwrap();
    let numbers = mux.numbers_in_the_move(0);

    mp4_move(&movie, path, &numbers).unwrap().nanos
}

/// Runs with MKVToolNix in tools/. ffmpeg copies the synthetic profile 7
/// source into an MP4 file, its EL in band, in each shape of its video's
/// edit list (`Mp4EditShapes`). The bake of each video is planned to the
/// move the mux gives the file's tracks, to the nanosecond. That is also
/// the move of the mux's plain remux of the file: its first frame of the
/// video lies at the reader's start of the video, moved, to the output's
/// tick
#[tokio::test]
async fn the_bakes_move_is_the_muxs_in_each_shape_of_edit_list() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let written = DualLayerSource::write(&tools.ffmpeg, dir.path());
    let own = written.write_mp4(dir.path(), "own.mp4", ElParameterSets::InSamples);
    let own = own.to_string_lossy().into_owned();
    // each copy keeps the Dolby Vision record
    let copied = ["-strict", "unofficial"];
    let into_mp4 = [&["-i", &own, "-c", "copy"][..], &copied].concat();
    let video = ffmpeg_to_file(dir.path(), "p7.mp4", &into_mp4);
    let shapes = Mp4EditShapes::write(dir.path(), &video, &copied, 1, "0.1");
    let shapes = [
        shapes.no_edits,
        shapes.from_first_frame,
        shapes.primed,
        shapes.primed_44100,
        shapes.cut,
        shapes.end_trimmed,
        shapes.delayed,
        shapes.delayed_beside_aac,
    ];
    for input in shapes {
        let probe = probe::probe_with(&tools, &input).await.unwrap();
        // the synthetic source's FEL does not brighten its picture
        let mut baked = baking_mp4(&probe, DvTarget::Profile81, None);
        edit_video_intents(&mut baked, |set| {
            set.encode.as_mut().unwrap().fel = Some(FelUse::Composed);
        });
        let graph = compiled(&baked, &probe);
        assert_eq!(steps(&graph), BAKED_AND_CARRIED, "{input:?}");
        let moved = the_bake(&graph).moved_nanos;
        assert_eq!(
            moved,
            moved_by_the_mux(the_mux(&graph), &input),
            "{input:?}"
        );

        let output = input.with_extension("mkv");
        let plain = RemuxSpec::keeping_all(&probe, &input, &output);
        assert!(mux::muxes(&plain, from_ref(&probe)), "{input:?}");
        run_clean(&tools, &plain).await;
        let start = probe
            .video(0)
            .and_then(|video| video.common.mp4?.start_nanos);
        let start = start.expect("the reader's start of the video");
        let (first, tick) = first_video_time_and_tick(&output);
        let moved_by_the_mux = first - i128::from(start);
        let apart = (i128::from(moved) - moved_by_the_mux).unsigned_abs();
        assert!(
            apart * 2 <= u128::from(tick),
            "{input:?}: the bake moves by {moved} ns, the mux by {moved_by_the_mux} ns"
        );
    }
}

/// The earliest time of a block of the first video track of the Matroska
/// file `file`, in nanoseconds, and the file's tick in nanoseconds
fn first_video_time_and_tick(file: &Path) -> (i128, u64) {
    let times = video_times(file);
    let read = MatroskaFile::open(File::open(file).unwrap()).unwrap();

    (times[0], read.info().timestamp_scale)
}

/// The time of each block of the first video track of the Matroska file
/// `file`, in nanoseconds, in the order of the times
fn video_times(file: &Path) -> Vec<i128> {
    let mut read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let video = read.tracks()[0].number().unwrap();
    let mut times = Vec::new();
    while let Some((track, packet)) = read.next_packet().unwrap() {
        if track == video {
            times.push(packet.time.as_nanos() as i128);
        }
    }
    times.sort_unstable();

    times
}

/// The samples the STREAMINFO of the FLAC file `file` counts: its 36 bits
/// from bit 108 of the block on (the FLAC format, STREAMINFO). The block
/// follows `fLaC` and its 4-byte header
fn flac_samples(file: &Path) -> u64 {
    let bytes = fs::read(file).unwrap();
    assert_eq!(&bytes[..4], b"fLaC");
    let info = &bytes[8..42];
    let low = u32::from_be_bytes(info[14..18].try_into().unwrap());

    (u64::from(info[13] & 0x0F) << 32) | u64::from(low)
}

/// The probe of an MP4 file that ffmpeg writes into `dir`: two seconds of
/// HEVC from 0, and beside it AAC whose priming the reader starts ahead of
/// the picture
async fn hevc_beside_primed_aac(
    tools: &crate::tools::Tools,
    dir: &Path,
) -> (MediaInfo, std::path::PathBuf) {
    let picture = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24:duration=2",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "log-level=error",
        "-pix_fmt",
        "yuv420p",
    ];
    let video = ffmpeg_to_file(dir, "video.mp4", &picture);
    let primed = beside_primed_aac(dir, "primed.mp4", &video, 48_000, 2, &[]);
    let probe = probe::probe_with(tools, &primed).await.unwrap();

    (probe, primed)
}

/// Runs with MKVToolNix in tools/. An MP4 file's AAC starts ahead of its
/// video by its priming. A job keeps the video alone and extracts the
/// AAC's encode to FLAC, which the mux feeds. The kept video lies where the
/// plain remux of the video alone puts it: the move counts the kept tracks
/// of the file, not a track read for its extraction alone. The extraction
/// holds the samples the extraction of the kept AAC's encode holds
#[tokio::test]
async fn a_track_fed_only_for_its_extraction_counts_in_no_move() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (probe, primed) = hevc_beside_primed_aac(&tools, dir.path()).await;
    let start_of = |track: TrackRef| {
        let common = probe.track(track.id).map(|(_, common)| common);
        common.and_then(|common| common.mp4?.start_nanos)
    };
    let (video_start, audio_start) = (start_of(VIDEO).unwrap(), start_of(AUDIO).unwrap());
    assert!(
        audio_start < video_start,
        "{audio_start} ns, {video_start} ns"
    );

    let files = |name: &str| dir.path().join(name);
    let mut extracting = RemuxSpec::keeping_all(&probe, &primed, files("extracting.mkv"));
    extracting.select_tracks(&[VIDEO]).unwrap();
    extracting.transforms = vec![flac_audio()];
    extracting.extracts = vec![Extraction::track(AUDIO, files("alone.flac"))];
    assert!(mux::muxes(&extracting, from_ref(&probe)));
    let graph = compiled(&extracting, &probe);
    assert_eq!(
        the_mux(&graph).numbers_in_the_move(0),
        [1],
        "the video's track_ID"
    );
    run_clean(&tools, &extracting).await;

    let mut plain = RemuxSpec::keeping_all(&probe, &primed, files("plain.mkv"));
    plain.select_tracks(&[VIDEO]).unwrap();
    run_clean(&tools, &plain).await;
    assert_eq!(
        video_times(&files("extracting.mkv")),
        video_times(&files("plain.mkv"))
    );

    let mut kept = RemuxSpec::keeping_all(&probe, &primed, files("kept.mkv"));
    kept.transforms = vec![flac_audio()];
    kept.extracts = vec![Extraction::track(AUDIO, files("kept.flac"))];
    run_clean(&tools, &kept).await;
    assert_eq!(
        flac_samples(&files("alone.flac")),
        flac_samples(&files("kept.flac"))
    );
}

/// Runs with MKVToolNix in tools/. The input's AAC starts ahead of its
/// video by its priming, and the job keeps the input's video alone. Beside
/// it the job keeps the AAC of a second file, encoded to FLAC. The encode
/// is made of the second file, and its track counts in no move of the
/// input, though the input's AAC has its track_ID. So the plan moves the
/// input as the plain remux of its video alone does, and so does the mux.
/// The input's video lies where that remux puts it
#[tokio::test]
async fn a_track_made_of_another_file_counts_in_no_move_of_the_input() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let files = |name: &str| dir.path().join(name);
    let (probe, primed) = hevc_beside_primed_aac(&tools, dir.path()).await;
    let other = files("other.mp4");
    fs::copy(&primed, &other).unwrap();
    let other_probe = probe::probe_with(&tools, &other).await.unwrap();
    let of_the_other = TrackRef::new(1, 1);

    let mut two = RemuxSpec::keeping_all(&probe, &primed, files("two.mkv"));
    two.add_extra(other, &other_probe).unwrap();
    two.select_tracks(&[VIDEO, of_the_other]).unwrap();
    two.transforms = vec![TrackTransform {
        track: of_the_other,
        ..flac_audio()
    }];
    let probes = [probe.clone(), other_probe];
    assert!(mux::muxes(&two, &probes));
    let graph = super::compile(&two, &context_of(&probes), anchor(&two));
    let mut plain = RemuxSpec::keeping_all(&probe, &primed, files("plain.mkv"));
    plain.select_tracks(&[VIDEO]).unwrap();

    let alone = from_ref(&probe);
    assert_eq!(
        output_move_nanos(&two, &probes, 0),
        output_move_nanos(&plain, alone, 0)
    );
    assert_eq!(
        moved_by_the_mux(the_mux(&graph), &primed),
        moved_by_the_mux(the_mux(&compiled(&plain, &probe)), &primed)
    );
    run_clean(&tools, &two).await;
    run_clean(&tools, &plain).await;
    assert_eq!(
        video_times(&files("two.mkv")),
        video_times(&files("plain.mkv"))
    );
}
