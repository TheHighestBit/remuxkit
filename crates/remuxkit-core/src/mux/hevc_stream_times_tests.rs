//! A bare HEVC stream with a times file: each frame at the time the file
//! lists for its place in the order shown, the frames the reader leaves
//! out among them, each lasting until the next frame listed; and the
//! failures where the file and the stream do not agree

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::hevc_access_units_tests::bare_hevc_job;
use super::hevc_stream::{BareHevc, open_bare_hevc};
use super::hevc_syntax_tests::{
    B_SLICE, I_SLICE, IDR_N_LP, P_SLICE, Sps, TRAIL_N, TRAIL_R, pps, slice, vps,
};
use super::one_track::OneTrackFile;
use super::tests::{annex_b, output, run};
use super::{MuxError, Source};
use crate::dovi::NalBuf;
use crate::fel::frame_times::write_frame_times;
use crate::watched::Watch;

/// The nanoseconds of a frame at 24000/1001 frames a second, which the
/// default SPS states, cut to a whole nanosecond
const FRAME: u64 = 41_708_333;

/// A packet as the reader gives it
#[derive(Debug, Clone, PartialEq, Eq)]
struct Given {
    time: Duration,
    duration: Option<Duration>,
    keyframe: bool,
    /// Its last unit, behind no length
    last_unit: Vec<u8>,
}

/// A stream of an IDR picture of picture order count 0, then 12 groups of
/// pictures each decoded as counts 4, 2, 1 and 3 past the group before, in
/// pictures of 24000/1001 frames a second. Each slice's tag is its place in
/// the order the pictures are decoded in. Returns the stream's units, and
/// each picture's slice in the order the pictures are decoded in, with its
/// picture order count
fn b_pictures() -> (Vec<NalBuf>, Vec<(NalBuf, u64)>) {
    let mut pictures = vec![(slice(IDR_N_LP, I_SLICE, 0, 0), 0)];
    for group in 0..12u64 {
        for (offset, kind, slice_type) in [
            (4, TRAIL_R, P_SLICE),
            (2, TRAIL_R, B_SLICE),
            (1, TRAIL_N, B_SLICE),
            (3, TRAIL_N, B_SLICE),
        ] {
            let order = group * 4 + offset;
            let tag = pictures.len() as u8;
            pictures.push((slice(kind, slice_type, order, tag), order));
        }
    }

    let mut units = vec![vps(), Sps::default().nal(), pps(0, 0, false, 0)];
    units.extend(pictures.iter().map(|(slice, _)| slice.clone()));

    (units, pictures)
}

/// Each packet that the reader of the stream at `stream` gives, timed by
/// the times file at `times` where there is one, up to the reader's first
/// failure, and that failure
fn read_packets(stream: &Path, times: Option<&Path>) -> (Vec<Given>, Option<MuxError>) {
    let cancel = AtomicBool::new(false);
    let mut progress = |_| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let file = File::open(stream).unwrap();
    let length = file.metadata().unwrap().len();
    let bare = BareHevc {
        path: stream.to_owned(),
        dolby_vision_records: BTreeMap::new(),
        times: times.map(Path::to_owned),
    };
    let mut track = match open_bare_hevc(file, length, &watch, 1 << 30, &bare) {
        Ok(track) => track,
        Err(failure) => return (Vec::new(), Some(failure)),
    };

    let mut out = Vec::new();
    loop {
        match track.next_packet() {
            Ok(Some(packet)) => {
                let frame: Vec<u8> = packet.frames.iter().flatten().copied().collect();
                out.push(Given {
                    time: packet.time,
                    duration: packet.duration,
                    keyframe: packet.keyframe,
                    last_unit: last_unit(&frame),
                });
            }
            Ok(None) => return (out, None),
            Err(failure) => return (out, Some(failure)),
        }
    }
}

/// The last unit of `frame`, whose units each lie behind a length of four
/// bytes
fn last_unit(frame: &[u8]) -> Vec<u8> {
    let mut rest = frame;
    let mut last = Vec::new();
    while let Some((length, after)) = rest.split_first_chunk::<4>() {
        let (unit, after) = after.split_at(u32::from_be_bytes(*length) as usize);
        last = unit.to_vec();
        rest = after;
    }

    last
}

/// Writes `units` as `in.hevc` and `times` as `in.txt` into `dir`, and
/// returns their paths
fn written(dir: &Path, units: &[NalBuf], times: &[u64]) -> (PathBuf, PathBuf) {
    let (stream, file) = (dir.join("in.hevc"), dir.join("in.txt"));
    std::fs::write(&stream, annex_b(units)).unwrap();
    write_frame_times(&file, times, None).unwrap();

    (stream, file)
}

/// `count` times from 1 s, in whole milliseconds of frames at 24000/1001
/// frames a second, with five frames from the one at `gap_after` to the
/// next
fn listed_with_a_gap(count: u64, gap_after: u64) -> Vec<u64> {
    let frames = (0..count).map(|k| if k > gap_after { k + 4 } else { k });

    frames
        .map(|frames| (1000 + (frames * 1_001_000 + 12_000) / 24_000) * 1_000_000)
        .collect()
}

/// Each picture lies at the time listed for its place in the order shown,
/// whatever the order it is decoded in. A frame lasts until the next frame
/// listed: in whole frames where that lies within a millisecond of a
/// count of them. The frame ahead of a gap of five frames lasts five, each
/// other frame one, as the times in whole milliseconds lie 41 or 42 ms
/// apart. The last frame lasts one frame. The pictures come in the order
/// they are decoded in, the IDR picture alone a keyframe
#[test]
fn each_picture_lies_at_the_time_listed_for_its_place_in_the_order_shown() {
    let dir = tempfile::tempdir().unwrap();
    let (units, pictures) = b_pictures();
    let listed = listed_with_a_gap(49, 20);
    let (stream, times) = written(dir.path(), &units, &listed);

    let (given, failure) = read_packets(&stream, Some(&times));

    assert!(failure.is_none(), "{failure:?}");
    assert_eq!(given.len(), pictures.len());
    for (packet, (slice, order)) in given.iter().zip(&pictures) {
        let shown = *order as usize;
        assert_eq!(packet.last_unit, *slice, "picture {order}");
        assert_eq!(
            packet.time,
            Duration::from_nanos(listed[shown]),
            "picture {order}"
        );
        let frames = if shown == 20 { 5 } else { 1 };
        let lasts = Duration::from_nanos(frames * FRAME);
        assert_eq!(packet.duration, Some(lasts), "picture {order}");
        assert_eq!(packet.keyframe, shown == 0, "picture {order}");
    }
}

/// A frame lasts until the next frame listed where that lies less than a
/// millisecond from a whole count of frames: one frame for a frame and
/// 999,999 ns. A millisecond off, and a gap of 100 ms, which lies 16.7 ms
/// from two frames, it lasts the gap itself
#[test]
fn a_frame_lasts_the_gap_itself_a_millisecond_or_more_off_a_count_of_frames() {
    let dir = tempfile::tempdir().unwrap();
    let (units, pictures) = b_pictures();
    let gap = |k: u64| match k {
        10 => FRAME + 999_999,
        20 => FRAME + 1_000_000,
        30 => 100_000_000,
        _ => FRAME,
    };
    let listed: Vec<u64> = (0..49u64)
        .scan(0, |time, k| {
            let at = *time;
            *time += gap(k);
            Some(at)
        })
        .collect();
    let (stream, times) = written(dir.path(), &units, &listed);

    let (given, failure) = read_packets(&stream, Some(&times));

    assert!(failure.is_none(), "{failure:?}");
    let lasts: BTreeMap<u64, Option<Duration>> = (given.iter().zip(&pictures))
        .map(|(packet, (_, order))| (*order, packet.duration))
        .collect();
    let nanos = |nanos: u64| Some(Duration::from_nanos(nanos));
    assert_eq!(lasts[&10], nanos(FRAME));
    assert_eq!(lasts[&20], nanos(FRAME + 1_000_000));
    assert_eq!(lasts[&30], nanos(100_000_000));
    assert_eq!(lasts[&9], nanos(FRAME));
    assert_eq!(lasts[&48], nanos(FRAME), "the last frame lasts one frame");
}

/// The pictures that the reader leaves out ahead of the first keyframe
/// keep their places among the frames listed. The first picture given takes
/// the third time listed, and the file lists a time for each of the two
/// left out
#[test]
fn the_pictures_left_out_ahead_of_the_first_keyframe_keep_their_listed_times() {
    let dir = tempfile::tempdir().unwrap();
    let (units, pictures) = b_pictures();
    let ahead = [
        slice(TRAIL_R, P_SLICE, 1, 100),
        slice(TRAIL_R, P_SLICE, 2, 101),
    ];
    let units = [&units[..3], &ahead, &units[3..]].concat();
    let listed: Vec<u64> = (0..51).map(|k| k * FRAME).collect();
    let (stream, times) = written(dir.path(), &units, &listed);

    let (given, failure) = read_packets(&stream, Some(&times));

    assert!(failure.is_none(), "{failure:?}");
    assert_eq!(given.len(), pictures.len());
    for (packet, (_, order)) in given.iter().zip(&pictures) {
        let at = listed[*order as usize + 2];
        assert_eq!(packet.time, Duration::from_nanos(at), "picture {order}");
    }

    // a file that lists no time for them lacks the last picture's
    let (stream, times) = written(dir.path(), &units, &listed[..49]);
    let (_, failure) = read_packets(&stream, Some(&times));
    let Some(MuxError::FrameTimes(reason)) = failure else {
        panic!("{failure:?}");
    };
    assert_eq!(
        reason,
        "the stream holds more frames than the 49 its times file lists"
    );
}

/// A times file that lists fewer frames than the stream holds fails at the
/// first frame it lists no time for. One that lists more fails at the
/// stream's end, with both counts. One whose times fall back fails as the
/// source opens, by the line's number. A times file that is named and not
/// there fails, and the stream is not read as one without it
#[test]
fn a_times_file_that_does_not_fit_its_stream_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let (units, _) = b_pictures();
    let failed = |times: &[u64]| {
        let (stream, file) = written(dir.path(), &units, times);
        match read_packets(&stream, Some(&file)) {
            (_, Some(MuxError::FrameTimes(reason))) => reason,
            other => panic!("{other:?}"),
        }
    };
    let film = |count: u64| -> Vec<u64> { (0..count).map(|k| k * FRAME).collect() };

    assert_eq!(
        failed(&film(48)),
        "the stream holds more frames than the 48 its times file lists"
    );
    assert_eq!(
        failed(&film(52)),
        "the times file lists 52 frames, and the stream holds 49"
    );
    let mut falling = film(49);
    falling[7] = falling[6];
    assert_eq!(
        failed(&falling),
        "line 9 of the times file holds a time no later than the time ahead of it"
    );

    let stream = dir.path().join("in.hevc");
    let (_, failure) = read_packets(&stream, Some(&dir.path().join("none.txt")));
    let Some(MuxError::FrameTimes(reason)) = failure else {
        panic!("{failure:?}");
    };
    assert!(
        reason.starts_with("the times file cannot be read: "),
        "{reason}"
    );
}

/// The mux writes each frame at its listed time, in milliseconds, and
/// states a BlockDuration where a frame lasts other than the track's
/// DefaultDuration: the frame ahead of the gap of five frames, 208.54 ms
/// in its millisecond, 209
#[test]
fn the_mux_writes_the_listed_times_and_the_frame_ahead_of_a_gap_lasts_its_gap() {
    let dir = tempfile::tempdir().unwrap();
    let (units, _) = b_pictures();
    let listed = listed_with_a_gap(49, 20);
    let (stream, times) = written(dir.path(), &units, &listed);
    let mut job = bare_hevc_job(stream, 1 << 30);
    if let Source::BareHevc(bare) = &mut job.sources[0] {
        bare.times = Some(times);
    }

    run(&job).unwrap();

    let mut file = output(&job);
    let mut blocks = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        let duration = packet.duration.filter(|_| packet.keep_duration);
        blocks.push((packet.time, duration));
    }

    blocks.sort();
    let at = |nanos: u64| Duration::from_nanos(nanos);
    let expected: Vec<(Duration, Option<Duration>)> = (listed.iter().enumerate())
        .map(|(k, time)| (at(*time), (k == 20).then(|| Duration::from_millis(209))))
        .collect();
    assert_eq!(blocks, expected);
}
