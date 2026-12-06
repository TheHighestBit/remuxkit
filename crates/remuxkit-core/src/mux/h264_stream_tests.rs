//! Bare H.264 streams through the muxer: streams that libx264 encodes,
//! checked in with their commands, which the output must hold picture for
//! picture, each frame at its count of frames, flagged and described as
//! mkvmerge writes them; the bound on what the reader holds; a time
//! that fits no block; pictures whose frames last another time than the
//! first keyframe's; and damaged copies of the fixtures

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::id;

use super::h264_access_units_tests::{
    bare_h264_job, failure, idr, job_of, p, sets, slice, times_of,
};
use super::read_first_sps;
use super::tests::{annex_b, blocks, output, pictures, run, video_field};
use super::{Mux, MuxError};
use crate::dovi::NalBuf;
use crate::probe::H264FirstSps;
use crate::testing::{H264_FILLER_DATA, H264Slice, H264Sps, h264_pps, h264_unit};

/// The fixture `name` of `tests/fixtures/bare-h264`, copied into `dir`
fn fixture(dir: &Path, name: &str) -> PathBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bare-h264");
    let copy = dir.join(name);
    std::fs::copy(fixtures.join(name), &copy).unwrap();

    copy
}

/// What mkvmerge v100 writes of a fixture [measured]: the
/// blocks it flags as keyframes and as discardable, by their places in
/// the file, its DefaultDuration, and its CodecPrivate
struct MkvmergesOutput {
    keyframes: &'static [usize],
    discardable: &'static [usize],
    default_duration: u64,
    record: &'static str,
}

/// The mux of the fixture `name` by remuxkit's framer, run
fn muxed(dir: &Path, name: &str) -> Mux {
    let job = bare_h264_job(fixture(dir, name), 1 << 30);
    run(&job).unwrap();

    job
}

/// The output of `job` holds the pictures of the bare stream at `stream`,
/// in the order shown, as the bundle's H.264 decoder decodes them. Sorted
/// by time, frame `k` lies at `k` frames of `frame_nanos`, to the nearest
/// millisecond. The blocks are flagged, and the entry is, as `measured`
/// says, with a frame of 64 by 48 pixels shown at that size
fn assert_holds_the_streams_pictures(
    job: &Mux,
    stream: &Path,
    frame_nanos: u64,
    measured: &MkvmergesOutput,
) {
    let blocks = blocks(job);
    let shown = pictures(stream);
    assert_eq!(shown.len(), blocks.len());
    assert_eq!(pictures(&job.output), shown);
    let mut times: Vec<Duration> = blocks.iter().map(|block| block.time).collect();
    times.sort();
    for (k, time) in times.iter().enumerate() {
        let millis = (k as u64 * frame_nanos + 500_000) / 1_000_000;
        assert_eq!(*time, Duration::from_millis(millis), "frame {k}");
    }
    let flagged = |flag: fn(&super::tests::Block) -> bool| {
        let places = blocks.iter().enumerate().filter(|(_, block)| flag(block));
        places.map(|(place, _)| place).collect::<Vec<usize>>()
    };
    assert_eq!(flagged(|block| block.keyframe), measured.keyframes);
    assert_eq!(flagged(|block| block.discardable), measured.discardable);

    let file = output(job);
    let entry = &file.tracks()[0];
    let sizes = [
        id::PIXEL_WIDTH,
        id::PIXEL_HEIGHT,
        id::DISPLAY_WIDTH,
        id::DISPLAY_HEIGHT,
    ]
    .map(|field| video_field(entry, field));
    assert_eq!(sizes, [Some(64), Some(48), Some(64), Some(48)]);
    let lasts = Duration::from_nanos(measured.default_duration);
    assert_eq!(entry.default_duration(), Some(lasts));
    let record = hex(entry.codec_private().unwrap());
    assert_eq!(record, measured.record);
}

/// `bytes` in hexadecimal digits
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Two fields of 1001/48000 of a second, each cut to a whole nanosecond
const FRAME_AT_23_976: u64 = 41_708_332;

/// Two fields of 1/50 of a second
const FRAME_AT_25: u64 = 40_000_000;

/// The record of the fixtures of libx264's High profile at level 1, whose
/// SPS states 24000/1001 frames a second [measured]
const HIGH_AT_23_976: &str =
    "0164000affe100166764000aacd9447b011000003e90000bb800f122596001000668ebe3cb22c0";

#[test]
fn a_stream_with_a_pyramid_of_b_pictures_comes_out_picture_for_picture() {
    let dir = tempfile::tempdir().unwrap();
    let job = muxed(dir.path(), "b-pyramid.h264");

    let measured = MkvmergesOutput {
        keyframes: &[0, 24],
        discardable: &[
            3, 4, 7, 8, 11, 12, 15, 16, 19, 20, 23, 27, 28, 31, 34, 35, 38, 41, 42, 46, 47,
        ],
        default_duration: 41_708_333,
        record: HIGH_AT_23_976,
    };
    assert_eq!(blocks(&job).len(), 48);
    let stream = dir.path().join("b-pyramid.h264");
    assert_holds_the_streams_pictures(&job, &stream, FRAME_AT_23_976, &measured);
}

/// The keyframes after the first are I pictures that follow a recovery
/// point. The B pictures read after one are shown ahead of it
#[test]
fn a_stream_of_open_gops_comes_out_picture_for_picture() {
    let dir = tempfile::tempdir().unwrap();
    let job = muxed(dir.path(), "open-gop.h264");

    let measured = MkvmergesOutput {
        keyframes: &[0, 9, 21, 36],
        discardable: &[
            3, 4, 7, 8, 11, 12, 15, 16, 19, 20, 23, 24, 27, 28, 31, 34, 35, 38, 41, 42, 46, 47,
        ],
        default_duration: 41_708_333,
        record: HIGH_AT_23_976,
    };
    assert_eq!(blocks(&job).len(), 48);
    let stream = dir.path().join("open-gop.h264");
    assert_holds_the_streams_pictures(&job, &stream, FRAME_AT_23_976, &measured);
}

/// libx264 writes a count of type 2 where it writes no B pictures
#[test]
fn a_stream_without_b_pictures_comes_out_picture_for_picture() {
    let dir = tempfile::tempdir().unwrap();
    let job = muxed(dir.path(), "no-b-pictures.h264");

    let measured = MkvmergesOutput {
        keyframes: &[0, 25],
        discardable: &[],
        default_duration: 40_000_000,
        record: "014d400affe10017674d400ad9047b011000000300100000030320f122648001000568ebc3cb20",
    };
    assert_eq!(blocks(&job).len(), 50);
    let stream = dir.path().join("no-b-pictures.h264");
    assert_holds_the_streams_pictures(&job, &stream, FRAME_AT_25, &measured);
}

/// The delimiters are left out, and the four slices of each picture are
/// one block
#[test]
fn a_stream_of_delimiters_and_four_slices_a_picture_comes_out_picture_for_picture() {
    let dir = tempfile::tempdir().unwrap();
    let job = muxed(dir.path(), "delimiters-and-slices.h264");

    let measured = MkvmergesOutput {
        keyframes: &[0, 25],
        discardable: &[3, 6, 9, 12, 15, 18, 21, 24, 28, 32, 35, 39, 42, 45, 48],
        default_duration: 40_000_000,
        record: "0164000affe100186764000aacd9447b011000000300100000030320f122596001000668ebe3cb22c0",
    };
    let blocks = blocks(&job);
    assert_eq!(blocks.len(), 50);
    for block in &blocks {
        let kinds = block.units.iter().map(|unit| unit[0] & 0x1F);
        let slices = kinds.filter(|kind| matches!(kind, 1 | 5)).count();
        assert_eq!(slices, 4);
        assert!(block.units.iter().all(|unit| unit[0] & 0x1F != 9));
    }
    let stream = dir.path().join("delimiters-and-slices.h264");
    assert_holds_the_streams_pictures(&job, &stream, FRAME_AT_25, &measured);
}

/// libx264 told the pictures are interlaced codes frames of pairs of
/// macroblocks, which the framer reads as frames: each of the frame's
/// height, at its count of frames. The plan refuses such a stream, so the
/// framer is held to mkvmerge's output alone
#[test]
fn an_interlaced_stream_of_frames_comes_out_picture_for_picture() {
    let dir = tempfile::tempdir().unwrap();
    let job = muxed(dir.path(), "mbaff.h264");

    let measured = MkvmergesOutput {
        keyframes: &[0, 25],
        discardable: &[3, 6, 9, 12, 15, 18, 21, 24, 28, 32, 35, 39, 42, 45, 48],
        default_duration: 40_000_000,
        record: "01640015ffe1001967640015acd9444fcb808800000300080000030190f8a14cb001000668fba3cb22c0",
    };
    assert_eq!(blocks(&job).len(), 50);
    let stream = dir.path().join("mbaff.h264");
    assert_holds_the_streams_pictures(&job, &stream, FRAME_AT_25, &measured);
}

/// The reader holds a run of frames from one keyframe to the next until
/// the next keyframe is read. A run of more bytes than the mux holds fails
/// the job by name, and so does a unit of more bytes, whatever its type
#[test]
fn a_run_or_a_unit_of_more_bytes_than_the_mux_holds_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.h264");
    let held_by = |units: &[NalBuf], most_held_bytes| {
        std::fs::write(&stream, annex_b(units)).unwrap();
        run(&bare_h264_job(stream.clone(), most_held_bytes)).map(|_| ())
    };
    let reason = |failed: Result<(), MuxError>| match failed {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    };

    let pictures: Vec<NalBuf> = (1..7).map(|n| p(n, 2 * n, n as u8)).collect();
    let run_of_seven = [sets(), vec![idr(0, 0)], pictures, vec![idr(1, 9)]].concat();
    assert!(held_by(&run_of_seven, 1 << 20).is_ok());
    assert_eq!(
        reason(held_by(&run_of_seven, 40)),
        "the stream's frames from one keyframe to the next hold more than 40 bytes, more than \
         the mux holds"
    );

    let filler = h264_unit(H264_FILLER_DATA, &[0xFF; 3 << 19]);
    let with_filler = [sets(), vec![idr(0, 0), filler, p(1, 2, 1)]].concat();
    assert!(held_by(&with_filler, 8 << 20).is_ok());
    assert_eq!(
        reason(held_by(&with_filler, 1 << 20)),
        "the stream's frames from one keyframe to the next hold more than 1048576 bytes, more \
         than the mux holds"
    );
}

/// A frame whose time lies past the nanoseconds a time holds fails the job
/// by name, with its place in the order shown. Fields of 4,294,967,295
/// seconds put frame 3 past 2^64 nanoseconds, and frame 2 short of them
#[test]
fn a_frame_whose_time_does_not_fit_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("in.h264");
    let sps = H264Sps {
        timing: Some((u32::MAX, 1)),
        ..H264Sps::default()
    };
    let mut units = vec![sps.nal(), h264_pps(0, 0, false), idr(0, 0)];
    units.extend((1..4).map(|n| p(n, 2 * n, n as u8)));
    std::fs::write(&stream, annex_b(&units)).unwrap();

    let failed = run(&bare_h264_job(stream, 1 << 30));

    let Err(MuxError::Failed(reason)) = failed else {
        panic!("{failed:?}");
    };
    assert_eq!(
        reason,
        "the stream's frame 3 in the order shown lies past the latest time a block holds"
    );
}

/// The frames of the stream lie one spacing apart, that of the SPS its
/// first keyframe names. A picture that is kept and names an SPS whose
/// frames last another time fails the job by name. One is a keyframe whose
/// SPS of the same id changed its timing. Another is a picture of a PPS
/// that names an SPS of another id
#[test]
fn a_picture_whose_frames_last_another_time_than_the_first_keyframes_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let at_100 = |id: u32| {
        let sps = H264Sps {
            id,
            timing: Some((1, 100)),
            ..H264Sps::default()
        };
        sps.nal()
    };
    let of_pps_1 = slice(H264Slice {
        pps_id: 1,
        frame_num: 2,
        order_count_lsb: 4,
        tag: 2,
        ..H264Slice::default()
    });
    let cases = [
        (
            [sets(), vec![idr(0, 0), p(1, 2, 1), at_100(0)]].concat(),
            idr(1, 2),
        ),
        (
            [sets(), vec![idr(0, 0), at_100(1), h264_pps(1, 1, false)]].concat(),
            of_pps_1,
        ),
    ];

    for (ahead, named) in cases {
        let at = annex_b(&ahead).len() + 4;
        let units = [ahead, vec![named, p(3, 6, 3)]].concat();
        assert_eq!(
            failure(&job_of(dir.path(), &units)),
            format!(
                "the unit at byte {at} of the stream is a slice that names an SPS whose frames \
                 last another time than those of the stream's first keyframe, which \
                 remuxkit's framer does not read"
            )
        );
    }
}

/// The frames compared are those mkvmerge times: a field of 20 ms where
/// the SPS states no timing, or a tick shorter than 5 µs. An SPS that no
/// kept picture names changes nothing, nor does one that the pictures
/// left out ahead of the first keyframe name. Each frame lies 40 ms on
#[test]
fn a_picture_whose_frames_last_as_long_as_the_first_keyframes_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let sps_of = |id: u32, timing| {
        H264Sps {
            id,
            timing,
            ..H264Sps::default()
        }
        .nal()
    };
    let untimed = vec![sps_of(0, None), h264_pps(0, 0, false)];
    let streams = [
        [untimed.clone(), vec![idr(0, 0), p(1, 2, 1)]].concat(),
        [sets(), vec![idr(0, 0), p(1, 2, 1), sps_of(0, None)]].concat(),
        [
            untimed,
            vec![
                idr(0, 0),
                p(1, 2, 1),
                sps_of(0, Some((4_999, 1_000_000_000))),
            ],
        ]
        .concat(),
        [
            sets(),
            vec![idr(0, 0), p(1, 2, 1), sps_of(1, Some((1, 100)))],
        ]
        .concat(),
    ];

    for stream in streams {
        let units = [stream, vec![idr(1, 2), p(1, 2, 3)]].concat();
        let times = times_of(dir.path(), &units);
        assert_eq!(times, [(0, true), (1, false), (2, true), (3, false)]);
    }
    let units = [
        vec![sps_of(0, Some((1, 100))), h264_pps(0, 0, false)],
        vec![p(5, 10, 0), p(6, 12, 1)],
        sets(),
        vec![idr(0, 2), p(1, 2, 3)],
    ];
    let times = times_of(dir.path(), &units.concat());
    assert_eq!(times, [(2, true), (3, false)]);
}

/// The probe reads a stream's first SPS for its picture order count type
/// and whether its pictures are frames alone: libx264 writes type 0 with B
/// pictures, type 2 without them, and frames of pairs of macroblocks where
/// the pictures are interlaced. A stream whose head holds no SPS, or whose
/// first SPS does not read, states none. The head holds 64 MiB
#[test]
fn the_probe_reads_the_first_sps_of_a_streams_head() {
    let dir = tempfile::tempdir().unwrap();
    let first_sps = |name| read_first_sps(&fixture(dir.path(), name));
    let of = |pic_order_cnt_type, frames_alone| {
        Some(H264FirstSps {
            pic_order_cnt_type,
            frames_alone,
        })
    };

    assert_eq!(first_sps("b-pyramid.h264"), of(0, true));
    assert_eq!(first_sps("no-b-pictures.h264"), of(2, true));
    assert_eq!(first_sps("mbaff.h264"), of(0, false));
    let without = dir.path().join("without.h264");
    std::fs::write(&without, annex_b(&[h264_pps(0, 0, false), idr(0, 0)])).unwrap();
    assert_eq!(read_first_sps(&without), None);
    let cut = dir.path().join("cut.h264");
    let sps = H264Sps::default().nal();
    std::fs::write(&cut, annex_b(&[sps[..6].to_vec()])).unwrap();
    assert_eq!(read_first_sps(&cut), None);

    let of_id_32 = H264Sps {
        id: 32,
        ..H264Sps::default()
    };
    let second = dir.path().join("second.h264");
    std::fs::write(&second, annex_b(&[of_id_32.nal(), sps.clone()])).unwrap();
    assert_eq!(read_first_sps(&second), None);
    let late = dir.path().join("late.h264");
    let filler = h264_unit(H264_FILLER_DATA, &[0xFF; 8 << 10]);
    std::fs::write(&late, annex_b(&[filler, sps])).unwrap();
    assert_eq!(read_first_sps(&late), of(0, true));
}

/// Numbers drawn by xorshift64 from a fixed seed
struct Draws(u64);

impl Draws {
    /// The next number drawn below `below`
    fn below(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;

        (self.0 % below as u64) as usize
    }
}

/// `stream` with one to three runs of up to 64 bytes damaged, at places
/// that `draws` draws: each run's bytes changed, cut out, or doubled. Also
/// what was done, in words
fn damaged(stream: &[u8], draws: &mut Draws) -> (Vec<u8>, String) {
    let mut bytes = stream.to_vec();
    let mut done = Vec::new();
    for _ in 0..1 + draws.below(3) {
        let at = draws.below(bytes.len());
        let length = (1 + draws.below(64)).min(bytes.len() - at);
        let run = at..at + length;
        match draws.below(3) {
            0 => {
                for byte in &mut bytes[run] {
                    *byte ^= 1 + draws.below(255) as u8;
                }
                done.push(format!("{length} bytes changed at {at}"));
            }
            1 => {
                bytes.drain(run);
                done.push(format!("{length} bytes cut out at {at}"));
            }
            _ => {
                let doubled = bytes[run].to_vec();
                bytes.splice(at..at, doubled);
                done.push(format!("{length} bytes doubled at {at}"));
            }
        }
    }

    (bytes, done.join(", "))
}

/// No damaged stream makes the reader panic. Of each job that writes its
/// output, the first block is a keyframe, and each block holds a slice. The
/// streams are 300 copies of the fixtures, each with runs of bytes changed,
/// cut out or doubled at places drawn from a fixed seed
#[test]
fn a_damaged_stream_comes_out_of_keyframes_and_slices_or_fails() {
    let dir = tempfile::tempdir().unwrap();
    let names = [
        "b-pyramid.h264",
        "open-gop.h264",
        "no-b-pictures.h264",
        "delimiters-and-slices.h264",
        "mbaff.h264",
    ];
    let fixtures: Vec<Vec<u8>> = (names.iter())
        .map(|name| std::fs::read(fixture(dir.path(), name)).unwrap())
        .collect();
    let stream = dir.path().join("damaged.h264");
    let job = bare_h264_job(stream.clone(), 1 << 30);
    let mut draws = Draws(0x9E37_79B9_7F4A_7C15);

    for case in 0..300 {
        let which = draws.below(fixtures.len());
        let (bytes, done) = damaged(&fixtures[which], &mut draws);
        let named = format!("case {case}, {} with {done}", names[which]);
        std::fs::write(&stream, bytes).unwrap();
        let _ = std::fs::remove_file(&job.output);
        let ran = std::panic::catch_unwind(AssertUnwindSafe(|| run(&job)));
        let Ok(ran) = ran else {
            panic!("{named}: the job panics");
        };
        if ran.is_err() {
            continue;
        }

        let blocks = blocks(&job);
        assert!(
            blocks[0].keyframe,
            "{named}: the first block is no keyframe"
        );
        for block in &blocks {
            let kinds = block.units.iter().filter_map(|unit| unit.first());
            let kinds = kinds.map(|header| header & 0x1F);
            let slices = kinds.filter(|kind| matches!(kind, 1 | 5)).count();
            assert!(
                slices > 0,
                "{named}: a block at {:?} holds no slice",
                block.time
            );
        }
    }
}
