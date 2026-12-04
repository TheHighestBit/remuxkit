use bitstream_io::{BigEndian, BitWrite, BitWriter};

/// The start codes of the units of a VC-1 stream of the Advanced profile
/// (SMPTE 421M, annex E)
const SEQUENCE_HEADER: u8 = 0x0F;
const ENTRY_POINT: u8 = 0x0E;
const FRAME: u8 = 0x0D;

/// The kind of a VC-1 picture, as its PTYPE codes it in a progressive
/// stream of the Advanced profile (SMPTE 421M, 7.1.1.4)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vc1Picture {
    I,
    P,
    B,
}

/// A unit of `start_code` whose header `bits` writes. The header ends with
/// a 1 and the zeros up to a byte. A 3 is put after each two zero bytes that
/// a byte of 3 or less follows, so that no start code arises in the unit
/// (SMPTE 421M, annex E)
fn unit(start_code: u8, bits: impl FnOnce(&mut BitWriter<Vec<u8>, BigEndian>)) -> Vec<u8> {
    let mut writer = BitWriter::endian(Vec::new(), BigEndian);
    bits(&mut writer);
    writer.write_bit(true).unwrap();
    writer.byte_align().unwrap();
    let mut out = vec![0, 0, 1, start_code];
    let mut zeros = 0;
    for byte in writer.into_writer() {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }

    out
}

/// A sequence header of the Advanced profile, of a progressive picture of
/// `width` by `height`, in 4:2:0, without display or HRD fields (SMPTE 421M,
/// 6.1)
pub fn vc1_sequence_header(width: u16, height: u16) -> Vec<u8> {
    unit(SEQUENCE_HEADER, |bits| {
        // PROFILE 3, LEVEL 1, COLORDIFF_FORMAT 1
        bits.write::<2, u8>(3).unwrap();
        bits.write::<3, u8>(1).unwrap();
        bits.write::<2, u8>(1).unwrap();
        // FRMRTQ_POSTPROC, BITRTQ_POSTPROC, POSTPROCFLAG
        bits.write::<3, u8>(0).unwrap();
        bits.write::<5, u8>(0).unwrap();
        bits.write_bit(false).unwrap();
        bits.write::<12, u16>(width / 2 - 1).unwrap();
        bits.write::<12, u16>(height / 2 - 1).unwrap();
        // PULLDOWN, INTERLACE, TFCNTRFLAG, FINTERPFLAG, a reserved 1, PSF,
        // DISPLAY_EXT, HRD_PARAM_FLAG
        for bit in [false, false, false, false, true, false, false, false] {
            bits.write_bit(bit).unwrap();
        }
    })
}

/// An entry point of a closed group of pictures, with no flag set and the
/// quantizer implied by each frame (SMPTE 421M, 6.2)
pub fn vc1_entry_point() -> Vec<u8> {
    unit(ENTRY_POINT, |bits| {
        // BROKEN_LINK, CLOSED_ENTRY, PANSCAN_FLAG, REFDIST_FLAG, LOOPFILTER,
        // FASTUVMC, EXTENDED_MV
        for bit in [false, true, false, false, false, false, false] {
            bits.write_bit(bit).unwrap();
        }
        // DQUANT, VSTRANSFORM, OVERLAP, QUANTIZER
        bits.write::<2, u8>(0).unwrap();
        bits.write_bit(false).unwrap();
        bits.write_bit(false).unwrap();
        bits.write::<2, u8>(0).unwrap();
        // CODED_SIZE_FLAG, RANGE_MAPY_FLAG, RANGE_MAPUV_FLAG
        for bit in [false, false, false] {
            bits.write_bit(bit).unwrap();
        }
    })
}

/// A frame of `picture`, whose header is followed by `payload` bytes of
/// 0xAA. The picture is not one a decoder can show: its header alone is
/// read. The header holds PTYPE, RNDCTRL, a BFRACTION of 1/2 for a B
/// picture, and a PQINDEX of 9 (SMPTE 421M, 7.1.1)
pub fn vc1_frame(picture: Vc1Picture, payload: usize) -> Vec<u8> {
    let mut frame = unit(FRAME, |bits| {
        match picture {
            Vc1Picture::I => bits.write::<3, u8>(0b110).unwrap(),
            Vc1Picture::P => bits.write_bit(false).unwrap(),
            Vc1Picture::B => bits.write::<2, u8>(0b10).unwrap(),
        }
        bits.write_bit(false).unwrap();
        if picture == Vc1Picture::B {
            bits.write::<3, u8>(0).unwrap();
        }
        bits.write::<5, u8>(9).unwrap();
    });
    frame.extend(std::iter::repeat_n(0xAA, payload));

    frame
}
