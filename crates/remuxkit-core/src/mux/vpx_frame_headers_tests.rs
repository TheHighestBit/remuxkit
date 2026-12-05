//! What the headers of VP8 and VP9 frames say, as remuxkit's IVF reader
//! reads them: RFC 6386's frame tag and key frame header, and VP9's
//! uncompressed header and superframe index

use super::vpx_frame_headers::{KeyFrameFacts, Vp9Samples, VpxCodec};
use crate::testing::{
    VP9_8_BIT_420, Vp9Format, vp8_inter_frame, vp8_key_frame, vp9_existing_frame_shown,
    vp9_inter_frame, vp9_key_frame, vp9_superframe,
};

/// A VP8 frame is a key frame where the first bit of its frame tag is 0,
/// and shows a picture where the tag's `show_frame` is 1 (RFC 6386, 9.1).
/// A key frame states its size in the 14 bits under its 2 bits of scaling.
/// A key frame whose start code is wrong states none
#[test]
fn a_vp8_frame_tag_says_whether_it_is_a_key_frame_and_whether_it_shows_a_picture() {
    let key = VpxCodec::Vp8.frame_header(&vp8_key_frame((321, 241)));
    assert!(key.keyframe && key.shown);
    let facts = KeyFrameFacts {
        size: (321, 241),
        vp9: None,
    };
    assert_eq!(key.stream, Some(facts));

    let hidden = VpxCodec::Vp8.frame_header(&vp8_inter_frame(false));
    assert_eq!(
        (hidden.keyframe, hidden.shown, hidden.stream),
        (false, false, None)
    );
    let shown = VpxCodec::Vp8.frame_header(&vp8_inter_frame(true));
    assert_eq!(
        (shown.keyframe, shown.shown, shown.stream),
        (false, true, None)
    );

    let mut no_start_code = vp8_key_frame((321, 241));
    no_start_code[3] = 0;
    let read = VpxCodec::Vp8.frame_header(&no_start_code);
    assert_eq!((read.keyframe, read.stream), (true, None));
}

/// A VP9 key frame states its profile, its bit depth, its subsampling and
/// its size (VP9 6.2). Profiles 0 and 1 are of 8 bits. Profiles 0 and 2
/// are of 4:2:0, and state no subsampling. A picture in RGB is 4:4:4
#[test]
fn a_vp9_key_frame_states_its_profile_its_depth_its_subsampling_and_its_size() {
    let samples = |profile, bit_depth, subsampling| Vp9Samples {
        profile,
        bit_depth,
        subsampling,
    };
    let format = |profile, bit_depth, subsampling| Vp9Format {
        profile,
        bit_depth,
        subsampling,
        rgb: false,
    };
    let cases = [
        (VP9_8_BIT_420, samples(0, 8, (true, true))),
        (format(2, 10, (true, true)), samples(2, 10, (true, true))),
        (format(2, 12, (true, true)), samples(2, 12, (true, true))),
        (format(1, 8, (true, false)), samples(1, 8, (true, false))),
        (format(1, 8, (false, true)), samples(1, 8, (false, true))),
        (format(1, 8, (false, false)), samples(1, 8, (false, false))),
        (
            format(3, 10, (false, false)),
            samples(3, 10, (false, false)),
        ),
        (format(3, 12, (true, false)), samples(3, 12, (true, false))),
        (
            Vp9Format {
                rgb: true,
                ..format(1, 8, (false, false))
            },
            samples(1, 8, (false, false)),
        ),
    ];
    for (format, samples) in cases {
        let header = VpxCodec::Vp9.frame_header(&vp9_key_frame(format, (321, 241)));
        assert!(header.keyframe && header.shown, "{format:?}");
        let facts = KeyFrameFacts {
            size: (321, 241),
            vp9: Some(samples),
        };
        assert_eq!(header.stream, Some(facts), "{format:?}");
    }
}

/// A VP9 inter frame is no key frame, and its `show_frame` says whether it
/// shows a picture. A frame that shows an existing frame shows one, and is
/// no key frame (VP9 6.2). A frame that does not start with the frame
/// marker 2 is no key frame, and counts as one that shows a picture
#[test]
fn a_vp9_frame_header_says_whether_it_is_a_key_frame_and_whether_it_shows_a_picture() {
    let header = |frame: &[u8]| {
        let read = VpxCodec::Vp9.frame_header(frame);
        (read.keyframe, read.shown, read.stream)
    };
    for profile in 0..4 {
        assert_eq!(header(&vp9_inter_frame(profile, true)), (false, true, None));
        assert_eq!(
            header(&vp9_inter_frame(profile, false)),
            (false, false, None)
        );
        assert_eq!(
            header(&vp9_existing_frame_shown(profile)),
            (false, true, None)
        );
    }

    let mut unmarked = vp9_key_frame(VP9_8_BIT_420, (64, 48));
    unmarked[0] &= 0b0011_1111;
    assert_eq!(header(&unmarked), (false, true, None));
}

/// A VP9 superframe is a key frame where its first frame is one, as
/// mkvmerge flags it: a hidden frame ahead of a key frame makes none
/// [measured: mkvmerge v100]. It shows a picture where one of its frames
/// does (VP9 annex B)
#[test]
fn a_vp9_superframe_is_a_key_frame_where_its_first_frame_is_one() {
    let key = vp9_key_frame(VP9_8_BIT_420, (64, 48));
    let hidden = vp9_inter_frame(0, false);
    let shown = vp9_inter_frame(0, true);
    let header = |frames: &[Vec<u8>]| VpxCodec::Vp9.frame_header(&vp9_superframe(frames));

    let hidden_then_key = header(&[hidden.clone(), key.clone()]);
    assert_eq!(
        (hidden_then_key.keyframe, hidden_then_key.shown),
        (false, true)
    );
    let key_then_hidden = header(&[key.clone(), hidden.clone()]);
    assert_eq!(
        (key_then_hidden.keyframe, key_then_hidden.shown),
        (true, true)
    );
    let facts = KeyFrameFacts {
        size: (64, 48),
        vp9: Some(Vp9Samples {
            profile: 0,
            bit_depth: 8,
            subsampling: (true, true),
        }),
    };
    assert_eq!(key_then_hidden.stream, Some(facts));

    assert!(header(&[hidden.clone(), shown.clone()]).shown);
    assert!(!header(&[hidden.clone(), hidden.clone(), hidden]).shown);
}

/// A packet whose last byte starts with the superframe marker is one frame
/// where its index does not hold: where the index's first byte does not
/// repeat its last, and where the sizes it lists run past it (VP9 annex B).
/// Read as one frame, a hidden frame ahead of a shown one shows no picture
#[test]
fn a_packet_whose_superframe_index_does_not_hold_is_one_frame() {
    let frames = [vp9_inter_frame(0, false), vp9_inter_frame(0, true)];
    let shown = |packet: &[u8]| VpxCodec::Vp9.frame_header(packet).shown;
    let superframe = vp9_superframe(&frames);
    assert!(shown(&superframe));
    // the index of two sizes of 2 bytes takes 6 bytes
    let index = superframe.len() - 6;

    let mut first_byte_differs = superframe.clone();
    first_byte_differs[index] ^= 1;
    assert!(!shown(&first_byte_differs));

    let mut too_long = superframe;
    too_long[index + 1..index + 3].copy_from_slice(&u16::MAX.to_le_bytes());
    assert!(!shown(&too_long));
}
