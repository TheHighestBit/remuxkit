//! Bare HEVC streams through the muxer: streams that the bundle's libx265
//! encodes, which the output must hold picture for picture, each frame at
//! its count of frames and each keyframe flagged; the bound on what the
//! reader holds; and the spacing of the frames, as mkvmerge times them

use std::path::Path;
use std::time::Duration;

use muxkit::id;

use super::hevc_access_units_tests::{annex_b, bare_hevc_job, blocks, sets};
use super::hevc_record_tests::video_field;
use super::hevc_syntax_tests::{
    FD_NUT, I_SLICE, IDR_N_LP, P_SLICE, Sps, TRAIL_R, header, pps, slice, vps,
};
use super::tests::{output, run};
use super::{Mux, MuxError};
use crate::dovi::NalBuf;
use crate::testing::{self, hevc_source, run_tool};

/// The nanoseconds of a frame at 24000/1001 frames a second, cut to a whole
/// nanosecond, which the SPS of libx265's encode states
const FRAME_NANOS: u64 = 41_708_333;

/// The NAL unit types of H.265, table 7-1, that the tests look for: the
/// first and the last of IRAP pictures of slices, BLA_W_LP and CRA_NUT
const BLA_W_LP_TYPE: u8 = 16;
const CRA_TYPE: u8 = 21;

/// The md5 of each picture that the bundle's ffmpeg decodes of `file`, in
/// the order shown
fn pictures(file: &Path) -> Vec<String> {
    let file = file.to_str().unwrap();
    let (framemd5, _) = run_tool(
        &testing::ffmpeg(),
        &["-v", "error", "-i", file, "-f", "framemd5", "-"],
    );
    let lines = framemd5.lines().filter(|line| !line.starts_with('#'));

    lines
        .map(|line| line.rsplit(',').next().unwrap().trim().to_owned())
        .collect()
}

/// Where each unit of the Annex B stream `stream` starts, behind its start
/// code, and its type
fn unit_starts(stream: &[u8]) -> Vec<(usize, u8)> {
    (3..stream.len())
        .filter(|&at| stream[at - 3..at] == [0, 0, 1])
        .map(|at| (at, stream[at] >> 1 & 0x3F))
        .collect()
}

/// Whether the unit at `at` of `stream` is the first slice of a picture
fn starts_a_picture(stream: &[u8], (at, kind): (usize, u8)) -> bool {
    kind < 32 && stream[at + 2] & 0x80 != 0
}

/// The mux of the bare stream `stream` into a file beside it, run
fn muxed(stream: &Path) -> Mux {
    let job = bare_hevc_job(stream.to_owned(), 1 << 30);
    run(&job).unwrap();

    job
}

/// The output of `job` holds the pictures of the bare stream at `stream`,
/// in the order shown. Its frames lie at their counts of frames, after the
/// places of `ahead` frames shown ahead of them that are left out: sorted
/// by time, frame `k` lies at `ahead` + `k` frames, twice half of
/// `FRAME_NANOS`, to the nearest millisecond. A block is a keyframe where
/// it holds an IRAP picture, which libx265 writes of I slices
fn assert_holds_the_streams_pictures(job: &Mux, stream: &Path, ahead: usize) {
    assert_eq!(pictures(&job.output), pictures(stream));
    let blocks = blocks(job);
    let mut times: Vec<Duration> = blocks.iter().map(|block| block.time).collect();
    times.sort();
    for (k, time) in times.iter().enumerate() {
        let nanos = (ahead + k) as u64 * 2 * (FRAME_NANOS / 2);
        let millis = (nanos + 500_000) / 1_000_000;
        assert_eq!(*time, Duration::from_millis(millis), "frame {k}");
    }
    for (n, block) in blocks.iter().enumerate() {
        let irap = (block.units.iter()).any(|unit| {
            let kind = unit[0] >> 1 & 0x3F;
            (BLA_W_LP_TYPE..=CRA_TYPE).contains(&kind)
        });
        assert_eq!(block.keyframe, irap, "block {n}");
    }
}

#[test]
fn a_stream_with_b_pictures_comes_out_picture_for_picture() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let x265 = "keyint=24:min-keyint=24:bframes=3:log-level=error";
    hevc_source(
        &testing::ffmpeg(),
        &[],
        &["-x265-params", x265, "-f", "hevc"],
        &stream,
    );

    let job = muxed(&stream);

    assert_eq!(blocks(&job).len(), 48);
    assert_holds_the_streams_pictures(&job, &stream, 0);
}

/// The RASL pictures of an open GOP's CRA picture are read after it and
/// shown before it
#[test]
fn a_stream_of_open_gops_comes_out_picture_for_picture() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let x265 = "keyint=12:min-keyint=12:open-gop=1:bframes=4:log-level=error";
    hevc_source(
        &testing::ffmpeg(),
        &[],
        &["-x265-params", x265, "-f", "hevc"],
        &stream,
    );

    let job = muxed(&stream);

    assert_eq!(blocks(&job).len(), 48);
    assert_holds_the_streams_pictures(&job, &stream, 0);
}

/// A stream cut at its second CRA picture starts there. That picture's RASL
/// pictures refer to pictures ahead of the cut, and ffmpeg does not show
/// them either. They keep their places, which libx265's open GOPs show
/// ahead of the CRA picture
#[test]
fn a_stream_cut_at_its_second_cra_picture_comes_out_without_its_rasl_pictures() {
    let dir = tempfile::tempdir().unwrap();
    let whole = dir.path().join("whole.hevc");
    let x265 = "keyint=12:min-keyint=12:open-gop=1:bframes=4:log-level=error";
    hevc_source(
        &testing::ffmpeg(),
        &[],
        &["-x265-params", x265, "-f", "hevc"],
        &whole,
    );
    let bytes = std::fs::read(&whole).unwrap();
    let units = unit_starts(&bytes);
    let cras: Vec<usize> = (0..units.len())
        .filter(|&n| units[n].1 == CRA_TYPE && starts_a_picture(&bytes, units[n]))
        .collect();
    // the parameter sets, the delimiter and the SEI ahead of the picture
    // belong to its access unit
    let mut first = cras[1];
    while first > 0 && (32..=39).contains(&units[first - 1].1) {
        first -= 1;
    }
    let stream = dir.path().join("in.hevc");
    std::fs::write(&stream, &bytes[units[first].0 - 3..]).unwrap();

    let job = bare_hevc_job(stream.clone(), 1 << 30);
    let warnings = run(&job).unwrap();

    let cut = std::fs::read(&stream).unwrap();
    let in_stream = (unit_starts(&cut).into_iter())
        .filter(|&unit| starts_a_picture(&cut, unit))
        .count();
    let shown = pictures(&stream).len();
    assert_eq!(blocks(&job).len(), shown);
    let left_out = in_stream - shown;
    assert!(left_out > 0, "the CRA picture has RASL pictures");
    assert_eq!(
        warnings,
        [format!(
            "{left_out} frames at the stream's start refer to frames it does not hold, and are \
             left out"
        )]
    );
    assert_holds_the_streams_pictures(&job, &stream, left_out);
}

/// The reader holds a run of frames from one keyframe to the next until
/// the next keyframe is read. A run of more bytes than the mux holds fails
/// the job by name
#[test]
fn a_run_of_more_bytes_than_the_mux_holds_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let pictures: Vec<NalBuf> = (0..6)
        .map(|n| slice(TRAIL_R, P_SLICE, n + 1, n as u8))
        .collect();
    let units = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        pictures,
        vec![slice(IDR_N_LP, I_SLICE, 0, 9)],
    ]
    .concat();
    let bytes = annex_b(&units);
    std::fs::write(&stream, &bytes).unwrap();
    let held_by = |most_held_bytes| {
        let job = bare_hevc_job(stream.clone(), most_held_bytes);
        run(&job).map(|_| ())
    };

    // the stream's sets go ahead of the second keyframe too
    assert!(held_by(2 * bytes.len() as u64).is_ok());
    let failed = held_by(40);
    let Err(MuxError::Failed(reason)) = failed else {
        panic!("{failed:?}");
    };
    assert_eq!(
        reason,
        "the stream's frames from one keyframe to the next hold more than 40 bytes, more than \
         the mux holds"
    );
}

/// The read of a unit stops past the most bytes the mux holds. A unit
/// longer than that fails the job by name, as a run of more bytes does,
/// whatever its type. Filler data, which is left out, fails it too. The
/// stream goes through where the mux holds it
#[test]
fn a_unit_of_more_bytes_than_the_mux_holds_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let filler = [&header(FD_NUT, 0)[..], &vec![0xFF; 3 << 19], &[0x80]].concat();
    let units = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0), filler],
        vec![slice(TRAIL_R, P_SLICE, 1, 1)],
    ]
    .concat();
    std::fs::write(&stream, annex_b(&units)).unwrap();
    let held_by = |most_held_bytes| run(&bare_hevc_job(stream.clone(), most_held_bytes));

    assert!(held_by(8 << 20).is_ok());
    let failed = held_by(1 << 20);
    let Err(MuxError::Failed(reason)) = failed else {
        panic!("{failed:?}");
    };
    assert_eq!(
        reason,
        "the stream's frames from one keyframe to the next hold more than 1048576 bytes, more \
         than the mux holds"
    );
}

/// A frame whose time lies past the nanoseconds a time holds fails the job
/// by name, with its place in the order shown. A frame of 4,294,967,295
/// seconds puts frame 5 past 2^64 nanoseconds, and frame 4 short of them
#[test]
fn a_frame_whose_time_does_not_fit_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let sps = Sps {
        timing: Some((u32::MAX, 1)),
        ..Sps::default()
    };
    let mut units = vec![vps(), sps.nal(), pps(0, 0, false, 0)];
    units.push(slice(IDR_N_LP, I_SLICE, 0, 0));
    for frame in 1..6 {
        units.push(slice(TRAIL_R, P_SLICE, frame, frame as u8));
    }
    std::fs::write(&stream, annex_b(&units)).unwrap();

    let failed = run(&bare_hevc_job(stream, 1 << 30));

    let Err(MuxError::Failed(reason)) = failed else {
        panic!("{failed:?}");
    };
    assert_eq!(
        reason,
        "the stream's frame 5 in the order shown lies past the latest time a block holds"
    );
}

/// libx265 told the pictures are interlaced codes each picture it is given
/// as a field, and sets the VUI's field_seq_flag. The entry states the
/// height of a frame of two fields, as mkvmerge writes it: 144 for pictures
/// of 72 rows [measured, mkvmerge v100]
#[test]
fn a_stream_of_fields_states_the_height_of_a_frame_of_two() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let x265 = "interlace=tff:log-level=error";
    hevc_source(
        &testing::ffmpeg(),
        &[],
        &["-x265-params", x265, "-f", "hevc"],
        &stream,
    );

    let job = muxed(&stream);

    let file = output(&job);
    let entry = &file.tracks()[0];
    let sizes = [
        id::PIXEL_WIDTH,
        id::PIXEL_HEIGHT,
        id::DISPLAY_WIDTH,
        id::DISPLAY_HEIGHT,
    ]
    .map(|field| video_field(entry, field));
    assert_eq!(sizes, [Some(128), Some(144), Some(128), Some(144)]);
}

/// Bytes ahead of the first start code belong to no unit. The job warns of
/// them
#[test]
fn bytes_ahead_of_the_first_start_code_are_left_out_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let units = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![slice(TRAIL_R, P_SLICE, 1, 1)],
    ]
    .concat();
    std::fs::write(&stream, [&[0x47, 0x11, 0][..], &annex_b(&units)].concat()).unwrap();

    let job = bare_hevc_job(stream, 1 << 30);

    assert_eq!(
        run(&job).unwrap(),
        ["2 bytes ahead of the stream's first start code are left out"]
    );
    assert_eq!(blocks(&job).len(), 2);
}

/// mkvmerge times a bare stream's frames by half the DefaultDuration it is
/// given, cut to a whole nanosecond, twice over, where its command line
/// gives one, as remuxkit's has [measured]. At 2997/125 frames a second a
/// frame lasts 41,708,375 ns, and frames lie 41,708,374 ns apart: frame
/// 1003 at 41,833,499,122 ns, which rounds to 41,833 ms
#[test]
fn frames_lie_twice_half_the_default_duration_apart() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.hevc");
    let sps = Sps {
        timing: Some((125, 2997)),
        ..Sps::default()
    };
    let mut units = vec![vps(), sps.nal(), pps(0, 0, false, 0)];
    units.push(slice(IDR_N_LP, I_SLICE, 0, 0));
    for frame in 1..1004u64 {
        units.push(slice(TRAIL_R, P_SLICE, frame % 256, frame as u8));
    }
    std::fs::write(&stream, annex_b(&units)).unwrap();

    let job = muxed(&stream);

    let lasts = output(&job).tracks()[0].default_duration();
    assert_eq!(lasts, Some(Duration::from_nanos(41_708_375)));
    let blocks = blocks(&job);
    assert_eq!(blocks.len(), 1004);
    assert_eq!(blocks[1003].time, Duration::from_millis(41_833));
    for (k, block) in blocks.iter().enumerate() {
        let millis = (k as u64 * 41_708_374 + 500_000) / 1_000_000;
        assert_eq!(block.time, Duration::from_millis(millis), "frame {k}");
    }
}
