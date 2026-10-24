use std::ffi::OsString;
use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::super::matroska::Record;
use super::carry_tests::{
    AUD, IDR, PPS, SPS, TRAIL, VPS, block_times, extract_metadata, first_track, plain_carry, rpu,
    ultrafast_hevc, write_real_source,
};
use super::spliced::CarriedFrame;
use super::*;
use crate::backends::ffmpeg::{EncodeInput, EncodeOutput, EncodedTrack, encode_args};
use crate::copy::{self, Encoding, Rewrite};
use crate::dovi::sps::tests::{AMF_SPS, vui_colour};
use crate::gpu_stream::tests::{P3_1000_PATCH, TOPLEFT_PATCH};
use crate::matroska::{CopyEdits, OutputTrack, SplicedTrack, check};
use crate::probe::{Track, TrackKind};
use crate::spec::TrackRef;
use crate::static_hdr10::tests::P3_1000_HDR10;
use crate::testing::{
    self, annex_b, assert_decodes, dev_tool, hevc_frame, hvcc, video, x265_encode,
};

/// The nanoseconds of one millisecond
const MS: u64 = 1_000_000;

/// The carry of `plain_carry` as the copy runs it. It names no encoded
/// file, no output and no timestamps file
fn carry_in_the_copy(dir: &TempDir) -> Carry {
    Carry {
        encoded: None,
        output: None,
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
    let mut spliced = SplicedGpuStreamPatch::new(P3_1000_PATCH);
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
fn the_codec_private_of_an_amf_encode_takes_the_sources_siting() {
    let mut spliced = SplicedGpuStreamPatch::new(TOPLEFT_PATCH);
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
    let mut spliced = SplicedGpuStreamPatch::new(P3_1000_PATCH);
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
        }],
        edits: CopyEdits {
            tracks: vec![OutputTrack::Spliced(spliced)],
            fed: vec![1],
            names: [(1, "video #0".to_owned())].into(),
            carried: vec![1],
            drop_chapters: false,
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
        }],
    };
    let job = carried_copy(&dir, encode_args(&EncodeInput::Feed, &[stdout]));
    let mut seen = Vec::new();
    let never = AtomicBool::new(false);
    let warnings = copy::rewrite(
        &job,
        &ffmpeg,
        &[],
        None,
        None,
        &mut |p| seen.push(p),
        &never,
    )
    .unwrap();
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
        copy::rewrite(&job, &ffmpeg, &[], None, None, &mut |_| {}, &cancel)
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
