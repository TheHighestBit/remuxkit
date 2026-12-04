//! Where a picture of a bare H.264 stream starts among slices whose fields
//! do not tell the pictures apart. A primary picture holds each of its
//! macroblocks once, so a second slice of its first macroblock starts
//! another picture. A redundant picture's slices and the slices of the
//! colour planes coded apart each start at macroblock 0, and stay in their
//! picture. A slice of a PPS that the stream has not given starts a picture
//! behind a unit that is no slice, and ahead of the first keyframe that
//! picture is left out.
//!
//! The SPS states fields of 1/50 of a second, so each frame lies on a whole
//! millisecond, 40 apart

use super::h264_access_units_tests::{
    blocks_of, idr, job_of, p, sets, slice, sps_at_25, times_in_frames, times_of, unit,
};
use super::tests::{blocks, run};
use crate::dovi::NalBuf;
use crate::testing::{
    H264_ACCESS_UNIT_DELIMITER, H264_I_SLICE, H264Slice, H264Sps, h264_pps,
    h264_pps_of_redundant_pictures, h264_sei,
};

/// The slice of an IDR picture of idr_pic_id 0 whose first macroblock is
/// `first_macroblock`, which holds `tag`
fn idr_from(first_macroblock: u32, tag: u8) -> NalBuf {
    slice(H264Slice {
        idr: Some(0),
        slice_type: H264_I_SLICE,
        first_macroblock,
        tag,
        ..H264Slice::default()
    })
}

/// Two IDR pictures of the same idr_pic_id, each of one slice of
/// macroblock 0, are two pictures, with nothing between them or with a
/// delimiter, an SEI or the sets between them. Each is a keyframe
#[test]
fn a_second_slice_of_a_pictures_first_macroblock_starts_a_picture() {
    let dir = tempfile::tempdir().unwrap();
    let sei = h264_sei(&[(5, &[3; 17])]);
    let delimiter = unit(H264_ACCESS_UNIT_DELIMITER, 0x10);
    let between = |units: Vec<NalBuf>| {
        let stream = [sets(), vec![idr(0, 0)], units, vec![idr(0, 1)]].concat();
        let job = job_of(dir.path(), &stream);
        run(&job).unwrap();
        let blocks: Vec<Vec<NalBuf>> = blocks(&job).into_iter().map(|b| b.units).collect();
        assert_eq!(times_in_frames(&job), [(0, true), (1, true)]);
        blocks
    };
    let first = [sets(), vec![idr(0, 0)]].concat();

    assert_eq!(between(vec![]), [first.clone(), vec![idr(0, 1)]]);
    assert_eq!(between(vec![delimiter]), [first.clone(), vec![idr(0, 1)]]);
    assert_eq!(
        between(vec![sei.clone()]),
        [first.clone(), vec![sei, idr(0, 1)]]
    );
    assert_eq!(between(sets()), [first, [sets(), vec![idr(0, 1)]].concat()]);
}

/// With arbitrary slice order a picture's slice of macroblock 0 may come
/// after another of its slices, and continues the picture. A picture that
/// holds a slice of macroblock 0 ends at the next one
#[test]
fn a_slice_of_the_first_macroblock_that_comes_second_continues_its_picture() {
    let dir = tempfile::tempdir().unwrap();
    let first = vec![idr_from(4, 0), idr_from(0, 1)];
    let second = vec![idr_from(0, 2), idr_from(4, 3)];

    let blocks = blocks_of(
        dir.path(),
        &[sets(), first.clone(), second.clone()].concat(),
    );

    assert_eq!(blocks, [[sets(), first].concat(), second]);
}

/// The slices of a redundant picture, of redundant_pic_cnt above 0, start
/// at macroblock 0 and stay in the access unit of their primary picture
#[test]
fn a_redundant_pictures_slice_of_the_first_macroblock_continues_its_picture() {
    let dir = tempfile::tempdir().unwrap();
    let of = |fields: H264Slice, redundant_count: u32| {
        let fields = H264Slice {
            redundant_count: Some(redundant_count),
            ..fields
        };
        fields.nal(&sps_at_25(), false)
    };
    let idr_slice = |first_macroblock: u32, tag: u8| H264Slice {
        idr: Some(0),
        slice_type: H264_I_SLICE,
        first_macroblock,
        tag,
        ..H264Slice::default()
    };
    let p_slice = H264Slice {
        frame_num: 1,
        order_count_lsb: 2,
        tag: 4,
        ..H264Slice::default()
    };
    let sets = vec![sps_at_25().nal(), h264_pps_of_redundant_pictures(0, 0)];
    let keyframe = vec![
        of(idr_slice(0, 0), 0),
        of(idr_slice(4, 1), 0),
        of(idr_slice(0, 2), 1),
        of(idr_slice(4, 3), 1),
    ];
    let picture = vec![of(p_slice, 0), of(p_slice, 1)];

    let blocks = blocks_of(
        dir.path(),
        &[sets.clone(), keyframe.clone(), picture.clone()].concat(),
    );

    assert_eq!(blocks, [[sets, keyframe].concat(), picture]);
}

/// Where the SPS codes the colour planes apart, each plane's slices start
/// at macroblock 0, and the three planes are one picture
#[test]
fn the_slices_of_colour_planes_coded_apart_are_one_picture() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        chroma_format_idc: 3,
        separate_colour_planes: true,
        timing: Some((1, 50)),
        ..H264Sps::default()
    };
    let planes = |fields: H264Slice| {
        (0..3)
            .map(|colour_plane| {
                let plane = H264Slice {
                    colour_plane,
                    tag: fields.tag + colour_plane,
                    ..fields
                };
                plane.nal(&sps, false)
            })
            .collect::<Vec<NalBuf>>()
    };
    let sets = vec![sps.nal(), h264_pps(0, 0, false)];
    let keyframe = planes(H264Slice {
        idr: Some(0),
        slice_type: H264_I_SLICE,
        ..H264Slice::default()
    });
    let picture = planes(H264Slice {
        frame_num: 1,
        order_count_lsb: 2,
        tag: 3,
        ..H264Slice::default()
    });

    let blocks = blocks_of(
        dir.path(),
        &[sets.clone(), keyframe.clone(), picture.clone()].concat(),
    );

    assert_eq!(blocks, [[sets, keyframe].concat(), picture]);
}

/// Ahead of the first keyframe, a slice of a PPS that the stream has not
/// given starts a picture behind a unit that is no slice, and does not fail
/// the job. The picture is left out, and keeps its place. Without a unit
/// between them, a slice of a later macroblock is of the picture ahead of
/// it
#[test]
fn a_slice_of_an_unknown_pps_behind_a_unit_starts_a_picture_that_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let of_pps_5 = |first_macroblock: u32, tag: u8| {
        slice(H264Slice {
            pps_id: 5,
            first_macroblock,
            frame_num: 3,
            order_count_lsb: 6,
            tag,
            ..H264Slice::default()
        })
    };
    let sei = h264_sei(&[(5, &[3; 17])]);
    let behind = |between: Vec<NalBuf>| {
        let units = [
            vec![of_pps_5(0, 0)],
            between,
            vec![of_pps_5(4, 1)],
            sets(),
            vec![idr(0, 2), p(1, 2, 3)],
        ];
        let job = job_of(dir.path(), &units.concat());
        let warnings = run(&job).unwrap();
        (warnings, times_in_frames(&job))
    };

    let left_out = |frames: u32| {
        format!(
            "{frames} frames at the stream's start refer to frames it does not hold, and are \
             left out"
        )
    };
    assert_eq!(
        behind(vec![sei]),
        (vec![left_out(2)], vec![(2, true), (3, false)])
    );
    assert_eq!(
        behind(vec![]),
        (vec![left_out(1)], vec![(1, true), (2, false)])
    );
}

/// A slice of a PPS that the stream has not given, after a slice of a PPS
/// it has given, names another PPS, and starts a picture whatever its first
/// macroblock. Both pictures lie ahead of the first keyframe, and are left
/// out
#[test]
fn a_slice_of_an_unknown_pps_after_one_that_reads_starts_a_picture() {
    let dir = tempfile::tempdir().unwrap();
    let of_pps_7 = slice(H264Slice {
        pps_id: 7,
        first_macroblock: 4,
        frame_num: 5,
        order_count_lsb: 10,
        tag: 1,
        ..H264Slice::default()
    });
    let units = [
        sets(),
        vec![p(5, 10, 0), of_pps_7],
        sets(),
        vec![idr(0, 2), p(1, 2, 3)],
    ];

    let times = times_of(dir.path(), &units.concat());

    assert_eq!(times, [(2, true), (3, false)]);
}
