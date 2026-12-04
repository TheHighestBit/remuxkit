//! A Blu-ray's LPCM of 16 bits in a transport stream, which ffmpeg's pipe
//! decodes and writes as PCM. The stream is written by hand, each sample of
//! each channel a value of its own, and the output is held against the
//! order of the channels, the blocks and the times mkvmerge writes
//! [measured, mkvmerge v100]

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::ebml::{children, read_float, read_uint};
use muxkit::{TrackEntry, id};

use super::piped_tests::{AC3_FRAME, AC3_FRAME_TICKS, ac3_frames, of_track, packets, piped_job};
use super::tests::{output, run};
use super::{Mux, MuxError, Source};
use crate::testing::{
    TS_AC3, TS_LPCM, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TS_VC1, TS_VIDEO_STREAM, TsStream,
    TsUnit, Vc1Picture, hdmv_mpeg_ts, vc1_entry_point, vc1_frame, vc1_sequence_header,
};

/// The samples of each channel in a PES packet of a Blu-ray's LPCM: 5 ms
/// at 48 kHz, as a disc holds them
const PACKET_SAMPLES: usize = 240;

/// The ticks of 90 kHz of a packet of `PACKET_SAMPLES`
const PACKET_TICKS: u64 = 450;

/// The channels of a 3/2+LFE track, and the order a Blu-ray stores them
/// in: L, R, C, LS, RS, LFE (`libavcodec/pcm-bluray.c`)
const CHANNELS: usize = 6;

/// Where a WAV file puts each channel of the Blu-ray's order: L, R, C, LFE,
/// LS, RS. mkvmerge writes the channels so, as ffmpeg's decoder gives them
/// [measured]
const IN_WAV_ORDER: [usize; CHANNELS] = [0, 1, 2, 5, 3, 4];

/// The value of sample `n` of channel `channel`, in the Blu-ray's order.
/// Each channel's values differ from every other's
fn sample(channel: usize, n: usize) -> i16 {
    ((channel + 1) * 3000 + n % 1000) as i16
}

/// The PES payload of `samples` of each channel from sample `from`: a
/// header of 4 bytes, then the samples big-endian. The header states 3/2+LFE
/// (9), 48 kHz (1) and 16 bits (1)
fn lpcm_packet(from: usize, samples: usize) -> Vec<u8> {
    let bytes = samples * CHANNELS * 2;
    let mut out = (bytes as u16).to_be_bytes().to_vec();
    out.extend([9 << 4 | 1, 1 << 6]);
    for n in from..from + samples {
        for channel in 0..CHANNELS {
            out.extend(sample(channel, n).to_be_bytes());
        }
    }

    out
}

/// A second of LPCM in a program registered as a Blu-ray's, whose first
/// packet is presented at `start` ticks of 90 kHz, and whose packets after
/// the first `before_gap` lie `gap` ticks later. A second of AC-3 beside
/// it starts at 10 s. Written as `in.m2ts` in `dir`
fn lpcm_and_ac3(dir: &Path, start: u64, before_gap: usize, gap: u64) -> (PathBuf, Vec<Vec<u8>>) {
    let packets = 48_000 / PACKET_SAMPLES;
    let units = (0..packets).map(|n| {
        let later = if n >= before_gap { gap } else { 0 };
        let pts = start + n as u64 * PACKET_TICKS + later;
        TsUnit::at(pts, lpcm_packet(n * PACKET_SAMPLES, PACKET_SAMPLES))
    });
    let lpcm = TsStream {
        pid: 0x1100,
        stream_type: TS_LPCM,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: units.collect(),
    };
    let frames = ac3_frames(dir);
    let timed = frames.iter().enumerate();
    let ac3 = TsStream {
        pid: 0x1101,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: timed
            .map(|(n, frame)| {
                TsUnit::at(
                    10 * TS_TICKS_PER_SECOND + n as u64 * AC3_FRAME_TICKS,
                    frame.clone(),
                )
            })
            .collect(),
    };
    let path = dir.join("in.m2ts");
    std::fs::write(&path, hdmv_mpeg_ts(&[lpcm, ac3])).unwrap();

    (path, frames)
}

/// The mux of both tracks of the file at `path`, moved 10 s earlier, with
/// the LPCM written as PCM of 16 bits
fn lpcm_job(path: PathBuf) -> Mux {
    let mut job = piped_job(path, -10_000_000_000, &[0, 1]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.codecs = vec![(0, "pcm_s16le")];

    job
}

/// The value of the child `child` of the Audio master of `entry`
fn of_audio(entry: &TrackEntry, child: id::Id) -> Option<f64> {
    let audio = children(entry.child(id::AUDIO)?).unwrap();
    let field = audio.iter().find(|field| field.header.id == child)?;
    let float = read_float(field.data).ok();

    float.or_else(|| read_uint(field.data).ok().map(|value| value as f64))
}

/// mkvmerge writes a Blu-ray's LPCM of 16 bits as `A_PCM/INT/LIT` with a
/// BitDepth of 16, in blocks of 40 ms counted from the track's first time,
/// and states 40 ms as the DefaultDuration. Its samples are little-endian,
/// each channel in the place a WAV file gives it [measured]. The LPCM
/// starts 100 ms after the AC-3, and keeps that place against it. The AC-3
/// is copied
#[test]
fn a_bluray_lpcm_track_of_16_bits_goes_out_as_pcm_in_blocks_of_40_ms_in_wav_order() {
    let dir = tempfile::tempdir().unwrap();
    let start = 10 * TS_TICKS_PER_SECOND + 9000;
    let (path, frames) = lpcm_and_ac3(dir.path(), start, usize::MAX, 0);
    let job = lpcm_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let out = output(&job);
    let entry = &out.tracks()[0];
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"A_PCM/INT/LIT"[..]));
    assert_eq!(of_audio(entry, id::BIT_DEPTH), Some(16.0));
    assert_eq!(of_audio(entry, id::CHANNELS), Some(CHANNELS as f64));
    assert_eq!(of_audio(entry, id::SAMPLING_FREQUENCY), Some(48_000.0));
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));

    // the output counts sound alone in ticks finer than a millisecond
    let blocks = of_track(&job, 1);
    // 48,000 samples of each channel: 25 blocks of 1,920
    let block_bytes = 1920 * CHANNELS * 2;
    assert_eq!(blocks.len(), 25);
    for (n, (time, bytes)) in blocks.iter().enumerate() {
        assert_eq!(
            *time,
            Duration::from_millis(100 + 40 * n as u64),
            "block {n}"
        );
        assert_eq!(bytes.len(), block_bytes, "block {n}");
    }
    let pcm: Vec<u8> = blocks.into_iter().flat_map(|(_, bytes)| bytes).collect();
    let in_wav_order = (0..48_000).flat_map(|n| IN_WAV_ORDER.map(|channel| sample(channel, n)));
    let expected: Vec<u8> = in_wav_order.flat_map(i16::to_le_bytes).collect();
    assert!(pcm == expected, "the samples differ");

    let sound_at = (0..frames.len() as u32).map(|n| AC3_FRAME * n);
    let expected: Vec<(Duration, Vec<u8>)> = sound_at.zip(frames).collect();
    assert!(of_track(&job, 2) == expected, "the AC-3 differs");
}

/// mkvmerge counts the samples of PCM anew at a packet that lies more than
/// 1 ms from the end of the PCM before it (`src/output/p_pcm.cpp`). The
/// muxer counts on, and so fails such a job by name: here 2 ms and 1.24 ms
/// after the 100th packet. A packet 0.4 ms off is counted on, as mkvmerge
/// counts it
#[test]
fn a_gap_of_more_than_1_ms_in_bluray_lpcm_fails_by_name() {
    let start = 10 * TS_TICKS_PER_SECOND;
    for ticks in [180, 112] {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = lpcm_and_ac3(dir.path(), start, 100, ticks);
        match run(&lpcm_job(path)) {
            Err(MuxError::Failed(reason)) => {
                assert!(reason.contains("no gap in PCM"), "{ticks} {reason}");
            }
            other => panic!("{ticks} {other:?}"),
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let (path, _) = lpcm_and_ac3(dir.path(), start, 100, 36);
    assert!(run(&lpcm_job(path)).is_ok());
}

/// The ticks of 90 kHz of a frame at 25 frames a second
const FRAME_TICKS: u64 = 3600;

/// 75 frames of VC-1 at 25 frames a second, and 1.01 s of LPCM, both from
/// 10 s into the stream's clock. Written as `in.m2ts` in `dir`. The frames
/// are decoded one a frame from 10 s: I0 P3 B1 B2 P6 B4 B5 and on, as
/// their place in the order shown says. A picture with B pictures ahead of
/// it in that order is decoded a frame before it is shown
fn vc1_and_short_lpcm(dir: &Path) -> PathBuf {
    let start = 10 * TS_TICKS_PER_SECOND;
    let pictures = (0..75u64).map(|decoded| {
        let (picture, shown) = match decoded {
            0 => (Vc1Picture::I, 1),
            _ => match (decoded - 1) % 3 {
                0 => (Vc1Picture::P, decoded + 3),
                _ => (Vc1Picture::B, decoded),
            },
        };
        let frame = vc1_frame(picture, 40);
        let frame = match decoded {
            0 => [vc1_sequence_header(64, 48), vc1_entry_point(), frame].concat(),
            _ => frame,
        };
        TsUnit {
            pts: Some(start + shown * FRAME_TICKS),
            dts: Some(start + decoded * FRAME_TICKS),
            bytes: frame,
        }
    });
    let picture = TsStream {
        pid: 0x1011,
        stream_type: TS_VC1,
        stream_id: TS_VIDEO_STREAM,
        language: None,
        units: pictures.collect(),
    };
    // 48,480 samples of each channel
    let sound = (0..202).map(|n| {
        let at = start + n as u64 * PACKET_TICKS;
        TsUnit::at(at, lpcm_packet(n * PACKET_SAMPLES, PACKET_SAMPLES))
    });
    let lpcm = TsStream {
        pid: 0x1100,
        stream_type: TS_LPCM,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: sound.collect(),
    };
    let path = dir.join("in.m2ts");
    std::fs::write(&path, hdmv_mpeg_ts(&[picture, lpcm])).unwrap();

    path
}

/// LPCM that ends before the file's picture does: 48,480 samples, 25
/// blocks of 1,920 and a last one of 480 at 1 s. mkvmerge writes the last
/// block in place, among the picture's frames of its time [measured,
/// mkvmerge v100]. The muxer gives it once a frame of the picture lies more
/// than a second past the end of the blocks given. The VC-1 frames go out
/// at their decode times, so that is after the frame at 2 s, ahead of the
/// frame at 2.04 s, and not at the file's end. The samples are those of the
/// stream, in a WAV file's order
#[test]
fn the_last_block_of_lpcm_that_ends_before_the_file_goes_out_near_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = vc1_and_short_lpcm(dir.path());
    let mut job = piped_job(path, -10_000_000_000, &[0, 1]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.codecs = vec![(1, "pcm_s16le")];

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let blocks = of_track(&job, 2);
    let times: Vec<Duration> = blocks.iter().map(|(time, _)| *time).collect();
    let expected: Vec<Duration> = (0..26).map(|n| Duration::from_millis(40 * n)).collect();
    assert_eq!(times, expected);
    let sizes: Vec<usize> = blocks.iter().map(|(_, bytes)| bytes.len()).collect();
    let block_bytes = 1920 * CHANNELS * 2;
    assert_eq!(
        sizes,
        [vec![block_bytes; 25], vec![480 * CHANNELS * 2]].concat()
    );
    let pcm: Vec<u8> = blocks.into_iter().flat_map(|(_, bytes)| bytes).collect();
    let in_wav_order = (0..48_480).flat_map(|n| IN_WAV_ORDER.map(|channel| sample(channel, n)));
    let expected: Vec<u8> = in_wav_order.flat_map(i16::to_le_bytes).collect();
    assert!(pcm == expected, "the samples differ");

    let order: Vec<(u64, Duration)> = (packets(&job).into_iter())
        .map(|(track, time, _)| (track, time))
        .collect();
    let last = order.iter().rposition(|(track, _)| *track == 2).unwrap();
    let around = [
        (1, Duration::from_millis(2000)),
        (2, Duration::from_secs(1)),
        (1, Duration::from_millis(2040)),
    ];
    assert_eq!(order[last - 1..=last + 1], around);
}
