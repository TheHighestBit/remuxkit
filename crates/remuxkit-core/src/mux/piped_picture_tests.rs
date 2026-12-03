//! MPEG-2 pictures that ffmpeg reads from a program stream or a bare
//! stream, written by the muxer: held against the fixtures' own bytes, the
//! times their PES packets state, and the order and the fields their
//! pictures name

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::id;

use super::piped_tests::{packets, piped_job};
use super::tests::{output, run};
use super::{Mux, Source};
use crate::testing::{Element, block_group, cluster, matroska, track_entry};

/// The ticks of a second of a program stream's times
const TICKS_PER_SECOND: u64 = 90_000;

/// The ticks of 90 kHz that a frame at 25 frames a second lasts
const FRAME_TICKS: u64 = 3_600;

/// The ticks of 90 kHz that a frame of AC-3 at 48 kHz lasts: 1536 samples
const AC3_FRAME_TICKS: u64 = 2_880;

/// The ticks of 90 kHz that a frame of MPEG audio layer II at 48 kHz lasts:
/// 1152 samples
const MP2_FRAME_TICKS: u64 = 2_160;

/// The `stream_id` of the first video stream (ISO/IEC 13818-1, table 2-22)
const VIDEO_STREAM: u8 = 0xE0;

/// The `stream_id` of the first MPEG audio stream
const AUDIO_STREAM: u8 = 0xC0;

/// The `stream_id` of the first private stream, which carries AC-3 on a DVD
const PRIVATE_STREAM_1: u8 = 0xBD;

/// The start code of a picture (ISO/IEC 13818-2, table 6-1)
const PICTURE_START: u8 = 0x00;

/// The start code of a group of pictures
const GROUP_START: u8 = 0xB8;

/// The start code of an extension
const EXTENSION_START: u8 = 0xB5;

/// The extension_start_code_identifier of a picture coding extension
const PICTURE_CODING_EXTENSION: u8 = 8;

/// The picture_coding_type of an I picture (ISO/IEC 13818-2, table 6-12)
const I_PICTURE: u8 = 1;

/// `name`, a fixture of this folder, copied into `dir`. The mux writes its
/// output beside its input
pub(super) fn fixture_in(dir: &Path, name: &str) -> PathBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-pictures");
    let path = dir.join(name);
    std::fs::copy(fixtures.join(name), &path).unwrap();

    path
}

/// `job`, whose file ffmpeg reads with `options`
fn read_with(mut job: Mux, options: &[&str]) -> Mux {
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        panic!("{:?}", job.sources[0]);
    };
    remuxing.input_options = options.iter().map(|option| (*option).to_owned()).collect();

    job
}

/// A PES packet of a program stream: its stream, the time it states in
/// ticks of 90 kHz where it states one, and its payload
struct Pes {
    stream: u8,
    pts: Option<u64>,
    payload: Vec<u8>,
}

/// The 33 bits of a PTS, from the five bytes that hold them with their
/// markers (ISO/IEC 13818-1, 2.4.3.7)
fn pts_of(bytes: &[u8]) -> u64 {
    let high = u64::from((bytes[0] >> 1) & 0x07);
    let middle = u64::from(u16::from_be_bytes([bytes[1], bytes[2]]) >> 1);
    let low = u64::from(u16::from_be_bytes([bytes[3], bytes[4]]) >> 1);

    high << 30 | middle << 15 | low
}

/// The PES packets of an MPEG-2 program stream, in the file's order
/// (ISO/IEC 13818-1, 2.5.3). A pack header's stuffing length is the low
/// three bits of its 14th byte. The system header, the padding stream and
/// the second private stream have no PES header
fn pes_packets(bytes: &[u8]) -> Vec<Pes> {
    let mut packets = Vec::new();
    let mut at = 0;
    while at + 4 <= bytes.len() {
        assert_eq!(bytes[at..at + 3], [0, 0, 1], "a start code at {at}");
        let stream = bytes[at + 3];
        match stream {
            0xBA => at += 14 + usize::from(bytes[at + 13] & 0x07),
            0xB9 => at += 4,
            _ => {
                let length = usize::from(u16::from_be_bytes([bytes[at + 4], bytes[at + 5]]));
                let packet = &bytes[at + 6..at + 6 + length];
                at += 6 + length;
                if matches!(stream, 0xBB | 0xBE | 0xBF) {
                    continue;
                }

                let header_length = usize::from(packet[2]);
                let pts = (packet[1] & 0x80 != 0).then(|| pts_of(&packet[3..8]));
                packets.push(Pes {
                    stream,
                    pts,
                    payload: packet[3 + header_length..].to_vec(),
                });
            }
        }
    }

    packets
}

/// The payloads of `stream` end to end, and the time the first PES packet
/// of it states. A DVD's AC-3 follows four bytes of the first private
/// stream's own: its substream, its count of frames and a pointer
fn stream_of(packets: &[Pes], stream: u8) -> (Vec<u8>, u64) {
    let of_stream = packets.iter().filter(|pes| pes.stream == stream);
    let skipped = if stream == PRIVATE_STREAM_1 { 4 } else { 0 };
    let bytes: Vec<u8> = of_stream
        .clone()
        .flat_map(|pes| pes.payload[skipped..].to_vec())
        .collect();
    let first = of_stream.clone().find_map(|pes| pes.pts).unwrap();

    (bytes, first)
}

/// A picture of an MPEG-2 video stream, in the order it is decoded
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Picture {
    /// Where it is shown, in frames from the stream's first frame shown
    shown: u64,
    intra: bool,
    /// Whether it repeats its first field (ISO/IEC 13818-2, 6.3.10)
    repeats_a_field: bool,
}

/// Where each start code of `stream` lies, with the byte that names it
fn start_codes(stream: &[u8]) -> impl Iterator<Item = (usize, u8)> + '_ {
    let at = 0..stream.len().saturating_sub(3);

    at.filter(|at| stream[*at..*at + 3] == [0, 0, 1])
        .map(|at| (at, stream[at + 3]))
}

/// The pictures of `stream`, an MPEG-2 video stream. A group of pictures
/// counts its pictures in the order they are shown from 0, as each
/// picture's temporal_reference (ISO/IEC 13818-2, 6.3.9)
fn pictures(stream: &[u8]) -> Vec<Picture> {
    let mut pictures: Vec<Picture> = Vec::new();
    let (mut group_starts, mut in_group) = (0, 0);
    for (at, code) in start_codes(stream) {
        let body = &stream[at + 4..];
        match code {
            GROUP_START => {
                group_starts += in_group;
                in_group = 0;
            }
            PICTURE_START => {
                let temporal_reference = u64::from(body[0]) << 2 | u64::from(body[1] >> 6);
                pictures.push(Picture {
                    shown: group_starts + temporal_reference,
                    intra: (body[1] >> 3) & 0x07 == I_PICTURE,
                    repeats_a_field: false,
                });
                in_group += 1;
            }
            EXTENSION_START if body[0] >> 4 == PICTURE_CODING_EXTENSION => {
                let picture = pictures.last_mut().unwrap();
                picture.repeats_a_field = (body[3] >> 1) & 1 == 1;
            }
            _ => {}
        }
    }

    pictures
}

/// `ticks` of 90 kHz in whole milliseconds, to the nearest, as ffmpeg's
/// stream has them
fn millis(ticks: u64) -> Duration {
    Duration::from_millis((ticks * 1000 + TICKS_PER_SECOND / 2) / TICKS_PER_SECOND)
}

/// The mux of fixture `name`, a program stream of a picture at 25 frames a
/// second with B pictures and of the sound `sounds`, each its `stream_id`
/// and the ticks its frames last. The job moves the file to start with its
/// earliest stream, which is one of sound. Each block holds one picture,
/// which goes out at the time it is shown. That time is its place in the
/// order its groups of pictures give, from the time of the first picture's
/// PES packet. Each frame of sound goes out at the time its first PES
/// packet states, one frame after the other. Every byte of each stream goes
/// out
fn program_stream_goes_out_at_its_times(name: &str, sounds: &[(u8, u64)]) {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_in(dir.path(), name);
    let pes = pes_packets(&std::fs::read(&path).unwrap());
    let (picture, picture_starts) = stream_of(&pes, VIDEO_STREAM);
    let sound: Vec<(Vec<u8>, u64)> = (sounds.iter())
        .map(|(stream, _)| stream_of(&pes, *stream))
        .collect();
    let moved = millis(sound.iter().map(|(_, starts)| *starts).min().unwrap());
    let streams: Vec<u64> = (0..=sounds.len() as u64).collect();
    let job = piped_job(path, -(moved.as_nanos() as i64), &streams);
    let job = read_with(job, &["-fflags", "+genpts"]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let out = packets(&job);
    let of = |number: u64| out.iter().filter(move |(of, ..)| *of == number);
    let frames: Vec<u8> = of(1).flat_map(|(.., bytes)| bytes.clone()).collect();
    assert!(frames == picture, "the picture's bytes differ");
    let shown = pictures(&picture);
    assert_eq!(of(1).count(), shown.len());
    for ((_, time, bytes), picture) in of(1).zip(&shown) {
        let at = millis(picture_starts + picture.shown * FRAME_TICKS) - moved;
        assert_eq!(*time, at, "{picture:?}");
        let held = start_codes(bytes).filter(|(_, code)| *code == PICTURE_START);
        assert_eq!(held.count(), 1, "{picture:?}");
    }

    let numbered = (2u64..).zip(sound.iter().zip(sounds));
    for (number, ((bytes, starts), (_, lasts))) in numbered {
        let heard: Vec<u8> = of(number).flat_map(|(.., bytes)| bytes.clone()).collect();
        assert!(&heard == bytes, "the bytes of track {number} differ");
        let times: Vec<Duration> = of(number).map(|(_, time, _)| *time).collect();
        let at = |n: usize| millis(starts + n as u64 * lasts) - moved;
        assert_eq!(times, (0..times.len()).map(at).collect::<Vec<_>>());
    }
}

/// The fixture is a VOB of a second of MPEG-2, AC-3 and MPEG audio layer
/// II. Its sound starts 210 ms ahead of its picture
#[test]
fn the_mpeg2_picture_and_the_sound_of_a_program_stream_go_out_at_their_times() {
    let sounds = [
        (PRIVATE_STREAM_1, AC3_FRAME_TICKS),
        (AUDIO_STREAM, MP2_FRAME_TICKS),
    ];
    program_stream_goes_out_at_its_times("program-stream.vob", &sounds);
}

/// The fixture is a program stream of a second of MPEG-1 and MPEG audio
/// layer II. Its sound starts 10 ms ahead of its picture
#[test]
fn the_mpeg1_picture_and_the_sound_of_a_program_stream_go_out_at_their_times() {
    program_stream_goes_out_at_its_times("mpeg1-mp2.mpg", &[(AUDIO_STREAM, MP2_FRAME_TICKS)]);
}

/// The keyframes of the program stream's picture are its I pictures. Its
/// entry says MPEG-2, holds the stream's sequence header, and lasts a frame
/// of the 25 frames a second the header names
#[test]
fn a_program_streams_picture_is_keyed_by_its_i_pictures_and_lasts_its_rate() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_in(dir.path(), "program-stream.vob");
    let pes = pes_packets(&std::fs::read(&path).unwrap());
    let shown = pictures(&stream_of(&pes, VIDEO_STREAM).0);
    let job = read_with(piped_job(path, 0, &[0]), &["-fflags", "+genpts"]);

    run(&job).unwrap();

    let mut file = output(&job);
    let entry = &file.tracks()[0];
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_MPEG2"[..]));
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
    assert!(entry.codec_private().unwrap().starts_with(&[0, 0, 1, 0xB3]));
    let mut keyframes = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        keyframes.push(packet.keyframe);
    }
    let intra: Vec<bool> = shown.iter().map(|picture| picture.intra).collect();
    assert_eq!(keyframes, intra);
}

/// The fixture is a bare MPEG-2 stream of 13 frames of film whose sequence
/// header names 30000/1001 frames a second, flagged for 3:2 pulldown. A
/// picture that repeats its first field lasts three fields, 50 ms, and one
/// that does not lasts two, a frame. The output's DefaultDuration is a
/// frame of that rate, cut to the nanosecond, as mkvmerge writes it. A
/// block states its duration where it is not a frame [measured, mkvmerge
/// v100]. ffmpeg's stream states 40 ms, its rate for any bare stream, and a
/// duration in each of its blocks
#[test]
fn a_bare_mpeg2_stream_with_pulldown_flags_lasts_a_frame_of_its_rate() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_in(dir.path(), "pulldown.m2v");
    let stream = std::fs::read(&path).unwrap();
    let job = read_with(piped_job(path, 0, &[0]), &["-fflags", "+genpts"]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut file = output(&job);
    let frame = Duration::from_nanos(1_000_000_000 * 1001 / 30_000);
    assert_eq!(file.tracks()[0].default_duration(), Some(frame));
    let mut stated = Vec::new();
    let mut bytes = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        stated.push(packet.keep_duration.then_some(packet.duration).flatten());
        bytes.extend(packet.frames.iter().flatten().copied());
    }
    assert!(bytes == stream, "the stream's bytes differ");
    let three_fields = Some(Duration::from_millis(50));
    let by_fields: Vec<Option<Duration>> = (pictures(&stream).iter())
        .map(|picture| picture.repeats_a_field.then_some(three_fields).flatten())
        .collect();
    assert_eq!(stated, by_fields);
}

/// The frames of `stream`, an MPEG-2 video stream, each with the headers
/// ahead of its picture. A frame starts at a sequence header, a group of
/// pictures or a picture that follows a picture's data
fn frames_of(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut after_a_picture = true;
    for (at, code) in start_codes(stream) {
        if !matches!(code, 0xB3 | GROUP_START | PICTURE_START) {
            continue;
        }
        if after_a_picture {
            starts.push(at);
        }
        after_a_picture = code == PICTURE_START;
    }
    let ends = starts.iter().skip(1).copied().chain([stream.len()]);

    starts
        .iter()
        .zip(ends)
        .map(|(start, end)| &stream[*start..end])
        .collect()
}

/// The pictures of `pulldown.m2v` in a Matroska file, whose entry states a
/// DefaultDuration of 40 ms, as ffmpeg states it of any bare stream. The
/// block of a picture of three fields states 50 ms, and the other blocks
/// state none. ffmpeg keeps such a file's DefaultDuration and leaves out
/// the duration of each block that lasts it [measured, ffmpeg n8.1]. The
/// output's DefaultDuration is a frame of the rate the sequence header
/// names. A block that states no duration lasts it, and one of three fields
/// still states 50 ms
#[test]
fn a_block_that_lasts_ffmpegs_default_duration_lasts_the_one_the_output_states() {
    let dir = tempfile::tempdir().unwrap();
    let stream = std::fs::read(fixture_in(dir.path(), "pulldown.m2v")).unwrap();
    let frames = frames_of(&stream);
    let shown = pictures(&stream);
    assert_eq!(frames.len(), shown.len());
    // the sequence header and its extension
    let headers = start_codes(&stream).find(|(_, code)| *code == GROUP_START);
    let codec_private = &stream[..headers.unwrap().0];
    let entry = track_entry(
        1,
        1,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEG2".to_vec()),
            Element::Data(id::CODEC_PRIVATE, codec_private.to_vec()),
            Element::uint(id::DEFAULT_DURATION, 40_000_000),
            Element::Master(
                id::VIDEO,
                vec![
                    Element::uint(id::PIXEL_WIDTH, 64),
                    Element::uint(id::PIXEL_HEIGHT, 48),
                ],
            ),
        ],
    );
    let blocks = frames.iter().zip(&shown).map(|(frame, picture)| {
        let mut rest = Vec::new();
        if picture.repeats_a_field {
            rest.push(Element::uint(id::BLOCK_DURATION, 50));
        }
        if !picture.intra {
            rest.push(Element::Data(id::REFERENCE_BLOCK, vec![0xD8]));
        }
        block_group(1, 40 * picture.shown as i16, frame, rest)
    });
    let info = Element::Master(
        id::INFO,
        vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
    );
    let tracks = Element::Master(id::TRACKS, vec![entry]);
    let path = dir.path().join("in.mkv");
    std::fs::write(
        &path,
        matroska(vec![info, tracks, cluster(0, blocks.collect())]),
    )
    .unwrap();
    let job = piped_job(path, 0, &[0]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut file = output(&job);
    let frame = Duration::from_nanos(1_000_000_000 * 1001 / 30_000);
    assert_eq!(file.tracks()[0].default_duration(), Some(frame));
    let mut stated = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        stated.push(packet.keep_duration.then_some(packet.duration).flatten());
    }
    let three_fields = Some(Duration::from_millis(50));
    let by_fields: Vec<Option<Duration>> = (shown.iter())
        .map(|picture| picture.repeats_a_field.then_some(three_fields).flatten())
        .collect();
    assert_eq!(stated, by_fields);
}
