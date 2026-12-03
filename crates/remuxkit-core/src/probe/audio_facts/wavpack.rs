use super::{AudioFacts, FirstFrame};

/// A WavPack block starts with this ID
const BLOCK_ID: &[u8; 4] = b"wvpk";

/// The bytes of a block's header
const HEADER_BYTES: usize = 32;

/// Where the block's samples of each channel lie in its header, a 32-bit
/// little-endian count
const BLOCK_SAMPLES_AT: usize = 20;

/// Where the flags lie in the block's header, 32 bits little-endian
const FLAGS_AT: usize = 24;

/// The lowest bit of the flags' four bits of sample rate
const RATE_SHIFT: u32 = 23;

/// The sample rates of the flags' rate index. Index 15 names a rate that a
/// metadata sub-block states
const RATES: [u32; 15] = [
    6_000, 8_000, 9_600, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 64_000,
    88_200, 96_000, 192_000,
];

/// The samples and the rate of the first block of `blocks`, WavPack blocks
/// end to end with their headers. mkvmerge states the DefaultDuration of
/// that block (`src/output/p_wavpack.cpp`). A block of no samples, or of a
/// rate that its metadata states, gives none
pub(super) fn read_wavpack_facts(blocks: &[u8]) -> AudioFacts {
    let first_frame = blocks
        .get(..HEADER_BYTES)
        .filter(|header| header.starts_with(BLOCK_ID))
        .and_then(|header| {
            let word = |at: usize| {
                let bytes = header.get(at..at + 4)?;
                Some(u32::from_le_bytes(bytes.try_into().ok()?))
            };
            let samples = word(BLOCK_SAMPLES_AT).filter(|samples| *samples > 0)?;
            let rate = RATES.get((word(FLAGS_AT)? >> RATE_SHIFT & 0xF) as usize)?;
            Some(FirstFrame {
                samples,
                rate: *rate,
                source_bits: None,
            })
        });

    AudioFacts {
        first_frame,
        starts_with_a_frame: blocks.starts_with(BLOCK_ID),
        ..AudioFacts::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A block header of `samples` at the rate index `rate_index`, as the
    /// WavPack file format lays it out: the ID, the block's size, the
    /// version, two bytes of index and total, the total samples, the block's
    /// first sample, its samples, its flags and its CRC
    fn header(samples: u32, rate_index: u32) -> Vec<u8> {
        let mut header = BLOCK_ID.to_vec();
        header.extend(1000u32.to_le_bytes());
        header.extend(0x410u16.to_le_bytes());
        header.extend([0, 0]);
        header.extend(88_200u32.to_le_bytes());
        header.extend(0u32.to_le_bytes());
        header.extend(samples.to_le_bytes());
        // 16 bits a sample, stereo, and the rate
        header.extend((rate_index << 23 | 0x1).to_le_bytes());
        header.extend(0u32.to_le_bytes());
        header.resize(64, 0);

        header
    }

    #[test]
    fn the_first_block_gives_its_samples_and_the_rate_its_flags_name() {
        let first = |header: &[u8]| read_wavpack_facts(header).first_frame;

        assert_eq!(
            first(&header(22_050, 9)),
            Some(FirstFrame {
                samples: 22_050,
                rate: 44_100,
                source_bits: None,
            })
        );
        assert_eq!(first(&header(4_800, 10)).map(|f| f.rate), Some(48_000));
        assert_eq!(first(&header(1_000, 0)).map(|f| f.rate), Some(6_000));
        // a rate its metadata states, and a block of no samples
        assert_eq!(first(&header(22_050, 15)), None);
        assert_eq!(first(&header(0, 9)), None);
        assert_eq!(first(&header(22_050, 9)[..20]), None, "cut short");
        assert_eq!(first(b"RIFF\0\0\0\0WAVEfmt "), None);
    }

    /// The first block starts with the block ID
    #[test]
    fn the_blocks_start_with_a_block_where_they_start_with_its_id() {
        let starts = |blocks: &[u8]| read_wavpack_facts(blocks).starts_with_a_frame;

        assert!(starts(&header(22_050, 9)));
        assert!(!starts(&[&b"TAG"[..], &header(22_050, 9)].concat()));
    }
}
