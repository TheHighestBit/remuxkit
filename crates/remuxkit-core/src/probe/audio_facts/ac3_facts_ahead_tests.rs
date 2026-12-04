//! The facts of an AC-3 or E-AC-3 track whose first bytes are no frame:
//! they are read from the first syncframe that a second follows end to
//! end. The track still does not start with a whole frame

use super::tests::{AC3_STEREO, EAC3_5_1, frames_of};
use super::{AudioFactsCodec, read_audio_facts};

/// The fixtures' first frames hold 1536 samples at 48 kHz (ATSC A/52).
/// Bytes ahead of them hide neither their length nor their dialnorm. A
/// sync word in those bytes starts no frame that another follows
#[test]
fn the_first_frame_behind_bytes_that_are_no_frame_is_read() {
    let ahead = [
        &b"no frame here, "[..],
        &[0x0B, 0x77, 0, 0, 0x14, 0x40],
        &[0; 400],
    ]
    .concat();
    let cases = [
        (AudioFactsCodec::Ac3, AC3_STEREO, -27),
        (AudioFactsCodec::Eac3, EAC3_5_1, -29),
    ];

    for (codec, frames, dialnorm) in cases {
        let behind = read_audio_facts(codec, &[&ahead[..], frames].concat());

        assert_eq!(behind.first_frame, frames_of(1536, None), "{codec:?}");
        assert_eq!(behind.dialnorm, Some(dialnorm), "{codec:?}");
        assert!(!behind.starts_with_a_frame, "{codec:?}");
    }
}
