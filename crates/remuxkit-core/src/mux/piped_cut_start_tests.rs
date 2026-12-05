//! A sound track of a transport stream or a program stream that starts
//! inside a frame, or whose first unit ffmpeg's stream puts too early. The
//! streams are written by hand, so each frame's own time is known: a PES
//! packet states the time of the first frame that starts in it, and no time
//! where none does (ISO/IEC 13818-1, 2.4.3.7). The output holds each whole
//! frame at that time, where ffmpeg's stream has some a frame late
//! [measured]

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::Packet;

use super::piped_cut_start::HeldStart;
use super::piped_sound_tests::{
    dts_core_bytes, fixture, frames_of, frames_of_stream, truehd_unit_bytes,
};
use super::piped_sound_ticks_tests::ac3_frame_bytes_at_44_1;
use super::piped_tests::{of_track, packets, piped_job};
use super::tests::{output, run};
use super::{Mux, PipedClock, PipedSound, PipedStart, Source};
use crate::testing::{
    DVD_AC3, DVD_DTS, PS_PRIVATE_STREAM_1, PsStream, TS_AC3, TS_ADTS_AAC, TS_AUDIO_STREAM,
    TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TsStream, TsUnit, ffmpeg_to_file, hdmv_mpeg_ts,
    mpeg_ps, mpeg_ts,
};

/// The ticks of 90 kHz of the stream's clock at which the tests' streams
/// start
const START: u64 = 10 * TS_TICKS_PER_SECOND;

/// The move that puts `START` at 0
const MOVED_NANOS: i64 = -10_000_000_000;

/// The bytes of a frame of AC-3 at 192 kb/s and 48 kHz (ATSC A/52, table
/// 5.18)
const AC3_FRAME_BYTES: usize = 768;

/// The ticks of 90 kHz of a frame of AC-3 at 48 kHz: 1536 samples
const AC3_FRAME_TICKS: u64 = 2880;

/// What a frame of AC-3 at 48 kHz lasts
const AC3_FRAME: Duration = Duration::from_millis(32);

/// The ticks of 90 kHz of a frame of AAC at 48 kHz: 1024 samples
const AAC_FRAME_TICKS: u64 = 1920;

/// The ticks of 90 kHz of a TrueHD unit at 48 kHz: 40 samples
const TRUEHD_UNIT_TICKS: u64 = 75;

/// The ticks of 90 kHz of a DTS frame of 512 samples at 48 kHz
const DTS_FRAME_TICKS: u64 = 960;

/// The bytes of their first frame ahead of the cut that the tests' streams
/// start at
const CUT: usize = 300;

/// ffmpeg's stream counts in whole milliseconds
const PIPE_ROUNDS_BY: Duration = Duration::from_millis(1);

/// `stream_type` of TrueHD in a program registered as `HDMV`, as ffmpeg
/// reads it (`libavformat/mpegts.c`)
const TS_TRUEHD: u8 = 0x83;

/// `stream_type` of DTS-HD Master Audio in a program registered as `HDMV`,
/// as ffmpeg reads it (`libavformat/mpegts.c`)
const TS_DTS_HD_MA: u8 = 0x86;

/// The filter of a transport stream's AAC that starts inside a frame
const DROPS_THE_FIRST_PACKET: &str = r"noise=drop=eq(n\,0)";

/// `seconds` of a stereo tone that the bundle's ffmpeg encodes as AC-3 at
/// 192 kb/s, cut into its frames of 768 bytes
fn ac3_frames(dir: &Path, seconds: u32) -> Vec<Vec<u8>> {
    let tone = format!("sine=frequency=440:sample_rate=48000:duration={seconds}");
    let args = [
        "-f", "lavfi", "-i", &tone, "-ac", "2", "-c:a", "ac3", "-b:a", "192k", "-f", "ac3",
    ];
    let bytes = std::fs::read(ffmpeg_to_file(dir, "tone.ac3", &args)).unwrap();
    let frames: Vec<Vec<u8>> = bytes.chunks(AC3_FRAME_BYTES).map(<[u8]>::to_vec).collect();
    assert!(frames.iter().all(|frame| frame.len() == AC3_FRAME_BYTES));

    frames
}

/// A second of a stereo tone that the bundle's ffmpeg encodes as AAC in
/// ADTS at 48 kHz, each frame as long as its header states (ISO/IEC
/// 13818-7, 6.2)
fn adts_frames(dir: &Path) -> Vec<Vec<u8>> {
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let args = [
        "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "aac", "-f", "adts",
    ];
    let bytes = std::fs::read(ffmpeg_to_file(dir, "tone.aac", &args)).unwrap();
    let length = |frame: &[u8]| {
        usize::from(frame[3] & 0x03) << 11 | usize::from(frame[4]) << 3 | usize::from(frame[5] >> 5)
    };

    frames_of_stream(&bytes, length)
}

/// The PES packets of `frames` from byte `cut` of the first frame on, each
/// `chunk` bytes of the frames end to end. Frame `n` starts at `START` + n
/// × `frame_ticks`. A packet states the time of the first frame that starts
/// in it, and no time where none does
fn cut_into_pes(frames: &[Vec<u8>], frame_ticks: u64, (cut, chunk): (usize, usize)) -> Vec<TsUnit> {
    let mut starts = Vec::with_capacity(frames.len());
    let mut at = 0;
    for frame in frames {
        starts.push(at);
        at += frame.len();
    }
    let bytes = frames.concat();
    let mut units = Vec::new();
    let mut from = cut;
    while from < bytes.len() {
        let to = (from + chunk).min(bytes.len());
        let first = starts.iter().position(|start| *start >= from);
        let pts = first
            .filter(|first| starts[*first] < to)
            .map(|first| START + first as u64 * frame_ticks);
        units.push(TsUnit {
            pts,
            dts: None,
            bytes: bytes[from..to].to_vec(),
        });
        from = to;
    }

    units
}

/// `job` with the read of its stream 0 told that the stream's first frames
/// are timed as `start` says. The probe read the first frame's samples and
/// rate as `first_frame`
fn starting(mut job: Mux, start: PipedStart, first_frame: Option<(u32, u32)>) -> Mux {
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.sound = vec![PipedSound {
        stream: 0,
        first_frame: first_frame.and_then(|(samples, rate)| frames_of(samples, rate)),
        counted: false,
        ffmpeg_ticks_a_second: None,
        start,
        bytes_dropped_ahead: 0,
    }];

    job
}

/// The mux of the transport stream of AC-3 `units` at `path`, which starts
/// inside a frame
fn ac3_cut_job(path: PathBuf, units: Vec<TsUnit>) -> Mux {
    let stream = TsStream {
        pid: 0x1100,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units,
    };
    std::fs::write(&path, mpeg_ts(&[stream])).unwrap();
    let inside = PipedStart::InsideAFrame {
        first_packet_dropped: false,
    };

    starting(
        piped_job(path, MOVED_NANOS, &[0]),
        inside,
        Some((1536, 48_000)),
    )
}

/// The mux of stream 0 of the program stream at `path`, read as the plan
/// reads such a file
fn program_stream_job(path: PathBuf) -> Mux {
    let mut job = piped_job(path, MOVED_NANOS, &[0]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.input_options = vec!["-fflags".to_owned(), "+genpts".to_owned()];
    remuxing.clock = PipedClock::ProgramStream;

    job
}

/// Frames `from` on of `frames`, each at its count of `frame` from 0
fn at_their_count(frames: &[Vec<u8>], from: usize, frame: Duration) -> Vec<(Duration, Vec<u8>)> {
    let counted = frames.iter().enumerate().skip(from);

    counted
        .map(|(n, bytes)| (frame * n as u32, bytes.clone()))
        .collect()
}

/// Asserts that `written`, the packets of the output, are `frames` from
/// frame `from` on, each within a millisecond of its count of `samples` at
/// 48 kHz from 0. `cut_off` is how many bytes ahead of each frame the
/// output leaves out
fn assert_within_a_millisecond(
    written: &[(u64, Duration, Vec<u8>)],
    frames: &[Vec<u8>],
    (from, samples): (usize, u64),
    cut_off: usize,
) {
    assert_eq!(written.len(), frames.len() - from);
    let frames = frames.iter().enumerate().skip(from);
    for ((n, frame), (_, time, bytes)) in frames.zip(written) {
        let own = Duration::from_nanos(n as u64 * samples * 1_000_000_000 / 48_000);
        assert!(time.abs_diff(own) < PIPE_ROUNDS_BY, "frame {n} at {time:?}");
        assert!(*bytes == frame[cut_off..], "frame {n}");
    }
}

/// AC-3 cut 300 bytes into its first frame, in PES packets of 2000 bytes.
/// ffmpeg's stream has the second and the third frame a frame late. The
/// output has each whole frame at the stream's own time. The part of the
/// first frame is left out with a warning
#[test]
fn ac3_that_starts_inside_a_frame_goes_out_at_the_streams_own_times() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path(), 1);
    let units = cut_into_pes(&frames, AC3_FRAME_TICKS, (CUT, 2000));
    let job = ac3_cut_job(dir.path().join("in.ts"), units);

    let warnings = run(&job).unwrap();

    let left_out = AC3_FRAME_BYTES - CUT;
    let expected =
        format!("track 0: {left_out} bytes of the source hold no AC-3 frame, and are left out");
    assert_eq!(warnings, [expected]);
    assert_eq!(of_track(&job, 1), at_their_count(&frames, 1, AC3_FRAME));
}

/// AC-3 cut inside its first frame, in PES packets of 20,000 bytes, and of
/// 61 frames. Each of the 26 and the 61 whole frames that start in the
/// first packet is a frame late in ffmpeg's stream [measured]. The 61 last
/// 1.95 s, within the 2 s the read holds. The output has each at the
/// stream's own time
#[test]
fn a_late_run_of_up_to_2_s_of_ac3_goes_out_at_the_streams_own_times() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path(), 3);
    for chunk in [20_000, 61 * AC3_FRAME_BYTES] {
        let units = cut_into_pes(&frames, AC3_FRAME_TICKS, (CUT, chunk));
        let job = ac3_cut_job(dir.path().join(format!("in-{chunk}.ts")), units);

        run(&job).unwrap();

        let expected = at_their_count(&frames, 1, AC3_FRAME);
        assert!(of_track(&job, 1) == expected, "{chunk}");
    }
}

/// AC-3 cut inside its first frame, whose first PES packet of 400 bytes
/// holds no frame's start and so states no time. ffmpeg's stream has each
/// whole frame at its own time [measured], and so has the output
#[test]
fn ac3_whose_first_pes_packet_states_no_time_keeps_the_streams_times() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path(), 1);
    let units = cut_into_pes(&frames, AC3_FRAME_TICKS, (CUT, 400));
    assert_eq!(units[0].pts, None);
    let job = ac3_cut_job(dir.path().join("in.ts"), units);

    run(&job).unwrap();

    assert_eq!(of_track(&job, 1), at_their_count(&frames, 1, AC3_FRAME));
}

/// AC-3 cut inside its first frame, in PES packets of 66 frames. The 66
/// whole frames of the first packet last more than 2 s, and the read holds
/// no more than 2 s of a track. They keep ffmpeg's times, each a frame
/// late, and the frames after them their own
#[test]
fn a_late_run_of_more_than_2_s_keeps_ffmpegs_times() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path(), 3);
    let units = cut_into_pes(&frames, AC3_FRAME_TICKS, (CUT, 66 * AC3_FRAME_BYTES));
    let job = ac3_cut_job(dir.path().join("in.ts"), units);

    run(&job).unwrap();

    let late = (frames.iter().enumerate().skip(1).take(66))
        .map(|(n, bytes)| (AC3_FRAME * (n as u32 + 1), bytes.clone()));
    let expected: Vec<(Duration, Vec<u8>)> =
        late.chain(at_their_count(&frames, 67, AC3_FRAME)).collect();
    assert_eq!(of_track(&job, 1), expected);
}

/// AAC in ADTS cut halfway into its first frame, in PES packets of 2000
/// bytes. ffmpeg's filter drops the packet of the cut frame, so that its
/// Matroska muxer reads the configuration from a whole frame. ffmpeg's
/// stream has the frames of the first PES packet a frame late. The output
/// has each whole frame within a millisecond of the stream's own time,
/// since ffmpeg's stream counts in whole milliseconds. Each frame goes out
/// without its header of 7 bytes. The job warns of the part of a frame left
/// out
#[test]
fn aac_that_starts_inside_a_frame_goes_out_at_the_streams_own_times() {
    let dir = tempfile::tempdir().unwrap();
    let frames = adts_frames(dir.path());
    let cut = frames[0].len() / 2;
    let stream = TsStream {
        pid: 0x1100,
        stream_type: TS_ADTS_AAC,
        stream_id: TS_AUDIO_STREAM,
        language: None,
        units: cut_into_pes(&frames, AAC_FRAME_TICKS, (cut, 2000)),
    };
    let path = dir.path().join("in.ts");
    std::fs::write(&path, mpeg_ts(&[stream])).unwrap();
    let inside = PipedStart::InsideAFrame {
        first_packet_dropped: true,
    };
    let mut job = starting(piped_job(path, MOVED_NANOS, &[0]), inside, None);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.scratch = Some(dir.path().join("scratch.mkv"));
    remuxing.filters = vec![(0, DROPS_THE_FIRST_PACKET)];

    let warnings = run(&job).unwrap();

    let expected =
        "track 0: the source starts inside a frame, and that part of a frame is left out";
    assert_eq!(warnings, [expected]);
    assert_within_a_millisecond(&packets(&job), &frames, (1, 1024), 7);
}

/// AC-3 of a DVD's program stream cut inside its first frame, in PES
/// packets of 2000 bytes, as a DVD's packs hold it. ffmpeg's stream has
/// the whole frames of the first packet a frame late [measured]. The
/// output has each whole frame at the stream's own time
#[test]
fn a_program_streams_ac3_that_starts_inside_a_frame_goes_out_at_its_own_times() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path(), 1);
    let stream = PsStream {
        stream_id: PS_PRIVATE_STREAM_1,
        sub_stream: Some(DVD_AC3),
        units: cut_into_pes(&frames, AC3_FRAME_TICKS, (CUT, 2000)),
    };
    let path = dir.path().join("in.vob");
    std::fs::write(&path, mpeg_ps(&[stream])).unwrap();
    let inside = PipedStart::InsideAFrame {
        first_packet_dropped: false,
    };
    let job = starting(program_stream_job(path), inside, Some((1536, 48_000)));

    run(&job).unwrap();

    assert_eq!(of_track(&job, 1), at_their_count(&frames, 1, AC3_FRAME));
}

/// DTS of a DVD's program stream, a frame in each PES packet. Each frame
/// goes out at its time, with the bytes the stream has
#[test]
fn a_program_streams_dts_goes_out_at_its_times() {
    let dir = tempfile::tempdir().unwrap();
    let dts = std::fs::read(fixture(dir.path(), "tone.dts")).unwrap();
    let frames = frames_of_stream(&dts, dts_core_bytes);
    let units = (frames.iter().enumerate())
        .map(|(n, frame)| TsUnit::at(START + n as u64 * DTS_FRAME_TICKS, frame.clone()));
    let stream = PsStream {
        stream_id: PS_PRIVATE_STREAM_1,
        sub_stream: Some(DVD_DTS),
        units: units.collect(),
    };
    let path = dir.path().join("in.vob");
    std::fs::write(&path, mpeg_ps(&[stream])).unwrap();
    let job = starting(
        program_stream_job(path),
        PipedStart::AsTheFile,
        Some((512, 48_000)),
    );

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_within_a_millisecond(&packets(&job), &frames, (0, 512), 0);
}

/// TrueHD of a Blu-ray file cut at a packet of its stream, a unit in each
/// PES packet from unit 5. The first unit with a major sync is unit 16.
/// ffmpeg's stream has it at the time of unit 5, and the units after it at
/// their own times [measured, as on cuts of two discs]. The output has the
/// first unit a unit of 40 samples before the second, which is within a
/// millisecond of its own time, and each other unit at its own time. The
/// stream uncut keeps the times of ffmpeg's stream: each unit's own time in
/// whole milliseconds, a half away from 0
#[test]
fn the_first_truehd_unit_of_a_cut_goes_out_a_unit_before_the_second() {
    let dir = tempfile::tempdir().unwrap();
    let truehd = std::fs::read(fixture(dir.path(), "tone.thd")).unwrap();
    let units = frames_of_stream(&truehd, truehd_unit_bytes);
    let major_sync = |unit: &Vec<u8>| unit[4..8] == [0xF8, 0x72, 0x6F, 0xBA];
    assert!(major_sync(&units[0]) && major_sync(&units[16]));
    assert!(!(1..16).any(|n| major_sync(&units[n])));
    for (cut, first) in [(5, 16), (0, 0)] {
        let timed = units.iter().enumerate().skip(cut);
        let stream = TsStream {
            pid: 0x1100,
            stream_type: TS_TRUEHD,
            stream_id: TS_PRIVATE_STREAM_1,
            language: None,
            units: timed
                .map(|(n, unit)| TsUnit::at(START + n as u64 * TRUEHD_UNIT_TICKS, unit.clone()))
                .collect(),
        };
        let path = dir.path().join(format!("in-{cut}.m2ts"));
        std::fs::write(&path, hdmv_mpeg_ts(&[stream])).unwrap();
        let job = starting(
            piped_job(path, MOVED_NANOS, &[0]),
            PipedStart::TrueHdOfATransportStream,
            None,
        );

        run(&job).unwrap();

        let written = packets(&job);
        assert_within_a_millisecond(&written, &units, (first, 40), 0);
        let times: Vec<Duration> = written.iter().map(|(_, time, _)| *time).collect();
        // the output counts sound alone in ticks of its own, which make no
        // whole millisecond
        let tick = Duration::from_nanos(output(&job).info().timestamp_scale);
        let near = |time: Duration, at: Duration| time.abs_diff(at) < tick;
        if cut == 0 {
            for (n, time) in (0..).zip(&times) {
                let ticks = n * TRUEHD_UNIT_TICKS;
                let millis = (2 * ticks * 1000 + 90_000) / (2 * 90_000);
                assert!(
                    near(*time, Duration::from_millis(millis)),
                    "unit {n} at {time:?}"
                );
            }
        } else {
            let unit = Duration::from_nanos(40 * 1_000_000_000 / 48_000);
            assert!(near(times[0], times[1] - unit), "{times:?}");
        }
    }
}

/// The two frames of DTS-HD Master Audio of the fixture: each a core of
/// 2012 bytes, and an extension substream after it, whose sync word is
/// `64 58 20 25`
fn dts_hd_frames() -> Vec<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pianist/audio-0.bin");
    let stream = std::fs::read(path).unwrap();
    let frames = vec![stream[..2080].to_vec(), stream[2080..].to_vec()];
    for frame in &frames {
        assert_eq!(frame[..4], [0x7F, 0xFE, 0x80, 0x01]);
        assert_eq!(frame[2012..2016], [0x64, 0x58, 0x20, 0x25]);
    }

    frames
}

/// The transport stream of DTS-HD Master Audio `units`, each at its count
/// of DTS frames from `START`, written as `in.m2ts` in `dir`
fn dts_hd_stream(dir: &Path, units: &[Vec<u8>]) -> PathBuf {
    let timed = units.iter().enumerate();
    let stream = TsStream {
        pid: 0x1100,
        stream_type: TS_DTS_HD_MA,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: timed
            .map(|(n, unit)| TsUnit::at(START + n as u64 * DTS_FRAME_TICKS, unit.clone()))
            .collect(),
    };
    let path = dir.join("in.m2ts");
    std::fs::write(&path, hdmv_mpeg_ts(&[stream])).unwrap();

    path
}

/// DTS-HD Master Audio of a Blu-ray file cut at a packet of its stream,
/// whose first PES packet holds the extension substream of a frame alone.
/// The track's frames each hold a core. The extension substream is left
/// out with a warning: ffmpeg's decoder refuses it without its core
/// [measured]. Each frame after it goes out at its time
#[test]
fn an_extension_substream_without_its_core_is_left_out_of_dts_with_a_core() {
    let dir = tempfile::tempdir().unwrap();
    let frames = dts_hd_frames();
    let mut units: Vec<Vec<u8>> = (0..40).map(|n| frames[n % 2].clone()).collect();
    let lone = units[0][2012..].to_vec();
    units[0] = lone.clone();
    let path = dts_hd_stream(dir.path(), &units);
    let job = starting(
        piped_job(path, MOVED_NANOS, &[0]),
        PipedStart::AsTheFile,
        Some((512, 48_000)),
    );

    let warnings = run(&job).unwrap();

    let bytes = lone.len();
    let expected =
        format!("track 0: {bytes} bytes of the source hold no DTS frame, and are left out");
    assert_eq!(warnings, [expected]);
    assert_within_a_millisecond(&packets(&job), &units, (1, 512), 0);
}

/// DTS whose frames are extension substreams alone, as a Blu-ray's
/// secondary sound may be, has no core header for the probe to read. Each
/// of its packets goes out
#[test]
fn dts_of_extension_substreams_alone_keeps_each_packet() {
    let dir = tempfile::tempdir().unwrap();
    let extensions: Vec<Vec<u8>> = (dts_hd_frames().iter())
        .map(|frame| frame[2012..].to_vec())
        .collect();
    let units: Vec<Vec<u8>> = (0..20).map(|n| extensions[n % 2].clone()).collect();
    let path = dts_hd_stream(dir.path(), &units);
    let job = starting(
        piped_job(path, MOVED_NANOS, &[0]),
        PipedStart::AsTheFile,
        None,
    );

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let written: Vec<Vec<u8>> = (packets(&job).into_iter())
        .map(|(.., bytes)| bytes)
        .collect();
    assert!(written == units, "{} packets", written.len());
}

/// What a frame of AC-3 at 44.1 kHz lasts: 1536 samples
const AC3_FRAME_AT_44_1: Duration = Duration::from_nanos(1536 * 1_000_000_000 / 44_100);

/// The times at which the hold of a track that starts inside a frame gives
/// frames whose times in ffmpeg's stream are `times` in milliseconds. A
/// frame lasts `frame`. A packet that held no whole frame lay ahead of the
/// frame at each place of `left_out` at the time it names, in
/// milliseconds. A frame that comes once the times are known goes out as
/// ffmpeg's stream has it
fn late_run_given(frame: Duration, left_out: &[(usize, u64)], times: &[u64]) -> Vec<Duration> {
    let start = PipedStart::InsideAFrame {
        first_packet_dropped: false,
    };
    let mut held = HeldStart::of(start, Some(frame)).unwrap();
    let mut given = Vec::new();
    for (place, millis) in times.iter().enumerate() {
        for (at, left_out_ms) in left_out {
            if *at == place {
                held.left_out_at(Duration::from_millis(*left_out_ms));
            }
        }
        let time = Duration::from_millis(*millis);
        match held.holds() {
            true => held.take(&Packet::new(time, &[0x0B, 0x77])),
            false => given.push(time),
        }
        while let Some(time) = held.give(false).map(|packet| packet.time) {
            given.push(time);
        }
    }
    while let Some(time) = held.give(true).map(|packet| packet.time) {
        given.push(time);
    }

    given
}

/// The run of late frames ends at a frame of the time of the frame before
/// it. Each frame of the run takes the time ffmpeg gave the packet before
/// it, the first the time of the packet left out ahead of it [measured]
#[test]
fn each_late_frame_takes_the_time_of_the_packet_before_it() {
    let given = late_run_given(AC3_FRAME, &[(0, 1000)], &[1032, 1064, 1096, 1096, 1128]);

    assert_eq!(given, millis(&[1000, 1032, 1064, 1096, 1128]));
}

/// Frames of AC-3 at 44.1 kHz last no whole number of milliseconds, so
/// ffmpeg's stream may put the frame that ends a run a millisecond from the
/// frame before it. It ends the run all the same. A frame 35 ms after the
/// frame before it is one frame on
#[test]
fn a_frame_a_millisecond_from_the_frame_before_it_ends_a_late_run() {
    let given = late_run_given(AC3_FRAME_AT_44_1, &[(0, 1000)], &[1035, 1070, 1105, 1104]);

    assert_eq!(given, millis(&[1000, 1035, 1070, 1104]));
}

/// The first frame of a run takes the time of the packet left out ahead of
/// it. A packet left out between two frames of the run does not count
#[test]
fn a_packet_left_out_inside_a_late_run_gives_no_time() {
    let left_out = [(0, 1000), (1, 1050)];
    let given = late_run_given(AC3_FRAME, &left_out, &[1032, 1064, 1096, 1096]);

    assert_eq!(given, millis(&[1000, 1032, 1064, 1096]));
}

/// A frame that lies other than a frame after the frame before it ends the
/// hold. The frames keep ffmpeg's times, also where a frame of the time of
/// the frame before it follows
#[test]
fn a_gap_in_a_late_run_keeps_ffmpegs_times() {
    let given = late_run_given(AC3_FRAME, &[(0, 1000)], &[1032, 1064, 1500, 1500]);

    assert_eq!(given, millis(&[1032, 1064, 1500, 1500]));
}

/// A frame that lies more than a millisecond before the frame before it is
/// no repeat of that frame's time. It ends the hold, and the frames keep
/// ffmpeg's times
#[test]
fn a_frame_that_steps_back_ends_a_late_run_at_ffmpegs_times() {
    let given = late_run_given(AC3_FRAME, &[(0, 1000)], &[1032, 1064, 1096, 1094]);

    assert_eq!(given, millis(&[1032, 1064, 1096, 1094]));
}

/// Each of `values` milliseconds
fn millis(values: &[u64]) -> Vec<Duration> {
    values
        .iter()
        .map(|value| Duration::from_millis(*value))
        .collect()
}

/// AC-3 at 44.1 kHz cut 300 bytes into its first frame, in PES packets of
/// 2000 bytes, in a file of sound alone. Frame `n` starts at `START` + n ×
/// 1536 samples, to the nearest tick. ffmpeg's stream has the first whole
/// frame at the time of the packet of the cut frame, a frame later, in
/// whole milliseconds. The output has that frame at the packet's time: its
/// own time to the millisecond. Each other frame lies within a millisecond
/// of its own time
#[test]
fn the_first_late_frame_of_ac3_at_44_1_khz_takes_the_cut_packets_time() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=44100:duration=1";
    let args = [
        "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "ac3", "-b:a", "192k", "-f", "ac3",
    ];
    let bytes = std::fs::read(ffmpeg_to_file(dir.path(), "tone.ac3", &args)).unwrap();
    let frames = frames_of_stream(&bytes, ac3_frame_bytes_at_44_1);
    let mut starts = Vec::new();
    let mut at = 0;
    for frame in &frames {
        starts.push(at);
        at += frame.len();
    }
    let own_ticks = |n: u64| START + (2 * n * 1536 * 90_000 + 44_100) / (2 * 44_100);
    let mut units = Vec::new();
    let mut from = CUT;
    while from < bytes.len() {
        let to = (from + 2000).min(bytes.len());
        let first = starts
            .iter()
            .position(|start| *start >= from && *start < to);
        let pts = first.map(|first| own_ticks(first as u64));
        units.push(TsUnit {
            pts,
            dts: None,
            bytes: bytes[from..to].to_vec(),
        });
        from = to;
    }
    let job = ac3_cut_job(dir.path().join("in.ts"), units);
    let job = starting(
        job,
        PipedStart::InsideAFrame {
            first_packet_dropped: false,
        },
        Some((1536, 44_100)),
    );

    run(&job).unwrap();

    let written = packets(&job);
    assert_eq!(written.len(), frames.len() - 1);
    // the cut packet's time in ffmpeg's stream: whole milliseconds, a half
    // away from 0
    let cut_ticks = own_ticks(1) - START;
    let cut_millis = (2 * cut_ticks * 1000 + 90_000) / (2 * 90_000);
    let (_, first, _) = &written[0];
    // the output counts sound alone in ticks of its own
    let tick = Duration::from_nanos(output(&job).info().timestamp_scale);
    assert!(
        first.abs_diff(Duration::from_millis(cut_millis)) < tick,
        "{first:?}"
    );
    for (n, (_, time, bytes)) in (1..).zip(&written) {
        let own = Duration::from_nanos((own_ticks(n) - START) * 1_000_000_000 / 90_000);
        assert!(time.abs_diff(own) < PIPE_ROUNDS_BY, "frame {n} at {time:?}");
        assert!(*bytes == frames[n as usize], "frame {n}");
    }
}

/// A track of AC-3 cut inside its first frame whose sound ends inside the
/// first PES packet, beside a track of 3 s. No frame of the time of the
/// frame before it comes, so the cut track's frames keep ffmpeg's times.
/// They go out once the pipe's next packet lies 2 s past the first of
/// them, ahead of the other track's frames of 2.2 s on, and not at the
/// file's end
#[test]
fn frames_held_of_a_track_that_ends_go_out_2_s_after_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let long = ac3_frames(dir.path(), 3);
    let short = &long[..16];
    let cut = TsStream {
        pid: 0x1100,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: cut_into_pes(short, AC3_FRAME_TICKS, (CUT, 16 * AC3_FRAME_BYTES)),
    };
    let beside = TsStream {
        pid: 0x1101,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: (long.iter().enumerate())
            .map(|(n, frame)| TsUnit::at(START + n as u64 * AC3_FRAME_TICKS, frame.clone()))
            .collect(),
    };
    let path = dir.path().join("in.ts");
    std::fs::write(&path, mpeg_ts(&[cut, beside])).unwrap();
    let job = starting(
        piped_job(path, MOVED_NANOS, &[0, 1]),
        PipedStart::InsideAFrame {
            first_packet_dropped: false,
        },
        Some((1536, 48_000)),
    );

    run(&job).unwrap();

    let late = (short.iter().enumerate().skip(1))
        .map(|(n, bytes)| (AC3_FRAME * (n as u32 + 1), bytes.clone()));
    assert!(of_track(&job, 1).into_iter().eq(late));
    let order: Vec<(u64, Duration)> = (packets(&job).into_iter())
        .map(|(track, time, _)| (track, time))
        .collect();
    let last_held = order.iter().rposition(|(track, _)| *track == 1).unwrap();
    let (_, after) = order[last_held + 1];
    assert!(after < Duration::from_millis(2200), "{after:?}");
}

/// AC-3 cut inside its first frame, with 100 bytes that are no frame after
/// its second frame, in PES packets of 2000 bytes. The bytes are left out
/// with the part of the cut frame, and each whole frame goes out at the
/// stream's own time
#[test]
fn bytes_between_the_frames_held_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let frames = ac3_frames(dir.path(), 1);
    let mut glued = frames.clone();
    glued[1].extend([0x55; 100]);
    let units = cut_into_pes(&glued, AC3_FRAME_TICKS, (CUT, 2000));
    let job = ac3_cut_job(dir.path().join("in.ts"), units);

    let warnings = run(&job).unwrap();

    let left_out = AC3_FRAME_BYTES - CUT + 100;
    let expected =
        format!("track 0: {left_out} bytes of the source hold no AC-3 frame, and are left out");
    assert_eq!(warnings, [expected]);
    assert_eq!(of_track(&job, 1), at_their_count(&frames, 1, AC3_FRAME));
}
