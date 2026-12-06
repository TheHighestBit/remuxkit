//! A kept track of VP8 or VP9 whose source flags its frames otherwise than
//! the frames' own headers say. A VP8 frame is a key frame where the first
//! bit of its frame tag is 0 (RFC 6386, 9.1), and a VP9 frame where its
//! `frame_type` is 0 (VP9 6.2). A decoder that starts at any other frame
//! shows nothing, and a seek starts at a cue point. So the output flags a
//! frame by its header, and has a cue point at each key frame alone. The
//! frames are made by hand (`crate::testing::vpx`)

use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::id;

use super::tests::{entry, info, job, kept, output, run};
use crate::testing::{
    Element, VP9_8_BIT_420, block, block_group, cluster, matroska, vp8_inter_frame, vp8_key_frame,
    vp9_inter_frame, vp9_key_frame,
};

/// The flags of a SimpleBlock that is a keyframe (RFC 9559, 10.2)
const KEYFRAME: u8 = 0x80;

/// A ReferenceBlock of 40 ticks before its block, in two's complement
fn reference_block() -> Element {
    Element::Data(id::REFERENCE_BLOCK, vec![0xD8])
}

/// A file of one video track of `codec`, numbered 1 with the UID 101, of
/// six frames 40 ms apart. The first is a key frame that the file flags as
/// one. Of the next four the file says the reverse of what the frame is:
/// an inter frame in a SimpleBlock flagged as a keyframe, an inter frame in
/// a BlockGroup without a ReferenceBlock, a key frame in a SimpleBlock with
/// no flag, and a key frame in a BlockGroup with a ReferenceBlock. The last
/// is an inter frame that the file flags as none
fn file_of_wrong_flags(codec: &str, key: &[u8], inter: &[u8]) -> Vec<u8> {
    let tracks = Element::Master(id::TRACKS, vec![entry(1, 101, 1, codec, Vec::new())]);
    let simple = |time: i16, flags: u8, frame: &[u8]| {
        Element::Data(id::SIMPLE_BLOCK, block(1, time, flags, frame))
    };
    let blocks = vec![
        simple(0, KEYFRAME, key),
        simple(40, KEYFRAME, inter),
        block_group(1, 80, inter, Vec::new()),
        simple(120, 0, key),
        block_group(1, 160, key, vec![reference_block()]),
        simple(200, 0, inter),
    ];

    matroska(vec![info(None), tracks, cluster(0, blocks)])
}

/// The milliseconds of each cue point of the file at `path`
fn cue_points(path: &std::path::Path) -> Vec<u64> {
    let bytes = std::fs::read(path).unwrap();
    let file = children(&bytes).unwrap();
    let segment = file.iter().find(|e| e.header.id == id::SEGMENT).unwrap();
    let mut times = Vec::new();
    for cues in children(segment.data).unwrap() {
        if cues.header.id != id::CUES {
            continue;
        }
        for point in children(cues.data).unwrap() {
            let fields = children(point.data).unwrap();
            let time = fields.iter().find(|f| f.header.id == id::CUE_TIME).unwrap();
            times.push(read_uint(time.data).unwrap());
        }
    }

    times
}

/// The output flags each frame of a VP8 and of a VP9 track by the frame's
/// own header, whatever its source says of it. A frame the output flags as
/// a keyframe has no ReferenceBlock. The cue points are those of the three
/// key frames
#[test]
fn a_vp8_or_vp9_frame_is_a_keyframe_where_its_own_header_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let codecs = [
        ("V_VP8", vp8_key_frame((64, 48)), vp8_inter_frame(true)),
        (
            "V_VP9",
            vp9_key_frame(VP9_8_BIT_420, (64, 48)),
            vp9_inter_frame(0, true),
        ),
    ];

    for (codec, key, inter) in codecs {
        let mut job = job(dir.path(), &file_of_wrong_flags(codec, &key, &inter));
        job.tracks = vec![kept(1, 101)];
        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{codec}");

        let mut reader = output(&job);
        let mut written = Vec::new();
        while let Some((_, packet)) = reader.next_packet().unwrap() {
            let frame = packet.frames.only().unwrap();
            let is_key = frame == &key[..];
            assert_eq!(packet.keyframe, is_key, "{codec} at {:?}", packet.time);
            if packet.keyframe {
                assert_eq!(packet.references, &[] as &[i64], "{codec}");
            }
            written.push((packet.time, packet.keyframe));
        }
        let millis = |n: u64| Duration::from_millis(n);
        let expected = [
            (millis(0), true),
            (millis(40), false),
            (millis(80), false),
            (millis(120), true),
            (millis(160), true),
            (millis(200), false),
        ];
        assert_eq!(written, expected, "{codec}");
        assert_eq!(cue_points(&job.output), [0, 120, 160], "{codec}");
    }
}
