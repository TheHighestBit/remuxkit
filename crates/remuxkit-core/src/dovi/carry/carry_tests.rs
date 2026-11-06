use std::fs::{self, File};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use tempfile::TempDir;

use super::super::obu_tests::{av1c, hidden, sequence_header, shown, unit};
use super::super::rpu::{Edits, rpu_info};
use super::super::source::Source;
use super::super::{Conversion, StreamFormat, convert};
use super::*;
use crate::backends::ffmpeg::{EncodeOutput, EncodedTrack};
use crate::dovi::sps::tests::{AMF_SPS, vui_colour};
use crate::gpu_stream::tests::{CENTER_UNSPECIFIED, P3_1000_PATCH, TOPLEFT_PATCH};
use crate::gpu_stream::{GpuStreamPatch, UNSPECIFIED_COLOUR};
use crate::matroska::MappingEdits;
use crate::mp4::nanos_of_nearest_tick;
use crate::probe::Track;
use crate::spec::{
    ActiveArea, DvTarget, Preset, VideoCodec, VideoEncode, VideoEncoder, X265Preset,
};
use crate::static_hdr10::tests::P3_1000_HDR10;
use crate::static_hdr10::{ContentLightLevel, StaticHdr10};
use crate::testing::av1::{hdr10plus_obu, matroska_av1_timed, obu_of_rpu_nal};
use crate::testing::{
    self, annex_b, assert_decodes, dev_tool, dev_tools, hdr10plus_frame, hdr10plus_json,
    hdr10plus_sei, hevc_source, matroska_hevc_timed, matroska_hevc_with_timestamp_scale, nals,
    rpu_nal, run_encode, run_mkvmerge, video,
};
use crate::tools::ToolProgram;

pub(super) const AUD: Nal = &[0x46, 0x01, 0x50];
pub(super) const VPS: Nal = &[0x40, 0x01, 0x0C];
pub(super) const SPS: Nal = &[0x42, 0x01, 0x01];
pub(super) const PPS: Nal = &[0x44, 0x01, 0xC0];
pub(super) const IDR: Nal = &[0x26, 0x01, 0xAF];
const CRA: Nal = &[0x2A, 0x01, 0xAF];
pub(super) const TRAIL: Nal = &[0x02, 0x01, 0xD0];
const RASL: Nal = &[0x10, 0x01, 0xD0];

/// An SEI prefix NAL of one user data message of two bytes
const USER_DATA_SEI: Nal = &[0x4E, 0x01, 0x05, 0x02, 0xAB, 0xCD, 0x80];

/// An encoder's own light level, MaxCLL 600 and MaxFALL 0. AMF writes its
/// own into every frame of HEVC
pub(super) const ENCODERS_LIGHT_LEVEL: StaticHdr10 = StaticHdr10 {
    mastering_display: None,
    light_level: Some(ContentLightLevel {
        max_cll: 600,
        max_fall: 0,
    }),
};

/// A profile 8 RPU whose L5 offsets are `top` and `bottom`, so each
/// frame's RPU can be told from the next
pub(super) fn rpu(top: u16, bottom: u16) -> NalBuf {
    let offsets = ActiveArea::Offsets {
        left: 0,
        right: 0,
        top,
        bottom,
    };
    let edits = Edits::of(&DolbyVision {
        active_area: Some(offsets),
        ..DolbyVision::default()
    });

    edits.unwrap().rewrite(&rpu_nal("pianist")).unwrap()
}

/// The top and bottom L5 offsets of the RPU `nal`
fn top_and_bottom_offsets(nal: Nal) -> (u16, u16) {
    let [_, _, top, bottom] = rpu_info(nal).unwrap().active_area.unwrap();
    (top, bottom)
}

/// A carry of `source.mkv` across `encoded.mkv` in `dir`. It writes
/// `carried.hevc` and `times.txt`. It converts no RPU, and the encode
/// keeps the picture as it was. Its times file makes the stream
/// mkvmerge's. A carry for mkvmerge fails on a stream of one frame
pub(super) fn plain_carry(dir: &TempDir) -> Carry {
    let at = |name: &str| dir.path().join(name);
    Carry {
        source: at("source.mkv"),
        track: 1,
        mp4: None,
        source_codec: VideoCodec::Hevc,
        name: "video #0".to_owned(),
        frame_duration: None,
        frame_rate: None,
        encoded: Some((at("encoded.mkv"), 1)),
        file_start: 0,
        output: Some(at("carried.hevc")),
        output_format: StreamFormat::Raw,
        timestamps: Some(at("times.txt")),
        extraction: None,
        dolby_vision: None,
        hdr10plus: None,
        codec: VideoCodec::Hevc,
        mappings: Vec::new(),
        rpu_in: None,
        hdr10plus_in: None,
        rpu_out: None,
        hdr10plus_out: None,
        picture: PictureChange {
            cut: [0; 4],
            source: (3840, 2160),
            encoded: (3840, 2160),
        },
        injects: false,
        baked: false,
        gpu_stream_patch: None,
    }
}

/// Writes the source and the encoded file of `carry`. Each block is
/// its time in milliseconds and its NAL units
fn write_files(carry: &Carry, source: &[(i16, Unit)], encoded: &[(i16, Unit)]) {
    let sets = [VPS, SPS, PPS];
    fs::write(&carry.source, matroska_hevc_timed(&sets, source)).unwrap();
    let (encoded_file, _) = carry.encoded.as_ref().unwrap();
    fs::write(encoded_file, matroska_hevc_timed(&sets, encoded)).unwrap();
}

fn run(carry: &Carry) -> Result<Vec<String>, Failure> {
    super::carry(carry, &mut |_| {}, &AtomicBool::new(false))
}

/// The reason `carry` fails
fn failure(carry: &Carry) -> String {
    match run(carry) {
        Err(Failure::Stream(reason)) => reason,
        other => panic!("expected a stream failure, got: {other:?}"),
    }
}

/// The access units of the bare stream `carry` wrote. Each unit of
/// the tests opens with an access unit delimiter
fn written_units(carry: &Carry) -> Vec<Vec<NalBuf>> {
    units_in(carry.output.as_ref().unwrap())
}

/// The access units of the bare stream `file`. Each unit of the tests
/// opens with an access unit delimiter
fn units_in(file: &Path) -> Vec<Vec<NalBuf>> {
    let stream = fs::read(file).unwrap();
    let mut units: Vec<Vec<NalBuf>> = Vec::new();
    for nal in nals(&stream) {
        if nal == AUD {
            units.push(Vec::new());
        }

        units.last_mut().unwrap().push(nal.to_vec());
    }

    units
}

/// The top and bottom L5 offsets of the RPU that ends each written unit
fn written_offsets(carry: &Carry) -> Vec<(u16, u16)> {
    let units = written_units(carry);
    let last_nals = units.iter().map(|unit| unit.last().unwrap());

    last_nals.map(|rpu| top_and_bottom_offsets(rpu)).collect()
}

/// The lines of the timestamps file `carry` wrote, after its header
fn written_times(carry: &Carry) -> Vec<String> {
    times_in(carry.timestamps.as_ref().unwrap())
}

/// The lines of the timestamps file `file`, after its header
pub(in crate::dovi) fn times_in(file: &Path) -> Vec<String> {
    let text = fs::read_to_string(file).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("# timestamp format v2"));

    lines.map(str::to_owned).collect()
}

#[test]
fn an_encoded_frame_takes_the_metadata_of_the_source_frame_at_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let carry = plain_carry(&dir);
    let rpus = [0, 40, 80, 120].map(|time| rpu(time, 0));
    let seis = [0, 40, 80, 120].map(hdr10plus_sei);
    // the source is shown as 0, 2, 1, 3, and ffmpeg returns its frames
    // in another order
    write_files(
        &carry,
        &[
            (0, &[AUD, &seis[0], IDR, &rpus[0]]),
            (80, &[AUD, &seis[2], TRAIL, &rpus[2]]),
            (40, &[AUD, &seis[1], TRAIL, &rpus[1]]),
            (120, &[AUD, &seis[3], TRAIL, &rpus[3]]),
        ],
        &[
            (0, &[AUD, IDR]),
            (120, &[AUD, TRAIL]),
            (40, &[AUD, TRAIL]),
            (80, &[AUD, TRAIL, TRAIL]),
        ],
    );

    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    let expected: [Vec<Nal>; 4] = [
        // the record's parameter sets, since the frame has none
        vec![AUD, VPS, SPS, PPS, &seis[0], IDR, &rpus[0]],
        vec![AUD, &seis[3], TRAIL, &rpus[3]],
        vec![AUD, &seis[1], TRAIL, &rpus[1]],
        // the message before the first slice, the RPU after the last
        vec![AUD, &seis[2], TRAIL, TRAIL, &rpus[2]],
    ];
    assert_eq!(written_units(&carry), expected);
    assert_eq!(written_times(&carry), ["0", "40", "80", "120"]);
}

#[test]
fn an_av1_source_is_read_unit_by_unit_outside_the_copy() {
    let dir = tempfile::tempdir().unwrap();
    let carry = Carry {
        source_codec: VideoCodec::Av1,
        ..plain_carry(&dir)
    };
    let rpus = [rpu(1, 0), rpu(2, 0)];
    // the second unit hides a frame before its own metadata
    let units = [
        unit(&[
            sequence_header(),
            hdr10plus_obu(400),
            obu_of_rpu_nal(&rpus[0]),
            shown(),
        ]),
        unit(&[
            hidden(),
            hdr10plus_obu(401),
            obu_of_rpu_nal(&rpus[1]),
            shown(),
        ]),
    ];
    let timed = [(0, &units[0][..]), (40, &units[1][..])];
    let av1c = av1c(0, &[sequence_header()]);
    fs::write(&carry.source, matroska_av1_timed(&av1c, &timed)).unwrap();
    let (encoded, _) = carry.encoded.as_ref().unwrap();
    let encoded_units: [(i16, Unit); 2] = [(0, &[AUD, IDR]), (40, &[AUD, TRAIL])];
    fs::write(
        encoded,
        matroska_hevc_timed(&[VPS, SPS, PPS], &encoded_units),
    )
    .unwrap();

    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    let seis = [400, 401].map(hdr10plus_sei);
    let expected: [Vec<Nal>; 2] = [
        vec![AUD, VPS, SPS, PPS, &seis[0], IDR, &rpus[0]],
        vec![AUD, &seis[1], TRAIL, &rpus[1]],
    ];
    assert_eq!(written_units(&carry), expected);
    assert_eq!(written_times(&carry), ["0", "40"]);
}

#[test]
fn the_encoders_static_values_go_and_ours_lead_the_seis_of_the_first_and_each_irap_unit() {
    let dir = tempfile::tempdir().unwrap();
    let carry = Carry {
        gpu_stream_patch: Some(P3_1000_PATCH),
        ..plain_carry(&dir)
    };
    let rpus = [0, 40, 80].map(|time| rpu(time, 0));
    let seis = [0, 40, 80].map(hdr10plus_sei);
    let own = &sei::static_hdr10_nals(ENCODERS_LIGHT_LEVEL)[0];
    write_files(
        &carry,
        &[
            (0, &[AUD, &seis[0], IDR, &rpus[0]]),
            (40, &[AUD, &seis[1], TRAIL, &rpus[1]]),
            (80, &[AUD, &seis[2], CRA, &rpus[2]]),
        ],
        &[
            // a first unit that is no IRAP still takes them
            (0, &[AUD, own, USER_DATA_SEI, TRAIL]),
            (40, &[AUD, own, TRAIL]),
            (80, &[AUD, own, CRA]),
        ],
    );

    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    let written = sei::static_hdr10_nals(P3_1000_HDR10);
    let [light_level, display] = [&written[0][..], &written[1][..]];
    let expected: [Vec<Nal>; 3] = [
        vec![
            AUD,
            VPS,
            SPS,
            PPS,
            light_level,
            display,
            USER_DATA_SEI,
            &seis[0],
            TRAIL,
            &rpus[0],
        ],
        vec![AUD, &seis[1], TRAIL, &rpus[1]],
        vec![
            AUD,
            VPS,
            SPS,
            PPS,
            light_level,
            display,
            &seis[2],
            CRA,
            &rpus[2],
        ],
    ];
    assert_eq!(written_units(&carry), expected);
}

/// The pass of the static values over the HEVC of `encoded.mkv` in `dir`.
/// It writes `written.hevc` and `times.txt`
pub(super) fn gpu_stream_pass(dir: &TempDir) -> GpuStreamPass {
    let at = |name: &str| dir.path().join(name);
    GpuStreamPass {
        encoded: (at("encoded.mkv"), 1),
        name: "video #0".to_owned(),
        output: at("written.hevc"),
        output_is_extraction: false,
        codec: VideoCodec::Hevc,
        timestamps: Some(at("times.txt")),
        frame_duration: None,
        frame_rate: None,
        patch: P3_1000_PATCH,
    }
}

#[test]
fn the_static_values_go_alone_into_an_encode_that_carries_nothing_dynamic() {
    let dir = tempfile::tempdir().unwrap();
    let pass = gpu_stream_pass(&dir);
    let own = &sei::static_hdr10_nals(ENCODERS_LIGHT_LEVEL)[0];
    // in stream order, shown as 0, 2, 1, 3
    let encoded = [
        (0, &[AUD, own, IDR][..]),
        (80, &[AUD, own, TRAIL]),
        (40, &[AUD, TRAIL]),
        (120, &[AUD, CRA]),
    ];
    fs::write(
        &pass.encoded.0,
        matroska_hevc_timed(&[VPS, SPS, PPS], &encoded),
    )
    .unwrap();

    patch_gpu_stream(&pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    let written = sei::static_hdr10_nals(P3_1000_HDR10);
    let [light_level, display] = [&written[0][..], &written[1][..]];
    let expected: [Vec<Nal>; 4] = [
        // the record's parameter sets, since the IRAP frames have none
        vec![AUD, VPS, SPS, PPS, light_level, display, IDR],
        vec![AUD, TRAIL],
        vec![AUD, TRAIL],
        vec![AUD, VPS, SPS, PPS, light_level, display, CRA],
    ];
    assert_eq!(units_in(&pass.output), expected);
    let times = times_in(pass.timestamps.as_ref().unwrap());
    assert_eq!(times, ["0", "40", "80", "120"]);
}

#[test]
fn each_sps_of_an_amf_encode_takes_the_siting_and_unspecified_colour() {
    let dir = tempfile::tempdir().unwrap();
    let pass = GpuStreamPass {
        patch: GpuStreamPatch {
            static_hdr10: None,
            sps_colour: Some(CENTER_UNSPECIFIED),
        },
        ..gpu_stream_pass(&dir)
    };
    // the first unit takes the record's parameter sets. A later IDR has
    // its own in band, as AMF writes them
    let encoded = [
        (0, &[AUD, IDR][..]),
        (40, &[AUD, TRAIL]),
        (80, &[AUD, VPS, AMF_SPS, PPS, IDR]),
    ];
    fs::write(
        &pass.encoded.0,
        matroska_hevc_timed(&[VPS, AMF_SPS, PPS], &encoded),
    )
    .unwrap();

    patch_gpu_stream(&pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    let units = units_in(&pass.output);
    let written_sps: Vec<&NalBuf> = (units.iter().flatten())
        .filter(|nal| nal[0] >> 1 == NAL_SPS)
        .collect();
    assert_eq!(written_sps.len(), 2);
    for sps in written_sps {
        assert_eq!(vui_colour(sps), (Some([UNSPECIFIED_COLOUR; 3]), Some(1)));
    }
    assert_eq!(units[1], [AUD.to_vec(), TRAIL.to_vec()]);
}

/// An x265 stream whose SPS has a VUI without a siting stands in for AMF's.
/// x265's SPS predicts its reference picture sets from one another. The
/// pass writes the siting, and the first frame decodes with it
#[tokio::test]
async fn an_sps_with_predicted_reference_sets_takes_the_siting() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let pass = GpuStreamPass {
        patch: TOPLEFT_PATCH,
        ..gpu_stream_pass(&dir)
    };
    hevc_source(&ffmpeg, &[crate::testing::PQ_COLOUR], &[], &pass.encoded.0);

    patch_gpu_stream(&pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    let info = crate::probe::probe_with(&dev_tools(), &pass.output)
        .await
        .unwrap();
    let frame = info.video(0).and_then(|video| video.bitstream.as_ref());
    let frame = frame.expect("the first frame was read");
    assert_eq!(frame.chroma_location.as_deref(), Some("topleft"));
    assert_eq!(frame.color.matrix.as_deref(), Some("bt2020nc"));
    assert_decodes(&ffmpeg, &pass.output);
}

/// An x265 encode without static values stands in for a GPU encoder's. The
/// pass writes them, and the probe reads them from the first frame
#[tokio::test]
async fn a_bare_encode_takes_its_static_values_from_the_pass() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let pass = gpu_stream_pass(&dir);
    hevc_source(&ffmpeg, &[], &[], &pass.encoded.0);
    let tools = dev_tools();
    let first_frame_hdr10 = async |file: &Path| {
        let info = crate::probe::probe_with(&tools, file).await.unwrap();
        let video = info.video(0).expect("a video track");
        video.bitstream.as_ref().and_then(|frame| frame.hdr10)
    };
    assert_eq!(first_frame_hdr10(&pass.encoded.0).await, None);

    patch_gpu_stream(&pass, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    let written = first_frame_hdr10(&pass.output).await;
    let written = written.expect("the first frame's static values");
    assert_eq!(StaticHdr10::from(written), P3_1000_HDR10);
}

#[test]
fn the_frames_before_the_first_keyframe_that_never_return_are_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = plain_carry(&dir);
    carry.rpu_out = Some(dir.path().join("out.rpu.bin"));
    let rpus = [0, 42, 83, 125, 167].map(|time| rpu(time, 0));
    // a cut that starts on an open GOP. The two frames shown first
    // need a frame from before the cut
    write_files(
        &carry,
        &[
            (83, &[AUD, CRA, &rpus[2]]),
            (0, &[AUD, RASL, &rpus[0]]),
            (42, &[AUD, RASL, &rpus[1]]),
            (167, &[AUD, TRAIL, &rpus[4]]),
            (125, &[AUD, TRAIL, &rpus[3]]),
        ],
        &[
            (83, &[AUD, IDR]),
            (167, &[AUD, TRAIL]),
            (125, &[AUD, TRAIL]),
        ],
    );

    assert_eq!(
        run(&carry).unwrap(),
        [
            "video #0: 2 frames before the first keyframe cannot be decoded, and the encode leaves them out"
        ]
    );
    assert_eq!(written_offsets(&carry), [(83, 0), (167, 0), (125, 0)]);
    assert_eq!(written_times(&carry), ["83", "125", "167"]);

    // the RPU file holds one RPU per encoded frame, in display order
    let extracted = fs::read(carry.rpu_out.as_ref().unwrap()).unwrap();
    let shown = [&rpus[2], &rpus[3], &rpus[4]].map(|rpu| &rpu[2..]);
    assert_eq!(extracted, annex_b(&shown));

    // with one leading frame, the warning says 1 frame
    write_files(
        &carry,
        &[
            (42, &[AUD, CRA, &rpus[1]]),
            (0, &[AUD, RASL, &rpus[0]]),
            (83, &[AUD, TRAIL, &rpus[2]]),
        ],
        &[(42, &[AUD, IDR]), (83, &[AUD, TRAIL])],
    );
    assert_eq!(
        run(&carry).unwrap(),
        [
            "video #0: 1 frame before the first keyframe cannot be decoded, and the encode leaves it out"
        ]
    );
}

#[test]
fn a_frame_the_source_does_not_have_or_one_the_encode_left_out_fails() {
    let dir = tempfile::tempdir().unwrap();
    let carry = plain_carry(&dir);
    let rpu = rpu(0, 0);
    let source: [(i16, Unit); 3] = [
        (0, &[AUD, IDR, &rpu]),
        (40, &[AUD, TRAIL, &rpu]),
        (80, &[AUD, TRAIL, &rpu]),
    ];

    write_files(&carry, &source, &[(0, &[AUD, IDR]), (999, &[AUD, TRAIL])]);
    assert_eq!(
        failure(&carry),
        "the encode returned a frame at 0:00:00.999 that the source does not have"
    );
    // a time is taken once
    write_files(&carry, &source, &[(0, &[AUD, IDR]), (0, &[AUD, TRAIL])]);
    assert_eq!(
        failure(&carry),
        "the encode returned a frame at 0:00:00.000 that the source does not have"
    );

    write_files(&carry, &source, &[(0, &[AUD, IDR]), (80, &[AUD, TRAIL])]);
    assert_eq!(failure(&carry), "the encode left out 1 frame of video #0");
    write_files(&carry, &source, &[(0, &[AUD, IDR])]);
    assert_eq!(failure(&carry), "the encode left out 2 frames of video #0");
    write_files(&carry, &source, &[]);
    assert_eq!(failure(&carry), "the encode returned no frame of video #0");
}

#[test]
fn a_source_with_finer_ticks_is_matched_in_milliseconds() {
    let dir = tempfile::tempdir().unwrap();
    let carry = plain_carry(&dir);
    let rpus = [0, 1, 2, 3].map(|frame| rpu(frame, 0));
    // ticks of 100 µs: frames at 0, 83.4, 41.7 and 125.1 ms
    let source: [(i16, Unit); 4] = [
        (0, &[AUD, IDR, &rpus[0]]),
        (834, &[AUD, TRAIL, &rpus[2]]),
        (417, &[AUD, TRAIL, &rpus[1]]),
        (1251, &[AUD, TRAIL, &rpus[3]]),
    ];
    let sets = [VPS, SPS, PPS];
    let file = matroska_hevc_with_timestamp_scale(&sets, 100_000, &source);
    fs::write(&carry.source, file).unwrap();
    // ffmpeg's Matroska counts in milliseconds
    let encoded: [(i16, Unit); 4] = [
        (0, &[AUD, IDR]),
        (83, &[AUD, TRAIL]),
        (42, &[AUD, TRAIL]),
        (125, &[AUD, TRAIL]),
    ];
    let (encoded_file, _) = carry.encoded.as_ref().unwrap();
    fs::write(encoded_file, matroska_hevc_timed(&sets, &encoded)).unwrap();

    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    assert_eq!(written_offsets(&carry), [(0, 0), (2, 0), (1, 0), (3, 0)]);
    // the frames keep the times of their source frames
    assert_eq!(written_times(&carry), ["0", "41.7", "83.4", "125.1"]);
}

#[test]
fn a_source_frame_without_an_rpu_gets_the_rpu_of_the_frame_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let carry = plain_carry(&dir);
    let (first, last) = (rpu(1, 0), rpu(3, 0));
    write_files(
        &carry,
        &[
            (0, &[AUD, IDR, &first]),
            (40, &[AUD, TRAIL]),
            (80, &[AUD, TRAIL, &last]),
        ],
        &[(0, &[AUD, IDR]), (40, &[AUD, TRAIL]), (80, &[AUD, TRAIL])],
    );

    assert_eq!(
        run(&carry).unwrap(),
        ["1 frame without an RPU gets a copy of the previous frame's: 1"]
    );
    assert_eq!(written_offsets(&carry), [(1, 0), (1, 0), (3, 0)]);
}

#[test]
fn the_l5_offsets_follow_the_crop_and_the_scale_of_the_encode() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = plain_carry(&dir);
    carry.picture = PictureChange {
        cut: [0, 0, 276, 276],
        source: (3840, 2160),
        encoded: (1920, 804),
    };
    let letterboxed = rpu(280, 284);
    let source: [(i16, Unit); 2] = [
        (0, &[AUD, IDR, &letterboxed]),
        (40, &[AUD, TRAIL, &letterboxed]),
    ];
    write_files(&carry, &source, &[(0, &[AUD, IDR]), (40, &[AUD, TRAIL])]);
    run(&carry).unwrap();
    assert_eq!(written_offsets(&carry), [(2, 4), (2, 4)]);

    // an active area that was asked for is written as it was asked
    carry.dolby_vision = Some(DolbyVision {
        active_area: Some(ActiveArea::Offsets {
            left: 0,
            right: 0,
            top: 10,
            bottom: 12,
        }),
        ..DolbyVision::default()
    });
    run(&carry).unwrap();
    assert_eq!(written_offsets(&carry), [(10, 12), (10, 12)]);
}

#[test]
fn a_metadata_file_gives_each_source_frame_its_entry_in_display_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = plain_carry(&dir);
    let rpus = [0, 1, 2, 3].map(|frame| rpu(frame, 0));
    let file = dir.path().join("in.rpu.bin");
    fs::write(&file, annex_b(&rpus.each_ref().map(|rpu| &rpu[2..]))).unwrap();
    carry.rpu_in = Some(file);
    carry.hdr10plus = Some(Hdr10Plus::Drop);
    let own = hdr10plus_sei(7);
    // shown as 0, 2, 1, 3: the frame at 80 ms is the file's third
    write_files(
        &carry,
        &[
            (0, &[AUD, &own, IDR]),
            (80, &[AUD, &own, TRAIL]),
            (40, &[AUD, &own, TRAIL]),
            (120, &[AUD, &own, IDR]),
        ],
        &[
            (0, &[AUD, IDR]),
            (120, &[AUD, IDR]),
            (80, &[AUD, TRAIL]),
            (40, &[AUD, TRAIL]),
        ],
    );

    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    let expected: [Vec<Nal>; 4] = [
        vec![AUD, VPS, SPS, PPS, IDR, &rpus[0]],
        vec![AUD, VPS, SPS, PPS, IDR, &rpus[3]],
        vec![AUD, TRAIL, &rpus[2]],
        vec![AUD, TRAIL, &rpus[1]],
    ];
    assert_eq!(
        written_units(&carry),
        expected,
        "the dropped HDR10+ stays out"
    );

    // a file for another number of frames fails before the output
    let short = [&rpus[0], &rpus[1]].map(|rpu| &rpu[2..]);
    fs::write(carry.rpu_in.as_ref().unwrap(), annex_b(&short)).unwrap();
    assert!(failure(&carry).contains("the RPU file holds 2 RPUs for"));
}

#[test]
fn a_baked_carry_removes_the_mapping_that_the_conversion_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let targeting = |target| DolbyVision {
        target,
        ..DolbyVision::default()
    };
    // the fixture's FEL made a MEL, whose 8.1 conversion keeps the mapping
    let to_mel = Edits::of(&targeting(DvTarget::Mel)).unwrap();
    let mel = to_mel.rewrite(&rpu_nal("transformers")).unwrap();
    let mut carry = Carry {
        dolby_vision: Some(targeting(DvTarget::Profile81)),
        ..plain_carry(&dir)
    };
    write_files(
        &carry,
        &[(0, &[AUD, IDR, &mel]), (40, &[AUD, TRAIL, &mel])],
        &[(0, &[AUD, IDR]), (40, &[AUD, TRAIL])],
    );
    let written_rpu = |carry: &Carry| {
        run(carry).unwrap();
        let units = written_units(carry);
        rpu_info(units[0].last().unwrap()).unwrap()
    };

    assert!(written_rpu(&carry).mapped);
    carry.baked = true;
    let baked = written_rpu(&carry);
    assert_eq!((baked.profile, baked.mapped), (8, false));
}

#[test]
fn a_carry_that_was_asked_for_rpus_fails_on_a_source_without_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = plain_carry(&dir);
    let sei = hdr10plus_sei(7);
    write_files(
        &carry,
        &[(0, &[AUD, &sei, IDR]), (40, &[AUD, &sei, TRAIL])],
        &[(0, &[AUD, IDR]), (40, &[AUD, TRAIL])],
    );

    // HDR10+ alone is carried without a warning
    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    let expected: [Vec<Nal>; 2] = [vec![AUD, VPS, SPS, PPS, &sei, IDR], vec![AUD, &sei, TRAIL]];
    assert_eq!(written_units(&carry), expected);

    carry.dolby_vision = Some(DolbyVision::default());
    assert_eq!(failure(&carry), "the stream carries no RPU");

    // a removal asks for none, as a WebM output's carry does
    carry.dolby_vision = Some(DolbyVision {
        target: DvTarget::Removed,
        ..DolbyVision::default()
    });
    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    assert_eq!(written_units(&carry), expected);
}

#[test]
fn a_file_that_starts_off_a_millisecond_is_matched_as_ffmpeg_rounds_it() {
    // ffmpeg counts a Matroska file's times from the start it puts the file
    // at
    let from_start = |time, start| encoded_millis(time, SourceTimeCount::Matroska, start);
    // the file starts at 125.13 ms. ffmpeg writes its frame of 208.54 ms
    // at 83 + 125 ms, and the frame's own time rounds to 209
    let (start, frame) = (125_130_000, 208_540_000);
    assert_eq!(from_start(frame, start), 208);
    assert_eq!(from_start(frame, 0), 209);
    assert_eq!(from_start(125_130_000, start), 125);

    // a file that starts on a whole millisecond is rounded once
    assert_eq!(from_start(208_540_000, 125_000_000), 209);

    // a leading frame lies before the start, and shares no time with the
    // first frame ffmpeg returns
    assert_eq!(from_start(83_420_000, start), 83);
    assert_eq!(from_start(41_710_000, start), 42);

    // a start below 0, as an Opus track's codec delay can put it. ffmpeg
    // rounds a half of the start away from 0. A frame at 21 ms lies 21.5 ms
    // after a start of -0.5 ms. The 21.5 ms round to 22, and the start's
    // -0.5 ms to -1, so the frame is written at 21 ms
    assert_eq!(from_start(21_000_000, -500_000), 21);
    assert_eq!(from_start(41_708_333, -21_333_000), 42);
    // a frame on a whole millisecond is written at its own time, as when
    // the start was taken as 0
    for frame in [0, 21_000_000, 42_000_000, 1_001_000_000] {
        let own = from_start(frame, 0);
        for start in [-500_000, -6_400_000, -6_500_000, -6_600_000] {
            assert_eq!(from_start(frame, start), own, "{frame} from {start}");
        }
    }
}

#[test]
fn an_mp4_tracks_frames_are_counted_from_its_move_and_the_files_start_in_ticks() {
    // ffmpeg counts the times of an MP4 track of 24000 ticks a second
    let in_ticks = |time, counted_from, offset| {
        let count = SourceTimeCount::Mp4 {
            counted_from,
            timescale: 24_000,
        };
        encoded_millis(time, count, offset)
    };
    // frame 12 of 24000/1001 lies 500.5 ms after the first, which ffmpeg
    // rounds up. Beside AAC primed at 44.1 kHz the move is 23,219,954 ns, and
    // the encode's offset that move rounded to 23,220 µs. The file starts at
    // 0, so ffmpeg counts the frame from the move
    let (moved, offset) = (23_219_954, 23_220_000);
    let frame = 500_500_000 + moved as u64;
    assert_eq!(in_ticks(frame, moved, offset), 501 + 23);
    // counted from the offset in nanoseconds, the frame would fall a half
    // millisecond short
    let matroska = SourceTimeCount::Matroska;
    assert_eq!(encoded_millis(frame, matroska, offset), 500 + 23);

    // B-frames without an edit list start the video at 2,002 ticks of 24000,
    // and ffprobe starts the file at 83,417 µs. The video alone moves back by
    // its start, and the offset rounds to 0. ffmpeg takes the file's start
    // off at its tick, so frame 12 lies 500.5 ms after it
    let start = nanos_of_nearest_tick(83_417, 24_000);
    assert_eq!(start, 83_416_666);
    let moved = -83_416_666;
    let frame = (14_014 * 1_000_000_000 / 24_000 + moved) as u64;
    assert_eq!(in_ticks(frame, moved + start, 0), 501);

    // a sample decoded at 11,011 ticks, shown 2,002 later, in an edit from
    // 1,001: the reader truncates each part, and times it 1 ns before the
    // 500.5 ms ffmpeg counts in ticks
    let nanos = |ticks: u64| ticks * 1_000_000_000 / 24_000;
    let frame = nanos(11_011) + nanos(2_002) - nanos(1_001);
    assert_eq!(frame, 500_499_999);
    assert_eq!(in_ticks(frame, 0, 0), 501);
    assert_eq!(
        encoded_millis(frame, matroska, 0),
        500,
        "counted in nanoseconds"
    );
}

#[test]
fn a_time_reads_as_a_clock() {
    assert_eq!(clock_text(723_456), "0:12:03.456");
    assert_eq!(clock_text(3_600_000 + 61_001), "1:01:01.001");
}

/// The time of each block of the HEVC track of `file` in nanoseconds,
/// the earliest first
pub(super) fn block_times(file: &Path) -> Vec<u64> {
    let mut source = Source::open(file, None).unwrap();
    let tick = source.timestamp_scale();
    let mut times = Vec::new();
    while let Some(block) = source.next().unwrap() {
        times.push(block.timestamp * tick);
    }

    times.sort_unstable();

    times
}

/// The first track of the Matroska file `file`, as its UID and its
/// DefaultDuration in nanoseconds
pub(super) fn first_track(file: &Path) -> (u64, Option<u64>) {
    let reader = std::io::BufReader::new(File::open(file).unwrap());
    let file = matroska_demuxer::MatroskaFile::open(reader).unwrap();
    let track = &file.tracks()[0];

    (
        track.track_uid().get(),
        track.default_duration().map(|ns| ns.get()),
    )
}

/// The DefaultDuration of the first track of the Matroska file `file`,
/// in nanoseconds
fn default_duration(file: &Path) -> Option<u64> {
    first_track(file).1
}

/// An x265 encode at CRF 30 with the `ultrafast` preset. The picture is
/// neither cropped nor scaled
pub(super) fn ultrafast_hevc() -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Cpu,
        quality: 30,
        preset: Some(Preset::X265(X265Preset::UltraFast)),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    }
}

/// A pass over the HEVC track of the Matroska file `input`, which
/// writes nothing
fn reading_pass(input: PathBuf) -> Conversion {
    Conversion {
        input,
        format: StreamFormat::Matroska,
        track: None,
        moved_nanos: 0,
        name: "video #0".to_owned(),
        output: None,
        output_format: StreamFormat::Raw,
        mappings: MappingEdits::default(),
        frame_rate: None,
        picture: None,
        muxed_ivf: None,
        timestamps: None,
        extraction: None,
        dolby_vision: None,
        hdr10plus: None,
        rpu_in: None,
        hdr10plus_in: None,
        rpu_out: None,
        hdr10plus_out: None,
        generate: None,
        injects: false,
    }
}

/// Writes the RPUs and the HDR10+ metadata of the Matroska file `input`
/// of `dir` into `dir`, as `<name>.rpu.bin` and `<name>.json`
pub(super) fn extract_metadata(dir: &Path, input: &str, name: &str) {
    let conversion = Conversion {
        rpu_out: Some(dir.join(format!("{name}.rpu.bin"))),
        hdr10plus_out: Some(dir.join(format!("{name}.json"))),
        ..reading_pass(dir.join(input))
    };
    convert(&conversion, &mut |_| {}, &AtomicBool::new(false)).unwrap();
}

/// Writes `source.mkv` into `dir` with ffmpeg and mkvmerge. Its 48
/// frames have B-frames, and each holds an RPU and an HDR10+ message of
/// its own. `picture_filters` run on the picture before it is encoded.
/// The metadata is also written as `source.rpu.bin` and `source.json`
pub(crate) fn write_real_source(
    ffmpeg: &ToolProgram,
    mkvmerge: &Path,
    dir: &Path,
    picture_filters: &[&str],
) {
    let at = |name: &str| dir.join(name);
    let text = |name: &str| at(name).to_string_lossy().into_owned();

    hevc_source(ffmpeg, picture_filters, &["-f", "hevc"], &at("plain.hevc"));
    run_mkvmerge(
        mkvmerge,
        &["-q", "-o", &text("plain.mkv"), &text("plain.hevc")],
    );
    let rpus: Vec<NalBuf> = (0..48).map(|frame| rpu(frame, 0)).collect();
    let entries: Vec<Nal> = rpus.iter().map(|rpu| &rpu[2..]).collect();
    fs::write(at("in.rpu.bin"), annex_b(&entries)).unwrap();
    let frames: Vec<String> = (0..48).map(hdr10plus_frame).collect();
    fs::write(at("in.json"), hdr10plus_json(&frames)).unwrap();
    let inject = Conversion {
        output: Some(at("source.hevc")),
        rpu_in: Some(at("in.rpu.bin")),
        hdr10plus_in: Some(at("in.json")),
        ..reading_pass(at("plain.mkv"))
    };
    convert(&inject, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    run_mkvmerge(
        mkvmerge,
        &["-q", "-o", &text("source.mkv"), &text("source.hevc")],
    );
    extract_metadata(dir, "source.mkv", "source");
}

/// Runs with mkvmerge in tools/. A source of 48 frames with B-frames holds
/// an RPU and an HDR10+ message of its own in each frame. x265 encodes it,
/// and the carry writes the metadata into the encode. The RPUs and the
/// HDR10+ metadata read out of the carried stream are the source's, byte
/// for byte. Each frame keeps its time, and the track its frame rate
#[test]
fn the_metadata_of_a_real_encode_is_the_sources_byte_for_byte() {
    let ffmpeg = testing::ffmpeg();
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let text = |name: &str| at(name).to_string_lossy().into_owned();
    let same =
        |name: &str, other: &str| fs::read(at(name)).unwrap() == fs::read(at(other)).unwrap();
    write_real_source(&ffmpeg, &mkvmerge, dir.path(), &[]);

    let Track::Video(probed) = video(0) else {
        unreachable!()
    };
    let (source, scratch) = (at("source.mkv"), at("encoded.mkv"));
    let outputs = [EncodeOutput::Scratch {
        path: &scratch,
        offset_micros: 0,
        tracks: vec![EncodedTrack::Video {
            stream: 0,
            encode: ultrafast_hevc(),
            source: &probed,
            written_hdr10: None,
            first_frame_shift_nanos: 0,
        }],
    }];
    run_encode(&ffmpeg, &source, &outputs).unwrap();

    let frame_duration = default_duration(&source);
    assert_eq!(frame_duration, Some(41_708_333));
    let carry = Carry {
        frame_duration,
        rpu_out: Some(at("carried.rpu.bin")),
        hdr10plus_out: Some(at("carried.json")),
        ..plain_carry(&dir)
    };
    assert_eq!(run(&carry).unwrap(), Vec::<String>::new());
    assert!(same("carried.rpu.bin", "source.rpu.bin"));
    assert!(same("carried.json", "source.json"));

    // mkvmerge gives the carried stream the times of the timestamps file
    let (carried, stream) = (text("carried.mkv"), text("carried.hevc"));
    let times = format!("0:{}", text("times.txt"));
    let args = ["-q", "-o", &carried, "--timestamps", &times, &stream];
    run_mkvmerge(&mkvmerge, &args);
    assert_eq!(block_times(&at("carried.mkv")), block_times(&source));
    assert_eq!(default_duration(&at("carried.mkv")), frame_duration);
    extract_metadata(dir.path(), "carried.mkv", "read-back");
    assert!(same("read-back.rpu.bin", "source.rpu.bin"));
    assert!(same("read-back.json", "source.json"));
}
