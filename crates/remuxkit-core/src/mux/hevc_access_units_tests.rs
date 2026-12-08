//! A bare HEVC stream written by hand, unit by unit, through the muxer:
//! where its access units start and end, which units stay and which go,
//! and the order and the times of its frames. The access units follow
//! ITU-T H.265, 7.4.2.4.4, and mkvmerge's HEVC reader where it takes units
//! of other types, which is the model. The picture order count follows
//! 8.3.1. A frame lies at its place in the order of the counts of its
//! run, from one keyframe to the next, times the spacing of the frames.
//!
//! The SPS states 1/25 of a second a frame, so each frame lies on a whole
//! millisecond, 40 apart

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::EntryEdits;

use super::hevc_syntax_tests::{
    AUD_NUT, B_SLICE, BLA_W_RADL, CRA_NUT, EOB_NUT, EOS_NUT, FD_NUT, I_SLICE, IDR_N_LP, IDR_W_RADL,
    P_SLICE, PREFIX_SEI_NUT, RADL_N, RADL_R, RASL_N, RASL_R, SUFFIX_SEI_NUT, Sps, TRAIL_N, TRAIL_R,
    VPS_NUT, header, later_slice, pps, slice, slice_of, vps,
};
use super::tests::{Block, annex_b, blocks, run};
use super::{BareHevc, Mux, MuxError, MuxedChapters, MuxedTrack, Source};
use crate::dovi::NalBuf;
use crate::spec::Edit;

/// The spacing of the frames of the SPS of `sets`, which states 1/25 of a
/// second
const FRAME: Duration = Duration::from_millis(40);

/// The default SPS, at 25 frames a second
pub(super) fn sps_at_25() -> Sps {
    Sps {
        timing: Some((1, 25)),
        ..Sps::default()
    }
}

/// A VPS, the SPS at 25 frames a second, and a PPS
pub(super) fn sets() -> Vec<NalBuf> {
    vec![vps(), sps_at_25().nal(), pps(0, 0, false, 0)]
}

/// The mux of the bare HEVC stream at `path` into `out.mkv` beside it. The
/// mux holds `most_held_bytes` of a file at the most
pub(super) fn bare_hevc_job(path: PathBuf, most_held_bytes: u64) -> Mux {
    let output = path.with_file_name("out.mkv");

    Mux {
        sources: vec![Source::BareHevc(BareHevc {
            path,
            dolby_vision_records: BTreeMap::new(),
            times: None,
        })],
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

/// The job of `units` written as `in.hevc` in `dir`
pub(super) fn job_of(dir: &Path, units: &[NalBuf]) -> Mux {
    let path = dir.join("in.hevc");
    std::fs::write(&path, annex_b(units)).unwrap();

    bare_hevc_job(path, 1 << 30)
}

/// The units of each block of `job`'s output
fn units_of_blocks(job: &Mux) -> Vec<Vec<NalBuf>> {
    blocks(job).into_iter().map(|block| block.units).collect()
}

/// Each block's time in frames, and its keyframe flag. Each block lies on
/// a frame
fn times_in_frames(job: &Mux) -> Vec<(u32, bool)> {
    let blocks = blocks(job).into_iter();
    let in_frames = |block: Block| {
        let frames = (block.time.as_nanos() / FRAME.as_nanos()) as u32;
        assert_eq!(block.time, FRAME * frames, "a block between two frames");
        (frames, block.keyframe)
    };

    blocks.map(in_frames).collect()
}

/// A unit of `kind` that holds `tag` after its header
fn unit(kind: u8, tag: u8) -> NalBuf {
    [&header(kind, 0)[..], &[tag, 0x80]].concat()
}

/// The reason of the failed mux of `job`
fn failure(job: &Mux) -> String {
    match run(job) {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

/// An access unit starts at an AUD, a VPS, an SPS, a PPS or a prefix SEI
/// where a picture came since the one before started, and at the first
/// slice of a picture. Units of the types H.265 reserves for what comes
/// ahead of a picture, 41 to 44 and 48 to 55, start one too, as mkvmerge
/// takes them. The units ahead of a picture stay with it
#[test]
fn each_unit_that_comes_ahead_of_a_picture_starts_an_access_unit_after_one() {
    let dir = tempfile::tempdir().unwrap();
    let idr = slice(IDR_N_LP, I_SLICE, 0, 0);
    let p = |lsb: u64| slice(TRAIL_R, P_SLICE, lsb, lsb as u8);
    let delimiter = unit(AUD_NUT, 1);
    let sei = unit(PREFIX_SEI_NUT, 2);
    let reserved = unit(41, 3);
    let unspecified = unit(48, 4);
    let written = sets();
    let [vps, sps, pps] = &written[..] else {
        unreachable!()
    };
    let units = [
        sets(),
        vec![idr.clone()],
        vec![delimiter.clone(), sei.clone(), p(1)],
        vec![sei.clone(), p(2)],
        vec![vps.clone(), sps.clone(), pps.clone(), p(3)],
        vec![p(4)],
        vec![reserved.clone(), p(5)],
        vec![unspecified.clone(), p(6)],
    ];
    let job = job_of(dir.path(), &units.concat());

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut blocks = units.to_vec();
    let first_picture = blocks.remove(1);
    blocks[0].extend(first_picture);
    assert_eq!(units_of_blocks(&job), blocks);
}

/// The later slices of a picture, a suffix SEI, an RPU, a unit of a Dolby
/// Vision enhancement layer, an end of sequence, and units of the types H.265
/// reserves for what comes after a picture, 45 to 47 and 56 to 61, stay in
/// the access unit of the picture ahead of them
#[test]
fn units_after_a_pictures_first_slice_stay_in_its_access_unit() {
    let dir = tempfile::tempdir().unwrap();
    let idr = vec![
        slice(IDR_W_RADL, I_SLICE, 0, 0),
        later_slice(IDR_W_RADL, 1),
        unit(SUFFIX_SEI_NUT, 2),
        unit(62, 3),
        unit(63, 4),
        unit(45, 5),
        unit(56, 6),
        unit(61, 7),
    ];
    let p = vec![
        slice(TRAIL_R, P_SLICE, 1, 1),
        later_slice(TRAIL_R, 8),
        unit(EOS_NUT, 9),
    ];
    let job = job_of(dir.path(), &[sets(), idr.clone(), p.clone()].concat());

    run(&job).unwrap();

    assert_eq!(units_of_blocks(&job), [[sets(), idr].concat(), p]);
}

/// Filler data and an end of bitstream are left out, as mkvmerge leaves
/// them out [measured]
#[test]
fn filler_data_and_an_end_of_bitstream_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let filler = [&header(FD_NUT, 0)[..], &[0xFF, 0xFF, 0x80]].concat();
    let idr = slice(IDR_N_LP, I_SLICE, 0, 0);
    let p = slice(TRAIL_R, P_SLICE, 1, 1);
    let units = [
        sets(),
        vec![idr.clone(), filler.clone()],
        vec![filler, p.clone(), header(EOB_NUT, 0).to_vec()],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    assert_eq!(
        units_of_blocks(&job),
        [[sets(), vec![idr]].concat(), vec![p]]
    );
}

/// I P B B in the order decoded, shown as I B B P. The blocks go out in the
/// order decoded, each at its place by its count
#[test]
fn a_run_with_b_pictures_goes_out_in_the_order_decoded_at_the_times_shown() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![slice(TRAIL_R, P_SLICE, 6, 1)],
        vec![slice(TRAIL_R, B_SLICE, 2, 2)],
        vec![slice(TRAIL_N, B_SLICE, 1, 3)],
        vec![slice(TRAIL_N, B_SLICE, 4, 4)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    assert_eq!(
        times_in_frames(&job),
        [(0, true), (4, false), (2, false), (1, false), (3, false)]
    );
}

/// An IDR picture's count is 0. A leading picture read after it is shown
/// before it, at a count below 0: slice_pic_order_cnt_lsb more than half
/// its range above the IDR's 0 counts back from it (H.265 8.3.1)
#[test]
fn a_leading_picture_of_an_idr_has_a_count_below_0_and_is_shown_first() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![slice(IDR_W_RADL, I_SLICE, 0, 0)],
        vec![slice(RADL_N, B_SLICE, 254, 1)],
        vec![slice(RADL_N, B_SLICE, 255, 2)],
        vec![slice(TRAIL_R, P_SLICE, 1, 3)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    assert_eq!(
        times_in_frames(&job),
        [(2, true), (0, false), (1, false), (3, false)]
    );
}

/// A leading picture is not the picture that the next count follows (H.265
/// 8.3.1). After an IDR picture of count 0, a RADL picture's low bits of
/// 200 count back to -56. A picture of low bits 100 after it follows the
/// IDR picture, and counts 100. Counted after the RADL picture it would
/// count -156, and be shown first
#[test]
fn a_leading_picture_is_not_the_picture_that_the_next_count_follows() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![slice(IDR_W_RADL, I_SLICE, 0, 0)],
        vec![slice(RADL_R, B_SLICE, 200, 1)],
        vec![slice(TRAIL_R, P_SLICE, 100, 2)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    assert_eq!(times_in_frames(&job), [(1, true), (0, false), (2, false)]);
}

/// An IRAP picture after an end of sequence or an end of bitstream starts a
/// coded video sequence, and so does a BLA picture. The high bits of its
/// count are 0 (H.265 8.3.1). An IRAP picture of P slices is no keyframe,
/// so it stays in the run of the pictures ahead of it, where its count
/// shows. Its low bits of 200 count 200. Counted after the picture of count
/// 1 ahead of it, they would count -56
#[test]
fn an_irap_picture_after_an_end_of_sequence_and_a_bla_picture_count_from_0() {
    let dir = tempfile::tempdir().unwrap();
    let times_after = |ended: Vec<NalBuf>, kind: u8| {
        let units = [
            sets(),
            vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
            vec![slice(TRAIL_R, P_SLICE, 1, 1)],
            ended,
            vec![slice(kind, P_SLICE, 200, 2)],
            vec![slice(TRAIL_R, P_SLICE, 201, 3)],
        ];
        let job = job_of(dir.path(), &units.concat());
        run(&job).unwrap();
        times_in_frames(&job)
    };
    let in_the_order_read = [(0, true), (1, false), (2, false), (3, false)];

    let end_of_sequence = header(EOS_NUT, 0).to_vec();
    assert_eq!(
        times_after(vec![end_of_sequence], CRA_NUT),
        in_the_order_read
    );
    let end_of_bitstream = header(EOB_NUT, 0).to_vec();
    assert_eq!(
        times_after(vec![end_of_bitstream], CRA_NUT),
        in_the_order_read
    );
    assert_eq!(times_after(Vec::new(), BLA_W_RADL), in_the_order_read);
}

/// The low bits of a count wrap. A count's high bits follow from the
/// picture it is counted after: the last of TemporalId 0 that is no leading
/// picture and no sub-layer non-reference picture (H.265 8.3.1). The 8 bits
/// of the SPS wrap at 256
#[test]
fn a_count_takes_its_high_bits_across_a_wrap_of_its_low_bits() {
    let dir = tempfile::tempdir().unwrap();
    // counts 0, 100, 200, 300, then 250, which a non-reference picture
    // has, then 406, counted after 300 and not after 250
    let units = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![slice(TRAIL_R, P_SLICE, 100, 1)],
        vec![slice(TRAIL_R, P_SLICE, 200, 2)],
        vec![slice(TRAIL_R, P_SLICE, 44, 3)],
        vec![slice(TRAIL_N, B_SLICE, 250, 4)],
        vec![slice(TRAIL_R, P_SLICE, 150, 5)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    assert_eq!(
        times_in_frames(&job),
        [
            (0, true),
            (1, false),
            (2, false),
            (4, false),
            (3, false),
            (5, false)
        ]
    );
}

/// Each run is put in order by itself, from one keyframe to the next. The
/// second run's frames lie after the first's
#[test]
fn two_runs_are_each_in_the_order_of_their_counts_one_after_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let run_of_three = || {
        vec![
            vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
            vec![slice(TRAIL_R, P_SLICE, 2, 1)],
            vec![slice(TRAIL_N, B_SLICE, 1, 2)],
        ]
    };
    let units = [vec![sets()], run_of_three(), run_of_three()].concat();
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    assert_eq!(
        times_in_frames(&job),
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

/// A stream that starts at a CRA picture is taken from it. The RASL
/// pictures after it refer to pictures ahead of it, which the stream does
/// not hold, and are left out. They keep their places in the order shown,
/// so the CRA picture lies after its three. The RASL pictures of a later
/// CRA picture stay. The job warns of the frames left out at the start
#[test]
fn a_stream_that_starts_at_a_cra_picture_leaves_out_its_rasl_pictures() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![slice(CRA_NUT, I_SLICE, 8, 0)],
        vec![slice(RASL_R, B_SLICE, 6, 1)],
        vec![slice(RASL_N, B_SLICE, 5, 2)],
        vec![slice(RASL_N, B_SLICE, 7, 3)],
        vec![slice(TRAIL_R, P_SLICE, 10, 4)],
        vec![slice(TRAIL_N, B_SLICE, 9, 5)],
        vec![slice(CRA_NUT, I_SLICE, 14, 6)],
        vec![slice(RASL_N, B_SLICE, 12, 7)],
        vec![slice(RASL_N, B_SLICE, 11, 8)],
        vec![slice(TRAIL_R, P_SLICE, 13, 9)],
    ];
    let job = job_of(dir.path(), &units.concat());

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        ["3 frames at the stream's start refer to frames it does not hold, and are left out"]
    );
    // counts 5, 6 and 7 left out, then 8, 9 and 10, then 11 to 14
    assert_eq!(
        times_in_frames(&job),
        [
            (3, true),
            (5, false),
            (4, false),
            (9, true),
            (7, false),
            (6, false),
            (8, false)
        ]
    );
}

/// The RADL pictures of a first CRA picture refer to no picture ahead of
/// it, and are kept. Its RASL pictures are left out
#[test]
fn the_radl_pictures_of_a_first_cra_picture_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![slice(CRA_NUT, I_SLICE, 8, 0)],
        vec![slice(RASL_N, B_SLICE, 6, 1)],
        vec![slice(RADL_N, B_SLICE, 7, 2)],
        vec![slice(TRAIL_R, P_SLICE, 9, 3)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    assert_eq!(times_in_frames(&job), [(2, true), (1, false), (3, false)]);
}

/// Frames ahead of the first keyframe refer to frames the stream does not
/// hold, and are left out. So is a picture whose PPS the stream has not
/// given by then. They keep their places in the order shown, ahead of the
/// first keyframe. The job warns of them
#[test]
fn a_stream_that_starts_ahead_of_its_first_keyframe_leaves_those_frames_out() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        vec![slice(TRAIL_R, P_SLICE, 30, 0)],
        sets(),
        vec![slice(TRAIL_R, P_SLICE, 31, 1)],
        vec![slice(TRAIL_N, B_SLICE, 32, 2)],
        vec![slice(IDR_W_RADL, I_SLICE, 0, 3)],
        vec![slice(TRAIL_R, P_SLICE, 1, 4)],
    ];
    let job = job_of(dir.path(), &units.concat());

    let warnings = run(&job).unwrap();

    assert_eq!(
        warnings,
        ["3 frames at the stream's start refer to frames it does not hold, and are left out"]
    );
    assert_eq!(times_in_frames(&job), [(3, true), (4, false)]);
}

/// A keyframe is an IDR or a CRA picture of I slices, as mkvmerge has it,
/// and a BLA picture too. An IRAP picture of other slices is none
#[test]
fn an_idr_a_cra_and_a_bla_picture_of_i_slices_are_keyframes() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![slice(TRAIL_R, P_SLICE, 1, 1)],
        vec![slice(CRA_NUT, I_SLICE, 2, 2)],
        vec![slice(BLA_W_RADL, I_SLICE, 3, 3)],
        vec![slice(CRA_NUT, P_SLICE, 4, 4)],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    let keyframes: Vec<bool> = blocks(&job).iter().map(|block| block.keyframe).collect();
    assert_eq!(keyframes, [true, false, true, true, false]);
}

/// A keyframe whose access unit holds no VPS, SPS or PPS gets the stream's
/// ahead of it: the latest of each id, VPS first, then SPS, then PPS, in
/// front of its delimiter too, as mkvmerge writes it [measured]. A keyframe
/// with a parameter set of its own gets none, nor does a frame that is no
/// keyframe
#[test]
fn a_keyframe_without_parameter_sets_of_its_own_gets_the_streams_ahead_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let delimiter = unit(AUD_NUT, 1);
    let second_pps = pps(1, 0, false, 0);
    let newer_sps = Sps {
        level: 123,
        ..sps_at_25()
    }
    .nal();
    let written = sets();
    let [vps, _, first_pps] = &written[..] else {
        unreachable!()
    };
    let idr = slice(IDR_N_LP, I_SLICE, 0, 0);
    let p = slice(TRAIL_R, P_SLICE, 1, 1);
    let cra = slice(CRA_NUT, I_SLICE, 2, 2);
    let later_cra = slice(CRA_NUT, I_SLICE, 3, 3);
    let units = [
        sets(),
        vec![idr.clone()],
        vec![delimiter.clone(), second_pps.clone(), p.clone()],
        vec![newer_sps.clone(), p.clone()],
        vec![delimiter.clone(), cra.clone()],
        vec![first_pps.clone(), later_cra.clone()],
    ];
    let job = job_of(dir.path(), &units.concat());

    run(&job).unwrap();

    let ahead = vec![
        vps.clone(),
        newer_sps.clone(),
        first_pps.clone(),
        second_pps.clone(),
    ];
    assert_eq!(
        units_of_blocks(&job),
        [
            [sets(), vec![idr]].concat(),
            vec![delimiter.clone(), second_pps, p.clone()],
            vec![newer_sps, p],
            [ahead, vec![delimiter, cra]].concat(),
            vec![first_pps.clone(), later_cra],
        ]
    );
}

/// A sub-layer non-reference picture of a stream of one sub-layer is one no
/// other picture refers to, and a decoder may drop it. With more sub-layers
/// a picture of a higher one may refer to it
#[test]
fn a_sub_layer_non_reference_picture_of_one_sub_layer_is_discardable() {
    let dir = tempfile::tempdir().unwrap();
    let pictures = [
        slice(IDR_N_LP, I_SLICE, 0, 0),
        slice(TRAIL_R, P_SLICE, 2, 1),
        slice(TRAIL_N, B_SLICE, 1, 2),
    ];
    let discardable = |sps: Sps| {
        let sets = vec![vps(), sps.nal(), pps(0, 0, false, 0)];
        let job = job_of(dir.path(), &[sets, pictures.to_vec()].concat());
        run(&job).unwrap();
        let flags = blocks(&job).into_iter().map(|block| block.discardable);
        flags.collect::<Vec<bool>>()
    };

    assert_eq!(discardable(sps_at_25()), [false, false, true]);
    let two_sub_layers = Sps {
        max_sub_layers_minus1: 1,
        ..sps_at_25()
    };
    assert_eq!(discardable(two_sub_layers), [false; 3]);
}

/// A unit that the stream's end cuts ahead of the fields the framer reads
/// is left out, with a warning, and nothing else is. A picture that the
/// stream holds whole ahead of the cut stays, whatever the cut unit is. The
/// units of an access unit that has no picture at the end are left out,
/// with a warning of their own
#[test]
fn a_unit_the_streams_end_cuts_is_left_out_and_the_picture_ahead_of_it_stays() {
    let dir = tempfile::tempdir().unwrap();
    let whole = [
        sets(),
        vec![slice(IDR_N_LP, I_SLICE, 0, 0)],
        vec![slice(TRAIL_R, P_SLICE, 1, 1)],
    ];
    let ended_by = |last: &[&[u8]]| {
        let last: Vec<NalBuf> = last.iter().map(|unit| unit.to_vec()).collect();
        let job = job_of(dir.path(), &[whole.concat(), last].concat());
        let warnings = run(&job).unwrap();
        (warnings, units_of_blocks(&job))
    };
    let [sets, idr, p] = whole.clone();
    let blocks_of_whole = vec![[sets, idr].concat(), p];
    let cut = "the stream ends inside a unit. The unit is left out".to_owned();
    let unpictured =
        "the stream ends with units of an access unit that has no picture. They are left out"
            .to_owned();
    let cut_alone = (vec![cut.clone()], blocks_of_whole.clone());

    // a picture's first slice cut ahead of its PPS's id
    assert_eq!(ended_by(&[&[0x02, 0x01, 0x80]]), cut_alone);
    // the same, after the delimiter of its access unit
    let delimiter = unit(AUD_NUT, 1);
    assert_eq!(
        ended_by(&[&delimiter, &[0x02, 0x01, 0x80]]),
        (vec![cut, unpictured.clone()], blocks_of_whole.clone())
    );
    // an SPS cut inside its profile, and a VPS cut ahead of its id
    let sps = sps_at_25().nal();
    assert_eq!(ended_by(&[&sps[..8]]), cut_alone);
    let vps_header = header(VPS_NUT, 0);
    assert_eq!(ended_by(&[&vps_header]), cut_alone);
    // a unit of one byte, and a slice of its header alone
    assert_eq!(ended_by(&[&[0x02]]), cut_alone);
    let slice_header = header(TRAIL_R, 0);
    assert_eq!(ended_by(&[&slice_header]), cut_alone);
    // a delimiter whose picture the stream does not hold
    assert_eq!(ended_by(&[&delimiter]), (vec![unpictured], blocks_of_whole));
}

/// A unit that ends ahead of its fields inside the stream fails the job by
/// name, and so does a slice of a PPS that the stream has not given, and a
/// slice of a layer above 0. The message names where the unit starts
#[test]
fn a_unit_the_framer_cannot_read_inside_the_stream_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let idr = slice(IDR_N_LP, I_SLICE, 0, 0);
    let p = slice(TRAIL_R, P_SLICE, 1, 1);
    let start = annex_b(&[sets(), vec![idr.clone()]].concat()).len() + 4;
    let failed = |inside: NalBuf| {
        let units = [sets(), vec![idr.clone(), inside, p.clone()]].concat();
        failure(&job_of(dir.path(), &units))
    };

    assert_eq!(
        failed(vec![0x02]),
        format!("the unit at byte {start} of the stream cannot be read")
    );
    let of_pps_9 = {
        let mut slice = slice(TRAIL_R, P_SLICE, 1, 1);
        // first_slice_segment_in_pic_flag, then slice_pic_parameter_set_id
        // 9 as ue(v), 0001010
        slice[2] = 0b1000_1010;
        slice
    };
    assert_eq!(
        failed(of_pps_9),
        format!(
            "the unit at byte {start} of the stream is a slice that names PPS 9, which the \
             stream has not given"
        )
    );
    let mut of_layer_1 = slice_of(TRAIL_R, 0, P_SLICE, 1, 1);
    of_layer_1[1] |= 1 << 3;
    assert_eq!(
        failed(of_layer_1),
        format!(
            "the unit at byte {start} of the stream is a slice of layer 1, and the track holds \
             pictures of one layer"
        )
    );
}

/// The frames of the stream lie one spacing apart, that of the SPS its
/// first keyframe names. A picture that is kept and names an SPS whose
/// frames last another time fails the job by name. The frames compared are
/// those mkvmerge times: 40 ms where the SPS states no timing. An SPS that
/// no kept picture names changes nothing, nor does one that the pictures
/// left out ahead of the first keyframe name
#[test]
fn a_picture_whose_frames_last_another_time_than_the_first_keyframes_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let sps_of = |id: u64, timing| {
        Sps {
            id,
            timing,
            ..Sps::default()
        }
        .nal()
    };
    let idr = |tag: u8| slice(IDR_N_LP, I_SLICE, 0, tag);
    let p = |lsb: u64| slice(TRAIL_R, P_SLICE, lsb, lsb as u8);

    let ahead = [sets(), vec![idr(0), p(1), sps_of(0, Some((1, 50)))]].concat();
    let at = annex_b(&ahead).len() + 4;
    let units = [ahead, vec![idr(2), p(1)]].concat();
    assert_eq!(
        failure(&job_of(dir.path(), &units)),
        format!(
            "the unit at byte {at} of the stream is a slice that names an SPS whose frames last \
             another time than those of the stream's first keyframe, which remuxkit's framer \
             does not read"
        )
    );

    let read = [
        [sets(), vec![idr(0), p(1), sps_of(0, None), idr(2), p(1)]].concat(),
        [
            sets(),
            vec![idr(0), p(1), sps_of(1, Some((1, 50))), idr(2), p(1)],
        ]
        .concat(),
    ];
    for units in read {
        let job = job_of(dir.path(), &units);
        run(&job).unwrap();
        assert_eq!(
            times_in_frames(&job),
            [(0, true), (1, false), (2, true), (3, false)]
        );
    }
    let units = [
        vec![vps(), sps_of(0, Some((1, 50))), pps(0, 0, false, 0), p(30)],
        sets(),
        vec![idr(0), p(1)],
    ];
    let job = job_of(dir.path(), &units.concat());
    run(&job).unwrap();
    assert_eq!(times_in_frames(&job), [(1, true), (2, false)]);
}
