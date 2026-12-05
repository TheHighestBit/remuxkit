use std::ffi::OsString;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use muxkit::copy::CopyEdits;
use muxkit::{FrameBuf, OutputTrack, SplicedTrack, check};
use tempfile::TempDir;

use super::super::ObuBuf;
use super::super::matroska::Record;
use super::super::obu::{OBU_FRAME, static_hdr10_obus};
use super::super::obu_tests::{
    av1c, hidden, obu, reduced_sequence_header, rpu_t35, sequence_header, shown, t35_obu, unit,
};
use super::carry_tests::{
    AUD, ENCODERS_LIGHT_LEVEL, IDR, PPS, SPS, TRAIL, VPS, block_times, first_track, plain_carry,
    rpu, ultrafast_hevc,
};
use super::real_source_tests::{extract_metadata, write_real_source};
use super::spliced::CarriedFrame;
use super::*;
use crate::backends::ffmpeg::{
    DecodedStream, EncodeInput, EncodeOutput, EncodedTrack, encode_args,
};
use crate::copy::{self, Encoding, Rewrite};
use crate::dovi::sps::tests::{AMF_SPS, vui_colour};
use crate::gpu_stream::tests::{P3_1000_PATCH, TOPLEFT_PATCH};
use crate::probe::{Track, TrackKind};
use crate::spec::TrackRef;
use crate::static_hdr10::tests::P3_1000_HDR10;
use crate::testing::av1::{hdr10plus_obu, obu_of_rpu_nal, rpu_obu, rpu_of_more_than_512_bytes};
use crate::testing::{
    self, annex_b, assert_decodes, dev_tool, hdr10plus_sei, hevc_frame, hvcc, rpu_file_of, video,
    x265_encode,
};

/// The nanoseconds of one millisecond
const MS: u64 = 1_000_000;

/// The carry of `plain_carry` as the copy runs it. It names no encoded
/// file, no output and no timestamps file
fn carry_in_the_copy(dir: &TempDir) -> Carry {
    Carry {
        encoded: None,
        output: None,
        output_format: StreamFormat::Matroska,
        timestamps: None,
        ..plain_carry(dir)
    }
}

/// `carry` started, with the CodecPrivate of the source track and of the
/// encoded track. Both name four-byte lengths
fn started(carry: &Carry) -> SplicedCarry<&'static str> {
    let mut spliced = SplicedCarry::begin(carry).unwrap();
    let hvcc = hvcc(&[VPS, SPS, PPS]);
    spliced.source_codec_private(&hvcc).unwrap();
    spliced.encoded_codec_private(&hvcc).unwrap();

    spliced
}

#[test]
fn a_returned_frame_takes_the_static_values_alone_as_it_comes() {
    let mut spliced = SplicedGpuStreamPatch::new(P3_1000_PATCH, VideoCodec::Hevc);
    assert!(spliced.rewrite(&hevc_frame(&[AUD, IDR])).is_err());

    spliced
        .encoded_codec_private(&hvcc(&[VPS, SPS, PPS]))
        .unwrap();
    let written = crate::dovi::sei::static_hdr10_nals(P3_1000_HDR10);
    let [light_level, display] = [&written[0][..], &written[1][..]];
    assert_eq!(
        spliced.rewrite(&hevc_frame(&[AUD, IDR])).unwrap(),
        hevc_frame(&[AUD, light_level, display, IDR])
    );
    assert_eq!(
        spliced.rewrite(&hevc_frame(&[AUD, TRAIL])).unwrap(),
        hevc_frame(&[AUD, TRAIL])
    );
}

#[test]
fn a_returned_av1_frame_takes_the_static_values_alone_after_its_sequence_header() {
    let mut spliced = SplicedGpuStreamPatch::new(P3_1000_PATCH, VideoCodec::Av1);
    let patched = spliced
        .encoded_codec_private(&av1c(0, &[sequence_header()]))
        .unwrap();
    assert_eq!(patched, None, "the av1C stays as ffmpeg wrote it");

    // the encoder's own values go from every unit
    let own = static_hdr10_obus(ENCODERS_LIGHT_LEVEL);
    let written = static_hdr10_obus(P3_1000_HDR10);
    let key = unit(&[&[sequence_header()], &own[..], &[shown()]].concat());
    assert_eq!(
        spliced.rewrite(&key).unwrap(),
        unit(&[&[sequence_header()], &written[..], &[shown()]].concat())
    );
    let inter = unit(&[&own[..], &[shown()]].concat());
    assert_eq!(spliced.rewrite(&inter).unwrap(), unit(&[shown()]));

    // a patch without static values leaves the encoder's own
    let no_values = crate::gpu_stream::GpuStreamPatch {
        static_hdr10: None,
        sps_colour: None,
    };
    let mut spliced = SplicedGpuStreamPatch::new(no_values, VideoCodec::Av1);
    assert_eq!(spliced.rewrite(&key).unwrap(), key);
}

#[test]
fn the_codec_private_of_an_amf_encode_takes_the_sources_siting() {
    let mut spliced = SplicedGpuStreamPatch::new(TOPLEFT_PATCH, VideoCodec::Hevc);
    let hvcc = hvcc(&[VPS, AMF_SPS, PPS]);
    let patched = spliced.encoded_codec_private(&hvcc).unwrap();
    let patched = patched.expect("the record takes the colour");
    assert_eq!(
        vui_colour(&Record::parse(&patched).unwrap().parameter_sets[1]).1,
        Some(2)
    );

    // a carry of AMF's encode writes the colour into its record too
    let dir = tempfile::tempdir().unwrap();
    let carry = Carry {
        gpu_stream_patch: Some(TOPLEFT_PATCH),
        ..carry_in_the_copy(&dir)
    };
    let mut carried = SplicedCarry::<&'static str>::begin(&carry).unwrap();
    assert_eq!(carried.encoded_codec_private(&hvcc).unwrap(), Some(patched));

    // the static values alone leave the record as it is
    let mut spliced = SplicedGpuStreamPatch::new(P3_1000_PATCH, VideoCodec::Hevc);
    assert_eq!(spliced.encoded_codec_private(&hvcc).unwrap(), None);
}

#[test]
fn a_returned_frame_gets_the_metadata_and_the_time_of_its_source_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = started(&carry_in_the_copy(&dir));
    let (first, second) = (rpu(1, 0), rpu(2, 0));
    // the source's times are finer than the milliseconds of the encode
    carry
        .source_frame(41_708_333, &hevc_frame(&[AUD, IDR, &first]))
        .unwrap();
    carry
        .source_frame(83_416_666, &hevc_frame(&[AUD, TRAIL, &second]))
        .unwrap();

    // the track's own metadata is known as soon as its frame is read
    carry.returned_frame(42 * MS, hevc_frame(&[AUD, IDR]), "first");
    let expected = CarriedFrame {
        source_time: 41_708_333,
        frame: hevc_frame(&[AUD, IDR, &first]),
        block: "first",
    };
    assert_eq!(carry.take_carried().unwrap(), [expected]);
    assert_eq!(carry.take_carried().unwrap(), [], "each is given once");

    carry.returned_frame(83 * MS, hevc_frame(&[AUD, TRAIL]), "second");
    let expected = CarriedFrame {
        source_time: 83_416_666,
        frame: hevc_frame(&[AUD, TRAIL, &second]),
        block: "second",
    };
    assert_eq!(carry.take_carried().unwrap(), [expected]);
    assert_eq!(carry.finish().unwrap(), Vec::<String>::new());
}

#[test]
fn a_returned_frame_waits_until_the_metadata_of_its_source_frame_is_known() {
    let dir = tempfile::tempdir().unwrap();
    let rpus = [0, 1, 2].map(|frame| rpu(frame, 0));
    let file = dir.path().join("in.rpu.bin");
    fs::write(&file, annex_b(&rpus.each_ref().map(|rpu| &rpu[2..]))).unwrap();
    let mut carry = started(&Carry {
        rpu_in: Some(file),
        ..carry_in_the_copy(&dir)
    });

    // an RPU file's entries are in display order. The pass knows that
    // order once the next keyframe has come, or the source has ended
    carry.source_frame(0, &hevc_frame(&[AUD, IDR])).unwrap();
    carry
        .source_frame(80 * MS, &hevc_frame(&[AUD, TRAIL]))
        .unwrap();
    carry.returned_frame(0, hevc_frame(&[AUD, IDR]), "first");
    carry.returned_frame(80 * MS, hevc_frame(&[AUD, TRAIL]), "second");
    assert_eq!(carry.take_carried().unwrap(), []);
    carry
        .source_frame(40 * MS, &hevc_frame(&[AUD, TRAIL]))
        .unwrap();
    assert_eq!(carry.take_carried().unwrap(), []);

    // the frames leave in the order the encode returned them. The frame
    // at 80 ms is shown last, so it gets the file's third RPU
    carry.end_source().unwrap();
    carry.returned_frame(40 * MS, hevc_frame(&[AUD, TRAIL]), "third");
    let carried = carry.take_carried().unwrap();
    let blocks: Vec<_> = carried.iter().map(|c| (c.block, c.source_time)).collect();
    assert_eq!(
        blocks,
        [("first", 0), ("second", 80 * MS), ("third", 40 * MS)]
    );
    assert_eq!(carried[1].frame, hevc_frame(&[AUD, TRAIL, &rpus[2]]));
    assert_eq!(carry.finish().unwrap(), Vec::<String>::new());
}

/// `carry_in_the_copy` into AV1, started with the CodecPrivate of the
/// source track and the av1C `encoded_av1c`
fn started_into_av1(dir: &TempDir, encoded_av1c: &[u8]) -> SplicedCarry<&'static str> {
    let carry = Carry {
        codec: VideoCodec::Av1,
        ..carry_in_the_copy(dir)
    };
    let mut spliced = SplicedCarry::begin(&carry).unwrap();
    spliced
        .source_codec_private(&hvcc(&[VPS, SPS, PPS]))
        .unwrap();
    let patched = spliced.encoded_codec_private(encoded_av1c).unwrap();
    assert_eq!(patched, None, "the av1C stays as ffmpeg wrote it");

    spliced
}

#[test]
fn an_av1_frame_takes_the_metadata_of_its_source_frame_before_its_shown_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = started_into_av1(&dir, &av1c(0, &[sequence_header()]));
    let rpus = [rpu(1, 0), rpu(2, 0), rpu(3, 0)];
    let averages = [400, 401];
    let seis = averages.map(hdr10plus_sei);
    carry
        .source_frame(0, &hevc_frame(&[AUD, &seis[0], IDR, &rpus[0]]))
        .unwrap();
    carry
        .source_frame(41_708_333, &hevc_frame(&[AUD, &seis[1], TRAIL, &rpus[1]]))
        .unwrap();
    // a frame without HDR10+ of its own repeats the frame's before it
    carry
        .source_frame(83_416_666, &hevc_frame(&[AUD, TRAIL, &rpus[2]]))
        .unwrap();

    // a key unit, a unit that carries a hidden frame, and a unit whose RPU
    // the encoder wrote of its own
    let own_rpu = rpu_obu("pianist");
    carry.returned_frame(0, unit(&[sequence_header(), shown()]), "key");
    carry.returned_frame(42 * MS, unit(&[hidden(), shown()]), "hiding");
    carry.returned_frame(83 * MS, unit(&[own_rpu, shown()]), "own RPU");
    let carried = carry.take_carried().unwrap();

    // each frame's HDR10+ and RPU, right before its shown frame. The RPU
    // the encoder wrote is taken out
    let written = |before: &[ObuBuf], rpu: &NalBuf, average: u32| {
        let written = [hdr10plus_obu(average), obu_of_rpu_nal(rpu), shown()];
        unit(&[before, &written].concat())
    };
    let expected = [
        written(&[sequence_header()], &rpus[0], averages[0]),
        written(&[hidden()], &rpus[1], averages[1]),
        written(&[], &rpus[2], averages[1]),
    ];
    let frames: Vec<&FrameBuf> = carried.iter().map(|carried| &carried.frame).collect();
    assert_eq!(frames, expected.each_ref());
    let times: Vec<u64> = carried.iter().map(|carried| carried.source_time).collect();
    assert_eq!(times, [0, 41_708_333, 83_416_666]);
    assert_eq!(
        carry.finish().unwrap(),
        ["1 frame without HDR10+ metadata gets a copy of the previous frame's: 2"]
    );
}

#[test]
fn a_gpus_av1_frame_takes_the_static_values_after_its_sequence_header() {
    let dir = tempfile::tempdir().unwrap();
    let carry = Carry {
        codec: VideoCodec::Av1,
        gpu_stream_patch: Some(P3_1000_PATCH),
        ..carry_in_the_copy(&dir)
    };
    let mut carry = SplicedCarry::<&'static str>::begin(&carry).unwrap();
    carry.source_codec_private(&hvcc(&[VPS, SPS, PPS])).unwrap();
    let patched = carry
        .encoded_codec_private(&av1c(0, &[sequence_header()]))
        .unwrap();
    assert_eq!(patched, None, "the av1C stays as ffmpeg wrote it");
    let rpus = [rpu(1, 0), rpu(2, 0)];
    carry
        .source_frame(0, &hevc_frame(&[AUD, IDR, &rpus[0]]))
        .unwrap();
    carry
        .source_frame(41_708_333, &hevc_frame(&[AUD, TRAIL, &rpus[1]]))
        .unwrap();

    // the encoder's own values go from every unit
    let own = static_hdr10_obus(ENCODERS_LIGHT_LEVEL);
    let key = unit(&[&[sequence_header()], &own[..], &[shown()]].concat());
    carry.returned_frame(0, key, "key");
    carry.returned_frame(42 * MS, unit(&[&own[..], &[shown()]].concat()), "inter");
    let carried = carry.take_carried().unwrap();

    // the key unit takes the patch's values after its sequence header, and
    // each frame its RPU before its shown frame
    let written = static_hdr10_obus(P3_1000_HDR10);
    let expected = [
        unit(
            &[
                &[sequence_header()],
                &written[..],
                &[obu_of_rpu_nal(&rpus[0]), shown()],
            ]
            .concat(),
        ),
        unit(&[obu_of_rpu_nal(&rpus[1]), shown()]),
    ];
    let frames: Vec<&FrameBuf> = carried.iter().map(|carried| &carried.frame).collect();
    assert_eq!(frames, expected.each_ref());
    assert_eq!(carry.finish().unwrap(), Vec::<String>::new());
}

#[test]
fn the_sequence_header_of_the_av1c_is_in_force_at_the_first_frame() {
    let dir = tempfile::tempdir().unwrap();
    // a still picture's frame shows its picture without saying so
    let still = obu(OBU_FRAME, &[0x00, 0xAA]);
    let rpu = rpu(1, 0);
    let mut carry = started_into_av1(&dir, &av1c(0, &[reduced_sequence_header()]));
    carry
        .source_frame(0, &hevc_frame(&[AUD, IDR, &rpu]))
        .unwrap();
    carry.returned_frame(0, still.clone(), "still");
    let [carried] = &carry.take_carried().unwrap()[..] else {
        panic!("one frame");
    };
    let written = obu_of_rpu_nal(&rpu);
    assert_eq!(carried.frame, unit(&[written, still.clone()]));

    // without it, the frame shows nothing
    let mut carry = started_into_av1(&dir, &av1c(0, &[]));
    carry
        .source_frame(0, &hevc_frame(&[AUD, IDR, &rpu]))
        .unwrap();
    carry.returned_frame(0, still, "still");
    assert!(carry.take_carried().is_err());
}

/// `carry` of an AV1 source, started with an av1C of a sequence header and
/// the CodecPrivate `encoded`
fn started_from_av1(carry: Carry, encoded: &[u8]) -> SplicedCarry<&'static str> {
    let carry = Carry {
        source_codec: VideoCodec::Av1,
        ..carry
    };
    let mut spliced = SplicedCarry::begin(&carry).unwrap();
    spliced
        .source_codec_private(&av1c(0, &[sequence_header()]))
        .unwrap();
    spliced.encoded_codec_private(encoded).unwrap();

    spliced
}

/// Three AV1 source frames, each with its RPU of `rpus`: a key unit with
/// HDR10+ of average 400, a unit that hides a frame before its HDR10+ of
/// 401, and a unit without HDR10+ whose RPU stands before a hidden frame
fn av1_source_frames(rpus: &[NalBuf; 3]) -> [TemporalUnitBuf; 3] {
    [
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
        unit(&[obu_of_rpu_nal(&rpus[2]), hidden(), shown()]),
    ]
}

#[test]
fn an_av1_source_frame_gives_its_metadata_to_the_hevc_frame_of_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = started_from_av1(carry_in_the_copy(&dir), &hvcc(&[VPS, SPS, PPS]));
    let rpus = [rpu(1, 0), rpu(2, 0), rpu(3, 0)];
    let times = [0, 41_708_333, 83_416_666];
    for (time, frame) in times.into_iter().zip(av1_source_frames(&rpus)) {
        carry.source_frame(time, &frame).unwrap();
    }

    // the encode returns its frames in another order
    carry.returned_frame(0, hevc_frame(&[AUD, IDR]), "first");
    carry.returned_frame(83 * MS, hevc_frame(&[AUD, TRAIL]), "third");
    carry.returned_frame(42 * MS, hevc_frame(&[AUD, TRAIL]), "second");
    let carried = carry.take_carried().unwrap();

    // HDR10+ goes into an SEI before the first slice, and the RPU after the
    // last NAL unit. The unit without HDR10+ repeats the one before it
    let seis = [400, 401].map(hdr10plus_sei);
    let expected = [
        hevc_frame(&[AUD, &seis[0], IDR, &rpus[0]]),
        hevc_frame(&[AUD, &seis[1], TRAIL, &rpus[2]]),
        hevc_frame(&[AUD, &seis[1], TRAIL, &rpus[1]]),
    ];
    let frames: Vec<&FrameBuf> = carried.iter().map(|carried| &carried.frame).collect();
    assert_eq!(frames, expected.each_ref());
    let sources: Vec<u64> = carried.iter().map(|carried| carried.source_time).collect();
    assert_eq!(sources, [times[0], times[2], times[1]]);
    assert_eq!(
        carry.finish().unwrap(),
        ["1 frame without HDR10+ metadata gets a copy of the previous frame's: 2"]
    );
}

#[test]
fn an_av1_source_frame_gives_its_metadata_to_the_av1_frame_of_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let encoded_av1c = av1c(0, &[sequence_header()]);
    let into_av1 = Carry {
        codec: VideoCodec::Av1,
        ..carry_in_the_copy(&dir)
    };
    let mut carry = started_from_av1(into_av1, &encoded_av1c);
    let rpus = [rpu(1, 0), rpu(2, 0), rpu(3, 0)];
    let times = [0, 41_708_333, 83_416_666];
    for (time, frame) in times.into_iter().zip(av1_source_frames(&rpus)) {
        carry.source_frame(time, &frame).unwrap();
    }

    // a key unit, a unit that carries a hidden frame, and an inter unit
    carry.returned_frame(0, unit(&[sequence_header(), shown()]), "key");
    carry.returned_frame(42 * MS, unit(&[hidden(), shown()]), "hiding");
    carry.returned_frame(83 * MS, unit(&[shown()]), "inter");
    let carried = carry.take_carried().unwrap();

    // each frame's HDR10+ and RPU, right before its shown frame
    let written = |before: &[ObuBuf], rpu: &NalBuf, average: u32| {
        let written = [hdr10plus_obu(average), obu_of_rpu_nal(rpu), shown()];
        unit(&[before, &written].concat())
    };
    let expected = [
        written(&[sequence_header()], &rpus[0], 400),
        written(&[hidden()], &rpus[1], 401),
        written(&[], &rpus[2], 401),
    ];
    let frames: Vec<&FrameBuf> = carried.iter().map(|carried| &carried.frame).collect();
    assert_eq!(frames, expected.each_ref());
}

#[test]
fn an_av1_source_frame_whose_rpu_cannot_be_read_fails_the_carry() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = started_from_av1(carry_in_the_copy(&dir), &hvcc(&[VPS, SPS, PPS]));
    let unreadable = t35_obu(&rpu_t35(&[1, 2, 3]), 0);
    let failed = carry.source_frame(0, &unit(&[sequence_header(), unreadable, shown()]));
    assert!(matches!(failed, Err(Failure::Stream(_))), "{failed:?}");
}

/// An RPU file of RPUs past the 512 bytes that ffmpeg's AV1 decoders read,
/// given to an AV1 source. The carry reads the source's units back alone,
/// so the RPUs go into HEVC byte for byte. Into AV1 the carry fails
#[test]
fn an_rpu_file_past_512_bytes_goes_from_an_av1_source_into_hevc_alone() {
    let dir = tempfile::tempdir().unwrap();
    let long = [rpu_of_more_than_512_bytes(0), rpu_of_more_than_512_bytes(1)];
    let rpu_file = dir.path().join("long.bin");
    fs::write(&rpu_file, rpu_file_of(&long)).unwrap();
    let from_file = |codec| Carry {
        codec,
        rpu_in: Some(rpu_file.clone()),
        ..carry_in_the_copy(&dir)
    };
    let source_frames = [unit(&[sequence_header(), shown()]), unit(&[shown()])];
    let times = [0, 41_708_333];

    let hvcc = hvcc(&[VPS, SPS, PPS]);
    let mut into_hevc = started_from_av1(from_file(VideoCodec::Hevc), &hvcc);
    for (time, frame) in times.into_iter().zip(&source_frames) {
        into_hevc.source_frame(time, frame).unwrap();
    }

    into_hevc.returned_frame(0, hevc_frame(&[AUD, IDR]), "first");
    into_hevc.returned_frame(42 * MS, hevc_frame(&[AUD, TRAIL]), "second");
    let carried = into_hevc.take_carried().unwrap();
    let expected = [
        hevc_frame(&[AUD, IDR, &long[0]]),
        hevc_frame(&[AUD, TRAIL, &long[1]]),
    ];
    let frames: Vec<&FrameBuf> = carried.iter().map(|carried| &carried.frame).collect();
    assert_eq!(frames, expected.each_ref());

    let encoded_av1c = av1c(0, &[sequence_header()]);
    let mut into_av1 = started_from_av1(from_file(VideoCodec::Av1), &encoded_av1c);
    for (time, frame) in times.into_iter().zip(&source_frames) {
        into_av1.source_frame(time, frame).unwrap();
    }

    into_av1.returned_frame(0, unit(&[sequence_header(), shown()]), "first");
    let failed = into_av1.take_carried();
    assert!(matches!(failed, Err(Failure::Stream(_))), "{failed:?}");
}

/// An RPU past the 512 bytes that ffmpeg's AV1 decoders read, in an HEVC
/// source. The source pass hands it on as it is. Into AV1 the carry fails
#[test]
fn an_rpu_that_cannot_go_into_av1_fails_the_carry() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = started_into_av1(&dir, &av1c(0, &[sequence_header()]));
    let large = rpu_of_more_than_512_bytes(1);
    carry
        .source_frame(0, &hevc_frame(&[AUD, IDR, &rpu(1, 0)]))
        .unwrap();
    carry
        .source_frame(41_708_333, &hevc_frame(&[AUD, TRAIL, &large]))
        .unwrap();

    carry.returned_frame(0, unit(&[sequence_header(), shown()]), "first");
    carry.returned_frame(42 * MS, unit(&[shown()]), "second");
    let failed = carry.take_carried();
    assert!(matches!(failed, Err(Failure::Stream(_))), "{failed:?}");
}

#[test]
fn a_frame_the_source_does_not_have_fails_the_carry() {
    let dir = tempfile::tempdir().unwrap();
    let mut carry = started(&carry_in_the_copy(&dir));
    carry.source_frame(0, &hevc_frame(&[AUD, IDR])).unwrap();

    carry.returned_frame(500 * MS, hevc_frame(&[AUD, IDR]), "stray");
    let failed = carry.take_carried();
    let reason = "the encode returned a frame at 0:00:00.500 that the source does not have";
    assert!(
        matches!(&failed, Err(Failure::Stream(r)) if r == reason),
        "{failed:?}"
    );
}

/// The copy of `source.mkv` of `dir` into `copied.mkv`, with its video
/// track fed to the ffmpeg of `args` and carried
fn carried_copy(dir: &TempDir, args: Vec<OsString>) -> Rewrite {
    let source = dir.path().join("source.mkv");
    let (uid, frame_duration) = first_track(&source);
    let spliced = SplicedTrack {
        from: 1,
        number: 1,
        uid: Some(uid),
        derived: false,
        mappings: Vec::new(),
        ..Default::default()
    };

    Rewrite {
        input: source.clone(),
        output: dir.path().join("copied.mkv"),
        conversions: Vec::new(),
        carries: vec![Carry {
            frame_duration,
            ..carry_in_the_copy(dir)
        }],
        encodes: vec![Encoding {
            fed: 1,
            track: TrackRef::input(0),
            kind: TrackKind::Video,
            args,
            tracks: vec![vec![TrackRef::input(0)]],
            rewrap: None,
            gpu_stream_patch: None,
            encoder: Some(x265_encode().codec_encoder()),
            decoded: Some(DecodedStream {
                index: 0,
                codec: VideoCodec::Hevc,
            }),
            ivfs: Vec::new(),
        }],
        edits: CopyEdits {
            tracks: vec![OutputTrack::Spliced(spliced)],
            fed: vec![1],
            names: [(1, "video #0".to_owned())].into(),
            carried: vec![1],
            drop_chapters: false,
            ..Default::default()
        },
    }
}

/// Runs with mkvmerge in tools/. The copy feeds x265 the source of
/// `write_real_source` and carries the track's metadata into the blocks
/// x265 returns. The RPUs and the HDR10+ metadata read out of the copy are
/// the source's, byte for byte, and each frame has its source frame's time
#[test]
fn a_real_encode_is_carried_inside_the_copy() {
    let ffmpeg = testing::ffmpeg();
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let same =
        |name: &str, other: &str| fs::read(at(name)).unwrap() == fs::read(at(other)).unwrap();
    write_real_source(&ffmpeg, &mkvmerge, dir.path(), &[]);

    let Track::Video(probed) = video(0) else {
        unreachable!()
    };
    let stdout = EncodeOutput::Stdout {
        tracks: vec![EncodedTrack::Video {
            stream: 0,
            encode: ultrafast_hevc(),
            source: &probed,
            written_hdr10: None,
            first_frame_shift_nanos: 0,
        }],
    };
    let job = carried_copy(&dir, encode_args(&EncodeInput::Feed, &[stdout]));
    let mut seen = Vec::new();
    let never = AtomicBool::new(false);
    let warnings = copy::rewrite(&job, &ffmpeg, None, None, &mut |p| seen.push(p), &never).unwrap();
    assert_eq!(warnings, Vec::<String>::new());

    // the progress waits just under its end for the encoder's last frames
    let [.., before_the_end, end] = seen[..] else {
        panic!("the copy reports its progress more than once, got {seen:?}");
    };
    assert!(before_the_end < 1.0 && end == 1.0, "{seen:?}");

    check(&job.output).expect("the copy passes the checker");
    extract_metadata(dir.path(), "copied.mkv", "copied");
    assert!(same("copied.rpu.bin", "source.rpu.bin"));
    assert!(same("copied.json", "source.json"));
    assert_eq!(block_times(&job.output), block_times(&job.input));
    assert_decodes(&ffmpeg, &job.output);
}

/// Runs with mkvmerge in tools/. The ffmpeg of the copy never reads its
/// feed and returns nothing for a minute. A cancel ends the copy long
/// before that
#[test]
fn a_cancel_reaches_a_copy_that_waits_for_a_carried_encode() {
    let ffmpeg = testing::ffmpeg();
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_real_source(&ffmpeg, &mkvmerge, dir.path(), &[]);

    #[rustfmt::skip]
    let idle = ["-re", "-f", "lavfi", "-i", "anullsrc", "-t", "60", "-f", "null", "-"];
    let job = carried_copy(&dir, idle.map(OsString::from).to_vec());
    let cancel = AtomicBool::new(false);
    let started = Instant::now();
    let stopped = thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(500));
            cancel.store(true, Relaxed);
        });
        copy::rewrite(&job, &ffmpeg, None, None, &mut |_| {}, &cancel)
    });
    assert!(
        matches!(stopped, Err(copy::Failure::Pass(Failure::Cancelled))),
        "got: {stopped:?}"
    );
    let waited = started.elapsed();
    assert!(
        waited < Duration::from_secs(20),
        "the copy waited {waited:?}"
    );
}
