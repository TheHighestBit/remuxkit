//! Files of sound alone that ffmpeg reads, written by the muxer: each frame
//! at its count of frames from 0, and each track's entry with the
//! DefaultDuration mkvmerge states. The frame lengths are the codecs' own,
//! worked out from their specifications and the fixtures' rates
//! (`tests/fixtures/README.md`, "Piped sound")

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::{TrackEntry, id};

use super::piped::{AskedOfPipe, PipedFile};
use super::piped_tests::piped_job;
use super::tests::{film, job, kept, output, run};
use super::{Mux, MuxError, MuxedTrack, PipedSound, Source};
use crate::probe::FirstFrame;
use crate::spec::TrackSync;
use crate::testing::{self, TsStream, TsUnit, ffmpeg_to_file, hdmv_mpeg_ts, run_tool};
use crate::watched::Watch;

/// The nanoseconds of a second
const NANOS: u128 = 1_000_000_000;

/// `stream_type` of E-AC-3, DTS and TrueHD in a program registered as
/// `HDMV`, as ffmpeg reads them (`libavformat/mpegts.c`)
const TS_EAC3: u8 = 0x84;
const TS_DTS: u8 = 0x82;
const TS_TRUEHD: u8 = 0x83;

/// `stream_id` of the first private stream (ISO/IEC 13818-1, table 2-22)
const PRIVATE_STREAM_1: u8 = 0xBD;

/// The fixture `name` of `tests/fixtures/piped-sound`, copied into `dir`
pub(super) fn fixture(dir: &Path, name: &str) -> PathBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-sound");
    let path = dir.join(name);
    std::fs::copy(fixtures.join(name), &path).unwrap();

    path
}

/// The header of a first frame of `samples` at `rate`
pub(super) fn frames_of(samples: u32, rate: u32) -> Option<FirstFrame> {
    Some(FirstFrame {
        samples,
        rate,
        source_bits: None,
    })
}

/// The mux of the stream at index 0 of the file at `path`, a file of sound
/// alone, whose first frame the probe read as `first_frame`
pub(super) fn sound_alone_job(path: PathBuf, first_frame: Option<FirstFrame>) -> Mux {
    let mut job = piped_job(path, 0, &[0]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.sound = vec![PipedSound {
        stream: 0,
        first_frame,
        counted: true,
    }];

    job
}

/// A packet of the output: its time, its bytes, and how long it lasts
pub(super) struct OutPacket {
    pub(super) time: Duration,
    pub(super) bytes: Vec<u8>,
    pub(super) duration: Option<Duration>,
}

/// The output of `job`: the entry of its first track, its TimestampScale,
/// and each packet of the track
pub(super) fn written(job: &Mux) -> (TrackEntry, u64, Vec<OutPacket>) {
    let mut file = output(job);
    let entry = file.tracks()[0].clone();
    let scale = file.info().timestamp_scale;
    let mut packets = Vec::new();
    while let Some((number, packet)) = file.next_packet().unwrap() {
        if number == 1 {
            packets.push(OutPacket {
                time: packet.time,
                bytes: packet.frames.iter().collect::<Vec<_>>().concat(),
                duration: packet.duration,
            });
        }
    }

    (entry, scale, packets)
}

/// Where frame `n` of `samples` at `rate` starts, in nanoseconds
fn start_of(n: usize, samples: u64, rate: u64) -> u128 {
    n as u128 * u128::from(samples) * NANOS / u128::from(rate)
}

/// Asserts that packet `n` of `packets` lies at `n` frames of `samples` at
/// `rate`, from `from`, to the tick of the output's `scale`. A block's time
/// is a count of ticks of the TimestampScale (RFC 9559, 11.1)
pub(super) fn assert_counted(
    packets: &[OutPacket],
    samples: u64,
    rate: u64,
    scale: u64,
    from: Duration,
) {
    for (n, packet) in packets.iter().enumerate() {
        let counted = from.as_nanos() + start_of(n, samples, rate);
        let off = packet.time.as_nanos().abs_diff(counted);
        assert!(
            off <= u128::from(scale / 2),
            "frame {n} of {samples} at {rate} Hz lies at {:?}, {off} ns from its count",
            packet.time
        );
    }
}

/// The value of the child `child` of the Audio master of `entry`
fn of_audio(entry: &TrackEntry, child: id::Id) -> Option<u64> {
    let audio = children(entry.child(id::AUDIO)?).unwrap();
    let field = audio.iter().find(|field| field.header.id == child)?;

    read_uint(field.data).ok()
}

/// The md5 of the samples the linked ffmpeg decodes from the first sound
/// track of `file`, up to the `samples` of each channel where it is given
fn decoded_md5(file: &Path, samples: Option<u32>) -> String {
    let file = file.to_string_lossy();
    let trim = samples.map(|samples| format!("atrim=end_sample={samples}"));
    let mut args = vec!["-v", "error", "-i", &file, "-map", "0:a:0"];
    if let Some(trim) = &trim {
        args.extend(["-af", trim]);
    }
    args.extend(["-f", "md5", "-"]);

    run_tool(&testing::ffmpeg(), &args).0
}

/// A second of a tone at `rate` that the linked ffmpeg encodes with
/// `codec_args`, written by its muxer `format` into `name` in `dir`
pub(super) fn encoded_tone(
    dir: &Path,
    name: &str,
    rate: u32,
    codec_args: &[&str],
    format: &str,
) -> PathBuf {
    let tone = format!("sine=frequency=440:sample_rate={rate}:duration=1");
    let args = [
        &["-f", "lavfi", "-i", &tone, "-ac", "2"][..],
        codec_args,
        &["-f", format],
    ];

    ffmpeg_to_file(dir, name, &args.concat())
}

/// The bit rates of AC-3 in kbit/s by `frmsizecod` / 2 (ATSC A/52, table
/// 5.18)
const AC3_KBPS: [usize; 19] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
];

/// The bit rates of MPEG-1 audio in kbit/s by the header's bit rate index,
/// of Layer II and of Layer III (ISO/IEC 11172-3)
const MPEG1_LAYER_2_KBPS: [usize; 15] = [
    0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
];
const MPEG1_LAYER_3_KBPS: [usize; 15] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];

/// The bytes of the frame that a stream starts with, as its header states
/// them
pub(super) type FrameBytes = fn(&[u8]) -> usize;

/// The bytes of the AC-3 or E-AC-3 frame at 48 kHz that `frame` starts
/// with (ATSC A/52). An AC-3 frame, of a `bsid` up to 10, takes 2 words of
/// 16 bits for each kbit/s its `frmsizecod` names. An E-AC-3 frame states
/// its words less one in the 11 bits after its sync word and stream type
pub(super) fn ac3_frame_bytes(frame: &[u8]) -> usize {
    assert_eq!(frame[4] >> 6, 0, "fscod of 48 kHz");
    match frame[5] >> 3 {
        0..=10 => 4 * AC3_KBPS[usize::from(frame[4] & 0x3F) / 2],
        _ => 2 * ((usize::from(frame[2] & 0x07) << 8 | usize::from(frame[3])) + 1),
    }
}

/// The bytes of the DTS core that `frame` starts with: its `FSIZE` + 1,
/// which it states in 14 bits from bit 46 (ETSI TS 102 114)
pub(super) fn dts_core_bytes(frame: &[u8]) -> usize {
    let fsize = usize::from(frame[5] & 0x03) << 12
        | usize::from(frame[6]) << 4
        | usize::from(frame[7] >> 4);

    fsize + 1
}

/// The bytes of the TrueHD or MLP access unit that `unit` starts with: the
/// words of 16 bits that the low 12 bits of its first two bytes state
/// (Dolby's MLP format)
pub(super) fn truehd_unit_bytes(unit: &[u8]) -> usize {
    2 * usize::from(u16::from_be_bytes([unit[0], unit[1]]) & 0x0FFF)
}

/// The bytes of the frame of MPEG-1 audio of Layer II or III at 44.1 kHz
/// that `frame` starts with: 144 × its bit rate / 44,100, cut down, and
/// one more where its padding bit is set (ISO/IEC 11172-3)
pub(super) fn mpeg1_frame_bytes(frame: &[u8]) -> usize {
    assert_eq!(frame[1] & 0xF8, 0xF8, "the sync and MPEG-1");
    assert_eq!(frame[2] & 0x0C, 0, "44.1 kHz");
    let kbps = match (frame[1] >> 1) & 0x03 {
        2 => MPEG1_LAYER_2_KBPS,
        1 => MPEG1_LAYER_3_KBPS,
        layer => panic!("layer bits {layer}"),
    };
    let bits = kbps[usize::from(frame[2] >> 4)] * 1000;

    144 * bits / 44_100 + usize::from((frame[2] >> 1) & 0x01)
}

/// A bare stream goes out frame by frame: each block is one frame of the
/// file, as the codec's header states its length. Frame `n` lies at `n`
/// frames from 0.
///
/// An AC-3 frame holds 1536 samples (ATSC A/52), and so does an E-AC-3
/// frame of six blocks, which the encoder writes. The DTS fixture's core
/// header states 16 blocks of 32 samples at 48 kHz (ETSI TS 102 114). A
/// TrueHD and an MLP frame hold 40 samples at 48 kHz.
///
/// mkvmerge states one frame as the DefaultDuration of AC-3, E-AC-3 and
/// DTS, the last to the nearest nanosecond: 512 / 48000 s is 10,666,666.7
/// ns. It states none for TrueHD and MLP [measured]. It states the bits of
/// a sample that a DTS core states. It leaves FlagLacing at its default,
/// where ffmpeg states 0 [measured]
#[test]
fn the_frames_of_a_bare_stream_go_out_whole_each_at_its_count_of_frames() {
    let dir = tempfile::tempdir().unwrap();
    let ac3 = encoded_tone(dir.path(), "tone.ac3", 48_000, &["-c:a", "ac3"], "ac3");
    let eac3 = encoded_tone(dir.path(), "tone.eac3", 48_000, &["-c:a", "eac3"], "eac3");
    let dts_frame = Some(FirstFrame {
        source_bits: Some(20),
        ..frames_of(512, 48_000).unwrap()
    });
    let cases = [
        (
            ac3,
            None,
            1536,
            Some(32_000_000),
            ac3_frame_bytes as FrameBytes,
        ),
        (
            eac3,
            frames_of(1536, 48_000),
            1536,
            Some(32_000_000),
            ac3_frame_bytes,
        ),
        (
            fixture(dir.path(), "tone.dts"),
            dts_frame,
            512,
            Some(10_666_667),
            dts_core_bytes,
        ),
        (
            fixture(dir.path(), "tone.thd"),
            None,
            40,
            None,
            truehd_unit_bytes,
        ),
        (
            fixture(dir.path(), "tone.mlp"),
            None,
            40,
            None,
            truehd_unit_bytes,
        ),
    ];

    for (path, first_frame, samples, default_duration, frame_bytes) in cases {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(&path).unwrap();
        let frames = frames_of_stream(&bytes, frame_bytes);
        assert_eq!(frames.concat(), bytes, "{name}: the file is its frames");
        let job = sound_alone_job(path, first_frame);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{name}");

        let (entry, scale, packets) = written(&job);
        assert!(packets.len() > 20, "{name}: {} packets", packets.len());
        assert_frames(&packets, &frames, &name);
        assert_counted(&packets, samples, 48_000, scale, Duration::ZERO);
        let stated = entry
            .default_duration()
            .map(|lasts| lasts.as_nanos() as u64);
        assert_eq!(stated, default_duration, "{name}");
        let bits = of_audio(&entry, id::BIT_DEPTH);
        let dts = name.ends_with(".dts");
        assert_eq!(bits, dts.then_some(20), "{name}");
        assert_eq!(entry.child(id::FLAG_LACING), None, "{name}");
    }
}

/// Asserts that each of `packets` is one of `frames`, in their order, and
/// that no frame is missing
pub(super) fn assert_frames(packets: &[OutPacket], frames: &[Vec<u8>], name: &str) {
    let sizes = |blocks: &mut dyn Iterator<Item = usize>| blocks.collect::<Vec<usize>>();
    assert_eq!(
        sizes(&mut packets.iter().map(|packet| packet.bytes.len())),
        sizes(&mut frames.iter().map(Vec::len)),
        "{name}: the blocks' sizes"
    );
    for (n, (packet, frame)) in packets.iter().zip(frames).enumerate() {
        assert!(packet.bytes == *frame, "{name}: block {n} is not frame {n}");
    }
}

/// The time the read of a pipe gives of its next packet is the time of the
/// packet it gives next. The mux merges its readers by the one, and writes
/// the other
#[test]
fn a_piped_read_times_its_next_packet_at_the_packets_count() {
    let dir = tempfile::tempdir().unwrap();
    let job = sound_alone_job(fixture(dir.path(), "tone.dts"), frames_of(512, 48_000));
    let Source::Remuxed(remuxing) = &job.sources[0] else {
        unreachable!();
    };
    let asked = [AskedOfPipe {
        stream: 0,
        label: "0",
    }];
    let cancel = AtomicBool::new(false);
    let mut progress = |_: f32| {};
    let watch = Watch::new(&cancel, 0, &mut progress);
    let mut file = PipedFile::open(&testing::ffmpeg(), remuxing, &asked, 0, &watch).unwrap();

    let mut frames = 0;
    while let Some(time) = file.next_time().unwrap() {
        let (_, packet) = file.next_packet().unwrap().unwrap();
        assert_eq!(time, packet.time, "{frames}");
        let counted = start_of(frames, 512, 48_000);
        assert_eq!(packet.time.as_nanos(), counted, "{frames}");
        frames += 1;
    }
    assert_eq!(frames, 47);
}

/// ffmpeg times a bare AC-3 file in ticks of 90 kHz, and cuts a frame of
/// 1536 samples at 44.1 kHz, 3134.69 ticks, down to 3134. Its times drift
/// from the frames' count by more than a millisecond within three seconds
/// [measured]. The read fails, as for a file of changing frame length. The
/// plan leaves such a file to mkvmerge
#[test]
fn ffmpegs_times_of_ac3_at_44_1_khz_drift_from_the_frames_count() {
    let dir = tempfile::tempdir().unwrap();
    let tone = "sine=frequency=440:sample_rate=44100:duration=3";
    let path = ffmpeg_to_file(
        dir.path(),
        "tone.ac3",
        &[
            "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "ac3", "-f", "ac3",
        ],
    );
    let job = sound_alone_job(path, frames_of(1536, 44_100));

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(
                reason.contains("frames do not follow its frame length"),
                "{reason}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// A file with a container of its own goes out with the samples it
/// decodes to, frame by frame, each frame at its count of frames.
///
/// The frame lengths are the codecs' own, at the fixtures' rates. MPEG-1
/// audio of Layer II and Layer III holds 1152 samples a frame (ISO/IEC
/// 11172-3). Layer III at the rates of MPEG-2 holds 576 (ISO/IEC 13818-3).
/// A TTA frame lasts 256/245 s: 25,078 samples at 24 kHz, to the
/// nearest, of 25,077.55. The ALAC fixture's config states frames of 4096
/// samples, and the WavPack fixture's first block states 4000. The linked
/// ffmpeg's FLAC encoder writes blocks of 4608 samples at 44.1 kHz
/// [measured].
///
/// mkvmerge states one frame as the DefaultDuration, cut down to a
/// nanosecond: 26,122,448 ns for 1152 samples at 44.1 kHz, and for 576 at
/// 22.05 kHz. For TTA it
/// states 256/245 s, to the nearest nanosecond. It states none for ALAC
/// [measured].
///
/// A mono track's entry states no Channels, nor a SamplingFrequency of 8
/// kHz, as mkvmerge writes it. Each is the element's default (RFC 9559,
/// 5.1.4.1.29.1 and 5.1.4.1.29.3)
#[test]
fn the_frames_of_a_file_of_sound_alone_decode_as_its_own_each_at_its_count_of_frames() {
    let dir = tempfile::tempdir().unwrap();
    let flac = encoded_tone(dir.path(), "tone.flac", 44_100, &["-c:a", "flac"], "flac");
    let mp3 = fixture(dir.path(), "tone.mp3");
    let mp3_22050 = fixture(dir.path(), "tone-22050.mp3");
    let mp2 = fixture(dir.path(), "tone.mp2");
    let tta = fixture(dir.path(), "tone.tta");
    let alac = fixture(dir.path(), "tone.caf");
    let wavpack = fixture(dir.path(), "tone.wv");
    let cases = [
        (mp3, None, 1152, 44_100, Some(26_122_448)),
        (mp3_22050, None, 576, 22_050, Some(26_122_448)),
        (mp2, None, 1152, 44_100, Some(26_122_448)),
        (tta, None, 25_078, 24_000, Some(1_044_897_959)),
        (alac, None, 4096, 44_100, None),
        (
            wavpack,
            frames_of(4000, 44_100),
            4000,
            44_100,
            Some(90_702_947),
        ),
        (flac, None, 4608, 44_100, Some(104_489_795)),
    ];

    for (path, first_frame, samples, rate, default_duration) in cases {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let job = sound_alone_job(path.clone(), first_frame);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{name}");

        let (entry, scale, packets) = written(&job);
        assert!(packets.len() >= 3, "{name}: {} packets", packets.len());
        assert_counted(&packets, samples, rate, scale, Duration::ZERO);
        // each fixture is mono, and the FLAC file is stereo
        let channels = of_audio(&entry, id::CHANNELS);
        assert_eq!(channels, name.ends_with(".flac").then_some(2), "{name}");
        let stated = entry
            .default_duration()
            .map(|lasts| lasts.as_nanos() as u64);
        assert_eq!(stated, default_duration, "{name}");
        // ffmpeg decodes a TTA track of Matroska to the samples that the
        // Segment's Duration holds. The Duration counts in ticks of 41,665
        // ns, and holds 72,001 samples, in mkvmerge's file too [measured]
        let samples = name.ends_with(".tta").then_some(72_000);
        let decoded = decoded_md5(&job.output, samples);
        assert_eq!(decoded, decoded_md5(&path, samples), "{name}");
    }
}

/// mkvmerge gives a FLAC or a WavPack frame the length it states itself,
/// the last one too. A second at 44.1 kHz ends with a FLAC frame of 44100 -
/// 9 × 4608 = 2628 samples, 59,591,836 ns cut down to a nanosecond, and
/// with a WavPack block of 44100 - 11 × 4000 = 100 samples, 2,267,574 ns to
/// the nearest [measured].
///
/// mkvmerge gives the last TTA frame what is left of the samples the
/// file's header states, after the frames before it at 256/245 s each. The
/// fixture's 72,000 samples at 24 kHz end with 72000 - 2 × 24000 × 256 /
/// 245 = 21,844.90 samples, 910,204,082 ns to the nearest
/// (`src/input/r_tta.cpp`)
#[test]
fn the_last_frame_of_flac_wavpack_and_tta_lasts_as_mkvmerge_counts_it() {
    let dir = tempfile::tempdir().unwrap();
    let flac = encoded_tone(dir.path(), "tone.flac", 44_100, &["-c:a", "flac"], "flac");
    let wavpack = fixture(dir.path(), "tone.wv");
    let tta = fixture(dir.path(), "tone.tta");

    for (path, first_frame, lasts) in [
        (flac, None, 59_591_836),
        (wavpack, frames_of(4000, 44_100), 2_267_574),
        (tta, None, 910_204_082),
    ] {
        let job = sound_alone_job(path, first_frame);
        run(&job).unwrap();

        let (_, scale, packets) = written(&job);
        let last = packets.last().unwrap().duration.unwrap();
        assert!(
            last.as_nanos().abs_diff(lasts) <= u128::from(scale / 2),
            "{last:?}"
        );
    }
}

/// A WAV file of `samples` samples of each of `channels` channels of
/// `bits` bits at `rate`, written by hand (Microsoft's RIFF WAVE format).
/// The bytes of its samples count up from 0
fn wav(path: &Path, rate: u32, channels: u16, bits: u16, samples: u32) -> Vec<u8> {
    let block_align = channels * bits / 8;
    let data: Vec<u8> = (0..samples * u32::from(block_align))
        .map(|n| n as u8)
        .collect();
    let mut format = Vec::new();
    format.extend(1u16.to_le_bytes());
    format.extend(channels.to_le_bytes());
    format.extend(rate.to_le_bytes());
    format.extend((rate * u32::from(block_align)).to_le_bytes());
    format.extend(block_align.to_le_bytes());
    format.extend(bits.to_le_bytes());
    let chunk = |id: &[u8], body: &[u8]| [id, &(body.len() as u32).to_le_bytes(), body].concat();
    let body = [
        &b"WAVE"[..],
        &chunk(b"fmt ", &format),
        &chunk(b"data", &data),
    ]
    .concat();
    std::fs::write(path, chunk(b"RIFF", &body)).unwrap();

    data
}

/// mkvmerge writes PCM in blocks of 40 ms counted from the track's start,
/// whatever packets its source gives it, and the last block holds what is
/// left (`src/output/p_pcm.cpp`). It states 40 ms as the DefaultDuration.
/// The blocks end to end are the WAV file's samples.
///
/// 44,541 samples at 44.1 kHz are 25 blocks of 1764 samples and one of
/// 441, which lasts 10 ms. 48,500 samples at 48 kHz are 25 blocks of 1920
/// samples and one of 500, which lasts 10,416,666 ns cut down to a
/// nanosecond
#[test]
fn a_wav_files_pcm_goes_out_in_blocks_of_40_ms_counted_from_its_start() {
    let dir = tempfile::tempdir().unwrap();
    for (rate, channels, bits, samples, block, last) in [
        (44_100, 2, 16, 44_541, 1764, 10_000_000),
        (48_000, 1, 24, 48_500, 1920, 10_416_666),
    ] {
        let path = dir.path().join(format!("in-{bits}.wav"));
        let data = wav(&path, rate, channels, bits, samples);
        let job = sound_alone_job(path, None);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{bits}");

        let (entry, scale, packets) = written(&job);
        assert_eq!(packets.len(), 26, "{bits}");
        let block_bytes = block * usize::from(channels * bits / 8);
        let whole = &packets[..25];
        assert!(whole.iter().all(|packet| packet.bytes.len() == block_bytes));
        let given: Vec<u8> = packets
            .iter()
            .flat_map(|packet| packet.bytes.clone())
            .collect();
        assert!(
            given == data,
            "{bits}: the blocks are not the file's samples"
        );
        assert_counted(&packets, block as u64, rate.into(), scale, Duration::ZERO);
        let last_lasts = packets[25].duration.unwrap().as_nanos();
        assert!(last_lasts.abs_diff(last) <= u128::from(scale / 2), "{bits}");
        assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
        assert_eq!(of_audio(&entry, id::BIT_DEPTH), Some(bits.into()));
        assert_eq!(entry.child(id::CODEC_ID), Some(&b"A_PCM/INT/LIT"[..]));
    }
}

/// A file of sound alone is never moved: carried beside a film, its first
/// frame lies at 0, and a sync moves it by as much as the sync says. Its
/// frames lie at their count of DTS frames of 512 samples at 48 kHz from
/// there
#[test]
fn a_file_of_sound_alone_beside_a_film_starts_at_0_or_where_its_sync_puts_it() {
    let dir = tempfile::tempdir().unwrap();
    let dts = fixture(dir.path(), "tone.dts");
    for shift_ms in [None, Some(200)] {
        let mut job = job(dir.path(), &film(Vec::new()));
        let Source::Remuxed(extra) = sound_alone_job(dts.clone(), frames_of(512, 48_000))
            .sources
            .remove(0)
        else {
            unreachable!();
        };
        job.sources.push(Source::Remuxed(extra));
        job.tracks = vec![
            kept(1, 101),
            MuxedTrack {
                source: 1,
                sync: shift_ms.map(|shift_ms| TrackSync {
                    shift_ms,
                    stretch: None,
                }),
                ..super::piped_tests::piped_track(1, 0)
            },
        ];

        run(&job).unwrap();

        let mut file = output(&job);
        let scale = file.info().timestamp_scale;
        let mut of_extra = Vec::new();
        while let Some((number, packet)) = file.next_packet().unwrap() {
            if number == 2 {
                of_extra.push(OutPacket {
                    time: packet.time,
                    bytes: Vec::new(),
                    duration: None,
                });
            }
        }
        assert_eq!(of_extra.len(), 47, "{shift_ms:?}");
        let from = Duration::from_millis(shift_ms.unwrap_or(0) as u64);
        assert_counted(&of_extra, 512, 48_000, scale, from);
    }
}

/// An AC-3 file whose frames turn from 48 kHz to 32 kHz halfway: each
/// frame after the turn lasts 48 ms, where the first frame says 32 ms. The
/// file does not follow its frame length, and the job fails
#[test]
fn a_file_whose_frames_change_length_fails() {
    let dir = tempfile::tempdir().unwrap();
    let at_48 = encoded_tone(dir.path(), "48.ac3", 48_000, &["-c:a", "ac3"], "ac3");
    let at_32 = encoded_tone(dir.path(), "32.ac3", 32_000, &["-c:a", "ac3"], "ac3");
    let path = dir.path().join("in.ac3");
    let turning = [std::fs::read(at_48).unwrap(), std::fs::read(at_32).unwrap()].concat();
    std::fs::write(&path, turning).unwrap();
    let job = sound_alone_job(path, frames_of(1536, 48_000));

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(
                reason.contains("frames do not follow its frame length"),
                "{reason}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// The frames of the bare stream `stream`, each as long as `bytes_of`
/// reads from its start
pub(super) fn frames_of_stream(stream: &[u8], bytes_of: impl Fn(&[u8]) -> usize) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut rest = stream;
    while rest.len() > 8 {
        let (frame, after) = rest.split_at(bytes_of(rest).clamp(1, rest.len()));
        frames.push(frame.to_vec());
        rest = after;
    }

    frames
}

/// A stream of `frames` on `pid` of `stream_type`, a frame each `ticks` of
/// 90 kHz from 10 s
fn ts_stream(pid: u16, stream_type: u8, frames: &[Vec<u8>], ticks: u64) -> TsStream {
    let start = 10 * 90_000;
    let units = frames.iter().enumerate();

    TsStream {
        pid,
        stream_type,
        stream_id: PRIVATE_STREAM_1,
        language: None,
        units: units
            .map(|(n, frame)| TsUnit::at(start + n as u64 * ticks, frame.clone()))
            .collect(),
    }
}

/// The sound of a transport stream keeps the stream's times, and its entry
/// states the DefaultDuration mkvmerge states: one E-AC-3 frame of 1536
/// samples at 48 kHz, one DTS frame of 512 samples to the nearest
/// nanosecond, and none for TrueHD [measured]. A DTS entry states the bits
/// of a sample its core states. A DTS frame lasts 960 ticks of 90 kHz, and
/// the stream has its second frame at 10.667 ms, which ffmpeg's stream
/// rounds to 11 ms
#[test]
fn the_sound_of_a_transport_stream_states_the_default_duration_mkvmerge_states() {
    let dir = tempfile::tempdir().unwrap();
    let eac3 = encoded_tone(dir.path(), "tone.eac3", 48_000, &["-c:a", "eac3"], "eac3");
    let eac3 = frames_of_stream(&std::fs::read(eac3).unwrap(), ac3_frame_bytes);
    let dts = std::fs::read(fixture(dir.path(), "tone.dts")).unwrap();
    let dts = frames_of_stream(&dts, dts_core_bytes);
    let truehd = std::fs::read(fixture(dir.path(), "tone.thd")).unwrap();
    let units = frames_of_stream(&truehd, truehd_unit_bytes);
    let path = dir.path().join("in.ts");
    let streams = [
        ts_stream(0x1100, TS_EAC3, &eac3, 2880),
        ts_stream(0x1101, TS_DTS, &dts, 960),
        ts_stream(0x1102, TS_TRUEHD, &units, 75),
    ];
    std::fs::write(&path, hdmv_mpeg_ts(&streams)).unwrap();
    let mut job = piped_job(path, -10_000_000_000, &[0, 1, 2]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    let dts_frame = Some(FirstFrame {
        source_bits: Some(16),
        ..frames_of(512, 48_000).unwrap()
    });
    remuxing.sound = [(0, frames_of(1536, 48_000)), (1, dts_frame), (2, None)]
        .map(|(stream, first_frame)| PipedSound {
            stream,
            first_frame,
            counted: false,
        })
        .to_vec();

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut file = output(&job);
    let lasts = |entry: &TrackEntry| entry.default_duration().map(|lasts| lasts.as_nanos());
    let stated: Vec<Option<u128>> = file.tracks().iter().map(lasts).collect();
    assert_eq!(stated, [Some(32_000_000), Some(10_666_667), None]);
    assert_eq!(of_audio(&file.tracks()[1], id::BIT_DEPTH), Some(16));
    let mut of_dts = Vec::new();
    while let Some((number, packet)) = file.next_packet().unwrap() {
        if number == 2 {
            of_dts.push(packet.time);
        }
    }
    let to_the_millisecond = |time: &Duration| (time.as_nanos() + 500_000) / 1_000_000;
    let millis: Vec<u128> = of_dts.iter().take(3).map(to_the_millisecond).collect();
    assert_eq!(millis, [0, 11, 21]);
}

/// The types of a FLAC header's metadata blocks after its marker, each
/// with whether it is marked last (the FLAC format, "Metadata block
/// header")
fn metadata_blocks(header: &[u8]) -> Vec<(u8, bool, Vec<u8>)> {
    let mut blocks = Vec::new();
    let mut rest = &header[4..];
    while rest.len() >= 4 {
        let length = u32::from_be_bytes([0, rest[1], rest[2], rest[3]]) as usize;
        blocks.push((
            rest[0] & 0x7F,
            rest[0] & 0x80 != 0,
            rest[4..4 + length].to_vec(),
        ));
        if rest[0] & 0x80 != 0 {
            break;
        }
        rest = &rest[4 + length..];
    }

    blocks
}

/// mkvmerge's CodecPrivate of a FLAC file holds the file's metadata blocks
/// but PADDING (type 1) and PICTURE (type 6), the last of them marked last
/// (`src/input/r_flac.cpp`). ffmpeg's flac muxer writes a STREAMINFO, a
/// picture, the comments and PADDING [measured]
#[test]
fn a_flac_files_codec_private_holds_its_metadata_blocks_but_padding_and_pictures() {
    let dir = tempfile::tempdir().unwrap();
    let picture = ffmpeg_to_file(
        dir.path(),
        "cover.png",
        &[
            "-f",
            "lavfi",
            "-i",
            "color=size=16x16",
            "-frames:v",
            "1",
            "-f",
            "image2",
        ],
    );
    let picture = picture.to_string_lossy().into_owned();
    let tone = "sine=frequency=440:sample_rate=44100:duration=1";
    let path = ffmpeg_to_file(
        dir.path(),
        "in.flac",
        &[
            "-f",
            "lavfi",
            "-i",
            tone,
            "-i",
            &picture,
            "-map",
            "0",
            "-map",
            "1",
            "-c:a",
            "flac",
            "-c:v",
            "png",
            "-disposition:v",
            "attached_pic",
            "-metadata",
            "artist=A band",
            "-f",
            "flac",
        ],
    );
    let in_file = metadata_blocks(&std::fs::read(&path).unwrap());
    let types: Vec<u8> = in_file.iter().map(|(kind, ..)| *kind).collect();
    assert_eq!(types, [0, 6, 4, 1], "the file's blocks");
    let job = sound_alone_job(path, None);

    run(&job).unwrap();

    let (entry, ..) = written(&job);
    let private = entry.codec_private().unwrap();
    assert!(private.starts_with(b"fLaC"));
    let kept = metadata_blocks(private);
    let expected = [
        (0, false, in_file[0].2.clone()),
        (4, true, in_file[2].2.clone()),
    ];
    assert_eq!(kept, expected);
}

/// A FLAC file whose STREAMINFO states a rate of 0 fails by name. ffmpeg
/// times its frames in ticks of 90 kHz, as if each frame's samples were
/// ticks, and puts frames of 104 ms 51 ms apart [measured]. mkvmerge
/// crashes on such a file [measured]
#[test]
fn a_flac_file_whose_streaminfo_states_a_rate_of_0_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = encoded_tone(dir.path(), "tone.flac", 44_100, &["-c:a", "flac"], "flac");
    let mut file = std::fs::read(&path).unwrap();
    // the marker, the STREAMINFO's header, and its block and frame sizes.
    // The rate takes the 20 bits that follow (the FLAC format, STREAMINFO)
    file[18] = 0;
    file[19] = 0;
    file[20] &= 0x0F;
    std::fs::write(&path, file).unwrap();
    let job = sound_alone_job(path, None);

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.contains("sample rate of 0"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// mkvmerge rounds a WavPack block's start and its length to the nearest
/// nanosecond, and states the DefaultDuration cut down
/// (`src/output/p_wavpack.cpp`).
///
/// The fixture's blocks hold 15,384 samples at 22.05 kHz: 697,687,074.83
/// ns. The output's tick lasts 45,350 ns, a little under one sample. To the
/// nearest nanosecond, 697,687,075 ns is 15,384.5 ticks, which rounds to
/// 15,385. Cut down, 697,687,074 ns would be 15,384 ticks. mkvmerge's file
/// has the second block at 15,385 ticks, and each whole block lasting
/// 15,385 ticks [measured]
#[test]
fn a_wavpack_blocks_start_and_length_round_to_the_nearest_nanosecond() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), "tone-22050.wv");
    let job = sound_alone_job(path, frames_of(15_384, 22_050));

    run(&job).unwrap();

    let (entry, scale, packets) = written(&job);
    assert_eq!(scale, 45_350);
    let ticks = |time: Duration| time.as_nanos() / u128::from(scale);
    assert_eq!(packets.len(), 3);
    assert_eq!(ticks(packets[1].time), 15_385);
    for packet in &packets[..2] {
        assert_eq!(packet.duration.map(ticks), Some(15_385));
    }
    let stated = entry.default_duration();
    assert_eq!(stated, Some(Duration::from_nanos(697_687_074)));
}
