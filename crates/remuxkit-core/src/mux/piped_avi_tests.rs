//! AVI files that ffmpeg reads, written by the muxer: held against the
//! fixtures' own chunks, the frame rate they were made at, and mkvmerge's
//! file of an AVI's picture of Video for Windows

use std::path::Path;
use std::time::Duration;

use muxkit::id;

use super::piped_picture_tests::fixture_in;
use super::piped_tests::{packets, piped_job};
use super::tests::{output, run};
use super::{AviPicture, Mux, MuxError, PipedClock, Source};
use crate::testing::{
    AviChunk, AviHead, AviStream, avi, avi_with, bitmap_info_header, ffmpeg_to_file, nals,
    riff_chunk,
};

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
    let job = avi_job(path, &[0, 1], AviPicture::H264);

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

/// The four-character code of an AVI's picture chunks of stream 0
const PICTURE_CHUNKS: [u8; 4] = *b"00dc";

/// The start code of a VOP of MPEG-4 part 2. The two bits after it are its
/// vop_coding_type, 0 for an I-VOP (ISO/IEC 14496-2, 6.2.5)
const VOP_START: [u8; 4] = [0, 0, 1, 0xB6];

/// What a frame lasts at 30000/1001 frames a second, to the nearest
/// nanosecond: 33,366,666.67 ns
const NTSC_FRAME_NANOS: u64 = 33_366_667;

/// An AVI of two seconds of MPEG-4 part 2 and AC-3 that the bundle's
/// ffmpeg writes in `dir`, at `rate` frames a second. The picture has B
/// pictures where `b_frames` is more than 0, an I picture every `group`
/// frames, and its codec's own header ahead of its first picture
fn mpeg4_ac3_avi(dir: &Path, rate: &str, b_frames: u32, group: u32) -> std::path::PathBuf {
    let picture = format!("testsrc2=size=64x48:rate={rate}:duration=2");
    let tone = "sine=frequency=440:sample_rate=48000:duration=2";
    let (b_frames, group) = (b_frames.to_string(), group.to_string());
    ffmpeg_to_file(
        dir,
        "in.avi",
        &[
            "-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i", tone, "-c:v", "mpeg4", "-bf",
            &b_frames, "-g", &group, "-c:a", "ac3", "-b:a", "64k", "-ac", "1", "-f", "avi",
        ],
    )
}

/// The data of each `strh` and `strf` of an AVI file, in the order of its
/// stream lists. A list is `LIST`, its size, its type and its chunks
fn stream_headers(bytes: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let size_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let mut found = Vec::new();
    let mut header = Vec::new();
    // the RIFF header, then the header list's head
    let mut at = 24;
    let end = 20 + size_at(16);
    while at + 8 <= end {
        let code = &bytes[at..at + 4];
        let size = size_at(at + 4);
        match code {
            b"LIST" => {
                at += 12;
                continue;
            }
            b"strh" => header = bytes[at + 8..at + 8 + size].to_vec(),
            b"strf" => found.push((header.clone(), bytes[at + 8..at + 8 + size].to_vec())),
            _ => {}
        }
        at += 8 + size.next_multiple_of(2);
    }

    found
}

/// Whether the index of an AVI file flags each chunk of `code` a keyframe
/// (AVIIF_KEYFRAME). Each entry of `idx1` is its chunk's code, its flags,
/// its offset and its size
fn index_keyframes(bytes: &[u8], code: [u8; 4]) -> Vec<bool> {
    let at = bytes.windows(4).rposition(|four| four == b"idx1").unwrap();
    let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
    let entries = bytes[at + 8..at + 8 + size].chunks(16);
    let own = entries.filter(|entry| entry[..4] == code);

    own.map(|entry| entry[4] & 0x10 != 0).collect()
}

/// Whether `vop`, a chunk of MPEG-4 part 2, holds an I-VOP
fn is_an_i_vop(vop: &[u8]) -> bool {
    let at = vop.windows(4).position(|code| code == VOP_START);

    at.is_some_and(|at| vop[at + 4] >> 6 == 0)
}

/// The mux of `streams` of the AVI file at `path`, whose stream 0 is a
/// picture of `picture`, read as the plan reads it: ffmpeg takes each
/// chunk's place as its packet's time
pub(super) fn avi_job(path: std::path::PathBuf, streams: &[u64], picture: AviPicture) -> Mux {
    let mut job = piped_job(path, 0, streams);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.clock = PipedClock::Own;
    remuxing.filters = vec![(0, "setts=pts=DTS")];
    remuxing.avi_pictures = vec![(0, picture)];

    job
}

/// Each block of track `number` of the output: its time, its duration,
/// whether it is a keyframe, and its bytes. A block that states no duration
/// lasts the track's DefaultDuration
pub(super) fn blocks_of(
    job: &Mux,
    number: u64,
) -> Vec<(Duration, Option<Duration>, bool, Vec<u8>)> {
    let mut file = output(job);
    let mut blocks = Vec::new();
    while let Some((of, packet)) = file.next_packet().unwrap() {
        if of == number {
            let bytes = packet.frames.iter().collect::<Vec<_>>().concat();
            blocks.push((packet.time, packet.duration, packet.keyframe, bytes));
        }
    }

    blocks
}

/// mkvmerge writes an AVI's MPEG-4 part 2 as Video for Windows: each chunk
/// that is not empty as one block, B pictures and all, at its place among
/// the picture's chunks. A frame whose first VOP is an I-VOP that is coded
/// is a keyframe, as the index flags it. The entry's CodecPrivate is the
/// stream's format with a biSize of 40, and its DefaultDuration a frame of
/// the stream's rate [measured, mkvmerge v100].
/// The AC-3 goes out frame for frame, each 1536 samples at 48 kHz after the
/// one before, and its empty chunks are left out
#[test]
fn an_avis_mpeg4_with_b_pictures_goes_out_as_video_for_windows_at_its_chunks_places() {
    let dir = tempfile::tempdir().unwrap();
    let path = mpeg4_ac3_avi(dir.path(), "25", 2, 12);
    let bytes = std::fs::read(&path).unwrap();
    let chunks = movi_chunks(&bytes);
    let job = avi_job(path, &[0, 1], AviPicture::VideoForWindows);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let pictures = of_stream(&chunks, 0, b"dc");
    assert!(pictures.iter().any(|vop| {
        vop.windows(5)
            .any(|code| code[..4] == VOP_START && code[4] >> 6 == 2)
    }));
    let keyed = index_keyframes(&bytes, PICTURE_CHUNKS);
    let expected: Vec<(Duration, Option<Duration>, bool, Vec<u8>)> = (pictures.iter())
        .zip(keyed)
        .enumerate()
        .filter(|(_, (vop, _))| !vop.is_empty())
        .map(|(place, (vop, keyframe))| (FRAME * place as u32, Some(FRAME), keyframe, vop.clone()))
        .collect();
    assert!(blocks_of(&job, 1) == expected, "the picture differs");
    // ffmpeg's AVI muxer writes empty chunks of sound beside a picture with
    // B pictures. A frame of AC-3 follows the frame before it
    let sound = of_stream(&chunks, 1, b"wb").into_iter();
    let sound = sound.filter(|frame| !frame.is_empty()).enumerate();
    let sound: Vec<(Duration, Vec<u8>)> = sound
        .map(|(n, frame)| (Duration::from_millis(32) * n as u32, frame))
        .collect();
    let heard = blocks_of(&job, 2).into_iter();
    let heard: Vec<(Duration, Vec<u8>)> = heard.map(|(time, _, _, bytes)| (time, bytes)).collect();
    assert!(heard == sound, "the sound differs");

    let file = output(&job);
    let picture = &file.tracks()[0];
    assert_eq!(picture.child(id::CODEC_ID), Some(&b"V_MS/VFW/FOURCC"[..]));
    let (_, format) = &stream_headers(&bytes)[0];
    let mut private = format.clone();
    private[..4].copy_from_slice(&40u32.to_le_bytes());
    assert_eq!(picture.codec_private(), Some(&private[..]));
    assert_eq!(picture.default_duration(), Some(FRAME));
}

/// mkvmerge leaves an empty chunk of an AVI's picture out, and gives the
/// frame ahead of it the length of each slot up to the next frame, each
/// slot of dwScale ÷ dwRate seconds, to the nearest nanosecond. Its
/// CodecPrivate is the stream's format with a biSize of 40, where the
/// format holds the codec's own header behind its BITMAPINFOHEADER and its
/// biSize counts both [measured, mkvmerge v100]
#[test]
fn the_frame_ahead_of_empty_chunks_lasts_until_the_next_frame() {
    let dir = tempfile::tempdir().unwrap();
    let made = std::fs::read(mpeg4_ac3_avi(dir.path(), "30000/1001", 0, 12)).unwrap();
    let vops = of_stream(&movi_chunks(&made), 0, b"dc");
    // the codec's own header: the bytes of the first chunk ahead of its VOP
    let head = vops[0]
        .windows(4)
        .position(|code| code == VOP_START)
        .unwrap();
    let format = bitmap_info_header(64, 48, *b"XVID", &vops[0][..head]);
    // two empty chunks behind the first, one behind the fifth
    let mut chunks = Vec::new();
    for (place, vop) in vops.iter().take(10).enumerate() {
        chunks.push(AviChunk {
            bytes: vop.clone(),
            keyframe: place == 0,
        });
        let empty = match place {
            0 => 2,
            4 => 1,
            _ => 0,
        };
        for _ in 0..empty {
            chunks.push(AviChunk {
                bytes: Vec::new(),
                keyframe: false,
            });
        }
    }
    let stream = AviStream {
        kind: *b"vids",
        handler: *b"XVID",
        scale: 1001,
        rate: 30000,
        start: 0,
        sample_size: 0,
        format: format.clone(),
        chunks,
    };
    let path = dir.path().join("empty.avi");
    std::fs::write(&path, avi(&[stream], true)).unwrap();
    let job = avi_job(path, &[0], AviPicture::VideoForWindows);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let blocks = blocks_of(&job, 1);
    // places 0 to 13, of which 1, 2 and 7 are empty
    let places = [0u64, 3, 4, 5, 6, 8, 9, 10, 11, 12];
    let at = |place: u64| Duration::from_millis((place * 1001 + 15) / 30);
    let times: Vec<Duration> = blocks.iter().map(|block| block.0).collect();
    assert_eq!(times, places.map(at));
    let lasts: Vec<Option<Duration>> = blocks.iter().map(|block| block.1).collect();
    // one frame by the DefaultDuration, and three slots and two at the 1 ms
    // ticks of the output
    let mut expected = vec![Some(Duration::from_nanos(NTSC_FRAME_NANOS)); places.len()];
    expected[0] = Some(Duration::from_millis(100));
    expected[4] = Some(Duration::from_millis(67));
    assert_eq!(lasts, expected);
    let bytes: Vec<&Vec<u8>> = blocks.iter().map(|block| &block.3).collect();
    assert!(bytes.iter().zip(&vops).all(|(block, vop)| *block == vop));

    let file = output(&job);
    let picture = &file.tracks()[0];
    let mut private = format;
    private[..4].copy_from_slice(&40u32.to_le_bytes());
    assert_eq!(picture.codec_private(), Some(&private[..]));
    let frame = Duration::from_nanos(NTSC_FRAME_NANOS);
    assert_eq!(picture.default_duration(), Some(frame));
}

/// An AVI without an index flags no keyframe. A frame whose first VOP is an
/// I-VOP that is coded is a keyframe (ISO/IEC 14496-2, 6.2.5), where
/// mkvmerge marks the first frame alone [measured, mkvmerge v100]
#[test]
fn the_keyframes_of_an_avi_without_an_index_are_its_i_vops() {
    let dir = tempfile::tempdir().unwrap();
    let made = std::fs::read(mpeg4_ac3_avi(dir.path(), "25", 0, 5)).unwrap();
    let vops = of_stream(&movi_chunks(&made), 0, b"dc");
    let (_, format) = stream_headers(&made).swap_remove(0);
    let chunks = vops.iter().map(|vop| AviChunk {
        bytes: vop.clone(),
        keyframe: false,
    });
    let stream = AviStream {
        kind: *b"vids",
        handler: *b"FMP4",
        scale: 1,
        rate: 25,
        start: 0,
        sample_size: 0,
        format,
        chunks: chunks.collect(),
    };
    let path = dir.path().join("unindexed.avi");
    std::fs::write(&path, avi(&[stream], false)).unwrap();
    let job = avi_job(path, &[0], AviPicture::VideoForWindows);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let keyframes: Vec<bool> = blocks_of(&job, 1).iter().map(|block| block.2).collect();
    let i_vops: Vec<bool> = vops.iter().map(|vop| is_an_i_vop(vop)).collect();
    assert_eq!(keyframes, i_vops);
    assert_eq!(i_vops.iter().filter(|i_vop| **i_vop).count(), 10);
}

/// An AVI stream's header states where the stream starts, in units of its
/// rate (dwStart). The sound of five units of AC-3 frames starts 160 ms
/// after the picture, as ffmpeg reads it. mkvmerge leaves the start out
/// [measured, mkvmerge v100]
#[test]
fn an_avi_streams_stated_start_puts_it_later() {
    let dir = tempfile::tempdir().unwrap();
    let made = std::fs::read(mpeg4_ac3_avi(dir.path(), "25", 0, 12)).unwrap();
    let chunks = movi_chunks(&made);
    let headers = stream_headers(&made);
    let picture = AviStream {
        kind: *b"vids",
        handler: *b"FMP4",
        scale: 1,
        rate: 25,
        start: 0,
        sample_size: 0,
        format: headers[0].1.clone(),
        chunks: of_stream(&chunks, 0, b"dc")
            .into_iter()
            .map(|bytes| AviChunk {
                keyframe: is_an_i_vop(&bytes),
                bytes,
            })
            .collect(),
    };
    let ac3: Vec<AviChunk> = (of_stream(&chunks, 1, b"wb").into_iter())
        .map(|bytes| AviChunk {
            bytes,
            keyframe: true,
        })
        .collect();
    let frames: Vec<Vec<u8>> = ac3.iter().map(|chunk| chunk.bytes.clone()).collect();
    let sound = AviStream {
        kind: *b"auds",
        handler: [0; 4],
        scale: 1536,
        rate: 48000,
        start: 5,
        sample_size: 0,
        format: headers[1].1.clone(),
        chunks: ac3,
    };
    let path = dir.path().join("late.avi");
    std::fs::write(&path, avi(&[picture, sound], true)).unwrap();
    let job = avi_job(path, &[0, 1], AviPicture::VideoForWindows);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let heard = blocks_of(&job, 2).into_iter();
    let heard: Vec<(Duration, Vec<u8>)> = heard.map(|(time, _, _, bytes)| (time, bytes)).collect();
    let expected: Vec<(Duration, Vec<u8>)> = (frames.into_iter().enumerate())
        .map(|(n, frame)| (Duration::from_millis(32) * (5 + n as u32), frame))
        .collect();
    assert!(heard == expected, "the sound differs");
    assert_eq!(blocks_of(&job, 1)[0].0, Duration::ZERO);
}

/// The picture of the AVI `mpeg4_ac3_avi` writes in `dir` at 25 frames a
/// second, with B pictures where `b_frames` is more than 0 and an I
/// picture every 12 frames, as a stream of its own: its chunks, each
/// flagged as the file's index flags it, and its stream format
fn mpeg4_stream(dir: &Path, b_frames: u32) -> AviStream {
    let made = std::fs::read(mpeg4_ac3_avi(dir, "25", b_frames, 12)).unwrap();
    let keyed = index_keyframes(&made, PICTURE_CHUNKS);
    let vops = of_stream(&movi_chunks(&made), 0, b"dc").into_iter();
    let chunks = vops
        .zip(keyed)
        .map(|(bytes, keyframe)| AviChunk { bytes, keyframe });

    AviStream {
        kind: *b"vids",
        handler: *b"FMP4",
        scale: 1,
        rate: 25,
        start: 0,
        sample_size: 0,
        format: stream_headers(&made).swap_remove(0).1,
        chunks: chunks.collect(),
    }
}

/// An AVI file in `dir` of `picture` alone, whose head `head` describes
fn picture_avi(dir: &Path, picture: AviStream, head: &AviHead) -> std::path::PathBuf {
    let path = dir.join("picture.avi");
    std::fs::write(&path, avi_with(&[picture], true, head)).unwrap();

    path
}

/// The picture of the AVI `mpeg4_ac3_avi` writes in `dir` at 25 frames a
/// second, as a stream that starts `start` frames late, in an AVI file of
/// its own
fn mpeg4_avi_of(dir: &Path, start: u32) -> std::path::PathBuf {
    let picture = AviStream {
        start,
        ..mpeg4_stream(dir, 0)
    };

    picture_avi(dir, picture, &AviHead::default())
}

/// The message of the job of the picture of the AVI at `path`, which fails
fn failure_of(path: std::path::PathBuf) -> String {
    match run(&avi_job(path, &[0], AviPicture::VideoForWindows)) {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

/// Holds that the job of the AVI at `path`, whose picture's chunks are
/// `chunks`, writes each chunk that is not empty as a block at its place,
/// flagged as the index flags it. ffmpeg reads the AVI's head as the
/// file's head describes it
fn assert_written_at_the_chunks_places(path: std::path::PathBuf, chunks: &[AviChunk]) {
    let job = avi_job(path, &[0], AviPicture::VideoForWindows);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let placed = chunks.iter().enumerate();
    let expected: Vec<(Duration, bool, Vec<u8>)> = placed
        .filter(|(_, chunk)| !chunk.bytes.is_empty())
        .map(|(place, chunk)| (FRAME * place as u32, chunk.keyframe, chunk.bytes.clone()))
        .collect();
    let written = blocks_of(&job, 1).into_iter();
    let written: Vec<(Duration, bool, Vec<u8>)> = written
        .map(|(time, _, keyframe, bytes)| (time, keyframe, bytes))
        .collect();
    assert!(written == expected, "the picture differs");
    let file = output(&job);
    assert_eq!(file.tracks()[0].default_duration(), Some(FRAME));
}

/// ffmpeg reads an AVI's header list behind the chunks ahead of it: a
/// `JUNK` chunk and a list of another type, `INFO` (`libavformat/avidec.c`)
#[test]
fn the_header_list_is_found_behind_the_chunks_ahead_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let picture = mpeg4_stream(dir.path(), 0);
    let chunks = picture.chunks.clone();
    let info = [&b"INFO"[..], &riff_chunk(b"ISFT", b"made\0")].concat();
    let head = AviHead {
        ahead_of_the_header_list: [riff_chunk(b"JUNK", &[0; 10]), riff_chunk(b"LIST", &info)]
            .concat(),
        ..AviHead::default()
    };

    assert_written_at_the_chunks_places(picture_avi(dir.path(), picture, &head), &chunks);
}

/// A chunk that runs past the header list ends the list. ffmpeg reads such
/// a file: here the list's last chunk, `JUNK`, states a byte more than the
/// list holds
#[test]
fn a_chunk_that_runs_past_the_header_list_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let picture = mpeg4_stream(dir.path(), 0);
    let chunks = picture.chunks.clone();
    let junk = [&b"JUNK"[..], &5u32.to_le_bytes(), &[0; 4]].concat();
    let head = AviHead {
        header_list_end: junk,
        ..AviHead::default()
    };

    assert_written_at_the_chunks_places(picture_avi(dir.path(), picture, &head), &chunks);
}

/// A stream list of padding, whose header is of type `pads`, is no stream.
/// ffmpeg numbers the streams after it from 0 as if it were not there
/// (`libavformat/avidec.c`)
#[test]
fn a_stream_list_of_padding_numbers_no_stream() {
    let dir = tempfile::tempdir().unwrap();
    let picture = mpeg4_stream(dir.path(), 0);
    let chunks = picture.chunks.clone();
    let head = AviHead {
        padding_stream: true,
        ..AviHead::default()
    };

    assert_written_at_the_chunks_places(picture_avi(dir.path(), picture, &head), &chunks);
}

/// A picture that states a scale and a rate of 0 is timed by the main
/// header's frame period, as ffmpeg times it. mkvmerge states the period as
/// the DefaultDuration, and puts the frames that far apart [measured,
/// mkvmerge v100, on a file of 40,000 µs]
#[test]
fn a_picture_without_a_rate_is_timed_by_the_main_headers_frame_period() {
    let dir = tempfile::tempdir().unwrap();
    let picture = AviStream {
        scale: 0,
        rate: 0,
        ..mpeg4_stream(dir.path(), 0)
    };
    let chunks = picture.chunks.clone();
    let head = AviHead {
        frame_period: Some(40_000),
        ..AviHead::default()
    };

    assert_written_at_the_chunks_places(picture_avi(dir.path(), picture, &head), &chunks);
}

/// A picture that states a scale or a rate of 0, in a file whose main
/// header states no frame period, fails the job by name: its frames have
/// no places
#[test]
fn a_picture_without_a_rate_or_a_frame_period_fails_by_name() {
    for (scale, rate) in [(0, 25), (1, 0), (0, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let picture = AviStream {
            scale,
            rate,
            ..mpeg4_stream(dir.path(), 0)
        };
        let head = AviHead {
            frame_period: Some(0),
            ..AviHead::default()
        };

        let reason = failure_of(picture_avi(dir.path(), picture, &head));
        assert!(reason.starts_with("track "), "{reason}");
        assert!(reason.contains("states no frame rate for it"), "{reason}");
    }
}

/// A picture's format shorter than a BITMAPINFOHEADER fails the job by
/// name: the entry of Video for Windows is made of that header
#[test]
fn a_picture_whose_format_is_shorter_than_a_bitmapinfoheader_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut picture = mpeg4_stream(dir.path(), 0);
    picture.format.truncate(30);

    let reason = failure_of(picture_avi(dir.path(), picture, &AviHead::default()));
    assert!(reason.starts_with("track "), "{reason}");
    assert!(
        reason.contains("states a format of 30 bytes for it, less than a BITMAPINFOHEADER"),
        "{reason}"
    );
}

/// A stream list that runs past the header list ends it, and its stream is
/// not read. ffmpeg reads the stream, so the job names a track the header
/// states no stream for, and fails by name
#[test]
fn a_stream_list_that_runs_past_the_header_list_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let head = AviHead {
        last_stream_list_overstates: 4,
        ..AviHead::default()
    };

    let reason = failure_of(picture_avi(dir.path(), mpeg4_stream(dir.path(), 0), &head));
    assert!(reason.starts_with("track "), "{reason}");
    assert!(
        reason.contains("the AVI's header states no stream for it"),
        "{reason}"
    );
}

/// The VOP of MPEG-4 part 2 that the bundle's encoder writes at 25 frames a
/// second: vop_coding_type 2 bits, modulo_time_base 0, a marker bit, a
/// vop_time_increment of 5 bits for its resolution of 25, a marker bit,
/// then vop_coded (ISO/IEC 14496-2, 6.2.5). This one is not coded, of
/// `coding_type`, and stuffed to a byte's end with a 0 and 1s
fn not_coded_vop(coding_type: u8) -> Vec<u8> {
    let bits: u16 = (u16::from(coding_type) << 14) | (1 << 12) | (1 << 6) | 0b1111;

    [&VOP_START[..], &bits.to_be_bytes()].concat()
}

/// The coding type of the first VOP of `chunk`: 0 for I, 1 for P, 2 for B
fn first_vop_type(chunk: &[u8]) -> u8 {
    let at = chunk.windows(4).position(|code| code == VOP_START).unwrap();

    chunk[at + 4] >> 6
}

/// A packed bitstream holds a B-VOP in the chunk of the frame decoded ahead
/// of it, and a VOP that is not coded in the next chunk. A not-coded VOP of
/// type I behind an I-VOP's chunk is no keyframe. A frame is a keyframe
/// where its first VOP is an I-VOP that is coded, as the index flags it.
/// mkvmerge flags the index's keyframes [measured, mkvmerge v100]
#[test]
fn a_not_coded_vop_behind_a_packed_frame_is_no_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let mut picture = mpeg4_stream(dir.path(), 1);
    // each chunk followed by a B-VOP's takes it, and a not-coded VOP of its
    // own type stands in the B-VOP's chunk
    let mut packed = Vec::new();
    let mut chunks = std::mem::take(&mut picture.chunks).into_iter().peekable();
    while let Some(mut chunk) = chunks.next() {
        let Some(b_vop) = chunks.next_if(|next| first_vop_type(&next.bytes) == 2) else {
            packed.push(chunk);
            continue;
        };
        let placeholder = not_coded_vop(first_vop_type(&chunk.bytes));
        chunk.bytes.extend(b_vop.bytes);
        packed.push(chunk);
        packed.push(AviChunk {
            bytes: placeholder,
            keyframe: false,
        });
    }
    let i_placeholders = (packed.windows(2))
        .filter(|pair| pair[0].keyframe && pair[1].bytes == not_coded_vop(0))
        .count();
    assert!(i_placeholders >= 3, "{i_placeholders}");
    picture.chunks = packed;
    let chunks = picture.chunks.clone();

    assert_written_at_the_chunks_places(
        picture_avi(dir.path(), picture, &AviHead::default()),
        &chunks,
    );
}

/// An AVI's MPEG-4 part 2 that starts ahead of its first keyframe keeps
/// the frames ahead of it at the places of their chunks, as mkvmerge keeps
/// them. Here the file's first chunk, an I-VOP, is cut away. mkvmerge
/// flags the first block too, which is no I-VOP [measured, mkvmerge v100]
#[test]
fn an_mpeg4_picture_that_starts_ahead_of_its_first_keyframe_keeps_those_frames() {
    let dir = tempfile::tempdir().unwrap();
    let mut picture = mpeg4_stream(dir.path(), 2);
    picture.chunks.drain(..1);
    let first_keyframe = picture.chunks.iter().position(|chunk| chunk.keyframe);
    assert!(
        first_keyframe.is_some_and(|first| first > 0),
        "{first_keyframe:?}"
    );
    let chunks = picture.chunks.clone();

    assert_written_at_the_chunks_places(
        picture_avi(dir.path(), picture, &AviHead::default()),
        &chunks,
    );
}

/// A picture that states a start of five frames lies 200 ms late, as ffmpeg
/// reads it. A job that keeps it alone moves the file by that start, and
/// its first frame lies at 0
#[test]
fn an_avi_picture_that_states_a_start_is_moved_with_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = mpeg4_avi_of(dir.path(), 5);
    let mut job = avi_job(path, &[0], AviPicture::VideoForWindows);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.moved_nanos = -200_000_000;

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let times: Vec<Duration> = blocks_of(&job, 1).iter().map(|block| block.0).collect();
    let places: Vec<Duration> = (0..50).map(|place| FRAME * place).collect();
    assert_eq!(times, places);
}

/// The read takes a stream for a picture only where the AVI's header states
/// one. A job that names the sound of an AVI a picture fails by name
#[test]
fn a_stream_the_avis_header_states_as_sound_is_no_picture() {
    let dir = tempfile::tempdir().unwrap();
    let path = mpeg4_ac3_avi(dir.path(), "25", 0, 12);
    let mut job = avi_job(path, &[0, 1], AviPicture::VideoForWindows);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        unreachable!();
    };
    remuxing.avi_pictures = vec![(1, AviPicture::VideoForWindows)];

    match run(&job) {
        Err(MuxError::Failed(reason)) => {
            assert!(reason.starts_with("track "), "{reason}");
            assert!(reason.contains("states no picture for it"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}
