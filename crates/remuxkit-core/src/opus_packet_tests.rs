//! The samples of an Opus packet as its TOC byte states them (RFC 6716,
//! 3.1 and 3.2), and the input sample rate of an OpusHead (RFC 7845, 5.1)

use crate::opus_packet::{opus_input_rate, opus_packet_samples};

/// A TOC byte of configuration `config`, a stereo flag of 0, and frame
/// count code `code` (RFC 6716, 3.1)
fn toc(config: u8, code: u8) -> u8 {
    config << 3 | code
}

/// A frame of each configuration lasts what RFC 6716, table 2, gives it.
/// At 48 kHz 2.5 ms is 120 samples, 5 ms 240, 10 ms 480, 20 ms 960, 40 ms
/// 1920 and 60 ms 2880. A packet of code 0 holds one frame
#[test]
fn a_packet_of_one_frame_lasts_its_configurations_frame() {
    let silk = [480, 960, 1920, 2880];
    let hybrid = [480, 960];
    let celt = [120, 240, 480, 960];
    let mut lasts = Vec::new();
    lasts.extend(silk.repeat(3));
    lasts.extend(hybrid.repeat(2));
    lasts.extend(celt.repeat(4));

    for (config, samples) in (0u8..32).zip(lasts) {
        assert_eq!(
            opus_packet_samples(&[toc(config, 0), 0xAA]),
            Ok(samples),
            "{config}"
        );
    }
}

/// Code 1 and code 2 packets hold two frames, of equal and of different
/// sizes (RFC 6716, 3.2.2 and 3.2.3)
#[test]
fn a_packet_of_code_1_or_2_holds_two_frames() {
    // 20 ms of CELT fullband
    assert_eq!(opus_packet_samples(&[toc(31, 1), 0, 0]), Ok(1920));
    // 10 ms of SILK wideband
    assert_eq!(opus_packet_samples(&[toc(8, 2), 1, 0]), Ok(960));
}

/// A code 3 packet counts its frames in the low six bits of its second
/// byte (RFC 6716, 3.2.5). Six frames of 20 ms make 120 ms, the longest a
/// packet may be. Its VBR and padding flags do not count
#[test]
fn a_packet_of_code_3_holds_the_frames_its_second_byte_counts() {
    assert_eq!(opus_packet_samples(&[toc(31, 3), 6]), Ok(5760));
    assert_eq!(opus_packet_samples(&[toc(3, 3), 0xC2]), Ok(5760));
    assert_eq!(opus_packet_samples(&[toc(16, 3), 48]), Ok(5760));
    assert_eq!(opus_packet_samples(&[toc(16, 3), 3]), Ok(360));
}

/// RFC 6716, 3.4, calls a packet of no bytes malformed (R1), one of code 3
/// of no frames or of more than 120 ms (R5), and one of code 3 without its
/// count byte (R6). Each fails
#[test]
fn a_malformed_packet_fails() {
    assert!(opus_packet_samples(&[]).is_err());
    assert!(opus_packet_samples(&[toc(31, 3)]).is_err());
    assert!(opus_packet_samples(&[toc(31, 3), 0]).is_err());
    // three frames of 60 ms
    assert!(opus_packet_samples(&[toc(3, 3), 3]).is_err());
    // 49 frames of 2.5 ms
    assert!(opus_packet_samples(&[toc(16, 3), 49]).is_err());
}

/// An OpusHead: its magic, version 1, `channels`, a pre-skip of 312, the
/// input sample rate `rate`, no gain, and mapping family 0 (RFC 7845, 5.1)
fn opus_head(channels: u8, rate: u32) -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend([1, channels]);
    head.extend(312u16.to_le_bytes());
    head.extend(rate.to_le_bytes());
    head.extend([0, 0, 0]);
    head
}

/// The input sample rate is the 32 bits after the pre-skip, little-endian.
/// A rate of 0 says the rate is not known (RFC 7845, 5.1)
#[test]
fn an_opus_heads_input_rate_is_read_and_0_is_none() {
    assert_eq!(opus_input_rate(&opus_head(2, 44_100)), Some(44_100));
    assert_eq!(opus_input_rate(&opus_head(1, 24_000)), Some(24_000));
    assert_eq!(opus_input_rate(&opus_head(2, 0)), None);
    assert_eq!(opus_input_rate(&opus_head(2, 48_000)[..15]), None);
    assert_eq!(opus_input_rate(b"OpusTags\0\0\0\0\0\0\0\0\0\0\0"), None);
}
