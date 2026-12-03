//! AVI files that ffmpeg reads, written by the muxer: held against the
//! fixtures' own chunks and the frame rate they were made at

use std::path::Path;
use std::time::Duration;

use muxkit::id;

use super::piped_picture_tests::fixture_in;
use super::piped_tests::{packets, piped_job};
use super::tests::{output, run};
use crate::testing::{ffmpeg_to_file, nals};

/// What a frame lasts at the 25 frames a second each AVI here is made at
const FRAME: Duration = Duration::from_millis(40);

/// The NAL unit type of an IDR picture's slice (H.264, table 7-1)
const IDR_SLICE: u8 = 5;

/// The chunks of an AVI file's `movi` list, in the file's order: each
/// chunk's four-character code and its data. A chunk is its code, its size
/// in 32 bits little-endian and its data, padded to an even size. A list
/// is `LIST`, its size, its type and its chunks (the AVI RIFF file
/// reference, Microsoft)
fn movi_chunks(bytes: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
    let size_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    // the RIFF header: `RIFF`, its size and `AVI `
    let mut at = 12;
    while &bytes[at..at + 4] != b"LIST" || &bytes[at + 8..at + 12] != b"movi" {
        at += 8 + size_at(at + 4).next_multiple_of(2);
    }

    let end = at + 8 + size_at(at + 4);
    let mut chunks = Vec::new();
    at += 12;
    while at + 8 <= end {
        let code: [u8; 4] = bytes[at..at + 4].try_into().unwrap();
        let size = size_at(at + 4);
        chunks.push((code, bytes[at + 8..at + 8 + size].to_vec()));
        at += 8 + size.next_multiple_of(2);
    }

    chunks
}

/// The chunks of stream `stream` of `chunks`, whose codes are the stream's
/// number in two digits and `kind`: `dc` for a compressed picture, `wb` for
/// sound
fn of_stream(chunks: &[([u8; 4], Vec<u8>)], stream: u8, kind: &[u8; 2]) -> Vec<Vec<u8>> {
    let code = [b'0', b'0' + stream, kind[0], kind[1]];
    let own = chunks.iter().filter(|(of, _)| *of == code);

    own.map(|(_, data)| data.clone()).collect()
}

/// The NAL units of `frame`, a frame of a Matroska track of H.264, each
/// behind a length of four bytes (ISO/IEC 14496-15, 5.3.2)
fn by_length(frame: &[u8]) -> Vec<&[u8]> {
    let mut rest = frame;
    let mut units = Vec::new();
    while rest.len() >= 4 {
        let (length, after) = rest.split_at(4);
        let length = u32::from_be_bytes(length.try_into().unwrap()) as usize;
        units.push(&after[..length]);
        rest = &after[length..];
    }

    units
}

/// The fixture is an AVI of a second of H.264 without B frames, and MP3.
/// An AVI file times its frames by their place among the stream's chunks.
/// An empty chunk of the picture is a frame that is left out, and holds its
/// place. Each picture goes out at its chunk's place, with the NAL units
/// the chunk holds behind start codes. A picture with an IDR slice is a
/// keyframe. Each frame of MP3 goes out as its chunk holds it, 1152
/// samples at 44.1 kHz after the one before. MPEG audio states no
/// CodecPrivate
#[test]
fn an_avis_h264_and_mp3_go_out_at_their_chunks_places() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_in(dir.path(), "h264-mp3.avi");
    let chunks = movi_chunks(&std::fs::read(&path).unwrap());
    let job = piped_job(path, 0, &[0, 1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let out = packets(&job);
    let of_track = |number: u64| out.iter().filter(move |(of, ..)| *of == number);
    let pictures = of_stream(&chunks, 0, b"dc");
    let placed = pictures.iter().enumerate();
    let pictures: Vec<(Duration, &Vec<u8>)> = placed
        .filter(|(_, data)| !data.is_empty())
        .map(|(place, data)| (FRAME * place as u32, data))
        .collect();
    assert_eq!(of_track(1).count(), pictures.len());
    for ((_, time, frame), (at, chunk)) in of_track(1).zip(&pictures) {
        assert_eq!(time, at);
        assert_eq!(by_length(frame), nals(chunk), "{at:?}");
    }

    let sound = of_stream(&chunks, 1, b"wb");
    let heard: Vec<(Duration, Vec<u8>)> = (of_track(2))
        .map(|(_, time, bytes)| (*time, bytes.clone()))
        .collect();
    let at = |n: usize| Duration::from_millis((n as u64 * 1152 * 1000 + 22_050) / 44_100);
    let expected: Vec<(Duration, Vec<u8>)> = (sound.into_iter().enumerate())
        .map(|(n, frame)| (at(n), frame))
        .collect();
    assert!(heard == expected, "the sound differs");

    let mut file = output(&job);
    let [picture, mp3] = file.tracks() else {
        panic!("{} tracks", file.tracks().len());
    };
    assert_eq!(picture.child(id::CODEC_ID), Some(&b"V_MPEG4/ISO/AVC"[..]));
    assert_eq!(mp3.child(id::CODEC_ID), Some(&b"A_MPEG/L3"[..]));
    assert_eq!(mp3.codec_private(), None);
    let mut keyframes = Vec::new();
    while let Some((number, packet)) = file.next_packet().unwrap() {
        if number == 1 {
            keyframes.push(packet.keyframe);
        }
    }
    let idr = |chunk: &&Vec<u8>| nals(chunk).iter().any(|nal| nal[0] & 0x1F == IDR_SLICE);
    let keyed: Vec<bool> = pictures.iter().map(|(_, chunk)| idr(chunk)).collect();
    assert_eq!(keyframes, keyed);
}

/// An AVI of two seconds of MPEG-4 part 2 without B frames, and AC-3, that
/// the bundle's ffmpeg writes in `dir`
fn mpeg4_ac3_avi(dir: &Path) -> std::path::PathBuf {
    let picture = "testsrc2=size=64x48:rate=25:duration=2";
    let tone = "sine=frequency=440:sample_rate=48000:duration=2";
    ffmpeg_to_file(
        dir,
        "in.avi",
        &[
            "-f", "lavfi", "-i", picture, "-f", "lavfi", "-i", tone, "-c:v", "mpeg4", "-bf", "0",
            "-c:a", "ac3", "-b:a", "64k", "-ac", "1", "-f", "avi",
        ],
    )
}

/// Each MPEG-4 frame goes out as its chunk holds it, at its chunk's place,
/// and an I picture's frame is a keyframe. Each frame of AC-3 goes out as
/// its chunk holds it, 1536 samples at 48 kHz after the one before. The
/// picture is written in the CodecID Matroska has for it, where mkvmerge
/// writes a Video for Windows track
#[test]
fn an_avis_mpeg4_and_ac3_go_out_at_their_chunks_places() {
    let dir = tempfile::tempdir().unwrap();
    let path = mpeg4_ac3_avi(dir.path());
    let chunks = movi_chunks(&std::fs::read(&path).unwrap());
    let job = piped_job(path, 0, &[0, 1]);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let out = packets(&job);
    let of_track = |number: u64| -> Vec<(Duration, Vec<u8>)> {
        let own = out.iter().filter(|(of, ..)| *of == number);
        own.map(|(_, time, bytes)| (*time, bytes.clone())).collect()
    };
    let placed = |stream: u8, kind: &[u8; 2], lasts: Duration| -> Vec<(Duration, Vec<u8>)> {
        let chunks = of_stream(&chunks, stream, kind).into_iter().enumerate();
        chunks
            .filter(|(_, data)| !data.is_empty())
            .map(|(place, data)| (lasts * place as u32, data))
            .collect()
    };
    assert!(
        of_track(1) == placed(0, b"dc", FRAME),
        "the picture differs"
    );
    let ac3_frame = Duration::from_millis(32);
    assert!(
        of_track(2) == placed(1, b"wb", ac3_frame),
        "the sound differs"
    );

    let mut file = output(&job);
    let picture = &file.tracks()[0];
    assert_eq!(picture.child(id::CODEC_ID), Some(&b"V_MPEG4/ISO/ASP"[..]));
    let mut keyframes = Vec::new();
    while let Some((number, packet)) = file.next_packet().unwrap() {
        if number == 1 {
            keyframes.push(packet.keyframe);
        }
    }
    // a VOP's start code, then two bits of its vop_coding_type, 0 for an I
    // picture (ISO/IEC 14496-2, 6.2.5)
    let intra = |frame: &Vec<u8>| {
        let at = frame.windows(4).position(|code| code == [0, 0, 1, 0xB6]);
        at.is_some_and(|at| frame[at + 4] >> 6 == 0)
    };
    let pictures = placed(0, b"dc", FRAME);
    let keyed: Vec<bool> = pictures.iter().map(|(_, frame)| intra(frame)).collect();
    assert_eq!(keyframes, keyed);
}
