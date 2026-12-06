//! Transport streams and program streams whose sound starts inside a
//! frame, and a Blu-ray's LPCM of 24 and of 20 bits, written by hand and
//! taken through the probe, the plan and the mux. A PES packet states the
//! time of the first frame that starts in it, and no time where none does
//! (ISO/IEC 13818-1, 2.4.3.7). So each frame's own time is known

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::MatroskaFile;

use super::graph::anchor;
use super::{PipedTrackRefusal, Step, TrackRefusal, compile};
use crate::mux::{Mux, PipedStart, Source};
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, Track};
use crate::spec::{RemuxSpec, SpecError, TrackRef};
use crate::testing::{
    self, DVD_AC3, DVD_DTS, LPCM_5_1, PS_PRIVATE_STREAM_1, PsStream, TS_AC3, TS_ADTS_AAC,
    TS_AUDIO_STREAM, TS_LPCM, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TsStream, TsUnit,
    bluray_lpcm_payload, ffmpeg_to_file, hdmv_mpeg_ts, mpeg_ps, plan_context, probed,
};

/// The ticks of 90 kHz of the stream's clock at which the tests' streams
/// start
pub(super) const START: u64 = 10 * TS_TICKS_PER_SECOND;

/// The ticks of 90 kHz of a frame of AC-3 at 48 kHz: 1536 samples
pub(super) const AC3_FRAME_TICKS: u64 = 2880;

/// The ticks of 90 kHz of a frame of AAC at 48 kHz: 1024 samples
pub(super) const AAC_FRAME_TICKS: u64 = 1920;

/// The ticks of 90 kHz of a DTS frame of 512 samples at 48 kHz
pub(super) const DTS_FRAME_TICKS: u64 = 960;

/// The ticks of 90 kHz of a PES packet of a Blu-ray's LPCM of 240 samples
/// at 48 kHz, as a disc holds it
pub(super) const LPCM_PACKET_TICKS: u64 = 450;

/// `stream_type` of DTS in a program registered as `HDMV`, as ffmpeg reads
/// it (`libavformat/mpegts.c`)
pub(super) const TS_DTS: u8 = 0x82;

/// ffmpeg's stream counts in whole milliseconds
const PIPE_ROUNDS_BY: Duration = Duration::from_millis(1);

/// The frames of a second of a stereo tone that the bundle's ffmpeg
/// encodes with `codec_args` and writes with its muxer `format`. Each frame
/// is as long as `bytes_of` reads from its start
pub(super) fn encoded_frames(
    dir: &Path,
    codec_args: &[&str],
    format: &str,
    bytes_of: fn(&[u8]) -> usize,
) -> Vec<Vec<u8>> {
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let args = [
        &["-f", "lavfi", "-i", tone, "-ac", "2"][..],
        codec_args,
        &["-f", format],
    ]
    .concat();
    let bytes = std::fs::read(ffmpeg_to_file(dir, &format!("tone.{format}"), &args)).unwrap();
    let mut frames = Vec::new();
    let mut rest = &bytes[..];
    while !rest.is_empty() {
        let (frame, after) = rest.split_at(bytes_of(rest).clamp(1, rest.len()));
        frames.push(frame.to_vec());
        rest = after;
    }

    frames
}

/// The bytes of an AC-3 frame at 192 kb/s and 48 kHz (ATSC A/52, table
/// 5.18)
pub(super) fn ac3_frame_bytes(_: &[u8]) -> usize {
    768
}

/// The bytes of the ADTS frame `frame` starts with, as its header states
/// them (ISO/IEC 13818-7, 6.2)
pub(super) fn adts_frame_bytes(frame: &[u8]) -> usize {
    usize::from(frame[3] & 0x03) << 11 | usize::from(frame[4]) << 3 | usize::from(frame[5] >> 5)
}

/// The bytes of the DTS core `frame` starts with: its `FSIZE` + 1 (ETSI TS
/// 102 114)
fn dts_core_bytes(frame: &[u8]) -> usize {
    (usize::from(frame[5] & 0x03) << 12 | usize::from(frame[6]) << 4 | usize::from(frame[7] >> 4))
        + 1
}

/// The PES packets of `frames` from byte `cut` of the first frame on, each
/// `chunk` bytes of the frames end to end. Frame `n` starts at `START` + n
/// × `frame_ticks`. A packet states the time of the first frame that starts
/// in it, and no time where none does
pub(super) fn cut_into_pes(
    frames: &[Vec<u8>],
    frame_ticks: u64,
    (cut, chunk): (usize, usize),
) -> Vec<TsUnit> {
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

/// Each frame of `frames` in a PES packet of its own, at its count of
/// `frame_ticks` from `START`
pub(super) fn whole_frames(frames: &[Vec<u8>], frame_ticks: u64) -> Vec<TsUnit> {
    let timed = frames.iter().enumerate();

    timed
        .map(|(n, frame)| TsUnit::at(START + n as u64 * frame_ticks, frame.clone()))
        .collect()
}

/// The mux that the plan of the job that keeps every track of the file at
/// `input`, whose probe is `probe`, has. It writes `out.mkv` beside the file
fn planned(probe: &MediaInfo, input: &Path) -> Mux {
    let output = input.with_file_name("out.mkv");
    let spec = RemuxSpec::keeping_all(probe, input, output);
    let context = PlanContext {
        sources: vec![probe.clone()],
        ..plan_context(probe)
    };
    let graph = compile(&spec, &context, anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    mux.expect("the muxer writes the output")
}

/// Runs `mux`, and gives its warnings
fn run(mux: &Mux) -> Vec<String> {
    crate::mux::mux(
        mux,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap()
}

/// The packets of track `number` of the output of `mux`: each one's time
/// and bytes
fn written(mux: &Mux, number: u64) -> Vec<(Duration, Vec<u8>)> {
    let mut file = MatroskaFile::open(std::fs::File::open(&mux.output).unwrap()).unwrap();
    let mut out = Vec::new();
    while let Some((of, packet)) = file.next_packet().unwrap() {
        if of == number {
            let bytes = packet.frames.iter().collect::<Vec<_>>().concat();
            out.push((packet.time, bytes));
        }
    }

    out
}

/// Asserts that `written` is `frames` from frame `from` on, each within a
/// millisecond of its count of `samples` at 48 kHz from 0, without the
/// first `header` bytes of each frame. The output has `START` at
/// `start_nanos`
fn assert_at_their_own_times(
    written: &[(Duration, Vec<u8>)],
    frames: &[Vec<u8>],
    (from, samples): (usize, u64),
    (header, start_nanos): (usize, i64),
) {
    assert_eq!(written.len(), frames.len() - from);
    let frames = frames.iter().enumerate().skip(from);
    for ((n, frame), (time, bytes)) in frames.zip(written) {
        let own = i128::from(n as u64 * samples * 1_000_000_000 / 48_000) + i128::from(start_nanos);
        let off = (time.as_nanos() as i128 - own).unsigned_abs();
        assert!(off < PIPE_ROUNDS_BY.as_nanos(), "frame {n} at {time:?}");
        assert!(*bytes == frame[header..], "frame {n}");
    }
}

/// What the probe of the file at `path` read of the start of its sound
/// track at index `index`
fn starts_with_a_frame(probe: &MediaInfo, index: u32) -> Option<bool> {
    let sound = probe.tracks.iter().find_map(|track| match track {
        Track::Audio(audio) if audio.common.index == index => Some(audio),
        _ => None,
    });

    sound.unwrap().starts_with_a_frame
}

/// A transport stream of whole AC-3 from `START`, AC-3 cut 300 bytes into
/// its first frame, AAC cut halfway into its first frame, and DTS cut 300
/// bytes into its first frame, each in PES packets of 2000 bytes. The probe
/// finds no whole frame at the start of the cut AC-3 and AAC. It does not
/// count the bytes ahead of the DTS's first frame, as it does in a program
/// stream. The plan gives the cut AAC the filter that drops its first
/// packet, and tells the mux that the frames after each cut of AC-3 or AAC
/// lie a frame late in ffmpeg's stream. The output has each whole frame
/// within a millisecond of the stream's own time. The job warns of the
/// parts of frames of AC-3 and AAC it leaves out. ffmpeg's parser drops the
/// part of the DTS frame, and no warning names it
#[test]
fn a_transport_streams_sound_that_starts_inside_a_frame_goes_out_at_its_own_times() {
    let dir = tempfile::tempdir().unwrap();
    let ac3 = encoded_frames(
        dir.path(),
        &["-c:a", "ac3", "-b:a", "192k"],
        "ac3",
        ac3_frame_bytes,
    );
    let aac = encoded_frames(dir.path(), &["-c:a", "aac"], "adts", adts_frame_bytes);
    let dts = dts_frames();
    let stream = |pid, stream_type, stream_id, units| TsStream {
        pid,
        stream_type,
        stream_id,
        language: None,
        units,
    };
    let streams = [
        stream(
            0x1100,
            TS_AC3,
            TS_PRIVATE_STREAM_1,
            whole_frames(&ac3, AC3_FRAME_TICKS),
        ),
        stream(
            0x1101,
            TS_AC3,
            TS_PRIVATE_STREAM_1,
            cut_into_pes(&ac3, AC3_FRAME_TICKS, (300, 2000)),
        ),
        stream(
            0x1102,
            TS_ADTS_AAC,
            TS_AUDIO_STREAM,
            cut_into_pes(&aac, AAC_FRAME_TICKS, (aac[0].len() / 2, 2000)),
        ),
        stream(
            0x1103,
            TS_DTS,
            TS_PRIVATE_STREAM_1,
            cut_into_pes(&dts, DTS_FRAME_TICKS, (300, 2000)),
        ),
    ];
    let input = dir.path().join("in.m2ts");
    std::fs::write(&input, hdmv_mpeg_ts(&streams)).unwrap();
    let probe = probed(&input);
    assert_eq!(
        [0, 1, 2].map(|index| starts_with_a_frame(&probe, index)),
        [Some(true), Some(false), Some(false)]
    );
    let ahead = probe
        .audio(3)
        .and_then(|sound| sound.bytes_ahead_of_a_frame);
    assert_eq!(ahead, None);

    let mux = planned(&probe, &input);
    let Source::Remuxed(remuxing) = &mux.sources[0] else {
        panic!("{:?}", mux.sources[0]);
    };
    assert_eq!(remuxing.filters, [(2, r"noise=drop=eq(n\,0)")]);
    let starts: Vec<PipedStart> = remuxing.sound.iter().map(|sound| sound.start).collect();
    let inside = |first_packet_dropped| PipedStart::InsideAFrame {
        first_packet_dropped,
    };
    let as_the_file = PipedStart::AsTheFile;
    assert_eq!(
        starts,
        [as_the_file, inside(false), inside(true), as_the_file]
    );
    let warnings = run(&mux);

    assert_eq!(
        warnings,
        [
            "track 1: 468 bytes of the source hold no AC-3 frame, and are left out",
            "track 2: the source starts inside a frame, and that part of a frame is left out",
        ]
    );
    assert_at_their_own_times(&written(&mux, 1), &ac3, (0, 1536), (0, 0));
    assert_at_their_own_times(&written(&mux, 2), &ac3, (1, 1536), (0, 0));
    assert_at_their_own_times(&written(&mux, 3), &aac, (1, 1024), (7, 0));
    assert_at_their_own_times(&written(&mux, 4), &dts, (1, 512), (0, 0));
}

/// The probe reads the start of a transport stream's AAC alone. It reads
/// none of AAC in another kind of file
#[test]
fn the_probe_reads_no_start_of_aac_in_a_matroska_file() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let input = ffmpeg_to_file(
        dir.path(),
        "tone.mka",
        &["-f", "lavfi", "-i", tone, "-c:a", "aac", "-f", "matroska"],
    );

    let probe = probed(&input);

    assert_eq!(starts_with_a_frame(&probe, 0), None);
}

/// A DVD's program stream of DTS and of AC-3, each cut 300 bytes into its
/// first frame. The AC-3 lies in PES packets of 2000 bytes. The DTS lies in
/// PES packets of half the rest of its first frame, so its first packet
/// holds no frame's start. The plan carries both, and tells the mux that
/// the frames after the AC-3's cut lie a frame late in ffmpeg's stream.
/// The output starts with the DTS's first whole frame, and has each whole
/// frame within a millisecond of the stream's own time from there. The job
/// warns of the parts of frames it leaves out, those of DTS too, which
/// ffmpeg's parser drops
#[test]
fn a_program_streams_dts_and_ac3_that_starts_inside_a_frame_go_out_at_their_own_times() {
    let dir = tempfile::tempdir().unwrap();
    let ac3 = encoded_frames(
        dir.path(),
        &["-c:a", "ac3", "-b:a", "192k"],
        "ac3",
        ac3_frame_bytes,
    );
    let dts_frames = dts_frames();
    let dts_ahead = dts_frames[0].len() - 300;
    let streams = [
        PsStream {
            stream_id: PS_PRIVATE_STREAM_1,
            sub_stream: Some(DVD_DTS),
            units: cut_into_pes(&dts_frames, DTS_FRAME_TICKS, (300, dts_ahead / 2 + 1)),
        },
        PsStream {
            stream_id: PS_PRIVATE_STREAM_1,
            sub_stream: Some(DVD_AC3),
            units: cut_into_pes(&ac3, AC3_FRAME_TICKS, (300, 2000)),
        },
    ];
    let input = dir.path().join("in.vob");
    std::fs::write(&input, mpeg_ps(&streams)).unwrap();
    let probe = probed(&input);
    assert_eq!(probe.container.format.as_deref(), Some("mpeg"));

    let mux = planned(&probe, &input);
    let Source::Remuxed(remuxing) = &mux.sources[0] else {
        panic!("{:?}", mux.sources[0]);
    };
    let starts: Vec<(u64, PipedStart)> = (remuxing.sound.iter())
        .map(|sound| (sound.stream, sound.start))
        .collect();
    let index_of = |codec: &str| {
        let mut tracks = probe.tracks.iter().filter_map(Track::common);
        u64::from(tracks.find(|common| common.codec == codec).unwrap().index)
    };
    let inside = PipedStart::InsideAFrame {
        first_packet_dropped: false,
    };
    assert!(starts.contains(&(index_of("dts"), PipedStart::AsTheFile)));
    assert!(starts.contains(&(index_of("ac3"), inside)));
    let warnings = run(&mux);

    let number = |codec: &str| {
        let place = mux
            .tracks
            .iter()
            .position(|track| track.number == index_of(codec));
        place.unwrap() as u64 + 1
    };
    // the job names a track by its stream's index
    let mut expected = [
        (
            index_of("ac3"),
            "468 bytes of the source hold no AC-3 frame".to_owned(),
        ),
        (
            index_of("dts"),
            format!("{dts_ahead} bytes of the source hold no DTS frame"),
        ),
    ];
    expected.sort();
    let expected: Vec<String> = (expected.into_iter())
        .map(|(track, text)| format!("track {track}: {text}, and are left out"))
        .collect();
    assert_eq!(warnings, expected);
    // the file starts with the DTS's first whole frame, 960 ticks of 90 kHz
    // after `START`
    let start_nanos = -10_666_667;
    let dts_written = written(&mux, number("dts"));
    assert_at_their_own_times(&dts_written, &dts_frames, (1, 512), (0, start_nanos));
    let ac3_written = written(&mux, number("ac3"));
    assert_at_their_own_times(&ac3_written, &ac3, (1, 1536), (0, start_nanos));
}

/// The frames of the DTS fixture `tone.dts`: a core of 512 samples at 48
/// kHz each (`tests/fixtures/README.md`)
pub(super) fn dts_frames() -> Vec<Vec<u8>> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-sound/tone.dts");
    let dts = std::fs::read(fixture).unwrap();
    let mut frames = Vec::new();
    let mut rest = &dts[..];
    while !rest.is_empty() {
        let (frame, after) = rest.split_at(dts_core_bytes(rest).min(rest.len()));
        frames.push(frame.to_vec());
        rest = after;
    }

    frames
}

/// A second of a Blu-ray's LPCM of `bits` a sample and 5.1 channels, in
/// PES packets of 240 samples from `START`, written as `in.m2ts` in `dir`.
/// Sample `n` of a channel is `n` in its top bits
fn bluray_lpcm(dir: &Path, bits: u8) -> PathBuf {
    let units = (0..200).map(|n| {
        let samples = (n * 240, 240);
        let payload = bluray_lpcm_payload(LPCM_5_1, bits, samples, |_, n| (n as i32) << 8);
        TsUnit::at(START + n as u64 * LPCM_PACKET_TICKS, payload)
    });
    let lpcm = TsStream {
        pid: 0x1100,
        stream_type: TS_LPCM,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: units.collect(),
    };
    let input = dir.join("in.m2ts");
    std::fs::write(&input, hdmv_mpeg_ts(&[lpcm])).unwrap();

    input
}

/// ffmpeg decodes a Blu-ray's LPCM of 24 bits, and the plan writes it with
/// `pcm_s24le`: 3 bytes a sample
#[test]
fn bluray_lpcm_of_24_bits_goes_to_the_muxer_as_pcm_of_24_bits() {
    let dir = tempfile::tempdir().unwrap();
    let input = bluray_lpcm(dir.path(), 24);
    let probe = probed(&input);

    let mux = planned(&probe, &input);

    let Source::Remuxed(remuxing) = &mux.sources[0] else {
        panic!("{:?}", mux.sources[0]);
    };
    assert_eq!(remuxing.codecs, [(0, "pcm_s24le")]);
    run(&mux);
    let blocks = written(&mux, 1);
    assert_eq!(blocks.len(), 25);
    assert!(blocks.iter().all(|(_, bytes)| bytes.len() == 1920 * 6 * 3));
}

/// ffmpeg decodes no Blu-ray LPCM of 20 bits, and ffprobe gives such a
/// track no sample format, rate or channels [measured]. The probe reads the
/// bits from the first packet's header, and the job that keeps the track
/// is refused by the track's name. ffprobe gives a track of 16 bits no
/// bits of a sample, and of 24 bits 24 [measured]. The probe reads no
/// header of a track that ffmpeg decodes
#[test]
fn bluray_lpcm_of_20_bits_is_read_by_its_header_and_refused() {
    for (bits, read) in [(16, None), (24, Some(24))] {
        let dir = tempfile::tempdir().unwrap();
        let probe = probed(&bluray_lpcm(dir.path(), bits));
        assert_eq!(probe.audio(0).unwrap().bit_depth, read, "{bits}");
    }
    let dir = tempfile::tempdir().unwrap();
    let input = bluray_lpcm(dir.path(), 20);

    let probe = probed(&input);

    let audio = probe.audio(0).unwrap();
    assert_eq!(audio.common.codec, "pcm_bluray");
    assert_eq!(audio.bit_depth, Some(20));
    let spec = RemuxSpec::keeping_all(&probe, &input, dir.path().join("out.mkv"));
    let bits = Some(20);
    let refused = SpecError::TrackRefused {
        track: TrackRef::input(0),
        refusal: TrackRefusal::Piped(PipedTrackRefusal::BlurayLpcmUndecoded { bits }),
    };
    assert_eq!(spec.validate(&plan_context(&probe)), Err(vec![refused]));
}
