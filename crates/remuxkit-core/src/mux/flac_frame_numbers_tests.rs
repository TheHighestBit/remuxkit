//! The numbers that FLAC frame headers state, and their hold to the frames
//! before them. Each header is written by hand to the FLAC format's "Frame
//! header": the sync code, the blocking strategy, a block of 4096 samples at
//! 44.1 kHz, two channels of 16 bits, then the coded number

use super::flac_frame_numbers::{FlacFrameNumber, FlacFrameNumbers, flac_frame_number};

/// The first bytes of a frame: its header up to and with the coded number
/// `coded`. The blocking strategy is variable where `variable` says so, and
/// fixed otherwise
fn header(variable: bool, coded: &[u8]) -> Vec<u8> {
    let strategy = match variable {
        true => 0xF9,
        false => 0xF8,
    };

    [&[0xFF, strategy, 0xC9, 0x18][..], coded].concat()
}

/// The number is coded as UTF-8 codes a character. A number below 128 is one
/// byte. A first byte of n leading ones comes before n - 1 bytes of 6 bits
/// each. 128 is C2 80 and 65,536 is F0 90 80 80, as UTF-8 codes U+0080 and
/// U+10000. A frame of a fixed block size states its own number, and one of
/// variable block sizes the number of its first sample
#[test]
fn a_frame_states_its_number_or_its_first_samples_number() {
    for (variable, coded, stated) in [
        (false, &[0x00][..], FlacFrameNumber::Frame(0)),
        (false, &[0x7F], FlacFrameNumber::Frame(127)),
        (false, &[0xC2, 0x80], FlacFrameNumber::Frame(128)),
        (
            true,
            &[0xF0, 0x90, 0x80, 0x80],
            FlacFrameNumber::Sample(65_536),
        ),
        // the largest sample number, 2^36 - 1, in seven bytes
        (
            true,
            &[0xFE, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF],
            FlacFrameNumber::Sample((1 << 36) - 1),
        ),
    ] {
        let read = flac_frame_number(&header(variable, coded));

        assert_eq!(read, Some(stated), "{coded:x?}");
    }
}

/// A header without FLAC's sync code does not read. Nor does a coded number
/// that starts with a byte of the form 10xxxxxx, that has a later byte of
/// another form, or that the frame cuts short
#[test]
fn a_header_that_breaks_the_format_does_not_read() {
    assert_eq!(flac_frame_number(&[0xFF, 0xF0, 0xC9, 0x18, 0x00]), None);
    for coded in [&[0x80][..], &[0xC2, 0x00], &[0xC2]] {
        assert_eq!(flac_frame_number(&header(false, coded)), None, "{coded:x?}");
    }
}

/// Each frame of a stream of a fixed block size is the frame after the one
/// before it. The hold fails at frame 3, which states 4: frame 3 is missing
#[test]
fn a_frame_after_a_missing_one_fails_at_its_place() {
    let mut numbers = FlacFrameNumbers::default();
    for number in 0..3 {
        numbers.hold(&header(false, &[number]), 4096).unwrap();
    }

    let failed = numbers.hold(&header(false, &[4]), 4096).unwrap_err();

    assert!(failed.contains("FLAC frame 3 "), "{failed}");
}

/// A stream's first frame is frame 0, or starts at sample 0. A stream that
/// a cut starts at frame 12, or at sample 4096, fails
#[test]
fn a_stream_whose_first_frame_is_not_its_first_fails() {
    let mut fixed = FlacFrameNumbers::default();
    let mut variable = FlacFrameNumbers::default();

    assert!(fixed.hold(&header(false, &[12]), 4096).is_err());
    assert!(
        variable
            .hold(&header(true, &[0xE1, 0x80, 0x80]), 4096)
            .is_err()
    );
}

/// A frame of variable block sizes starts at the sample where the frame
/// before it ends. After frames of 1152 and 576 samples from 0, the next
/// frame starts at 1728 (DB 80). One that starts at 2880 (E0 AD 80) follows
/// a missing frame. A frame number among sample numbers fails too
#[test]
fn a_variable_frame_starts_where_the_frame_before_it_ends() {
    let mut numbers = FlacFrameNumbers::default();
    numbers.hold(&header(true, &[0x00]), 1152).unwrap();
    // 1152
    numbers.hold(&header(true, &[0xD2, 0x80]), 576).unwrap();

    let mut missing = FlacFrameNumbers::default();
    missing.hold(&header(true, &[0x00]), 1152).unwrap();
    missing.hold(&header(true, &[0xD2, 0x80]), 576).unwrap();
    let mut fixed_among = FlacFrameNumbers::default();
    fixed_among.hold(&header(true, &[0x00]), 1152).unwrap();

    assert_eq!(numbers.hold(&header(true, &[0xDB, 0x80]), 576), Ok(()));
    assert!(
        missing
            .hold(&header(true, &[0xE0, 0xAD, 0x80]), 576)
            .is_err()
    );
    assert!(fixed_among.hold(&header(false, &[0x01]), 1152).is_err());
}
