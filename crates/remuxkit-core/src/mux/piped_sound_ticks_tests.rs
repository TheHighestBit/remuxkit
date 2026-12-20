//! Bare AC-3, E-AC-3 and DTS files at a rate whose frames last no whole
//! number of ticks of 90 kHz. ffmpeg's raw reader times such a file in
//! those ticks, and cuts each frame's length down to a whole tick
//! (`libavformat/rawdec.c`, `parse_packet` in `libavformat/demux.c`), so
//! its times drift from the frames' count. mkvmerge times frame `n` at `n`
//! frames from 0, and the muxer writes mkvmerge's times. Each time below is
//! worked out by hand from the frame's samples and the rate

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::piped_sound_tests::{
    FrameBytes, OutPacket, assert_counted, assert_frames, dts_core_bytes, fixture, frames_of,
    frames_of_stream, sound_alone_job, written,
};
use super::tests::run;
use super::{Mux, MuxError, Source};
use crate::probe::FirstFrame;
use crate::testing::ffmpeg_to_file;

/// The ticks a second of ffmpeg's clock for a bare AC-3, E-AC-3 or DTS file
const TICKS: u64 = 90_000;

/// The mux of the bare file at `path`, whose first frame the probe read as
/// `first_frame`, and whose frames ffmpeg times in ticks of 90 kHz, as the
/// plan says of a bare AC-3, E-AC-3 or DTS file
pub(super) fn ticked_job(path: PathBuf, first_frame: Option<FirstFrame>) -> Mux {
    let mut job = sound_alone_job(path, first_frame);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.sound[0].ffmpeg_ticks_a_second = Some(TICKS);

    job
}

/// `secs` seconds of a stereo tone at `rate`, which the linked ffmpeg
/// encodes as `codec` and writes by its muxer `codec` into `name` in `dir`
fn tone(dir: &Path, name: &str, rate: u32, secs: u32, codec: &str) -> PathBuf {
    let tone = format!("sine=frequency=440:sample_rate={rate}:duration={secs}");
    let args = [
        "-f", "lavfi", "-i", &tone, "-ac", "2", "-c:a", codec, "-b:a", "96k", "-f", codec,
    ];

    ffmpeg_to_file(dir, name, &args)
}

/// Asserts that `packets[n]` lies `nanos` from 0, to the tick of the
/// output's `scale`. A block's time is a count of ticks of the
/// TimestampScale (RFC 9559, 11.1)
fn assert_at(packets: &[OutPacket], n: usize, nanos: u64, scale: u64, name: &str) {
    let time = packets[n].time.as_nanos();
    let off = time.abs_diff(u128::from(nanos));
    assert!(
        off <= u128::from(scale / 2) + 1,
        "{name}: frame {n} lies at {time} ns, {off} ns from {nanos} ns"
    );
}

/// An AC-3 or E-AC-3 frame holds 1536 samples (ATSC A/52), 34,829,931.97
/// ns at 44.1 kHz. Frame 160 starts at 160 × 1536 / 44100 s, 5,572,789,116
/// ns to the nearest. ffmpeg cuts the frame's 3134.69 ticks of 90 kHz down
/// to 3134, and has frame 160 at 160 × 3134 ticks: 5,571,555,556 ns, 1.23
/// ms early.
///
/// A DTS frame of the fixture's 16 blocks of 32 samples (ETSI TS 102 114)
/// lasts 11,609,977.32 ns at 44.1 kHz. Frame 120 starts at 1,393,197,279
/// ns. ffmpeg cuts the frame's 1044.90 ticks down to 1044, and has frame
/// 120 at 1,392,000,000 ns, 1.20 ms early.
///
/// mkvmerge states one frame as the DefaultDuration, cut down to a
/// nanosecond for AC-3 and E-AC-3, and to the nearest for DTS [measured]
#[test]
fn a_bare_file_at_44_1_khz_goes_out_at_its_frames_count_where_ffmpeg_drifts() {
    let dir = tempfile::tempdir().unwrap();
    let ac3 = tone(dir.path(), "tone.ac3", 44_100, 6, "ac3");
    let eac3 = tone(dir.path(), "tone.eac3", 44_100, 6, "eac3");
    let dts = fixture(dir.path(), "tone-44100.dts");
    let cases = [
        (
            ac3,
            1536,
            160,
            5_572_789_116,
            34_829_931,
            ac3_frame_bytes_at_44_1 as FrameBytes,
        ),
        (eac3, 1536, 160, 5_572_789_116, 34_829_931, eac3_frame_bytes),
        (dts, 512, 120, 1_393_197_279, 11_609_977, dts_core_bytes),
    ];

    for (path, samples, far, far_nanos, default_duration, frame_bytes) in cases {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).unwrap();
        let frames = frames_of_stream(&bytes, frame_bytes);
        assert_eq!(frames.concat(), bytes, "{name}: the file is its frames");
        let job = ticked_job(path, frames_of(samples, 44_100));

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{name}");

        let (entry, scale, packets) = written(&job);
        assert_frames(&packets, &frames, &name);
        let start_of = |n: u64| n * u64::from(samples) * 1_000_000_000 / 44_100;
        for n in 0..3 {
            assert_at(&packets, n as usize, start_of(n), scale, &name);
        }
        assert_at(&packets, far, far_nanos, scale, &name);
        assert_counted(&packets, samples.into(), 44_100, scale, Duration::ZERO);
        let stated = entry.default_duration();
        assert_eq!(
            stated,
            Some(Duration::from_nanos(default_duration)),
            "{name}"
        );
    }
}

/// The bytes of the AC-3 frame at 44.1 kHz that `frame` starts with: 1536
/// samples at the bit rate its `frmsizecod` names, in words of 16 bits cut
/// down, and one word more for an odd code (ATSC A/52, table 5.18)
pub(super) fn ac3_frame_bytes_at_44_1(frame: &[u8]) -> usize {
    let kbps = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
    ];
    assert_eq!(frame[4] >> 6, 1, "fscod of 44.1 kHz");
    let code = usize::from(frame[4] & 0x3F);
    let words = kbps[code / 2] * 1000 * 1536 / 44_100 / 16 + (code & 1);

    2 * words
}

/// The bytes of the E-AC-3 frame that `frame` starts with: its words less
/// one in the 11 bits after its sync word and stream type (ATSC A/52,
/// Annex E)
fn eac3_frame_bytes(frame: &[u8]) -> usize {
    2 * ((usize::from(frame[2] & 0x07) << 8 | usize::from(frame[3])) + 1)
}

/// The CRC of ATSC A/52: the polynomial x^16 + x^15 + x^2 + 1 from 0, the
/// high bit first (ATSC A/52, 7.10.1)
fn ac3_crc(bytes: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for byte in bytes {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = match crc & 0x8000 {
                0 => crc << 1,
                _ => (crc << 1) ^ 0x8005,
            };
        }
    }

    crc
}

/// `stream`, E-AC-3 of six blocks a frame, with each frame's header set to
/// the half rate of `fscod2`. Its `fscod` of 3 calls for `fscod2` in the
/// two bits of `numblkscod`, and a frame of six blocks (ATSC A/52, Annex
/// E). The frame's last 16 bits are its CRC, which the header is part of
fn at_half_rate(stream: &[u8], fscod2: u8) -> Vec<u8> {
    let mut frames = Vec::with_capacity(stream.len());
    for frame in frames_of_stream(stream, eac3_frame_bytes) {
        let mut frame = frame.clone();
        assert_eq!((frame[4] >> 4) & 0x03, 3, "six blocks");
        frame[4] = 0xC0 | fscod2 << 4 | (frame[4] & 0x0F);
        let end = frame.len() - 2;
        let crc = ac3_crc(&frame[2..end]);
        frame[end..].copy_from_slice(&crc.to_be_bytes());
        frames.extend(frame);
    }

    frames
}

/// E-AC-3 at 22.05 kHz, the half rate of 44.1 kHz: a frame of 1536
/// samples lasts 69,659,863.95 ns. Frame 240 starts at 240 × 1536 / 22050
/// s, 16,718,367,347 ns. ffmpeg cuts the frame's 6269.39 ticks of 90 kHz
/// down to 6269, and has frame 240 at 16,717,333,333 ns, 1.03 ms early.
/// mkvmerge states the DefaultDuration cut down to a nanosecond [measured]
#[test]
fn eac3_at_a_half_rate_goes_out_at_its_frames_count() {
    let dir = tempfile::tempdir().unwrap();
    let at_48 = tone(dir.path(), "48.eac3", 48_000, 9, "eac3");
    let path = dir.path().join("22050.eac3");
    std::fs::write(&path, at_half_rate(&std::fs::read(at_48).unwrap(), 1)).unwrap();
    let frames = frames_of_stream(&std::fs::read(&path).unwrap(), eac3_frame_bytes);
    assert!(frames.len() > 240, "{} frames", frames.len());
    let job = ticked_job(path, frames_of(1536, 22_050));

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (entry, scale, packets) = written(&job);
    assert_frames(&packets, &frames, "22050.eac3");
    let start_of = |n: u64| n * 1536 * 1_000_000_000 / 22_050;
    for n in 0..3 {
        assert_at(&packets, n as usize, start_of(n), scale, "22050.eac3");
    }
    assert_at(&packets, 240, 16_718_367_347, scale, "22050.eac3");
    assert_counted(&packets, 1536, 22_050, scale, Duration::ZERO);
    let stated = entry.default_duration();
    assert_eq!(stated, Some(Duration::from_nanos(69_659_863)));
}

/// An AC-3 file whose frames turn from 44.1 kHz to 48 kHz after a second:
/// each frame after the turn lasts 32 ms, where the first frame says 34.83
/// ms. ffmpeg's times then lie a frame's 2.83 ms less apart than the
/// frame length gives, and the job fails
#[test]
fn a_file_at_44_1_khz_whose_frames_change_length_fails() {
    let dir = tempfile::tempdir().unwrap();
    let at_44 = tone(dir.path(), "44.ac3", 44_100, 1, "ac3");
    let at_48 = tone(dir.path(), "48.ac3", 48_000, 1, "ac3");
    let path = dir.path().join("in.ac3");
    let turning = [std::fs::read(at_44).unwrap(), std::fs::read(at_48).unwrap()].concat();
    std::fs::write(&path, turning).unwrap();
    let job = ticked_job(path, frames_of(1536, 44_100));

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(
                reason.contains("the source's frames are not 1536 samples"),
                "{reason}"
            );
        }
        other => panic!("{other:?}"),
    }
}
