/// The samples at 48 kHz of each frame of an Opus packet, by the
/// configuration number its TOC byte's top five bits give (RFC 6716, 3.1,
/// table 2). SILK takes 10, 20, 40 and 60 ms, Hybrid 10 and 20 ms, and CELT
/// 2.5, 5, 10 and 20 ms
const FRAME_SAMPLES: [u32; 32] = [
    480, 960, 1920, 2880, 480, 960, 1920, 2880, 480, 960, 1920, 2880, 480, 960, 480, 960, 120, 240,
    480, 960, 120, 240, 480, 960, 120, 240, 480, 960, 120, 240, 480, 960,
];

/// The most samples an Opus packet holds: 120 ms at 48 kHz (RFC 6716,
/// 3.2.5)
const MOST_PACKET_SAMPLES: u32 = 5760;

/// The TOC's frame count code of a packet of any number of frames, whose
/// second byte states the count (RFC 6716, 3.2.5)
const ANY_NUMBER_OF_FRAMES: u8 = 3;

/// The bits of a code 3 packet's second byte that count its frames
const FRAME_COUNT: u8 = 0x3F;

/// The bytes of an OpusHead up to its input sample rate, and where that rate
/// lies in it, 32 bits little-endian (RFC 7845, 5.1)
const OPUS_HEAD_BYTES: usize = 16;
const INPUT_RATE_AT: usize = 12;

/// How an OpusHead starts (RFC 7845, 5.1)
const OPUS_HEAD: &[u8] = b"OpusHead";

/// The samples at 48 kHz that the Opus packet `packet` holds: its frames
/// times the samples of each, as its TOC byte states them (RFC 6716, 3.1).
/// Fails by name for a packet that RFC 6716, 3.4, calls malformed: one of no
/// bytes, one of code 3 without its count, one of no frames, and one of
/// more than 120 ms
pub(crate) fn opus_packet_samples(packet: &[u8]) -> Result<u32, String> {
    let Some(&toc) = packet.first() else {
        return Err("an Opus packet holds no bytes".to_owned());
    };

    let frame = FRAME_SAMPLES[usize::from(toc >> 3)];
    let frames = match toc & 0x03 {
        0 => 1,
        1 | 2 => 2,
        _ => {
            let Some(&count) = packet.get(1) else {
                return Err(format!(
                    "an Opus packet of frame count code {ANY_NUMBER_OF_FRAMES} has no byte that \
                     counts its frames"
                ));
            };
            u32::from(count & FRAME_COUNT)
        }
    };
    let samples = frame * frames;
    if frames == 0 || samples > MOST_PACKET_SAMPLES {
        return Err(format!(
            "an Opus packet holds {frames} frames of {frame} samples, where a packet holds 1 to \
             {MOST_PACKET_SAMPLES} samples"
        ));
    }

    Ok(samples)
}

/// The input sample rate that the OpusHead `head` states, in Hz. `None` for
/// a header that does not read, and for one that states 0, which RFC 7845,
/// 5.1, reads as unspecified
pub(crate) fn opus_input_rate(head: &[u8]) -> Option<u32> {
    let head = head
        .get(..OPUS_HEAD_BYTES)
        .filter(|head| head.starts_with(OPUS_HEAD))?;
    let rate = u32::from_le_bytes(*head[INPUT_RATE_AT..].first_chunk()?);

    (rate > 0).then_some(rate)
}
