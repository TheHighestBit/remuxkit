/// The sync code and the reserved bit that start a FLAC frame's header, in
/// its first 15 bits (RFC 9639, 9.1)
const SYNC: u64 = 0b111_1111_1111_1100;

/// The subframe types of FLAC (RFC 9639, 9.2.1, table 19)
const CONSTANT: u64 = 0;
const VERBATIM: u64 = 1;
const FIXED_ORDERS: std::ops::RangeInclusive<u64> = 8..=12;
const LPC_ORDERS: std::ops::RangeInclusive<u64> = 32..=63;

/// The bytes of the CRC-16 that ends a frame (RFC 9639, 9.3)
const FRAME_CRC_BYTES: usize = 2;

/// The bits of `bytes`, read from the first byte's top bit on
struct Bits<'b> {
    bytes: &'b [u8],
    /// The bits read
    at: u64,
}

impl Bits<'_> {
    /// The next `count` bits, as an unsigned number. `count` is 64 at the
    /// most. `None` past the bytes' end
    fn read(&mut self, count: u32) -> Option<u64> {
        let mut value = 0u64;
        for _ in 0..count {
            let byte = self.bytes.get(usize::try_from(self.at / 8).ok()?)?;
            let bit = byte >> (7 - self.at % 8) & 1;
            value = value << 1 | u64::from(bit);
            self.at += 1;
        }

        Some(value)
    }

    /// Passes over the next `count` bits. `None` where they run past the
    /// bytes' end
    fn skip(&mut self, count: u64) -> Option<()> {
        let at = self.at.checked_add(count)?;
        if at > self.bytes.len() as u64 * 8 {
            return None;
        }

        self.at = at;
        Some(())
    }

    /// A number coded in unary: the zero bits ahead of the next one bit
    fn unary(&mut self) -> Option<u64> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
        }

        Some(zeros)
    }

    /// Passes over the bits up to the next byte's start
    fn align(&mut self) {
        self.at = self.at.next_multiple_of(8);
    }
}

/// What a frame's header says of the frame's subframes
struct FrameHeader {
    block_size: u64,
    /// The bits a sample of each channel's subframe takes, before its
    /// wasted bits. A side channel takes one more
    channel_bits: Vec<u32>,
}

/// The frame header that `bits` reads next (RFC 9639, 9.1). `stream_bits`
/// is the bits a sample that the STREAMINFO states, which a header of
/// sample size code 0 takes. `None` for a header that does not read, or of
/// a reserved value
fn frame_header(bits: &mut Bits, stream_bits: u32) -> Option<FrameHeader> {
    if bits.read(15)? != SYNC {
        return None;
    }

    // the blocking strategy
    bits.skip(1)?;
    let block_size_code = bits.read(4)?;
    let rate_code = bits.read(4)?;
    let channels_code = bits.read(4)?;
    let sample_bits = match bits.read(3)? {
        0 => stream_bits,
        1 => 8,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        7 => 32,
        _ => return None,
    };
    // the reserved bit, then the frame's or the first sample's number,
    // coded as UTF-8 codes a character: its first byte's leading ones count
    // its bytes
    bits.skip(1)?;
    let first = bits.read(8)?;
    let number_bytes = match (first as u8).leading_ones() {
        0 => 1,
        bytes @ 2..=7 => u64::from(bytes),
        _ => return None,
    };
    bits.skip(8 * (number_bytes - 1))?;
    let block_size = match block_size_code {
        1 => 192,
        code @ 2..=5 => 576 << (code - 2),
        6 => bits.read(8)? + 1,
        7 => bits.read(16)? + 1,
        code @ 8..=15 => 256 << (code - 8),
        _ => return None,
    };
    match rate_code {
        12 => bits.skip(8)?,
        13 | 14 => bits.skip(16)?,
        15 => return None,
        _ => {}
    }
    // the header's CRC-8
    bits.skip(8)?;
    let channel_bits = match channels_code {
        code @ 0..=7 => vec![sample_bits; code as usize + 1],
        // left and side, side and right, mid and side
        8 | 10 => vec![sample_bits, sample_bits + 1],
        9 => vec![sample_bits + 1, sample_bits],
        _ => return None,
    };

    Some(FrameHeader {
        block_size,
        channel_bits,
    })
}

/// Passes over the residual of a subframe of `block_size` samples whose
/// predictor is of `order` (RFC 9639, 9.2.7). `None` for a residual that
/// does not read
fn skip_residual(bits: &mut Bits, block_size: u64, order: u64) -> Option<()> {
    let (parameter_bits, escape) = match bits.read(2)? {
        0 => (4, 15),
        1 => (5, 31),
        _ => return None,
    };
    let partition_order = bits.read(4)?;
    let partitions = 1u64 << partition_order;
    let partition_samples = block_size >> partition_order;
    if partition_samples << partition_order != block_size || partition_samples < order {
        return None;
    }

    for partition in 0..partitions {
        let samples = match partition {
            0 => partition_samples - order,
            _ => partition_samples,
        };
        let parameter = bits.read(parameter_bits)?;
        if parameter == escape {
            let raw_bits = bits.read(5)?;
            bits.skip(samples.checked_mul(raw_bits)?)?;
            continue;
        }

        for _ in 0..samples {
            bits.unary()?;
            bits.skip(parameter)?;
        }
    }

    Some(())
}

/// Passes over the subframe that `bits` reads next, of `block_size`
/// samples of `sample_bits` each (RFC 9639, 9.2). `None` for a subframe
/// that does not read, or of a reserved type
fn skip_subframe(bits: &mut Bits, block_size: u64, sample_bits: u32) -> Option<()> {
    // the zero bit that starts the subframe's header
    if bits.read(1)? != 0 {
        return None;
    }

    let kind = bits.read(6)?;
    let wasted = match bits.read(1)? {
        0 => 0,
        _ => bits.unary()? + 1,
    };
    let sample_bits = u64::from(sample_bits).checked_sub(wasted)?;
    match kind {
        CONSTANT => bits.skip(sample_bits),
        VERBATIM => bits.skip(block_size.checked_mul(sample_bits)?),
        kind if FIXED_ORDERS.contains(&kind) => {
            let order = kind - FIXED_ORDERS.start();
            bits.skip(order * sample_bits)?;
            skip_residual(bits, block_size, order)
        }
        kind if LPC_ORDERS.contains(&kind) => {
            let order = kind - LPC_ORDERS.start() + 1;
            bits.skip(order * sample_bits)?;
            let precision = bits.read(4)?;
            if precision == 0b1111 {
                return None;
            }
            // the shift of 5 bits, then a coefficient of `precision` + 1
            // bits for each order
            bits.skip(5)?;
            bits.skip(order * (precision + 1))?;
            skip_residual(bits, block_size, order)
        }
        _ => None,
    }
}

/// The bytes of the FLAC frame that `bytes` starts with, as its header and
/// its subframes code them, and its CRC-16 after them (RFC 9639, 9). The
/// subframes are read for their lengths, and not decoded. `stream_bits` is
/// the bits a sample that the STREAMINFO states. `None` for a frame that
/// does not read so, or that `bytes` cut short
pub(super) fn flac_frame_length(bytes: &[u8], stream_bits: u32) -> Option<usize> {
    let mut bits = Bits { bytes, at: 0 };
    let header = frame_header(&mut bits, stream_bits)?;
    for sample_bits in header.channel_bits {
        skip_subframe(&mut bits, header.block_size, sample_bits)?;
    }
    bits.align();
    let length = usize::try_from(bits.at / 8).ok()? + FRAME_CRC_BYTES;

    (length <= bytes.len()).then_some(length)
}
