//! The warnings of the reads of the carry outside the mux and of the patch
//! of a GPU encode: of a source track and of an encode, HEVC or AV1, in a
//! file that ends inside its last block. matroska-demuxer failed each such
//! read [measured]

use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::super::ivf::IvfReader;
use super::super::obu_tests::{av1c, sequence_header, shown, unit};
use super::carry_tests::{
    AUD, IDR, PPS, SPS, TRAIL, VPS, gpu_stream_pass, plain_carry, rpu, run, write_files,
};
use super::*;
use crate::spec::VideoCodec;
use crate::testing::av1::{IVF_HEADER, matroska_av1_timed, obu_of_rpu_nal};
use crate::testing::matroska_hevc_timed;

/// `path` without its last two bytes, so that it ends inside its last block
fn cut_inside_its_last_block(path: &Path) {
    let whole = fs::read(path).unwrap();
    fs::write(path, &whole[..whole.len() - 2]).unwrap();
}

/// How many frames the IVF file `path` holds
fn ivf_frames(path: &Path) -> usize {
    let mut ivf = IvfReader::new(File::open(path).unwrap()).unwrap();
    let mut frames = 0;
    while ivf.next_frame().unwrap().is_some() {
        frames += 1;
    }

    frames
}

/// Three AV1 units at 0, 40 and 80 ms, the first with the sequence header.
/// Each holds the RPU of `rpus` of its place, where `rpus` has one
fn av1_units_at_25_fps(rpus: &[NalBuf]) -> Vec<(i16, TemporalUnitBuf)> {
    (0..3)
        .map(|n| {
            let mut obus = Vec::new();
            if n == 0 {
                obus.push(sequence_header());
            }
            obus.extend(rpus.get(n).map(|rpu| obu_of_rpu_nal(rpu)));
            obus.push(shown());
            (40 * n as i16, unit(&obus))
        })
        .collect()
}

/// `units` as the AV1 track 1 of a Matroska file, written to `path`
fn write_av1(path: &Path, units: &[(i16, TemporalUnitBuf)]) {
    let timed: Vec<(i16, TemporalUnit)> = (units.iter())
        .map(|(time, unit)| (*time, &unit[..]))
        .collect();
    let av1c = av1c(0, &[sequence_header()]);
    fs::write(path, matroska_av1_timed(&av1c, &timed)).unwrap();
}

/// An AV1 source that ends inside its last block is carried up to that
/// block. The carry warns of the end of the source
#[test]
fn an_av1_source_cut_inside_its_last_block_is_carried_up_to_it_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let carry = Carry {
        source_codec: VideoCodec::Av1,
        ..plain_carry(&dir)
    };
    let rpus = [0, 40, 80].map(|time| rpu(time, 0));
    write_av1(&carry.source, &av1_units_at_25_fps(&rpus));
    cut_inside_its_last_block(&carry.source);
    let (encoded, _) = carry.encoded.as_ref().unwrap();
    let encoded_units: [(i16, Unit); 2] = [(0, &[AUD, IDR]), (40, &[AUD, TRAIL])];
    fs::write(
        encoded,
        matroska_hevc_timed(&[VPS, SPS, PPS], &encoded_units),
    )
    .unwrap();

    // the encode holds the two frames ahead of the cut alone. The carry
    // fails on an encoded frame that the source does not have
    let warnings = run(&carry).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// An HEVC encode that ends inside its last block is carried up to that
/// block. The carry warns of the end of the encode, which it names as the
/// encode of the track
#[test]
fn an_hevc_encode_cut_inside_its_last_block_is_carried_up_to_it_and_named_in_the_warning() {
    let dir = tempfile::tempdir().unwrap();
    let carry = plain_carry(&dir);
    let rpus = [0, 40].map(|time| rpu(time, 0));
    write_files(
        &carry,
        &[(0, &[AUD, IDR, &rpus[0]]), (40, &[AUD, TRAIL, &rpus[1]])],
        &[(0, &[AUD, IDR]), (40, &[AUD, TRAIL]), (80, &[AUD, TRAIL])],
    );
    cut_inside_its_last_block(&carry.encoded.as_ref().unwrap().0);

    let warnings = run(&carry).unwrap();
    let [warning] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert!(warning.starts_with("the encode of video #0: "), "{warning}");
}

/// An AV1 encode that ends inside its last block is carried into IVF up to
/// that block. The carry warns of the end of the encode, which it names as
/// the encode of the track
#[test]
fn an_av1_encode_cut_inside_its_last_block_is_carried_up_to_it_and_named_in_the_warning() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("carried.ivf");
    let carry = Carry {
        codec: VideoCodec::Av1,
        output: Some(output.clone()),
        output_format: StreamFormat::Ivf,
        ..plain_carry(&dir)
    };
    let rpus = [0, 40].map(|time| rpu(time, 0));
    let source: [(i16, Unit); 2] = [(0, &[AUD, IDR, &rpus[0]]), (40, &[AUD, TRAIL, &rpus[1]])];
    fs::write(
        &carry.source,
        matroska_hevc_timed(&[VPS, SPS, PPS], &source),
    )
    .unwrap();
    let encoded = &carry.encoded.as_ref().unwrap().0;
    write_av1(encoded, &av1_units_at_25_fps(&[]));
    cut_inside_its_last_block(encoded);

    let warnings = run(&carry).unwrap();
    let [warning] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert!(warning.starts_with("the encode of video #0: "), "{warning}");
    assert_eq!(ivf_frames(&output), 2);
}

/// An AV1 encode that ends inside its last block is patched up to that
/// block. The pass warns of the end of the encode, which it names as the
/// encode of the track
#[test]
fn an_av1_encode_cut_inside_its_last_block_is_patched_up_to_it_and_named_in_the_warning() {
    let dir = tempfile::tempdir().unwrap();
    let pass = GpuStreamPass {
        output: dir.path().join("written.ivf"),
        codec: VideoCodec::Av1,
        frame_rate: Some((IVF_HEADER.rate, IVF_HEADER.scale)),
        ..gpu_stream_pass(&dir)
    };
    write_av1(&pass.encoded.0, &av1_units_at_25_fps(&[]));
    cut_inside_its_last_block(&pass.encoded.0);

    let warnings = patch_gpu_stream(&pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    let [warning] = &warnings[..] else {
        panic!("{warnings:?}");
    };
    assert!(warning.starts_with("the encode of video #0: "), "{warning}");
    assert_eq!(ivf_frames(&pass.output), 2);
}
