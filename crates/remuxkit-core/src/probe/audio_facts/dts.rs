use std::io;

use bitstream_io::BitRead;

use super::{AudioFacts, ExtendedSurround, FirstFrame, SpatialAudio, bit_reader, invalid_data};

const DTS_CORE_SYNC: u32 = 0x7FFE_8001;
const DTS_EXSS_SYNC: u32 = 0x6458_2025;
const DTS_XLL_SYNC: u32 = 0x41A2_9547;

/// DTS:X metadata opens with one of these words. The 0xF14000Dx ones
/// include IMAX's
const DTS_X_SYNCS: [u32; 6] = [
    0x0200_0850,
    0xF140_00D0,
    0xF140_00D1,
    0xF140_00D2,
    0xF140_00D3,
    0xF140_00D4,
];

/// The bytes before a DTS:X sync word that follows an extension substream
/// frame's assets
const DTS_X_AFTER_ASSETS: [u8; 6] = [0x3A, 0x42, 0x9B, 0x0A, 0x00, 0x11];

/// DTS:X needs its metadata in this many frames. One match alone could be
/// audio data
const DTS_X_FRAMES: usize = 2;

/// The core's `EXT_AUDIO_ID` of the XCh extension, a discrete back centre
const DTS_EXT_AUDIO_XCH: u8 = 0;

/// The samples of each channel in a PCM sample block of the core (ETSI TS
/// 102 114)
const SAMPLE_BLOCK_SAMPLES: u32 = 32;

/// The core's sample rates by `SFREQ`. 0 is a code that names none (ETSI
/// TS 102 114)
const CORE_RATES: [u32; 16] = [
    0, 8_000, 16_000, 32_000, 0, 0, 11_025, 22_050, 44_100, 0, 0, 12_000, 24_000, 48_000, 0, 0,
];

/// The bits of a sample of the source by the core's `PCMR`. 0 is a code
/// that names none (ETSI TS 102 114)
const SOURCE_BITS: [u8; 8] = [16, 16, 20, 20, 0, 24, 24, 0];

/// DTS-ES comes from the first core. DTS:X comes from the extension
/// substream frames
pub(super) fn read_dts_facts(frames: &[u8]) -> AudioFacts {
    let mut facts = AudioFacts {
        starts_with_a_frame: frame_bytes(frames).is_some_and(|bytes| bytes <= frames.len()),
        ..AudioFacts::default()
    };
    let mut core_read = false;
    let mut frames_with_x = 0;

    let mut rest = frames;
    while let Some(sync) = rest.first_chunk::<4>().map(|w| u32::from_be_bytes(*w)) {
        let size = match sync {
            DTS_CORE_SYNC => {
                let Ok(core) = read_core_header(rest) else {
                    break;
                };

                if !core_read {
                    core_read = true;
                    facts.extended_surround = core.extended_surround;
                    facts.first_frame = core.first_frame;
                }

                core_frame_end(rest, core.frame_size)
            }
            DTS_EXSS_SYNC => {
                let Ok(size) = extension_substream_frame_size(rest) else {
                    break;
                };

                let frame = &rest[..size.min(rest.len())];
                if lossless_frames(frame).any(lossless_frame_holds_dts_x)
                    || holds_dts_x_after_assets(frame)
                {
                    frames_with_x += 1;
                }

                size
            }
            _ => break,
        };

        rest = &rest[size.min(rest.len())..];
    }

    if frames_with_x >= DTS_X_FRAMES {
        facts.spatial = SpatialAudio::DtsX;
    }

    facts
}

/// The bytes of the frame that `bytes` starts with: a core or an extension
/// substream, as its header states them. They may run past `bytes`. A core
/// takes the bytes up to an extension substream that follows it. `None`
/// where `bytes` starts with neither, or with a header that does not read
pub(super) fn frame_bytes(bytes: &[u8]) -> Option<usize> {
    match u32::from_be_bytes(*bytes.first_chunk()?) {
        DTS_CORE_SYNC => {
            let core = read_core_header(bytes).ok()?;
            Some(core_frame_end(bytes, core.frame_size))
        }
        DTS_EXSS_SYNC => extension_substream_frame_size(bytes).ok(),
        _ => None,
    }
}

/// An extension substream after a core starts at the next 32-bit
/// boundary. A core after a core starts at its end
fn core_frame_end(rest: &[u8], frame_size: usize) -> usize {
    let aligned = frame_size.next_multiple_of(4);
    let extension_follows = rest.get(aligned..aligned + 4) == Some(&DTS_EXSS_SYNC.to_be_bytes());

    if extension_follows {
        aligned
    } else {
        frame_size
    }
}

struct CoreHeader {
    frame_size: usize,
    extended_surround: Option<ExtendedSurround>,
    /// `None` for a rate code that names no rate
    first_frame: Option<FirstFrame>,
}

/// DTS-ES is the ES flag of the source PCM resolution, or an XCh extension
fn read_core_header(frame: &[u8]) -> io::Result<CoreHeader> {
    let mut r = bit_reader(frame);
    // sync, frame type, deficit sample count
    r.skip(32 + 1 + 5)?;
    let crc_present = r.read_bit()?;
    let sample_blocks = r.read::<7, u32>()? + 1;
    let frame_size = r.read::<14, u32>()? as usize + 1;
    r.skip(6)?; // the channel arrangement
    let rate = CORE_RATES[usize::from(r.read::<4, u8>()?)];
    // the fields from the bit rate to HDCD
    r.skip(5 + 5)?;
    let extension = r.read::<3, u8>()?;
    let extended_coding = r.read_bit()?;
    // audio sync word insertion, LFE, predictor history
    r.skip(1 + 2 + 1)?;
    if crc_present {
        r.skip(16)?;
    }

    // multirate interpolator, encoder revision, copy history
    r.skip(1 + 4 + 2)?;
    let pcm_resolution = r.read::<3, u8>()?;
    let es = pcm_resolution & 1 != 0;
    let xch = extended_coding && extension == DTS_EXT_AUDIO_XCH;
    let source_bits = SOURCE_BITS[usize::from(pcm_resolution)];

    Ok(CoreHeader {
        frame_size,
        extended_surround: (es || xch).then_some(ExtendedSurround::DtsEs),
        first_frame: (rate > 0).then_some(FirstFrame {
            samples: sample_blocks * SAMPLE_BLOCK_SAMPLES,
            rate,
            source_bits: (source_bits > 0).then_some(source_bits),
        }),
    })
}

fn extension_substream_frame_size(frame: &[u8]) -> io::Result<usize> {
    let mut r = bit_reader(frame);
    // sync, user defined bits, substream index
    r.skip(32 + 8 + 2)?;
    let (header_bits, size_bits) = if r.read_bit()? { (12, 20) } else { (8, 16) };
    r.skip(header_bits)?;

    Ok(r.read_var::<u32>(size_bits)? as usize + 1)
}

/// Each lossless frame is cut to its stated size or to the end of `frame`
fn lossless_frames(frame: &[u8]) -> impl Iterator<Item = &[u8]> {
    let sync = DTS_XLL_SYNC.to_be_bytes();
    (frame.windows(4).enumerate())
        .filter(move |&(_, word)| word == sync)
        .filter_map(move |(at, _)| {
            let size = lossless_frame_size(&frame[at..]).ok()?;
            Some(&frame[at..(at + size).min(frame.len())])
        })
}

/// Only version 1 is read
fn lossless_frame_size(frame: &[u8]) -> io::Result<usize> {
    let mut r = bit_reader(frame);
    r.skip(32)?;
    if r.read::<4, u8>()? != 0 {
        return Err(invalid_data("XLL version"));
    }

    r.skip(8)?; // header size
    let size_bits = r.read::<5, u32>()? + 1;

    Ok(r.read_var::<u32>(size_bits)? as usize + 1)
}

/// The DTS:X sync word sits at a 32-bit boundary past the frame's own sync
/// word
fn lossless_frame_holds_dts_x(frame: &[u8]) -> bool {
    (frame.as_chunks::<4>().0.iter().skip(1))
        .any(|word| DTS_X_SYNCS.contains(&u32::from_be_bytes(*word)))
}

fn holds_dts_x_after_assets(frame: &[u8]) -> bool {
    frame.windows(10).any(|bytes| {
        let sync = u32::from_be_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
        bytes[..6] == DTS_X_AFTER_ASSETS && DTS_X_SYNCS.contains(&sync)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::audio_facts::tests::DTS_HD_MA;

    fn offsets_of(stream: &[u8], sync: u32) -> Vec<usize> {
        (stream.windows(4).enumerate())
            .filter(|&(_, word)| word == sync.to_be_bytes())
            .map(|(at, _)| at)
            .collect()
    }

    /// The fixture with a DTS:X sync word at the end of its first `frames`
    /// lossless frames
    fn with_x_in_lossless_frames(frames: usize) -> Vec<u8> {
        let mut stream = DTS_HD_MA.to_vec();
        let lossless = offsets_of(&stream, DTS_XLL_SYNC);
        assert_eq!(lossless.len(), 2);
        for &at in &lossless[..frames] {
            let size = lossless_frame_size(&stream[at..]).unwrap();
            let last_word = at + (size / 4 - 1) * 4;
            stream[last_word..last_word + 4].copy_from_slice(&DTS_X_SYNCS[0].to_be_bytes());
        }

        stream
    }

    /// DTS:X metadata opens with a sync word at a 32-bit boundary of a
    /// lossless frame. It must be found in two frames
    #[test]
    fn reads_dts_x_from_two_lossless_frames() {
        let spatial = |stream: Vec<u8>| read_dts_facts(&stream).spatial;
        assert_eq!(spatial(with_x_in_lossless_frames(1)), SpatialAudio::None);
        assert_eq!(spatial(with_x_in_lossless_frames(2)), SpatialAudio::DtsX);
    }

    /// The extension substream starts at the 32-bit boundary after a core
    /// whose size is not a multiple of 4
    #[test]
    fn finds_the_extension_substream_after_a_core_of_any_size() {
        let mut stream = with_x_in_lossless_frames(2);
        for at in offsets_of(&stream, DTS_CORE_SYNC) {
            // FSIZE, the frame size less one, is bits 46 to 59
            let fsize = 2010 - 1;
            stream[at + 5] = (stream[at + 5] & 0xFC) | (fsize >> 12) as u8;
            stream[at + 6] = (fsize >> 4) as u8;
            stream[at + 7] = (stream[at + 7] & 0x0F) | ((fsize & 0xF) << 4) as u8;
        }

        let facts = read_dts_facts(&stream);
        assert_eq!(facts.spatial, SpatialAudio::DtsX);
    }

    /// A DTS:X sync word can follow the assets, behind six fixed bytes
    #[test]
    fn reads_dts_x_after_the_assets() {
        let mut stream = DTS_HD_MA.to_vec();
        for at in offsets_of(&stream, DTS_EXSS_SYNC) {
            let end = at + extension_substream_frame_size(&stream[at..]).unwrap();
            stream[end - 10..end - 4].copy_from_slice(&DTS_X_AFTER_ASSETS);
            stream[end - 4..end].copy_from_slice(&DTS_X_SYNCS[1].to_be_bytes());
        }

        assert_eq!(read_dts_facts(&stream).spatial, SpatialAudio::DtsX);
    }
}
