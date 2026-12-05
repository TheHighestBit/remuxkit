use std::fs::{self, File};
use std::sync::atomic::AtomicBool;

use super::super::ivf::IvfReader;
use super::super::obu::static_hdr10_obus;
use super::super::obu_static_hdr10_tests::assert_static_hdr10_in_key_units;
use super::super::obu_tests::{av1c, delimiter, hidden, sequence_header, shown, unit};
use super::carry_tests::{ENCODERS_LIGHT_LEVEL, gpu_stream_pass, times_in};
use super::*;
use crate::fel::frame_times::write_frame_times;
use crate::static_hdr10::tests::P3_1000_HDR10;
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DecodedStaticHdr10, IVF_HEADER, dav1d_static_hdr10, matroska_av1_timed,
    plain_av1_ivf,
};
use crate::testing::{self, dev_tool, run_mkvmerge};

/// The frame rate of `IVF_HEADER`, as a numerator and a denominator
const IVF_FRAME_RATE: Option<(u32, u32)> = Some((IVF_HEADER.rate, IVF_HEADER.scale));

#[test]
fn the_static_values_go_alone_into_an_av1_encode_that_carries_nothing_dynamic() {
    let dir = tempfile::tempdir().unwrap();
    let pass = GpuStreamPass {
        output: dir.path().join("written.ivf"),
        codec: VideoCodec::Av1,
        frame_rate: IVF_FRAME_RATE,
        ..gpu_stream_pass(&dir)
    };
    // the encoder's own light level is in every unit. The track starts at
    // 42 ms, as a section of a title may
    let own = static_hdr10_obus(ENCODERS_LIGHT_LEVEL);
    let key = unit(&[&[sequence_header()], &own[..], &[shown()]].concat());
    let hidden_then_shown = unit(&[&own[..], &[hidden(), shown()]].concat());
    let inter = unit(&[&own[..], &[shown()]].concat());
    let encoded = [
        (42, &key[..]),
        (83, &hidden_then_shown[..]),
        (125, &inter[..]),
        (167, &key[..]),
    ];
    let av1c = av1c(0, &[sequence_header()]);
    fs::write(&pass.encoded.0, matroska_av1_timed(&av1c, &encoded)).unwrap();

    patch_gpu_stream(&pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    // each key unit takes the patch's values after its sequence header.
    // The frames count steps of the track's rate, the earliest at its
    // nearest step
    let mut ivf = IvfReader::new(File::open(&pass.output).unwrap()).unwrap();
    assert_eq!(ivf.header(), IVF_HEADER);
    let written = static_hdr10_obus(P3_1000_HDR10);
    let keyed = unit(&[&[delimiter(), sequence_header()], &written[..], &[shown()]].concat());
    let expected = [
        (1, keyed.clone()),
        (2, unit(&[delimiter(), hidden(), shown()])),
        (3, unit(&[delimiter(), shown()])),
        (4, keyed),
    ];
    let mut frames = Vec::new();
    while let Some(frame) = ivf.next_frame().unwrap() {
        frames.push((frame.time, frame.unit));
    }

    assert_eq!(frames, expected);
    let times = times_in(pass.timestamps.as_ref().unwrap());
    assert_eq!(times, ["42", "83", "125", "167"]);
}

/// Runs with mkvmerge in tools/. libsvtav1 encodes a picture without
/// static HDR10 metadata, as a GPU's AV1 writes a bake. mkvmerge muxes the
/// IVF file at the frames' times, as a bake's step does, from the third
/// frame of 23.976 fps on. The pass writes the static values into the
/// stream's two key units. Its IVF file takes the picture's size from
/// mkvmerge's track and counts its frames from the earliest's step.
/// libdav1d reads the values back onto every frame
#[test]
fn the_static_values_go_into_a_muxed_av1_encode_written_as_ivf() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let text = |name: &str| at(name).to_string_lossy().into_owned();
    let plain = plain_av1_ivf(&testing::ffmpeg(), dir.path());
    let frames = 2..2 + DYNAMIC_HDR_AV1_FRAMES as u64;
    let times: Vec<u64> = (frames.clone())
        .map(|frame| frame * 1_001_000_000_000 / 24_000)
        .collect();
    let frame_duration = Some(41_708_333);
    write_frame_times(&at("bake.txt"), &times, frame_duration).unwrap();
    let timestamps = format!("0:{}", text("bake.txt"));
    let plain = plain.to_string_lossy();
    let muxing = [
        "-q",
        "-o",
        &text("muxed.mkv"),
        "--timestamps",
        &timestamps,
        &plain,
    ];
    run_mkvmerge(&mkvmerge, &muxing);

    let pass = GpuStreamPass {
        encoded: (at("muxed.mkv"), 1),
        output: at("written.ivf"),
        codec: VideoCodec::Av1,
        frame_duration,
        frame_rate: IVF_FRAME_RATE,
        ..gpu_stream_pass(&dir)
    };
    patch_gpu_stream(&pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    let mut ivf = IvfReader::new(File::open(&pass.output).unwrap()).unwrap();
    assert_eq!(ivf.header(), IVF_HEADER);
    let (mut frame_times, mut units) = (Vec::new(), Vec::new());
    while let Some(frame) = ivf.next_frame().unwrap() {
        frame_times.push(frame.time);
        units.push(frame.unit);
    }

    assert_eq!(frame_times, frames.collect::<Vec<u64>>());
    let written = static_hdr10_obus(P3_1000_HDR10);
    let key_units = assert_static_hdr10_in_key_units("the muxed encode", &units, &written);
    assert_eq!(key_units, 2);
    let decoded = vec![DecodedStaticHdr10::of(P3_1000_HDR10); DYNAMIC_HDR_AV1_FRAMES];
    assert_eq!(dav1d_static_hdr10(&pass.output), decoded);
}
