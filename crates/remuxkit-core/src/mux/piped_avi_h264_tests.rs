//! An AVI file's H.264 through ffmpeg's pipe and the muxer: each run of
//! frames from one keyframe to the next takes the places of its chunks,
//! sorted, in the order its frames are shown in, as mkvmerge times it

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::id;

use super::piped_tests::piped_job;
use super::tests::{Block, blocks, output, pictures, run};
use super::{AviPicture, Mux, MuxError, PipedClock, Source};
use crate::dovi::NalBuf;
use crate::testing::{
    AviChunk, AviStream, H264_ACCESS_UNIT_DELIMITER, H264_I_SLICE, H264_IDR_SLICE,
    H264_NON_IDR_SLICE, H264OrderCount, H264Slice, H264Sps, avi, bitmap_info_header,
    ffmpeg_to_file, h264_pps, nals,
};

/// What a frame lasts at 24000/1001 frames a second, in nanoseconds:
/// 41,708,333.33
const FRAME_NANOS: f64 = 1e9 * 1001.0 / 24000.0;

/// The DefaultDuration mkvmerge states for an AVI's H.264 at 24000/1001
/// frames a second: a frame of the AVI's rate, to the nearest nanosecond
/// [measured, mkvmerge v100]
const DEFAULT_DURATION: Duration = Duration::from_nanos(41_708_333);

/// The record mkvmerge writes of libx264's High profile at level 1, whose
/// SPS states 24000/1001 frames a second [measured, mkvmerge v100]
const HIGH_AT_23_976: &str =
    "0164000affe100166764000aacd9447b011000003e90000bb800f122596001000668ebe3cb22c0";

/// The access units of `stream`, a bare H.264 stream whose every picture
/// is one slice, each behind start codes of four bytes. A unit ahead of a
/// picture's slice goes with it (H.264, 7.4.1.2.3)
fn access_units(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut units = Vec::new();
    let mut unit = Vec::new();
    for nal in nals(stream) {
        unit.extend_from_slice(&[0, 0, 0, 1]);
        unit.extend_from_slice(nal);
        if [H264_IDR_SLICE, H264_NON_IDR_SLICE].contains(&(nal[0] & 0x1F)) {
            units.push(std::mem::take(&mut unit));
        }
    }

    units
}

/// The access units of `stream`, a bare H.264 stream whose every access
/// unit starts with a delimiter, each unit behind start codes of four bytes
/// (H.264, 7.4.1.2.3)
fn delimited_access_units(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut units: Vec<Vec<u8>> = Vec::new();
    for nal in nals(stream) {
        if nal[0] & 0x1F == H264_ACCESS_UNIT_DELIMITER || units.is_empty() {
            units.push(Vec::new());
        }
        let unit = units.last_mut().unwrap();
        unit.extend_from_slice(&[0, 0, 0, 1]);
        unit.extend_from_slice(nal);
    }

    units
}

/// The bare stream `name` of `tests/fixtures/bare-h264`
fn bare_stream(name: &str) -> Vec<u8> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bare-h264");

    std::fs::read(fixtures.join(name)).unwrap()
}

/// The stream of `units`, the access units of an H.264 stream at
/// 24000/1001 frames a second, each in a chunk of its own, under the code
/// `code`. Behind the unit of each place `empty_after` names stands an
/// empty chunk
fn h264_stream(units: &[Vec<u8>], code: [u8; 4], empty_after: &[usize]) -> AviStream {
    let mut chunks = Vec::new();
    for (place, unit) in units.iter().enumerate() {
        let idr = nals(unit).iter().any(|nal| nal[0] & 0x1F == H264_IDR_SLICE);
        chunks.push(AviChunk {
            bytes: unit.clone(),
            keyframe: idr,
        });
        for _ in empty_after.iter().filter(|after| **after == place) {
            chunks.push(AviChunk {
                bytes: Vec::new(),
                keyframe: false,
            });
        }
    }
    AviStream {
        kind: *b"vids",
        handler: code,
        scale: 1001,
        rate: 24000,
        start: 0,
        sample_size: 0,
        format: bitmap_info_header(64, 48, code, &[]),
        chunks,
    }
}

/// An AVI file in `dir` of the stream `h264_stream` makes of `units`,
/// `code` and `empty_after`
fn h264_avi(dir: &Path, units: &[Vec<u8>], code: [u8; 4], empty_after: &[usize]) -> PathBuf {
    let path = dir.join("in.avi");
    std::fs::write(&path, avi(&[h264_stream(units, code, empty_after)], true)).unwrap();

    path
}

/// The bytes of a frame of AC-3 at 64 kb/s, 1536 samples at 48 kHz (ATSC
/// A/52, table 5.18)
const AC3_FRAME_BYTES: usize = 256;

/// An AVI file in `dir` of `units`, the access units of an H.264 stream at
/// 24000/1001 frames a second under the code `H264`, and two seconds of
/// AC-3 at 48 kHz that the bundle's ffmpeg writes, each frame in a chunk of
/// its own. The chunks lie in the order of their times
fn h264_ac3_avi(dir: &Path, units: &[Vec<u8>]) -> PathBuf {
    let tone = "sine=frequency=440:sample_rate=48000:duration=2";
    let ac3 = ffmpeg_to_file(
        dir,
        "tone.ac3",
        &[
            "-f", "lavfi", "-i", tone, "-c:a", "ac3", "-b:a", "64k", "-ac", "1", "-f", "ac3",
        ],
    );
    let ac3 = std::fs::read(ac3).unwrap();
    let frames = ac3.chunks(AC3_FRAME_BYTES).map(|frame| {
        // the syncword of each frame (ATSC A/52, 5.4.1.1)
        assert_eq!(frame[..2], [0x0B, 0x77]);
        AviChunk {
            bytes: frame.to_vec(),
            keyframe: true,
        }
    });
    // a WAVEFORMATEX of AC-3: its tag, one channel, 48 kHz, 8000 bytes a
    // second, a frame's bytes, no bits a sample and no extra bytes
    let mut format = 0x2000u16.to_le_bytes().to_vec();
    format.extend(1u16.to_le_bytes());
    format.extend(48_000u32.to_le_bytes());
    format.extend(8000u32.to_le_bytes());
    format.extend((AC3_FRAME_BYTES as u16).to_le_bytes());
    format.extend([0; 4]);
    let sound = AviStream {
        kind: *b"auds",
        handler: [0; 4],
        scale: 1536,
        rate: 48_000,
        start: 0,
        sample_size: 0,
        format,
        chunks: frames.collect(),
    };
    let picture = h264_stream(units, *b"H264", &[]);
    let path = dir.join("in.avi");
    std::fs::write(&path, avi(&[picture, sound], true)).unwrap();

    path
}

/// The fixture `bare-h264/b-pyramid.h264`: two seconds of 64 by 48 pixels
/// at 24000/1001 frames a second, with B pictures in a pyramid, and an IDR
/// picture every 24 frames (`tests/fixtures/README.md`)
fn pyramid() -> Vec<Vec<u8>> {
    access_units(&bare_stream("b-pyramid.h264"))
}

/// The mux of the AVI file at `path`, whose stream 0 is H.264, read as the
/// plan reads it
fn h264_job(path: PathBuf) -> Mux {
    h264_job_of(path, &[0])
}

/// The mux of `streams` of the AVI file at `path`, whose stream 0 is H.264,
/// read as the plan reads it
fn h264_job_of(path: PathBuf, streams: &[u64]) -> Mux {
    let mut job = piped_job(path, 0, streams);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.clock = PipedClock::Own;
    remuxing.filters = vec![(0, "setts=pts=DTS")];
    remuxing.avi_pictures = vec![(0, AviPicture::H264)];

    job
}

/// mkvmerge times an AVI's H.264 by the places of its chunks, sorted in
/// each run of frames from one keyframe to the next, in the order the
/// frames are shown in. An empty chunk holds a place no frame takes, and
/// the frame shown ahead of it lasts until the next frame shown
/// [measured, mkvmerge v100, on files of 96 and 100 frames]. The output
/// holds the source's pictures in the order the bundle's decoder shows
/// them. The entry is the one mkvmerge writes of the stream
#[test]
fn an_avis_h264_with_b_pictures_takes_its_runs_places_in_the_order_shown() {
    let dir = tempfile::tempdir().unwrap();
    let units = pyramid();
    assert_eq!(units.len(), 48);
    // an empty chunk behind the fifth unit and two behind the thirtieth
    let path = h264_avi(dir.path(), &units, *b"H264", &[5, 30, 30]);
    let job = h264_job(path.clone());

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let blocks = blocks(&job);
    assert_eq!(pictures(&job.output), pictures(&path));
    assert_eq!(blocks.len(), 48);
    // the places of the units: 6 to 30 lie one later, 31 on three later
    let place = |unit: usize| unit + usize::from(unit > 5) + 2 * usize::from(unit > 30);
    let at =
        |place: usize| Duration::from_millis((place as f64 * FRAME_NANOS / 1e6).round() as u64);
    let mut times: Vec<Duration> = blocks.iter().map(|block| block.time).collect();
    times.sort();
    let places: Vec<Duration> = (0..48).map(|unit| at(place(unit))).collect();
    assert_eq!(times, places);
    // the runs keep apart: each frame of the second run lies after the first
    let first_run_last = blocks[..24].iter().map(|block| block.time).max().unwrap();
    assert!(blocks[24..].iter().all(|block| block.time > first_run_last));
    let keyframes: Vec<usize> = (blocks.iter().enumerate())
        .filter(|(_, block)| block.keyframe)
        .map(|(unit, _)| unit)
        .collect();
    assert_eq!(keyframes, [0, 24]);

    let mut file = output(&job);
    let entry = &file.tracks()[0];
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_MPEG4/ISO/AVC"[..]));
    let record: String = (entry.codec_private().unwrap().iter())
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(record, HIGH_AT_23_976);
    assert_eq!(entry.default_duration(), Some(DEFAULT_DURATION));
    // the frame shown ahead of each gap lasts to the next frame shown: two
    // places from place 5, and three from place 31, at the 1 ms ticks of the
    // output. Every other frame lasts the DefaultDuration
    let mut shown = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        shown.push((packet.time, packet.duration));
    }
    shown.sort();
    let slots = |count: f64| Duration::from_millis((count * FRAME_NANOS / 1e6).round() as u64);
    let mut expected: Vec<(Duration, Option<Duration>)> = (shown.iter())
        .map(|(time, _)| (*time, Some(DEFAULT_DURATION)))
        .collect();
    for (gap_at, count) in [(5, 2.0), (31, 3.0)] {
        let ahead = expected.iter_mut().find(|(time, _)| *time == at(gap_at));
        ahead.unwrap().1 = Some(slots(count));
    }
    assert_eq!(shown, expected);
}

/// What the mux of an AVI's H.264 writes
#[derive(Debug, PartialEq)]
struct WrittenH264 {
    codec_id: Option<Vec<u8>>,
    codec_private: Option<Vec<u8>>,
    default_duration: Option<Duration>,
    blocks: Vec<Block>,
    /// Each block's time, and the duration it states
    lasts: Vec<(Duration, Option<Duration>)>,
}

/// What the mux of an AVI of `units`, the access units of an H.264 stream,
/// under the code `code` writes. An empty chunk stands behind the sixth
/// unit
fn written_under(units: &[Vec<u8>], code: [u8; 4]) -> WrittenH264 {
    let dir = tempfile::tempdir().unwrap();
    let job = h264_job(h264_avi(dir.path(), units, code, &[5]));

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut file = output(&job);
    let entry = file.tracks()[0].clone();
    let mut lasts = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        lasts.push((packet.time, packet.duration));
    }

    WrittenH264 {
        codec_id: entry.child(id::CODEC_ID).map(<[u8]>::to_vec),
        codec_private: entry.codec_private().map(<[u8]>::to_vec),
        default_duration: entry.default_duration(),
        blocks: blocks(&job),
        lasts,
    }
}

/// ffmpeg reads an AVI's picture as H.264 under each code its table names
/// for H.264, `DAVC`, `Q264`, `SMV2` and `VSSH` among them
/// (`libavformat/riff.c`). The read takes it under such a code as under
/// `H264`: the output holds the same entry, and the same blocks at the same
/// times with the same key flags, without B pictures and with them.
/// mkvmerge writes such a picture as Video for Windows
#[test]
fn an_avis_h264_under_another_code_goes_out_as_under_h264() {
    let stills = access_units(&bare_stream("no-b-pictures.h264"));
    for units in [stills, pyramid()] {
        let under_h264 = written_under(&units, *b"H264");
        assert_eq!(under_h264.blocks.len(), units.len());
        for code in [*b"DAVC", *b"Q264", *b"SMV2", *b"VSSH"] {
            let code_text = String::from_utf8_lossy(&code).into_owned();
            assert!(written_under(&units, code) == under_h264, "{code_text}");
        }
    }
}

/// mkvmerge reads an AVI's H.264 as H.264 under a code that starts with
/// `avc`, `h264` or `x264` alone (`src/common/avc/util.cpp`). The
/// record's SPS of a picture order count of type 1 fails the job by name:
/// the read cannot tell the order its frames are shown in
#[test]
fn an_avis_h264_with_an_order_count_of_type_1_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let sps = H264Sps {
        order_count: H264OrderCount::One,
        ..H264Sps::default()
    };
    let slice = H264Slice {
        idr: Some(0),
        slice_type: H264_I_SLICE,
        ..H264Slice::default()
    };
    let mut unit = Vec::new();
    let units: [NalBuf; 3] = [sps.nal(), h264_pps(0, 0, false), slice.nal(&sps, false)];
    for nal in units {
        unit.extend_from_slice(&[0, 0, 0, 1]);
        unit.extend(nal);
    }
    let path = h264_avi(dir.path(), &[unit.clone(), unit], *b"H264", &[]);

    match run(&h264_job(path)) {
        Err(MuxError::Failed(reason)) => assert_eq!(
            reason,
            "track 0: the configuration record of its H.264 holds a unit that is an SPS of \
             picture order count type 1, which remuxkit's framer does not read"
        ),
        other => panic!("{other:?}"),
    }
}

/// mkvmerge leaves an H.264 access unit's delimiter out of its block, and
/// keeps the four slices of a picture in one block [measured, mkvmerge
/// v100, on this fixture in an AVI]. The output holds the source's pictures
/// in the order shown, at the places of their chunks
#[test]
fn an_avis_h264_goes_out_without_its_delimiters_and_with_each_pictures_slices() {
    let dir = tempfile::tempdir().unwrap();
    let units = delimited_access_units(&bare_stream("delimiters-and-slices.h264"));
    let path = h264_avi(dir.path(), &units, *b"H264", &[]);
    let job = h264_job(path.clone());

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(pictures(&job.output), pictures(&path));
    let blocks = blocks(&job);
    assert_eq!(blocks.len(), units.len());
    for (block, unit) in blocks.iter().zip(&units) {
        let kept: Vec<&[u8]> = nals(unit)
            .into_iter()
            .filter(|nal| nal[0] & 0x1F != H264_ACCESS_UNIT_DELIMITER)
            .collect();
        let slices = kept
            .iter()
            .filter(|nal| nal[0] & 0x1F == H264_IDR_SLICE || nal[0] & 0x1F == H264_NON_IDR_SLICE);
        assert_eq!(slices.count(), 4);
        assert!(
            block.units.iter().map(Vec::as_slice).eq(kept),
            "{:?}",
            block.time
        );
    }
}

/// mkvmerge states a frame of the AVI's rate as the DefaultDuration, also
/// where the SPS states another rate. The last frame shown of each run
/// lasts the frame the SPS states: 40 ms for the fixture at 25 frames a
/// second, in an AVI at 24000/1001 [measured, mkvmerge v100]
#[test]
fn the_last_frame_shown_of_each_h264_run_lasts_the_frame_its_sps_states() {
    let dir = tempfile::tempdir().unwrap();
    let units = delimited_access_units(&bare_stream("delimiters-and-slices.h264"));
    assert_eq!(units.len(), 50);
    let path = h264_avi(dir.path(), &units, *b"H264", &[]);
    let job = h264_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut file = output(&job);
    assert_eq!(file.tracks()[0].default_duration(), Some(DEFAULT_DURATION));
    let mut shown = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        shown.push((packet.time, packet.duration));
    }
    shown.sort();
    // the fixture's keyframes stand at frames 0 and 25: each run's last
    // frame shown lies at place 24 or place 49
    let at = |place: f64| Duration::from_millis((place * FRAME_NANOS / 1e6).round() as u64);
    let expected: Vec<(Duration, Option<Duration>)> = (0..50)
        .map(|place| match place {
            24 | 49 => (at(f64::from(place)), Some(Duration::from_millis(40))),
            _ => (at(f64::from(place)), Some(DEFAULT_DURATION)),
        })
        .collect();
    assert_eq!(shown, expected);
}

/// mkvmerge leaves out the frames of an AVI's H.264 ahead of its first
/// keyframe, and keeps the places of the chunks of the frames after it:
/// the cut fixture's keyframe in its chunk 23 lies at 959 ms [measured,
/// mkvmerge v100]. ffmpeg's stream copy leaves out the packets ahead of
/// the first one the index flags a keyframe (`-copyinitialnonkeyframes`,
/// ffmpeg's manual). Neither says so
#[test]
fn an_avis_h264_cut_ahead_of_a_keyframe_starts_at_the_keyframes_place() {
    let dir = tempfile::tempdir().unwrap();
    let units = pyramid();
    // the stream's sets with the second frame, the first one cut away
    let sets: Vec<u8> = (nals(&units[0]).into_iter())
        .filter(|nal| !matches!(nal[0] & 0x1F, H264_IDR_SLICE | H264_NON_IDR_SLICE))
        .flat_map(|nal| [&[0, 0, 0, 1][..], nal].concat())
        .collect();
    let mut cut = vec![[&sets[..], &units[1]].concat()];
    cut.extend(units[2..].iter().cloned());
    let path = h264_avi(dir.path(), &cut, *b"H264", &[]);
    let job = h264_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let blocks = blocks(&job);
    assert_eq!(blocks.len(), 24);
    assert!(blocks[0].keyframe);
    let first = blocks.iter().map(|block| block.time).min().unwrap();
    assert_eq!(first, Duration::from_millis(959));
}

/// Where the SPS changes at a keyframe, the keyframe's block holds each set
/// once, as its chunk holds them. mkvmerge writes a stream whose second
/// keyframe brings an SPS of another profile so [measured, mkvmerge v100].
/// Every other block holds the units of its chunk too
#[test]
fn a_keyframe_that_brings_a_new_sps_holds_each_set_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut units = pyramid();
    // the second keyframe's SPS states level 1.1 for 1: its level_idc
    // stands behind the unit's header, profile_idc and the constraint flags
    // (H.264, 7.3.2.1.1). Its start code is four bytes
    assert_eq!(nals(&units[24])[0][0] & 0x1F, 7);
    assert_eq!(units[24][4 + 3], 10);
    units[24][4 + 3] = 11;
    let path = h264_avi(dir.path(), &units, *b"H264", &[]);
    let job = h264_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let blocks = blocks(&job);
    assert_eq!(blocks.len(), units.len());
    for (block, unit) in blocks.iter().zip(&units) {
        let held: Vec<&[u8]> = block.units.iter().map(Vec::as_slice).collect();
        assert_eq!(held, nals(unit), "{:?}", block.time);
    }
}

/// A chunk of an AVI holds one frame. One that holds two pictures fails the
/// job by name: the read cannot give each its own place
#[test]
fn an_avi_chunk_of_two_h264_pictures_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut units = pyramid();
    let second = units.remove(2);
    units[1].extend(second);
    let path = h264_avi(dir.path(), &units, *b"H264", &[]);

    match run(&h264_job(path)) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.starts_with("track 0: packet 2 "), "{reason}");
            assert!(reason.contains("two pictures"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// The read holds a run of H.264 frames, from one keyframe to the next, to
/// the bound of what the mux holds, and fails by name past it
#[test]
fn a_run_of_h264_frames_past_what_the_mux_holds_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = h264_avi(dir.path(), &pyramid(), *b"H264", &[]);
    let mut job = h264_job(path);
    job.most_held_bytes = 1000;

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("more than 1000 bytes"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// While the read holds a run of H.264, from one keyframe to the next, it
/// holds the sound beside it, and gives both by their times. The file's
/// order then follows the times: a picture lies behind the sound before it
/// by no more than its B pictures are shown after the frames decoded ahead
/// of them, and the sound lies behind no picture. mkvmerge's file of this
/// AVI has the picture 123 ms behind at the most, and the sound behind
/// none [measured, mkvmerge v100]
#[test]
fn an_avis_h264_goes_out_among_its_sound_by_time() {
    let dir = tempfile::tempdir().unwrap();
    let units = pyramid();
    let job = h264_job_of(h264_ac3_avi(dir.path(), &units), &[0, 1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut file = output(&job);
    let mut order = Vec::new();
    while let Some((number, packet)) = file.next_packet().unwrap() {
        order.push((number, packet.time));
    }
    assert_eq!(order.iter().filter(|(number, _)| *number == 1).count(), 48);
    assert!(order.iter().filter(|(number, _)| *number == 2).count() >= 60);
    // how far a block of `track` lies behind the latest block of another
    // track before it
    let behind = |track: u64| {
        let mut latest_other = Duration::ZERO;
        let mut worst = Duration::ZERO;
        for (number, time) in &order {
            if *number == track {
                worst = worst.max(latest_other.saturating_sub(*time));
            } else {
                latest_other = latest_other.max(*time);
            }
        }

        worst
    };
    assert!(behind(1) <= Duration::from_millis(123), "{:?}", behind(1));
    assert_eq!(behind(2), Duration::ZERO);
}

/// The bytes of `units`, as the read holds them: each unit behind a length
/// of four bytes in place of its start code
fn held_bytes(units: &[Vec<u8>]) -> u64 {
    units.iter().map(|unit| unit.len() as u64).sum()
}

/// The bound of the read's hold counts the frames of one run, from one
/// keyframe to the next, and starts anew at each keyframe. A bound that
/// holds the larger of the fixture's two runs holds the file
#[test]
fn the_bound_of_the_hold_starts_anew_at_each_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let units = pyramid();
    let (first, second) = (held_bytes(&units[..24]), held_bytes(&units[24..]));
    let path = h264_avi(dir.path(), &units, *b"H264", &[]);
    let mut job = h264_job(path);
    job.most_held_bytes = first.max(second) + 16;
    assert!(job.most_held_bytes < first + second);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(blocks(&job).len(), 48);
}

/// The sound held beside a run counts toward the bound of the hold, as the
/// run's frames do
#[test]
fn the_sound_held_beside_a_run_counts_toward_the_bound() {
    let dir = tempfile::tempdir().unwrap();
    let units = pyramid();
    let largest = held_bytes(&units[..24]).max(held_bytes(&units[24..]));
    let path = h264_ac3_avi(dir.path(), &units);
    let mut job = h264_job_of(path, &[0, 1]);
    job.most_held_bytes = largest + 16;

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.starts_with("track 0: "), "{reason}");
            let bound = format!("more than {} bytes", largest + 16);
            assert!(reason.contains(&bound), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// A frame whose slices no other frame refers to, of nal_ref_idc 0, is
/// discardable, as mkvmerge flags it [measured, mkvmerge v100, on this
/// fixture in an AVI]
#[test]
fn an_avis_h264_frame_that_no_frame_refers_to_is_discardable() {
    let dir = tempfile::tempdir().unwrap();
    let units = pyramid();
    let job = h264_job(h264_avi(dir.path(), &units, *b"H264", &[]));

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let blocks = blocks(&job);
    let discardable: Vec<bool> = blocks.iter().map(|block| block.discardable).collect();
    let is_a_slice = |nal: &&[u8]| matches!(nal[0] & 0x1F, H264_IDR_SLICE | H264_NON_IDR_SLICE);
    let unreferred = units.iter().map(|unit| {
        let slices = nals(unit)
            .into_iter()
            .filter(is_a_slice)
            .collect::<Vec<_>>();
        slices.iter().all(|slice| slice[0] >> 5 == 0)
    });
    assert_eq!(discardable, unreferred.collect::<Vec<bool>>());
    assert_eq!(discardable.iter().filter(|flag| **flag).count(), 21);
}
