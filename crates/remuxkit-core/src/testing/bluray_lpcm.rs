/// The rate code of 48 kHz in an LPCM header (`libavcodec/pcm-bluray.c`)
const RATE_48_KHZ: u8 = 1;

/// The channels of a Blu-ray's LPCM: the channel assignment that its header
/// states, and the channels it holds (`libavcodec/pcm-bluray.c`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlurayLpcmLayout {
    pub assignment: u8,
    pub channels: usize,
}

impl BlurayLpcmLayout {
    /// The channels each sample takes on the disc. A disc stores an odd
    /// count with one more channel, which holds nothing
    pub fn stored_channels(self) -> usize {
        self.channels.next_multiple_of(2)
    }
}

/// One channel
pub const LPCM_MONO: BlurayLpcmLayout = BlurayLpcmLayout {
    assignment: 1,
    channels: 1,
};

/// L, R
pub const LPCM_STEREO: BlurayLpcmLayout = BlurayLpcmLayout {
    assignment: 3,
    channels: 2,
};

/// L, R, C
pub const LPCM_3_0: BlurayLpcmLayout = BlurayLpcmLayout {
    assignment: 4,
    channels: 3,
};

/// L, R, C, LS, RS, LFE
pub const LPCM_5_1: BlurayLpcmLayout = BlurayLpcmLayout {
    assignment: 9,
    channels: 6,
};

/// L, R, C, LS, Rls, Rrs, RS, LFE
pub const LPCM_7_1: BlurayLpcmLayout = BlurayLpcmLayout {
    assignment: 11,
    channels: 8,
};

/// The payload of a PES packet of a Blu-ray's LPCM of `layout`, at 48 kHz
/// and `bits` a sample: 16, 20 or 24. It holds `samples` of each channel
/// from sample `from`.
///
/// It is a header of 4 bytes, then each sample of each channel big-endian,
/// in the disc's order of the channels. A sample of 20 or 24 bits takes 3
/// bytes. `sample(channel, n)` is the value of sample `n` of `channel`. The
/// channel a disc adds to an odd count holds 0
pub fn bluray_lpcm_payload(
    layout: BlurayLpcmLayout,
    bits: u8,
    (from, samples): (usize, usize),
    sample: impl Fn(usize, usize) -> i32,
) -> Vec<u8> {
    let sample_bytes = usize::from(bits.div_ceil(8));
    let bytes = samples * layout.stored_channels() * sample_bytes;
    let bits_code = match bits {
        16 => 1,
        20 => 2,
        _ => 3,
    };
    let mut out = (bytes as u16).to_be_bytes().to_vec();
    out.extend([layout.assignment << 4 | RATE_48_KHZ, bits_code << 6]);
    for n in from..from + samples {
        for channel in 0..layout.stored_channels() {
            let value = match channel < layout.channels {
                true => sample(channel, n),
                false => 0,
            };
            out.extend(&value.to_be_bytes()[4 - sample_bytes..]);
        }
    }

    out
}
