//! A Blu-ray's LPCM of 16 and of 24 bits in a transport stream, which
//! ffmpeg's pipe decodes and writes as PCM. The stream is written by hand,
//! each sample of each channel a value of its own, and the output is held
//! against the order of the channels, the blocks and the times mkvmerge
//! writes [measured, mkvmerge v100]

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::ebml::{children, read_float, read_uint};
use muxkit::{TrackEntry, id};

use super::piped_tests::{AC3_FRAME, AC3_FRAME_TICKS, ac3_frames, of_track, packets, piped_job};
use super::tests::{output, run};
use super::{Mux, Source};
use crate::testing::{
    BlurayLpcmLayout, LPCM_3_0, LPCM_5_1, LPCM_7_1, LPCM_MONO, LPCM_STEREO, TS_AC3, TS_LPCM,
    TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TS_VC1, TS_VIDEO_STREAM, TsStream, TsUnit,
    Vc1Picture, bluray_lpcm_payload, hdmv_mpeg_ts, vc1_entry_point, vc1_frame, vc1_sequence_header,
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

/// A second of a Blu-ray's 5.1 LPCM of `bits` a sample from 10.1 s, in PES
/// packets of 240 samples. Packet `n` lies `off(n)` ticks of 90 kHz off its
/// count of samples. Its mux moves the file 10 s earlier, and writes the
/// LPCM as PCM of its bits
fn lpcm_off_its_count(dir: &Path, bits: u8, off: impl Fn(usize) -> i64) -> Mux {
    let start = 10 * TS_TICKS_PER_SECOND + 9000;
    let value = |channel: usize, n: usize| match bits {
        16 => i32::from(sample(channel, n)),
        _ => sample_24(channel, n),
    };
    let units = (0..48_000 / PACKET_SAMPLES).map(|n| {
        let pts = (start + n as u64 * PACKET_TICKS).saturating_add_signed(off(n));
        let samples = (n * PACKET_SAMPLES, PACKET_SAMPLES);
        TsUnit::at(pts, bluray_lpcm_payload(LPCM_5_1, bits, samples, value))
    });
    let lpcm = TsStream {
        pid: 0x1100,
        stream_type: TS_LPCM,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: units.collect(),
    };
    let path = dir.join("in.m2ts");
    std::fs::write(&path, hdmv_mpeg_ts(&[lpcm])).unwrap();
    let mut job = piped_job(path, -10_000_000_000, &[0]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    let encoder = if bits == 16 { "pcm_s16le" } else { "pcm_s24le" };
    remuxing.codecs = vec![(0, encoder)];

    job
}

/// The PCM of `samples` of each channel from sample `from`, as the output
/// holds it: little-endian, in a WAV file's order, of `bits` a sample
fn pcm_written(bits: u8, (from, samples): (usize, usize)) -> Vec<u8> {
    let in_wav_order = (from..from + samples).flat_map(|n| IN_WAV_ORDER.map(|at| (at, n)));
    let bytes = |(at, n): (usize, usize)| match bits {
        16 => sample(at, n).to_le_bytes().to_vec(),
        _ => sample_24(at, n).to_le_bytes()[..3].to_vec(),
    };

    in_wav_order.flat_map(bytes).collect()
}

/// mkvmerge counts the samples of PCM on where a packet lies 1 ms or less
/// from its count, and cuts no block there (`src/output/p_pcm.cpp`)
/// [measured]. Packets 1 ms early, 1 ms late and 0.5 ms either way go on by
/// the count, at 16 and at 24 bits: 25 blocks of 40 ms from 100 ms
#[test]
fn bluray_lpcm_up_to_1_ms_off_its_count_goes_on_by_its_count() {
    let offs = [0, -90, 45, 90, -45, 0, 90];
    for bits in [16, 24] {
        let dir = tempfile::tempdir().unwrap();
        let job = lpcm_off_its_count(dir.path(), bits, |n| offs[n % offs.len()]);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        let blocks = of_track(&job, 1);
        let times: Vec<Duration> = blocks.iter().map(|(time, _)| *time).collect();
        let counted: Vec<Duration> = (0..25)
            .map(|n| Duration::from_millis(100 + 40 * n))
            .collect();
        assert_eq!(times, counted, "{bits} bits");
        let pcm: Vec<u8> = blocks.into_iter().flat_map(|(_, bytes)| bytes).collect();
        assert!(pcm == pcm_written(bits, (0, 48_000)), "{bits} bits");
    }
}

/// mkvmerge ends the block in the making short at a packet that lies more
/// than 1 ms after its count, and counts the samples anew from that
/// packet's time (`src/output/p_pcm.cpp`) [measured, mkvmerge v100]. Here
/// the packets lie 100 ms later from packet 100 on, at 16 and at 24 bits.
/// 12 blocks of 40 ms from 100 ms, a block of 20 ms at 580 ms, then 12
/// blocks of 40 ms from 700 ms and a last one of 20 ms. Every sample goes
/// out, in order
#[test]
fn a_gap_in_bluray_lpcm_ends_the_block_before_it_short_and_counts_anew() {
    for bits in [16, 24] {
        let dir = tempfile::tempdir().unwrap();
        let job = lpcm_off_its_count(dir.path(), bits, |n| if n >= 100 { 9000 } else { 0 });

        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        let blocks = of_track(&job, 1);
        let part = |from: u64| {
            let whole = (0..12).map(move |n| (Duration::from_millis(from + 40 * n), 1920));
            whole.chain([(Duration::from_millis(from + 480), 960)])
        };
        let expected: Vec<(Duration, usize)> = part(100).chain(part(700)).collect();
        let sample_bytes = CHANNELS * usize::from(bits / 8);
        let written: Vec<(Duration, usize)> = (blocks.iter())
            .map(|(time, bytes)| (*time, bytes.len() / sample_bytes))
            .collect();
        assert_eq!(written, expected, "{bits} bits");
        let pcm: Vec<u8> = blocks.into_iter().flat_map(|(_, bytes)| bytes).collect();
        assert!(pcm == pcm_written(bits, (0, 48_000)), "{bits} bits");
    }
}

/// The PCM of the output of `job`, the blocks of its first track end to end
fn pcm_of(job: &Mux) -> Vec<u8> {
    let blocks = of_track(job, 1).into_iter();

    blocks.flat_map(|(_, bytes)| bytes).collect()
}

/// The PCM of 16 bits of the 48,000 samples of `lpcm_off_its_count`, but
/// `left_out` samples from sample `at`
fn pcm_without(at: usize, left_out: usize) -> Vec<u8> {
    let after = at + left_out;

    [
        pcm_written(16, (0, at)),
        pcm_written(16, (after, 48_000 - after)),
    ]
    .concat()
}

/// PCM that starts more than 1.5 ms before the end of the PCM before it
/// lies over that PCM. The samples of a packet that lie over it are left
/// out, and the rest of the packet goes on where it belongs. Each later
/// packet lies at its own time. A packet that lies whole over the PCM before
/// it is left out whole. The job warns once, with the count of such packets,
/// the time of the first, and how long the samples left out last. mkvmerge
/// counts anew from such a packet, and writes blocks over blocks [measured,
/// mkvmerge v100].
///
/// The packets of 240 samples lie 5 ms apart from 100 ms. From packet 100
/// on they lie 2 ms early, so packet 100 at 598 ms lies 96 samples over
/// packet 99, and each later packet follows the one before. From packet 1
/// on they lie 3 ms early, so packet 1 at 102 ms lies 144 samples over
/// packet 0. Either way the samples go on by their count in blocks of 40
/// ms from 100 ms, the last one short
#[test]
fn bluray_lpcm_that_overlaps_the_pcm_before_it_is_written_without_what_overlaps() {
    let cases: [(i64, usize, usize, &str, &str); 2] = [
        (-180, 100, 96, "0.598 s", "0.002 s left out in all"),
        (-270, 1, 144, "0.102 s", "0.003 s left out in all"),
    ];
    for (off, from, left_out, first, length) in cases {
        let dir = tempfile::tempdir().unwrap();
        let job = lpcm_off_its_count(dir.path(), 16, |n| if n >= from { off } else { 0 });

        let warnings = run(&job).unwrap();

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("1 packet"), "{warnings:?}");
        assert!(warnings[0].contains(first), "{warnings:?}");
        assert!(warnings[0].ends_with(length), "{warnings:?}");
        let pcm = pcm_of(&job);
        assert!(pcm == pcm_without(from * PACKET_SAMPLES, left_out), "{off}");
        let times: Vec<Duration> = of_track(&job, 1).iter().map(|(time, _)| *time).collect();
        let counted: Vec<Duration> = (0..25)
            .map(|n| Duration::from_millis(100 + 40 * n))
            .collect();
        assert_eq!(times, counted, "{off}");
    }
}

/// From packet 100 on the packets lie 7 ms early: more than one packet of 5
/// ms. Packet 100 lies whole over packet 99, and is left out. Packet 101
/// lies 96 samples over packet 99, and its other 144 go on. ffmpeg raises
/// the time of packet 100 to that of packet 99, as a packet's decode time
/// does not fall in its stream [measured]. The job warns of the two
/// packets, and of the 336 samples left out: 7 ms
#[test]
fn bluray_lpcm_that_overlaps_by_more_than_a_packet_leaves_out_whole_packets() {
    let dir = tempfile::tempdir().unwrap();
    let job = lpcm_off_its_count(dir.path(), 16, |n| if n >= 100 { -630 } else { 0 });

    let warnings = run(&job).unwrap();

    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("2 packets"), "{warnings:?}");
    assert!(
        warnings[0].ends_with("0.007 s left out in all"),
        "{warnings:?}"
    );
    let pcm = pcm_of(&job);
    assert!(pcm == pcm_without(100 * PACKET_SAMPLES, PACKET_SAMPLES + 96));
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

/// Each layout of a Blu-ray's LPCM that this test writes, with the place on
/// the disc of each channel of the output. mkvmerge writes the channels in
/// a WAV file's order, without the channel a disc adds to an odd count
/// (`src/input/bluray_pcm_channel_layout_packet_converter.cpp`). ffmpeg's
/// decoder gives them in that order too [measured]
const IN_WAV_ORDER_BY_LAYOUT: [(BlurayLpcmLayout, &[usize]); 5] = [
    (LPCM_MONO, &[0]),
    (LPCM_STEREO, &[0, 1]),
    (LPCM_3_0, &[0, 1, 2]),
    (LPCM_5_1, &[0, 1, 2, 5, 3, 4]),
    (LPCM_7_1, &[0, 1, 2, 7, 4, 5, 3, 6]),
];

/// The value of sample `n` of `channel` of 24 bits, in the disc's order.
/// Each channel's values differ from every other's. Some are below 0
fn sample_24(channel: usize, n: usize) -> i32 {
    ((channel + 1) * 0x10_0000 + n % 0x1000) as i32 - 0x40_0000
}

/// mkvmerge writes a Blu-ray's LPCM of 24 bits as `A_PCM/INT/LIT` with a
/// BitDepth of 24, in blocks of 40 ms, each sample little-endian in 3
/// bytes, the channels in a WAV file's order and without the disc's added
/// channel [measured]. So does the muxer, through `pcm_s24le`, for one,
/// two, three, six and eight channels. A track of one channel states none,
/// which is Matroska's default (RFC 9559, 5.1.4.1.29.3)
#[test]
fn bluray_lpcm_of_24_bits_goes_out_as_pcm_in_wav_order_for_each_layout() {
    for (layout, in_wav_order) in IN_WAV_ORDER_BY_LAYOUT {
        let dir = tempfile::tempdir().unwrap();
        let packets = 48_000 / PACKET_SAMPLES;
        let units = (0..packets).map(|n| {
            let pts = 10 * TS_TICKS_PER_SECOND + n as u64 * PACKET_TICKS;
            let samples = (n * PACKET_SAMPLES, PACKET_SAMPLES);
            TsUnit::at(pts, bluray_lpcm_payload(layout, 24, samples, sample_24))
        });
        let lpcm = TsStream {
            pid: 0x1100,
            stream_type: TS_LPCM,
            stream_id: TS_PRIVATE_STREAM_1,
            language: None,
            units: units.collect(),
        };
        let path = dir.path().join("in.m2ts");
        std::fs::write(&path, hdmv_mpeg_ts(&[lpcm])).unwrap();
        let mut job = piped_job(path, -10_000_000_000, &[0]);
        let Source::Remuxed(remuxing) = &mut job.sources[0] else {
            unreachable!();
        };
        remuxing.codecs = vec![(0, "pcm_s24le")];

        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        let channels = layout.channels;
        let out = output(&job);
        let entry = &out.tracks()[0];
        assert_eq!(entry.child(id::CODEC_ID), Some(&b"A_PCM/INT/LIT"[..]));
        assert_eq!(of_audio(entry, id::BIT_DEPTH), Some(24.0));
        let stated = (channels > 1).then_some(channels as f64);
        assert_eq!(of_audio(entry, id::CHANNELS), stated, "{channels}");
        assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
        let blocks = of_track(&job, 1);
        assert_eq!(blocks.len(), 25, "{channels}");
        for (n, (time, bytes)) in blocks.iter().enumerate() {
            assert_eq!(*time, Duration::from_millis(40 * n as u64), "{channels}");
            assert_eq!(bytes.len(), 1920 * channels * 3, "{channels}");
        }
        let pcm: Vec<u8> = blocks.into_iter().flat_map(|(_, bytes)| bytes).collect();
        let in_wav_order =
            (0..48_000).flat_map(|n| in_wav_order.iter().map(move |at| sample_24(*at, n)));
        let expected: Vec<u8> = in_wav_order
            .flat_map(|value| value.to_le_bytes()[..3].to_vec())
            .collect();
        assert!(pcm == expected, "the samples of {channels} channels differ");
    }
}
