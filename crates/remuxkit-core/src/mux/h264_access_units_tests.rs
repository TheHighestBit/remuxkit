//! A bare H.264 stream written by hand, unit by unit, through the muxer:
//! where its access units start and end, which units stay and which go,
//! and the order and the times of its frames. The model is mkvmerge's AVC
//! reader, measured on streams made by hand and by libx264, where the
//! tests say so. The first slice of a picture differs from the slice
//! before in one of the fields that ITU-T H.264 holds the same over the
//! slices of a picture. The picture order count is H.264's. A frame lies at
//! its place in the order of the counts of its run, from one keyframe to
//! the next, times the frame's duration.
//!
//! The SPS states fields of 1/50 of a second, so each frame lies on a whole
//! millisecond, 40 apart

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::EntryEdits;

use super::tests::{Block, annex_b, blocks, run};
use super::{Mux, MuxError, MuxedChapters, MuxedTrack, Source};
use crate::dovi::NalBuf;
use crate::spec::Edit;
use crate::testing::{
    H264_ACCESS_UNIT_DELIMITER, H264_B_SLICE, H264_END_OF_SEQUENCE, H264_END_OF_STREAM,
    H264_FILLER_DATA, H264_I_SLICE, H264_P_SLICE, H264_RECOVERY_POINT, H264_RECOVERY_POINT_PAYLOAD,
    H264_SI_SLICE, H264OrderCount, H264Slice, H264Sps, h264_pps, h264_sei, h264_unit,
};

/// A frame of the SPS of `sets`: two fields of 1/50 of a second
const FRAME: Duration = Duration::from_millis(40);

/// The SPS of fields of 1/50 of a second, 25 frames a second
pub(super) fn sps_at_25() -> H264Sps {
    H264Sps {
        timing: Some((1, 50)),
        ..H264Sps::default()
    }
}

/// The SPS at 25 frames a second, and a PPS of id 0 that names it
pub(super) fn sets() -> Vec<NalBuf> {
    vec![sps_at_25().nal(), h264_pps(0, 0, false)]
}

/// `slice` of the SPS at 25 frames a second, whose PPS has a frame's slice
/// state no count of its bottom
pub(super) fn slice(slice: H264Slice) -> NalBuf {
    slice.nal(&sps_at_25(), false)
}

/// The slice of an IDR picture of idr_pic_id `id`, which holds `tag`
pub(super) fn idr(id: u32, tag: u8) -> NalBuf {
    slice(H264Slice {
        idr: Some(id),
        slice_type: H264_I_SLICE,
        tag,
        ..H264Slice::default()
    })
}

/// The slice of a P picture that others refer to, of `frame_num` and
/// pic_order_cnt_lsb `lsb`, which holds `tag`
pub(super) fn p(frame_num: u32, lsb: u32, tag: u8) -> NalBuf {
    slice(H264Slice {
        frame_num,
        order_count_lsb: lsb,
        tag,
        ..H264Slice::default()
    })
}

/// The slice of a B picture that no other refers to, of `frame_num` and
/// pic_order_cnt_lsb `lsb`, which holds `tag`
pub(super) fn b(frame_num: u32, lsb: u32, tag: u8) -> NalBuf {
    slice(H264Slice {
        reference: false,
        slice_type: H264_B_SLICE,
        frame_num,
        order_count_lsb: lsb,
        tag,
        ..H264Slice::default()
    })
}

/// The mux of the bare H.264 stream at `path` into `out.mkv` beside it. The
/// mux holds `most_held_bytes` of a file at the most
pub(super) fn bare_h264_job(path: PathBuf, most_held_bytes: u64) -> Mux {
    let output = path.with_file_name("out.mkv");

    Mux {
        sources: vec![Source::BareH264(path)],
        output,
        webm: false,
        tracks: vec![MuxedTrack {
            source: 0,
            number: 0,
            label: "0".to_owned(),
            uid: 700,
            named: None,
            entry: EntryEdits::default(),
            sync: None,
            alone: false,
            tap: None,
            conversion: None,
        }],
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes,
    }
}

/// The job of `units` written as `in.h264` in `dir`
pub(super) fn job_of(dir: &Path, units: &[NalBuf]) -> Mux {
    let path = dir.join("in.h264");
    std::fs::write(&path, annex_b(units)).unwrap();

    bare_h264_job(path, 1 << 30)
}

/// The units of each block of the output of the job of `units`
pub(super) fn blocks_of(dir: &Path, units: &[NalBuf]) -> Vec<Vec<NalBuf>> {
    let job = job_of(dir, units);
    run(&job).unwrap();

    blocks(&job).into_iter().map(|block| block.units).collect()
}

/// Each block's time in frames, and its keyframe flag. Each block lies on
/// a frame
pub(super) fn times_in_frames(job: &Mux) -> Vec<(u32, bool)> {
    let in_frames = |block: Block| {
        let frames = (block.time.as_nanos() / FRAME.as_nanos()) as u32;
        assert_eq!(block.time, FRAME * frames, "a block between two frames");
        (frames, block.keyframe)
    };

    blocks(job).into_iter().map(in_frames).collect()
}

/// The times in frames and the keyframe flags of the output of `units`
pub(super) fn times_of(dir: &Path, units: &[NalBuf]) -> Vec<(u32, bool)> {
    let job = job_of(dir, units);
    run(&job).unwrap();

    times_in_frames(&job)
}

/// The reason of the failed mux of `job`
pub(super) fn failure(job: &Mux) -> String {
    match run(job) {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

/// A unit of `kind`, whose nal_ref_idc is 0, that holds `tag`
pub(super) fn unit(kind: u8, tag: u8) -> NalBuf {
    h264_unit(kind, &[tag, 0x80])
}

/// A slice starts a picture where it differs from the slice before in
/// frame_num, in its PPS, in nal_ref_idc being 0, in being of an IDR
/// picture, in idr_pic_id, in pic_order_cnt_lsb, or in
/// delta_pic_order_cnt_bottom. A slice that differs in none is of the same
/// picture, whatever its nal_ref_idc that is not 0. Each picture is a block
#[test]
fn a_slice_that_differs_from_the_slice_before_starts_a_picture() {
    let dir = tempfile::tempdir().unwrap();
    let bottom_order_sets = vec![
        sps_at_25().nal(),
        h264_pps(0, 0, true),
        h264_pps(1, 0, true),
    ];
    let of = |fields: H264Slice| fields.nal(&sps_at_25(), true);
    let first = H264Slice {
        frame_num: 1,
        order_count_lsb: 2,
        ..H264Slice::default()
    };
    let second = H264Slice {
        first_macroblock: 4,
        tag: 1,
        ..first
    };
    let blocks_after = |second: NalBuf| {
        let keyframe = of(H264Slice {
            idr: Some(0),
            slice_type: H264_I_SLICE,
            tag: 9,
            ..H264Slice::default()
        });
        let units = [bottom_order_sets.clone(), vec![keyframe, of(first), second]];
        blocks_of(dir.path(), &units.concat()).len() - 1
    };

    assert_eq!(blocks_after(of(second)), 1);
    let mut reference_3 = of(second);
    reference_3[0] |= 0x60;
    assert_eq!(blocks_after(reference_3), 1);
    let differing = [
        H264Slice {
            frame_num: 2,
            ..second
        },
        H264Slice {
            pps_id: 1,
            ..second
        },
        H264Slice {
            reference: false,
            ..second
        },
        H264Slice {
            idr: Some(0),
            slice_type: H264_I_SLICE,
            ..second
        },
        H264Slice {
            order_count_lsb: 3,
            ..second
        },
        H264Slice {
            below: -1,
            ..second
        },
    ];
    for (n, second) in differing.into_iter().enumerate() {
        assert_eq!(blocks_after(of(second)), 2, "case {n}");
    }

    // two IDR pictures one after the other differ in idr_pic_id
    let idr_slice = |id: u32, first_macroblock: u32| H264Slice {
        idr: Some(id),
        slice_type: H264_I_SLICE,
        first_macroblock,
        ..H264Slice::default()
    };
    let units = [
        bottom_order_sets.clone(),
        vec![
            of(idr_slice(0, 0)),
            of(idr_slice(0, 4)),
            of(idr_slice(1, 0)),
        ],
    ];
    assert_eq!(blocks_of(dir.path(), &units.concat()).len(), 2);
}

/// An SEI, a parameter set, and a unit of types 13, 14 and 16 to 18, which
/// mkvmerge takes as it takes an SEI, start an access unit where a picture
/// came since, and stay ahead of the next picture, in its block [measured]
#[test]
fn units_ahead_of_a_picture_stay_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let sei = h264_sei(&[(5, &[3; 17])]);
    let ahead = [
        vec![sei],
        sets(),
        [13, 14, 16, 17, 18].map(|kind| unit(kind, kind)).to_vec(),
    ]
    .concat();
    let units = [sets(), vec![idr(0, 0)], ahead.clone(), vec![p(1, 2, 1)]];

    let blocks = blocks_of(dir.path(), &units.concat());

    assert_eq!(
        blocks,
        [
            [sets(), vec![idr(0, 0)]].concat(),
            [ahead, vec![p(1, 2, 1)]].concat()
        ]
    );
}

/// A unit of type 0, 19, or 22 to 31 joins the access unit being read, and
/// starts none. The slices of an auxiliary coded picture stay in the block
/// of their primary picture. Between two slices of a picture such a unit
/// is passed over, as filler data is
#[test]
fn units_of_the_types_that_follow_a_first_slice_join_its_access_unit() {
    let dir = tempfile::tempdir().unwrap();
    let following = [0, 19, 22, 23, 24, 31]
        .map(|kind| unit(kind, kind))
        .to_vec();
    let second_slice = slice(H264Slice {
        idr: Some(0),
        slice_type: H264_I_SLICE,
        first_macroblock: 4,
        tag: 1,
        ..H264Slice::default()
    });
    let keyframe = [
        vec![idr(0, 0), unit(19, 1), second_slice],
        following.clone(),
    ]
    .concat();
    let units = [
        sets(),
        keyframe.clone(),
        vec![p(1, 2, 2)],
        following.clone(),
    ];

    let blocks = blocks_of(dir.path(), &units.concat());

    assert_eq!(
        blocks,
        [
            [sets(), keyframe].concat(),
            [vec![p(1, 2, 2)], following].concat()
        ]
    );
}

/// Access unit delimiters, ends of a sequence and of the stream, and
/// filler data are left out, as mkvmerge leaves them out [measured]
#[test]
fn delimiters_ends_and_filler_data_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let delimiter = unit(H264_ACCESS_UNIT_DELIMITER, 0x10);
    let units = [
        vec![delimiter.clone()],
        sets(),
        vec![idr(0, 0), unit(H264_FILLER_DATA, 0xFF)],
        vec![delimiter, p(1, 2, 1), unit(H264_END_OF_SEQUENCE, 0)],
        vec![idr(1, 2), unit(H264_END_OF_STREAM, 0)],
    ];

    let blocks = blocks_of(dir.path(), &units.concat());

    assert_eq!(
        blocks,
        [
            [sets(), vec![idr(0, 0)]].concat(),
            vec![p(1, 2, 1)],
            vec![idr(1, 2)]
        ]
    );
}

/// A slice of filler data between them leaves the slices of one picture in
/// one block. Any other unit between them fails the job by name, where
/// mkvmerge cuts the picture into blocks [measured]
#[test]
fn a_unit_between_the_slices_of_a_picture_fails_the_job_but_filler_data() {
    let dir = tempfile::tempdir().unwrap();
    let second_slice = slice(H264Slice {
        idr: Some(0),
        slice_type: H264_I_SLICE,
        first_macroblock: 4,
        tag: 1,
        ..H264Slice::default()
    });
    let between = |unit: NalBuf| [sets(), vec![idr(0, 0), unit, second_slice.clone()]].concat();

    let blocks = blocks_of(dir.path(), &between(unit(H264_FILLER_DATA, 0xFF)));
    assert_eq!(
        blocks,
        [[sets(), vec![idr(0, 0), second_slice.clone()]].concat()]
    );
    for unit in [
        h264_sei(&[(5, &[3; 17])]),
        unit(H264_ACCESS_UNIT_DELIMITER, 0x10),
        sps_at_25().nal(),
    ] {
        let units = between(unit);
        let at = annex_b(&units[..4]).len() + 4;
        assert_eq!(
            failure(&job_of(dir.path(), &units)),
            format!(
                "the unit at byte {at} of the stream is a slice of the picture ahead of the unit \
                 before it, which remuxkit's framer does not read"
            )
        );
    }
}

/// Pictures of counts 0, 6, 4 and 2 in the order decoded are shown in the
/// order of their counts. The blocks go out in the order decoded, each at
/// its place by its count
#[test]
fn a_run_with_b_pictures_goes_out_in_the_order_decoded_at_the_times_shown() {
    let dir = tempfile::tempdir().unwrap();
    let units = [sets(), vec![idr(0, 0), p(1, 6, 1), p(2, 4, 2), b(3, 2, 3)]];

    let times = times_of(dir.path(), &units.concat());

    assert_eq!(times, [(0, true), (3, false), (2, false), (1, false)]);
}

/// A count of type 0 takes its high part from the last reference picture:
/// pic_order_cnt_lsb that wraps past half its span of 256 moves it by the
/// span. Counts 0, 100, 200, then 44 is 300, then 250 of a picture no other
/// refers to, then 150 counted after 300 and not after 250, which is 406
#[test]
fn a_count_of_type_0_takes_its_high_part_across_a_wrap_of_its_low_bits() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![
            idr(0, 0),
            p(1, 100, 1),
            p(2, 200, 2),
            p(3, 44, 3),
            b(4, 250, 4),
            p(4, 150, 5),
        ],
    ];

    let times = times_of(dir.path(), &units.concat());

    let shown: Vec<u32> = times.into_iter().map(|(frame, _)| frame).collect();
    assert_eq!(shown, [0, 1, 2, 4, 3, 5]);
}

/// Where pic_order_cnt_lsb falls by half its span of 256 or more, the high
/// part of the count rises by the span. Where it rises by more than half,
/// the high part falls by the span. From 200, 72 falls by 128 and counts
/// 328. From 72, 200 rises by 128 alone and counts 456. B pictures of 300
/// and 400 lie between them
#[test]
fn a_count_of_type_0_wraps_where_its_low_bits_move_by_half_their_span() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![
            idr(0, 0),
            p(1, 100, 1),
            p(2, 200, 2),
            p(3, 72, 3),
            b(4, 44, 4),
            p(4, 200, 5),
            b(5, 144, 6),
        ],
    ];

    let times = times_of(dir.path(), &units.concat());

    let shown: Vec<u32> = times.into_iter().map(|(frame, _)| frame).collect();
    assert_eq!(shown, [0, 1, 2, 4, 3, 6, 5]);
}

/// A count of type 2 doubles frame_num from the start of the sequence, so
/// that the pictures are shown in the order decoded. frame_num of 4 bits
/// wraps from 15 to 0, and the frames after the wrap count 16 more
#[test]
fn a_count_of_type_2_counts_frame_num_across_its_wrap() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        order_count: H264OrderCount::Two,
        timing: Some((1, 50)),
        ..H264Sps::default()
    };
    let of = |frame_num: u32, reference: bool| {
        let fields = H264Slice {
            idr: (frame_num == 0).then_some(0),
            slice_type: if frame_num == 0 {
                H264_I_SLICE
            } else {
                H264_P_SLICE
            },
            reference,
            frame_num: frame_num % 16,
            tag: frame_num as u8,
            ..H264Slice::default()
        };
        fields.nal(&sps, false)
    };
    let mut units = vec![sps.nal(), h264_pps(0, 0, false)];
    units.extend((0..14).map(|frame_num| of(frame_num, true)));
    // a picture no other refers to shares frame_num with the next
    units.extend([
        of(14, false),
        of(14, true),
        of(15, true),
        of(16, true),
        of(17, true),
    ]);

    let times = times_of(dir.path(), &units);

    let shown: Vec<u32> = times.into_iter().map(|(frame, _)| frame).collect();
    assert_eq!(shown, (0..19).collect::<Vec<u32>>());
}

/// A frame's count is the lower of its top count and its bottom count,
/// which delta_pic_order_cnt_bottom sets apart from the top. A P picture of
/// a top of 4 and a bottom of 1 is shown ahead of a B picture of 2
#[test]
fn a_frames_count_is_the_lower_of_its_top_and_bottom_counts() {
    let dir = tempfile::tempdir().unwrap();
    let of = |fields: H264Slice| fields.nal(&sps_at_25(), true);
    let units = [
        vec![sps_at_25().nal(), h264_pps(0, 0, true)],
        vec![
            of(H264Slice {
                idr: Some(0),
                slice_type: H264_I_SLICE,
                ..H264Slice::default()
            }),
            of(H264Slice {
                frame_num: 1,
                order_count_lsb: 4,
                below: -3,
                tag: 1,
                ..H264Slice::default()
            }),
            of(H264Slice {
                reference: false,
                slice_type: H264_B_SLICE,
                frame_num: 2,
                order_count_lsb: 2,
                tag: 2,
                ..H264Slice::default()
            }),
        ],
    ];

    let times = times_of(dir.path(), &units.concat());

    assert_eq!(times, [(0, true), (1, false), (2, false)]);
}

/// A picture of memory_management_control_operation 5 counts 0, and the
/// pictures after it count from it. Each picture ahead of it in the order
/// decoded is shown ahead of it. Of counts 0 and 10, then 20 with the
/// operation, then 2 and 1, the operation's picture is the third shown.
/// The operation counts behind other operations of the slice too
#[test]
fn a_picture_that_ends_the_references_is_shown_after_those_ahead_of_it() {
    let dir = tempfile::tempdir().unwrap();
    for unmarked_ahead in [0, 1] {
        let ends = slice(H264Slice {
            frame_num: 2,
            order_count_lsb: 20,
            ends_references: true,
            unmarked_ahead,
            tag: 2,
            ..H264Slice::default()
        });
        let units = [
            sets(),
            vec![idr(0, 0), p(1, 10, 1), ends, p(1, 2, 3), b(2, 1, 4)],
        ];

        let times = times_of(dir.path(), &units.concat());

        let shown: Vec<u32> = times.into_iter().map(|(frame, _)| frame).collect();
        assert_eq!(shown, [0, 1, 2, 4, 3], "{unmarked_ahead} ahead");
    }
}

/// The counts of an epoch lie past those of the epoch before however far
/// they run. Of pic_order_cnt_lsb of 16 bits, counts 0 and 5000, then a
/// picture of memory_management_control_operation 5, which counts 0, and 2
/// after it, are shown in the order decoded
#[test]
fn a_count_after_a_picture_that_ends_the_references_lies_past_any_before() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        order_count: H264OrderCount::Zero {
            lsb_bits_minus4: 12,
        },
        ..sps_at_25()
    };
    let of = |fields: H264Slice| fields.nal(&sps, false);
    let units = [
        vec![sps.nal(), h264_pps(0, 0, false)],
        vec![
            of(H264Slice {
                idr: Some(0),
                slice_type: H264_I_SLICE,
                ..H264Slice::default()
            }),
            of(H264Slice {
                frame_num: 1,
                order_count_lsb: 5000,
                tag: 1,
                ..H264Slice::default()
            }),
            of(H264Slice {
                frame_num: 2,
                order_count_lsb: 5002,
                ends_references: true,
                tag: 2,
                ..H264Slice::default()
            }),
            of(H264Slice {
                frame_num: 1,
                order_count_lsb: 2,
                tag: 3,
                ..H264Slice::default()
            }),
        ],
    ];

    let times = times_of(dir.path(), &units.concat());

    let shown: Vec<u32> = times.into_iter().map(|(frame, _)| frame).collect();
    assert_eq!(shown, [0, 1, 2, 3]);
}

/// Each run is put in order by itself, from one keyframe to the next. The
/// second run's frames lie after the first's
#[test]
fn two_runs_are_each_in_the_order_of_their_counts_one_after_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let run_of_three = |id| vec![idr(id, 0), p(1, 4, 1), b(2, 2, 2)];
    let units = [sets(), run_of_three(0), run_of_three(1)];

    let times = times_of(dir.path(), &units.concat());

    assert_eq!(
        times,
        [
            (0, true),
            (2, false),
            (1, false),
            (3, true),
            (5, false),
            (4, false)
        ]
    );
}

/// The pictures ahead of the first keyframe are left out, and keep their
/// places in the order shown. So are the pictures whose PPS the stream has
/// not given by then. The sets after them start the keyframe's access
/// unit, as they start one after any picture. The job warns of the frames
/// left out
#[test]
fn a_stream_that_starts_ahead_of_its_first_keyframe_leaves_those_frames_out() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        vec![p(5, 10, 0), p(6, 12, 1)],
        sets(),
        vec![idr(0, 2), p(1, 2, 3)],
    ];
    let job = job_of(dir.path(), &units.concat());

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        ["2 frames at the stream's start refer to frames it does not hold, and are left out"]
    );
    let units: Vec<Vec<NalBuf>> = blocks(&job).into_iter().map(|block| block.units).collect();
    assert_eq!(
        units,
        [[sets(), vec![idr(0, 2)]].concat(), vec![p(1, 2, 3)]]
    );
    assert_eq!(times_in_frames(&job), [(2, true), (3, false)]);

    // the sets ahead of pictures that read, ahead of the first keyframe,
    // stay with the keyframe that the sets come again ahead of
    let units = [
        sets(),
        vec![p(5, 10, 0), p(6, 12, 1)],
        sets(),
        vec![idr(0, 2), p(1, 2, 3)],
    ];
    let job = job_of(dir.path(), &units.concat());
    run(&job).unwrap();
    let units: Vec<Vec<NalBuf>> = blocks(&job).into_iter().map(|block| block.units).collect();
    assert_eq!(
        units,
        [[sets(), vec![idr(0, 2)]].concat(), vec![p(1, 2, 3)]]
    );
}

/// A picture that follows a recovery point is a keyframe, of I slices or of
/// P slices, and ends the run ahead of it, as mkvmerge flags it
/// [measured]. An I picture without one is no keyframe. The pictures read
/// after a first recovery point and shown ahead of it are kept
#[test]
fn a_picture_after_a_recovery_point_is_a_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let recovery_point = h264_sei(&[(H264_RECOVERY_POINT, &H264_RECOVERY_POINT_PAYLOAD)]);
    let i = |frame_num: u32, lsb: u32, tag: u8| {
        slice(H264Slice {
            slice_type: H264_I_SLICE,
            frame_num,
            order_count_lsb: lsb,
            tag,
            ..H264Slice::default()
        })
    };
    let units = [
        sets(),
        vec![
            recovery_point.clone(),
            i(5, 20, 0),
            b(6, 16, 1),
            p(6, 24, 2),
        ],
        vec![i(7, 28, 3), recovery_point, p(8, 32, 4), b(9, 30, 5)],
    ];

    let times = times_of(dir.path(), &units.concat());

    // the first run: 16, 20 and 24, then 28 with its run. The second: 32
    // and 30
    assert_eq!(
        times,
        [
            (1, true),
            (0, false),
            (2, false),
            (3, false),
            (5, true),
            (4, false)
        ]
    );
}

/// An SEI whose messages do not read stays where it lies, as a whole SEI
/// does, in the stream and at its end. A recovery point read ahead of the
/// message that does not read makes the next picture a keyframe
#[test]
fn an_sei_whose_messages_do_not_read_stays_where_it_lies() {
    let dir = tempfile::tempdir().unwrap();
    let recovery_point = (H264_RECOVERY_POINT, &H264_RECOVERY_POINT_PAYLOAD[..]);
    let whole = h264_sei(&[recovery_point, (5, &[7; 17])]);
    // the second message's 17 bytes, cut after 15
    let cut = whole[..whole.len() - 3].to_vec();
    // a message that states 200 bytes where 3 and the trailing bits follow
    let past_its_end = h264_unit(6, &[5, 200, 7, 7, 7, 0x80]);
    let i = slice(H264Slice {
        slice_type: H264_I_SLICE,
        frame_num: 2,
        order_count_lsb: 4,
        tag: 2,
        ..H264Slice::default()
    });
    let units = [
        sets(),
        vec![idr(0, 0), p(1, 2, 1), cut.clone(), i.clone(), p(3, 6, 3)],
        vec![past_its_end.clone(), p(4, 8, 4), past_its_end.clone()],
    ];
    let job = job_of(dir.path(), &units.concat());

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        [
            "the stream ends with units of an access unit that has no picture. They are left \
             out"
        ]
    );
    let units: Vec<Vec<NalBuf>> = blocks(&job).into_iter().map(|block| block.units).collect();
    assert_eq!(
        units,
        [
            [sets(), vec![idr(0, 0)]].concat(),
            vec![p(1, 2, 1)],
            vec![cut, i],
            vec![p(3, 6, 3)],
            vec![past_its_end, p(4, 8, 4)]
        ]
    );
    assert_eq!(
        times_in_frames(&job),
        [(0, true), (1, false), (2, true), (3, false), (4, false)]
    );
}

/// A picture that no other refers to and that follows a recovery point is
/// a keyframe, and discardable, as mkvmerge flags it [measured]
#[test]
fn a_picture_no_other_refers_to_after_a_recovery_point_is_a_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let recovery_point = h264_sei(&[(H264_RECOVERY_POINT, &H264_RECOVERY_POINT_PAYLOAD)]);
    let units = [
        sets(),
        vec![idr(0, 0), p(1, 4, 1), recovery_point, b(2, 2, 2)],
        vec![p(2, 8, 3), b(3, 6, 4), idr(1, 5), p(1, 2, 6)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    let flags: Vec<(bool, bool)> = (blocks(&job).iter())
        .map(|block| (block.keyframe, block.discardable))
        .collect();
    let (key, discardable, neither) = ((true, false), (false, true), (false, false));
    assert_eq!(
        flags,
        [
            key,
            neither,
            (true, true),
            neither,
            discardable,
            key,
            neither
        ]
    );
}

/// An IDR picture whose first slice is an I or an SI slice is a keyframe,
/// as mkvmerge flags it (`src/common/avc/es_parser.cpp`), and starts a
/// run. An IDR picture of P slices is none. It counts from 0
/// again all the same, and is shown after the pictures ahead of it
#[test]
fn an_idr_picture_of_i_or_si_slices_is_a_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let idr_of = |id: u32, slice_type: u32, tag: u8| {
        slice(H264Slice {
            idr: Some(id),
            slice_type,
            tag,
            ..H264Slice::default()
        })
    };
    let units = [
        sets(),
        vec![idr(0, 0), p(1, 4, 1)],
        vec![idr_of(1, H264_SI_SLICE, 2), p(1, 6, 3)],
        vec![idr_of(2, H264_P_SLICE, 4), p(1, 2, 5)],
    ];

    let times = times_of(dir.path(), &units.concat());

    assert_eq!(
        times,
        [
            (0, true),
            (1, false),
            (2, true),
            (3, false),
            (4, false),
            (5, false)
        ]
    );
}

/// Once a set of a new id, or new bytes under its id, comes after the
/// stream's first sets, each keyframe gets every set ahead of it: each SPS,
/// then each PPS, the latest of each id, in place of its own, ahead of the
/// other units ahead of it, as mkvmerge writes them [measured]. A keyframe
/// gets none ahead of it before
#[test]
fn once_a_set_changes_each_keyframe_gets_every_set_ahead_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let pps_1 = h264_pps(1, 0, false);
    let sei = h264_sei(&[(5, &[3; 17])]);
    let units = [
        sets(),
        vec![idr(0, 0), p(1, 2, 1)],
        vec![idr(1, 2)],
        vec![pps_1.clone(), p(1, 2, 3)],
        vec![sei.clone(), h264_pps(0, 0, false), idr(2, 4)],
    ];

    let blocks = blocks_of(dir.path(), &units.concat());

    let every_set = [sets(), vec![pps_1.clone()]].concat();
    assert_eq!(
        blocks,
        [
            [sets(), vec![idr(0, 0)]].concat(),
            vec![p(1, 2, 1)],
            vec![idr(1, 2)],
            vec![pps_1, p(1, 2, 3)],
            [every_set, vec![sei, idr(2, 4)]].concat(),
        ]
    );
}

/// A picture that no other refers to, of nal_ref_idc 0, is discardable, as
/// mkvmerge flags it [measured]
#[test]
fn a_picture_no_other_refers_to_is_discardable() {
    let dir = tempfile::tempdir().unwrap();
    let units = [sets(), vec![idr(0, 0), p(1, 4, 1), b(2, 2, 2)]];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    let discardable: Vec<bool> = blocks(&job).iter().map(|block| block.discardable).collect();
    assert_eq!(discardable, [false, false, true]);
}

/// An SPS of picture order count type 1, a slice of a field, a slice data
/// partition, a unit of a second view or layer, and a slice of a PPS the
/// stream has not given after the first keyframe each fail the job by
/// name. The message names where the unit starts
#[test]
fn a_unit_the_framer_does_not_take_fails_the_job_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let start = annex_b(&[sets(), vec![idr(0, 0)]].concat()).len() + 4;
    let failed = |inside: NalBuf| {
        let units = [sets(), vec![idr(0, 0), inside, p(1, 2, 1)]].concat();
        failure(&job_of(dir.path(), &units))
    };
    let named = |why: &str| format!("the unit at byte {start} of the stream {why}");

    let of_type_1 = H264Sps {
        order_count: H264OrderCount::One,
        ..sps_at_25()
    };
    assert_eq!(
        failed(of_type_1.nal()),
        named("is an SPS of picture order count type 1, which remuxkit's framer does not read")
    );
    for kind in [2, 3, 4] {
        assert_eq!(
            failed(unit(kind, 0)),
            named("is a slice data partition, which remuxkit's framer does not read")
        );
    }
    for kind in [15, 20, 21] {
        assert_eq!(
            failed(unit(kind, 0)),
            named("is a unit of a second view or layer, which remuxkit's framer does not read")
        );
    }
    assert_eq!(
        failed(slice(H264Slice {
            pps_id: 9,
            frame_num: 1,
            ..H264Slice::default()
        })),
        named("is a slice that names PPS 9, which the stream has not given")
    );

    let fields = H264Sps {
        frames_alone: false,
        ..sps_at_25()
    };
    let units = [
        vec![fields.nal(), h264_pps(0, 0, false)],
        vec![
            H264Slice {
                idr: Some(0),
                slice_type: H264_I_SLICE,
                field: Some(false),
                ..H264Slice::default()
            }
            .nal(&fields, false),
        ],
    ];
    let start = annex_b(&units[0]).len() + 4;
    assert_eq!(
        failure(&job_of(dir.path(), &units.concat())),
        format!(
            "the unit at byte {start} of the stream is a slice of a field, and remuxkit's framer \
             reads frames alone"
        )
    );
}

/// A unit that ends ahead of its fields inside the stream fails the job by
/// name. One that the stream's end cuts is left out with a warning, and the
/// picture the stream holds whole ahead of it stays
#[test]
fn a_unit_the_framer_cannot_read_fails_the_job_or_ends_the_stream() {
    let dir = tempfile::tempdir().unwrap();
    let whole = [sets(), vec![idr(0, 0), p(1, 2, 1)]].concat();
    let cut_slice = p(2, 4, 2)[..2].to_vec();
    let cut_sps = sps_at_25().nal()[..6].to_vec();

    for cut in [cut_slice.clone(), cut_sps.clone()] {
        let job = job_of(dir.path(), &[whole.clone(), vec![cut]].concat());
        let warnings = run(&job).unwrap();
        assert_eq!(
            warnings,
            ["the stream ends inside a unit. The unit is left out"]
        );
        assert_eq!(blocks(&job).len(), 2);
    }

    let start = annex_b(&whole).len() + 4;
    let inside = [whole.clone(), vec![cut_slice, p(3, 6, 3)]].concat();
    assert_eq!(
        failure(&job_of(dir.path(), &inside)),
        format!("the unit at byte {start} of the stream cannot be read")
    );
}
