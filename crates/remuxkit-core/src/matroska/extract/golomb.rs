use std::io;

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;

/// The most leading zeros of an Exp-Golomb code read. A header field of
/// AVC or HEVC takes at most 32
const MOST_LEADING_ZEROS: u32 = 32;

/// An unsigned Exp-Golomb code, ue(v). A code of more than 32 leading
/// zeros fails as invalid data
pub(super) fn read_ue(r: &mut BsIoSliceReader) -> io::Result<u64> {
    let mut leading_zeros = 0;
    while !r.read_bit()? {
        leading_zeros += 1;
        if leading_zeros > MOST_LEADING_ZEROS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "an Exp-Golomb code of more than 32 leading zeros",
            ));
        }
    }
    let rest: u64 = r.read_var(leading_zeros)?;

    Ok((1 << leading_zeros) - 1 + rest)
}

/// A signed Exp-Golomb code, se(v)
pub(super) fn read_se(r: &mut BsIoSliceReader) -> io::Result<i64> {
    let code = read_ue(r)?;
    let magnitude = code.div_ceil(2) as i64;

    Ok(if code % 2 == 1 { magnitude } else { -magnitude })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_read_up_to_32_leading_zeros() {
        // 1, 010, 011, 00100 and 00101: 0, 1, 2, 3 and 4
        let mut r = BsIoSliceReader::from_slice(&[0b1010_0110, 0b0100_0010, 0b1000_0000]);
        let codes: Vec<u64> = (0..5).map(|_| read_ue(&mut r).unwrap()).collect();
        assert_eq!(codes, [0, 1, 2, 3, 4]);

        let mut r = BsIoSliceReader::from_slice(&[0b0100_1110]);
        let signed: Vec<i64> = (0..3).map(|_| read_se(&mut r).unwrap()).collect();
        assert_eq!(signed, [1, -1, 0]);

        // 32 zeros, a 1 and 32 ones: the largest code
        let mut longest = vec![0; 4];
        longest.extend([0xFF; 4]);
        longest.push(0x80);
        let mut r = BsIoSliceReader::from_slice(&longest);
        assert_eq!(read_ue(&mut r).unwrap(), (1 << 33) - 2);

        let mut r = BsIoSliceReader::from_slice(&[0; 9]);
        assert_eq!(
            read_ue(&mut r).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
