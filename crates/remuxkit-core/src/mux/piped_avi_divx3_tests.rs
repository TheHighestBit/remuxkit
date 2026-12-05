//! An AVI file's DivX 3 through ffmpeg's pipe and the muxer, written as
//! mkvmerge writes it: a track of Video for Windows, each chunk at its
//! place among the picture's chunks

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::id;

use super::AviPicture;
use super::piped_avi_tests::{avi_job, blocks_of};
use super::tests::{output, run};
use crate::testing::{AviChunk, AviStream, avi, bitmap_info_header};

/// What a frame lasts at the 25 frames a second each AVI here is made at
const FRAME: Duration = Duration::from_millis(40);

/// The picture type of an I picture and of a P picture of DivX 3, in the
/// first two bits of its frame (`libavcodec/msmpeg4dec.c`)
const I_PICTURE: u8 = 0;
const P_PICTURE: u8 = 1;

/// A frame of DivX 3 of `picture_type`, the `nth` of its picture. Its bytes
/// after the type tell it from every other frame here
fn divx3_frame(picture_type: u8, nth: usize) -> Vec<u8> {
    let mut frame = vec![picture_type << 6 | 0x15];
    frame.extend((nth as u32).to_be_bytes());
    frame.extend([0xA5; 59]);

    frame
}

/// The chunk of a frame of `picture_type`, the `nth` of its picture, which
/// the index flags where `flagged`
fn chunk_of(picture_type: u8, nth: usize, flagged: bool) -> AviChunk {
    AviChunk {
        bytes: divx3_frame(picture_type, nth),
        keyframe: flagged,
    }
}

/// An empty chunk, which stands for a frame left out
fn empty_chunk() -> AviChunk {
    AviChunk {
        bytes: Vec::new(),
        keyframe: false,
    }
}

/// An AVI file in `dir` of a picture of DivX 3 alone, of 64 by 48 pixels at
/// 25 frames a second, whose chunks are `chunks`. `index` says whether the
/// file has an index
fn divx3_avi(dir: &Path, chunks: Vec<AviChunk>, index: bool) -> PathBuf {
    let picture = AviStream {
        kind: *b"vids",
        handler: *b"DIV3",
        scale: 1,
        rate: 25,
        start: 0,
        sample_size: 0,
        format: bitmap_info_header(64, 48, *b"DIV3", &[]),
        chunks,
    };
    let path = dir.join("divx3.avi");
    std::fs::write(&path, avi(&[picture], index)).unwrap();

    path
}

/// The times, the keyframe flags and the bytes of the blocks of the
/// picture that the job of the AVI at `path` writes
fn picture_blocks_of(path: PathBuf) -> Vec<(Duration, bool, Vec<u8>)> {
    let job = avi_job(path, &[0], AviPicture::DivX3);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let blocks = blocks_of(&job, 1).into_iter();

    blocks
        .map(|(time, _, keyframe, bytes)| (time, keyframe, bytes))
        .collect()
}

/// mkvmerge writes an AVI's DivX 3 as Video for Windows: each chunk that is
/// not empty as one block at its place among the picture's chunks. Here
/// the index flags the I pictures, which are the keyframes. It leaves an
/// empty chunk out, and gives the frame
/// ahead of it the length of each slot up to the next frame. The entry's
/// CodecPrivate is the stream's format, a BITMAPINFOHEADER, and its
/// DefaultDuration a frame of the stream's rate [measured, mkvmerge v100]
#[test]
fn an_avis_divx3_goes_out_as_video_for_windows_at_its_chunks_places() {
    let dir = tempfile::tempdir().unwrap();
    // an I picture every 12 frames. Two empty chunks behind the fifth
    // frame, and one behind the twentieth
    let mut chunks = Vec::new();
    for nth in 0..30 {
        let picture_type = if nth % 12 == 0 { I_PICTURE } else { P_PICTURE };
        chunks.push(chunk_of(picture_type, nth, nth % 12 == 0));
        let empty = match nth {
            4 => 2,
            19 => 1,
            _ => 0,
        };
        chunks.extend((0..empty).map(|_| empty_chunk()));
    }
    let path = divx3_avi(dir.path(), chunks.clone(), true);
    let job = avi_job(path, &[0], AviPicture::DivX3);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    // places 0 to 32, of which 5, 6 and 22 are empty. The frames at places
    // 4 and 21 last until the next frame
    let mut expected = Vec::new();
    for (place, chunk) in chunks.iter().enumerate() {
        if chunk.bytes.is_empty() {
            continue;
        }
        let lasts = match place {
            4 => FRAME * 3,
            21 => FRAME * 2,
            _ => FRAME,
        };
        let at = FRAME * place as u32;
        expected.push((at, Some(lasts), chunk.keyframe, chunk.bytes.clone()));
    }
    assert_eq!(expected.len(), 30);
    assert!(blocks_of(&job, 1) == expected, "the picture differs");

    let file = output(&job);
    let picture = &file.tracks()[0];
    assert_eq!(picture.child(id::CODEC_ID), Some(&b"V_MS/VFW/FOURCC"[..]));
    let format = bitmap_info_header(64, 48, *b"DIV3", &[]);
    assert_eq!(picture.codec_private(), Some(&format[..]));
    assert_eq!(picture.default_duration(), Some(FRAME));
}

/// A frame of DivX 3 is a keyframe where its picture is an I picture,
/// which no other picture is needed to decode, whatever the file's index
/// flags. mkvmerge flags the frames the index flags [measured, mkvmerge
/// v100]. Here the index flags a P picture and leaves out an I picture.
/// An index that flags no I picture leaves the keyframes as they are
#[test]
fn a_frame_of_divx3_is_a_keyframe_where_its_picture_is_an_i_picture() {
    let types = [
        I_PICTURE, P_PICTURE, P_PICTURE, I_PICTURE, P_PICTURE, I_PICTURE,
    ];
    let i_pictures = types.map(|picture_type| picture_type == I_PICTURE);
    for flagged in [
        [true, false, true, false, false, true],
        [false, true, true, false, true, false],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chunks = (types.iter().zip(flagged).enumerate())
            .map(|(nth, (picture_type, flagged))| chunk_of(*picture_type, nth, flagged));

        let written = picture_blocks_of(divx3_avi(dir.path(), chunks.collect(), true));

        let keyframes: Vec<bool> = written.iter().map(|block| block.1).collect();
        assert_eq!(keyframes, i_pictures, "flagged {flagged:?}");
    }
}

/// A frame of DivX 3 of an AVI without an index is a keyframe where its
/// picture is an I picture. mkvmerge flags the first frame alone of such a
/// file [measured, mkvmerge v100]
#[test]
fn the_keyframes_of_divx3_without_an_index_are_its_i_pictures() {
    let dir = tempfile::tempdir().unwrap();
    let types: Vec<u8> = (0..25)
        .map(|nth| if nth % 10 == 0 { I_PICTURE } else { P_PICTURE })
        .collect();
    let chunks =
        (types.iter().enumerate()).map(|(nth, picture_type)| chunk_of(*picture_type, nth, false));

    let written = picture_blocks_of(divx3_avi(dir.path(), chunks.collect(), false));

    let keyframes: Vec<bool> = written.iter().map(|block| block.1).collect();
    let i_pictures: Vec<bool> = types
        .iter()
        .map(|picture_type| *picture_type == I_PICTURE)
        .collect();
    assert_eq!(keyframes, i_pictures);
}

/// An AVI's DivX 3 that starts ahead of its first keyframe keeps the frames
/// ahead of it at the places of their chunks, as mkvmerge keeps them
/// [measured, mkvmerge v100]
#[test]
fn a_divx3_picture_that_starts_ahead_of_its_first_keyframe_keeps_those_frames() {
    let dir = tempfile::tempdir().unwrap();
    let types = [
        P_PICTURE, P_PICTURE, P_PICTURE, I_PICTURE, P_PICTURE, P_PICTURE,
    ];
    let chunks: Vec<AviChunk> = (types.iter().enumerate())
        .map(|(nth, picture_type)| chunk_of(*picture_type, nth, *picture_type == I_PICTURE))
        .collect();

    let written = picture_blocks_of(divx3_avi(dir.path(), chunks.clone(), true));

    let expected: Vec<(Duration, bool, Vec<u8>)> = (chunks.into_iter().enumerate())
        .map(|(place, chunk)| (FRAME * place as u32, chunk.keyframe, chunk.bytes))
        .collect();
    assert!(written == expected, "the picture differs");
}
