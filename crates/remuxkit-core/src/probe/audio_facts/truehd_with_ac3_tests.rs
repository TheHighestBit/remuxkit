//! Whether a bare TrueHD file holds AC-3 frames, as a Blu-ray's TrueHD
//! track carries them: an AC-3 syncframe at the file's start, or one
//! between two access units. Each access unit states its length in the low
//! 12 bits of its first 16, in words of 16 bits, and the AC-3 syncframe
//! starts with the sync word 0x0B77 (ATSC A/52)

use std::path::Path;

use super::read_bare_truehd_start;
use super::tests::AC3_STEREO;
use super::truehd::{holds_ac3_frames, major_sync_of_format};

/// The fixture `name` of `tests/fixtures/piped-sound`: a tone of TrueHD or
/// of MLP at 48 kHz, 600 access units
fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-sound");

    std::fs::read(path.join(name)).unwrap()
}

/// The access units of `stream`, each as long as its first 16 bits state
fn units_of(stream: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut rest = stream;
    while rest.len() >= 4 {
        let words = usize::from(u16::from_be_bytes([rest[0], rest[1]]) & 0x0FFF);
        let (unit, after) = rest.split_at((2 * words).clamp(4, rest.len()));
        units.push(unit);
        rest = after;
    }

    units
}

/// The first AC-3 syncframe of the AC-3 fixture: 2 words of 16 bits for
/// each kbit/s its `frmsizecod` names at 48 kHz (ATSC A/52, table 5.18)
fn ac3_frame() -> &'static [u8] {
    let kbps = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
    ];
    assert_eq!(AC3_STEREO[4] >> 6, 0, "fscod of 48 kHz");
    let bytes = 4 * kbps[usize::from(AC3_STEREO[4] & 0x3F) / 2];

    &AC3_STEREO[..bytes]
}

/// `units` with `frame` put after unit `after`
fn with_frame_after(units: &[&[u8]], after: usize, frame: &[u8]) -> Vec<u8> {
    let (ahead, behind) = units.split_at(after + 1);

    [ahead.concat(), frame.to_vec(), behind.concat()].concat()
}

/// A file of TrueHD units alone holds no AC-3 frame. A file that starts
/// with an AC-3 frame, and one with an AC-3 frame between two units, hold
/// one
#[test]
fn an_ac3_frame_at_the_start_or_between_two_units_is_found() {
    let truehd = fixture("tone.thd");
    let units = units_of(&truehd);
    assert_eq!(units.concat(), truehd, "the file is its units");
    let major_sync = major_sync_of_format("truehd").unwrap();

    assert!(!holds_ac3_frames(&truehd, major_sync));
    assert!(holds_ac3_frames(
        &[ac3_frame(), &truehd].concat(),
        major_sync
    ));
    for after in [0, 1, 40, 200] {
        let between = with_frame_after(&units, after, ac3_frame());
        assert!(holds_ac3_frames(&between, major_sync), "after unit {after}");
    }

    let mlp = fixture("tone.mlp");
    let mlp_sync = major_sync_of_format("mlp").unwrap();
    assert!(!holds_ac3_frames(&mlp, mlp_sync));
    let between = with_frame_after(&units_of(&mlp), 10, ac3_frame());
    assert!(holds_ac3_frames(&between, mlp_sync));
}

/// Bytes ahead of the first unit that has a major sync are passed over:
/// zeros, text, and the end of a unit that the file's start cut. The units
/// after them are read, and an AC-3 frame between two of them is found
#[test]
fn bytes_ahead_of_the_first_unit_with_a_major_sync_are_no_ac3_frame() {
    let truehd = fixture("tone.thd");
    let units = units_of(&truehd);
    let major_sync = major_sync_of_format("truehd").unwrap();
    let text = b"no frame here, ".repeat(67);
    let zeros = vec![0; 1000];
    let cut = &units[0][units[0].len() / 2..];

    for ahead in [&zeros[..], &text, cut] {
        let file = [ahead, &truehd].concat();
        assert!(!holds_ac3_frames(&file, major_sync));

        let between = [ahead, &with_frame_after(&units, 30, ac3_frame())].concat();
        assert!(holds_ac3_frames(&between, major_sync));
    }
}

/// The read of the units ends at bytes that state a unit shorter than a
/// unit's header of 4 bytes. An AC-3 frame after such bytes is not read
#[test]
fn the_read_ends_at_a_unit_shorter_than_its_header() {
    let truehd = fixture("tone.thd");
    let major_sync = major_sync_of_format("truehd").unwrap();

    let after_zeros = [&truehd[..], &[0; 10], ac3_frame()].concat();

    assert!(!holds_ac3_frames(&after_zeros, major_sync));
}

/// The probe reads a bare TrueHD or MLP file's start, and no other file's
#[tokio::test]
async fn the_probe_says_whether_a_bare_truehd_file_holds_ac3_frames() {
    let dir = tempfile::tempdir().unwrap();
    let truehd = fixture("tone.thd");
    let with_ac3 = with_frame_after(&units_of(&truehd), 5, ac3_frame());
    let cases = [
        ("truehd", truehd.clone(), false),
        ("truehd", with_ac3.clone(), true),
        ("mlp", with_ac3.clone(), false),
        ("ac3", [ac3_frame(), &truehd].concat(), false),
    ];

    for (n, (format, bytes, expected)) in cases.into_iter().enumerate() {
        let path = dir.path().join(format!("{n}.{format}"));
        std::fs::write(&path, bytes).unwrap();
        let mut info = crate::testing::info(vec![crate::testing::audio(0)]);
        info.container.format = Some(format.to_owned());

        read_bare_truehd_start(&mut info, &path).await;

        assert_eq!(info.container.truehd_with_ac3, expected, "case {n}");
    }
}
