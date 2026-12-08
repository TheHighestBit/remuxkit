//! An IVF file with a times file: each frame at the time the file lists
//! for its place in the file, whatever the IVF file's own times and rate,
//! each lasting until the next frame listed; and the failures where the
//! times file and the IVF file do not agree

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::EntryEdits;

use super::ivf_source::{IvfFile, IvfTrack};
use super::one_track::OneTrackFile;
use super::tests::{output, run};
use super::{Mux, MuxError, MuxedChapters, MuxedTrack, Source};
use crate::dovi::{TemporalUnitBuf, ivf_file_header};
use crate::fel::frame_times::write_frame_times;
use crate::spec::Edit;
use crate::testing::av1::{av1_units, plain_av1_ivf};
use crate::testing::{self, AV1_PATTERN_FRAMES, AV1_PATTERN_RATE, AV1_PATTERN_SIZE};
use crate::watched::Watch;

/// The nanoseconds of a frame at 24000/1001 frames a second, cut to a whole
/// nanosecond
const FRAME: u64 = 41_708_333;

/// A packet as the reader gives it
#[derive(Debug, Clone, PartialEq, Eq)]
struct Given {
    time: Duration,
    duration: Option<Duration>,
}

/// The units of the test pattern that the bundle's libsvtav1 encodes, one
/// shown frame each
fn pattern_units(dir: &Path) -> Vec<TemporalUnitBuf> {
    av1_units(&plain_av1_ivf(&testing::ffmpeg(), dir))
}

/// The bytes of an IVF file of `units`, under a header of `rate`, each
/// unit at `step` steps of that rate
fn ivf(units: &[TemporalUnitBuf], rate: (u32, u32), step: impl Fn(usize) -> u64) -> Vec<u8> {
    let count = units.len() as u32;
    let mut file = ivf_file_header(b"AV01", AV1_PATTERN_SIZE, rate, count).to_vec();
    for (at, unit) in units.iter().enumerate() {
        file.extend_from_slice(&(unit.len() as u32).to_le_bytes());
        file.extend_from_slice(&step(at).to_le_bytes());
        file.extend_from_slice(unit);
    }

    file
}

/// Writes `ivf` as `in.ivf` and `times` as `in.txt` into `dir`, and
/// returns their paths
fn written(dir: &Path, ivf: &[u8], times: &[u64]) -> (PathBuf, PathBuf) {
    let (path, file) = (dir.join("in.ivf"), dir.join("in.txt"));
    std::fs::write(&path, ivf).unwrap();
    write_frame_times(&file, times).unwrap();

    (path, file)
}

/// What the reader knows of the IVF file at `path` and its times file at
/// `times`. The probe read the pattern's frame rate
fn ivf_file(path: &Path, times: Option<&Path>) -> IvfFile {
    IvfFile {
        path: path.to_owned(),
        frame_rate: Some(AV1_PATTERN_RATE),
        mappings: Vec::new(),
        times: times.map(Path::to_owned),
    }
}

/// Each packet that the reader of `ivf` gives, up to its first failure, and
/// that failure
fn read_packets(ivf: &IvfFile) -> (Vec<Given>, Option<MuxError>) {
    let cancel = AtomicBool::new(false);
    let mut progress = |_| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let file = File::open(&ivf.path).unwrap();
    let length = file.metadata().unwrap().len();
    let mut track = match IvfTrack::open(file, length, ivf, &watch) {
        Ok(track) => track,
        Err(failure) => return (Vec::new(), Some(failure)),
    };

    let mut out = Vec::new();
    loop {
        match track.next_packet() {
            Ok(Some(packet)) => out.push(Given {
                time: packet.time,
                duration: packet.duration,
            }),
            Ok(None) => return (out, None),
            Err(failure) => return (out, Some(failure)),
        }
    }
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

/// Frame `k` of the file lies at time `k` of its times file, though the
/// file's own times put every frame at 0 and its header names no rate.
/// Without a times file the reader fails on either. A frame lasts until the
/// next frame listed: in whole frames where that lies within a millisecond
/// of a count of them. The frame ahead of a gap of five frames lasts five,
/// each other frame one, and the last frame one
#[test]
fn each_frame_lies_at_its_listed_time_whatever_the_files_own_times_and_rate() {
    let dir = tempfile::tempdir().unwrap();
    let units = pattern_units(dir.path());
    assert_eq!(units.len(), AV1_PATTERN_FRAMES);
    let listed = listed_with_a_gap(48, 20);
    let (path, times) = written(dir.path(), &ivf(&units, (0, 1), |_| 0), &listed);

    let (given, failure) = read_packets(&ivf_file(&path, Some(&times)));

    assert!(failure.is_none(), "{failure:?}");
    let expected: Vec<Given> = (listed.iter().enumerate())
        .map(|(k, time)| Given {
            time: Duration::from_nanos(*time),
            duration: Some(Duration::from_nanos(if k == 20 {
                5 * FRAME
            } else {
                FRAME
            })),
        })
        .collect();
    assert_eq!(given, expected);

    let (_, without) = read_packets(&ivf_file(&path, None));
    assert!(matches!(without, Some(MuxError::Failed(_))), "{without:?}");

    // a header of the track's rate whose frames lie two steps apart.
    // Without a times file the second frame lies at two steps of 41708333
    // ns, so at 83 ms. The listed times lie off whole milliseconds, and each
    // frame takes its own to the nanosecond
    let film: Vec<u64> = (0..48).map(|k| k * FRAME).collect();
    let two_steps = ivf(&units, AV1_PATTERN_RATE, |at| 2 * at as u64);
    let (path, times) = written(dir.path(), &two_steps, &film);
    let (without, failure) = read_packets(&ivf_file(&path, None));
    assert!(failure.is_none(), "{failure:?}");
    assert_eq!(without[1].time, Duration::from_millis(83));
    let (given, failure) = read_packets(&ivf_file(&path, Some(&times)));
    assert!(failure.is_none(), "{failure:?}");
    let at: Vec<Duration> = given.iter().map(|packet| packet.time).collect();
    let film: Vec<Duration> = film.into_iter().map(Duration::from_nanos).collect();
    assert_eq!(at, film);
}

/// A times file that lists fewer frames than the IVF file holds fails at
/// the first frame it lists no time for. One that lists more fails at the
/// file's end, with both counts, and so does an IVF file that its end cuts
/// inside its last frame. One whose times fall back fails as the source
/// opens, by the line's number. A times file that is named and not there
/// fails
#[test]
fn a_times_file_that_does_not_fit_its_ivf_file_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let units = pattern_units(dir.path());
    let whole = ivf(&units, AV1_PATTERN_RATE, |at| at as u64);
    let failed = |ivf: &[u8], times: &[u64]| {
        let (path, file) = written(dir.path(), ivf, times);
        match read_packets(&ivf_file(&path, Some(&file))) {
            (_, Some(MuxError::FrameTimes(reason))) => reason,
            other => panic!("{other:?}"),
        }
    };
    let film = |count: u64| -> Vec<u64> { (0..count).map(|k| k * FRAME).collect() };

    assert_eq!(
        failed(&whole, &film(47)),
        "the stream holds more frames than the 47 its times file lists"
    );
    assert_eq!(
        failed(&whole, &film(50)),
        "the times file lists 50 frames, and the stream holds 48"
    );
    assert_eq!(
        failed(&whole[..whole.len() - 1], &film(48)),
        "the times file lists 48 frames, and the stream holds 47"
    );
    let mut falling = film(48);
    falling[30] = falling[29] - 1;
    assert_eq!(
        failed(&whole, &falling),
        "line 32 of the times file holds a time no later than the time ahead of it"
    );

    let path = dir.path().join("in.ivf");
    let (_, failure) = read_packets(&ivf_file(&path, Some(&dir.path().join("none.txt"))));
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
    let units = pattern_units(dir.path());
    let listed = listed_with_a_gap(48, 20);
    let reversed = ivf(&units, AV1_PATTERN_RATE, |at| (48 - at) as u64);
    let (path, times) = written(dir.path(), &reversed, &listed);
    let job = Mux {
        sources: vec![Source::Ivf(ivf_file(&path, Some(&times)))],
        output: dir.path().join("out.mkv"),
        webm: false,
        tracks: vec![MuxedTrack {
            source: 0,
            number: 0,
            label: "0".to_owned(),
            uid: 500,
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
        most_held_bytes: 1 << 30,
    };

    run(&job).unwrap();

    let mut file = output(&job);
    let mut blocks = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        let duration = packet.duration.filter(|_| packet.keep_duration);
        blocks.push((packet.time, duration));
    }

    let expected: Vec<(Duration, Option<Duration>)> = (listed.iter().enumerate())
        .map(|(k, time)| {
            let gap = (k == 20).then(|| Duration::from_millis(209));
            (Duration::from_nanos(*time), gap)
        })
        .collect();
    assert_eq!(blocks, expected);
}
