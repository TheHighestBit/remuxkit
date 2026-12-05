use bitstream_io::{BigEndian, BitWrite, BitWriter};

use crate::dovi::ivf_file_header;

/// The bytes a frame of these writers holds after its header. No decoder
/// reads them
const BODY: [u8; 8] = [0xA5; 8];

/// The `color_space` of a VP9 picture in BT.709, and of one in RGB (VP9
/// 7.2.2)
const VP9_BT709: u8 = 2;
const VP9_RGB: u8 = 7;

/// A VP8 key frame of a picture of `size`, which shows it (RFC 6386, 9.1).
/// Its frame tag's first bit is 0, its version 0, its `show_frame` 1. The
/// start code follows, then the width and the height in 14 bits each with 2
/// bits of scaling above, here 1, which a reader of the size leaves out
pub fn vp8_key_frame(size: (u16, u16)) -> Vec<u8> {
    let scaled = |side: u16| (side | 1 << 14).to_le_bytes();
    let tag = [0b0001_0000, 0x01, 0x00];

    [
        &tag[..],
        &[0x9D, 0x01, 0x2A],
        &scaled(size.0),
        &scaled(size.1),
        &BODY,
    ]
    .concat()
}

/// A VP8 inter frame, whose frame tag's first bit is 1 (RFC 6386, 9.1).
/// `shown` is its `show_frame`. An alternate reference frame shows none
pub fn vp8_inter_frame(shown: bool) -> Vec<u8> {
    let tag = [0b0000_0001 | u8::from(shown) << 4, 0x01, 0x00];

    [&tag[..], &BODY].concat()
}

/// What a VP9 key frame states of its samples (VP9 6.2.2)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vp9Format {
    /// 0 to 3
    pub profile: u8,
    /// 8, 10 or 12. Profiles 0 and 1 are of 8 bits
    pub bit_depth: u8,
    /// `subsampling_x` and `subsampling_y`. Profiles 0 and 2 are of 4:2:0
    /// and state none
    pub subsampling: (bool, bool),
    /// A picture in RGB, of profile 1 or 3, which is 4:4:4
    pub rgb: bool,
}

/// Profile 0: 8 bits, 4:2:0
pub const VP9_8_BIT_420: Vp9Format = Vp9Format {
    profile: 0,
    bit_depth: 8,
    subsampling: (true, true),
    rgb: false,
};

/// Writes into `w` a VP9 frame's uncompressed header up to `show_frame`
/// (VP9 6.2): the frame marker, the profile's bits, `show_existing_frame`
/// 0, then `frame_type` and `show_frame`
fn vp9_header_start(w: &mut BitWriter<Vec<u8>, BigEndian>, profile: u8, key: bool, shown: bool) {
    w.write::<2, u8>(2).unwrap();
    w.write_bit(profile & 1 == 1).unwrap();
    w.write_bit(profile >> 1 == 1).unwrap();
    if profile == 3 {
        // reserved_zero
        w.write_bit(false).unwrap();
    }
    // show_existing_frame, then a frame_type of 0 for a key frame
    w.write_bit(false).unwrap();
    w.write_bit(!key).unwrap();
    w.write_bit(shown).unwrap();
}

/// The bytes of the header `w` holds, then the frame's body
fn vp9_frame_of(mut w: BitWriter<Vec<u8>, BigEndian>) -> Vec<u8> {
    w.byte_align().unwrap();

    [&w.into_writer()[..], &BODY].concat()
}

/// A VP9 key frame of `format`, of a picture of `size`, which shows it (VP9
/// 6.2): its sync code, its `color_config` and its `frame_size`, then a
/// render size of the frame's size
pub fn vp9_key_frame(format: Vp9Format, size: (u16, u16)) -> Vec<u8> {
    let mut w = BitWriter::endian(Vec::new(), BigEndian);
    vp9_header_start(&mut w, format.profile, true, true);
    // error_resilient_mode, then frame_sync_code
    w.write_bit(false).unwrap();
    w.write::<24, u32>(0x49_83_42).unwrap();
    if format.profile >= 2 {
        // ten_or_twelve_bit
        w.write_bit(format.bit_depth == 12).unwrap();
    }
    let stated_subsampling = format.profile & 1 == 1;
    match format.rgb {
        true => {
            w.write::<3, u8>(VP9_RGB).unwrap();
            // reserved_zero
            w.write_bit(false).unwrap();
        }
        false => {
            w.write::<3, u8>(VP9_BT709).unwrap();
            // color_range
            w.write_bit(false).unwrap();
            if stated_subsampling {
                w.write_bit(format.subsampling.0).unwrap();
                w.write_bit(format.subsampling.1).unwrap();
                // reserved_zero
                w.write_bit(false).unwrap();
            }
        }
    }
    w.write::<16, u16>(size.0 - 1).unwrap();
    w.write::<16, u16>(size.1 - 1).unwrap();
    // render_and_frame_size_different
    w.write_bit(false).unwrap();

    vp9_frame_of(w)
}

/// A VP9 inter frame of `profile` (VP9 6.2). `shown` is its `show_frame`.
/// An alternate reference frame shows none
pub fn vp9_inter_frame(profile: u8, shown: bool) -> Vec<u8> {
    let mut w = BitWriter::endian(Vec::new(), BigEndian);
    vp9_header_start(&mut w, profile, false, shown);
    // error_resilient_mode
    w.write_bit(false).unwrap();

    vp9_frame_of(w)
}

/// A VP9 frame of `profile` that shows the frame in slot 0 again: its
/// `show_existing_frame` is 1 (VP9 6.2)
pub fn vp9_existing_frame_shown(profile: u8) -> Vec<u8> {
    let mut w = BitWriter::endian(Vec::new(), BigEndian);
    w.write::<2, u8>(2).unwrap();
    w.write_bit(profile & 1 == 1).unwrap();
    w.write_bit(profile >> 1 == 1).unwrap();
    if profile == 3 {
        w.write_bit(false).unwrap();
    }
    // show_existing_frame, then frame_to_show_map_idx
    w.write_bit(true).unwrap();
    w.write::<3, u8>(0).unwrap();
    w.byte_align().unwrap();

    w.into_writer()
}

/// A VP9 superframe of `frames`, in their order (VP9 annex B). The index
/// after them lists each frame's size in 2 bytes, little-endian. A byte
/// stands at each end of the index. It starts with the marker 110, then
/// states the bytes of a size and the count of frames, each less 1
pub fn vp9_superframe(frames: &[Vec<u8>]) -> Vec<u8> {
    let count = u8::try_from(frames.len() - 1).expect("at most 8 frames");
    let marker = 0b1100_0000 | 1 << 3 | count;
    let mut out = frames.concat();
    out.push(marker);
    for frame in frames {
        let size = u16::try_from(frame.len()).expect("a frame of 64 KiB at most");
        out.extend_from_slice(&size.to_le_bytes());
    }
    out.push(marker);

    out
}

/// The bytes of an IVF file of `fourcc` with a header of `size` and `rate`,
/// and each of `frames` at its time in steps of that rate. The header
/// counts the frames
pub fn vpx_ivf(
    fourcc: &[u8; 4],
    size: (u16, u16),
    rate: (u32, u32),
    frames: &[(u64, Vec<u8>)],
) -> Vec<u8> {
    let count = u32::try_from(frames.len()).expect("a count of 32 bits");
    let mut file = ivf_file_header(fourcc, size, rate, count).to_vec();
    for (time, frame) in frames {
        let len = u32::try_from(frame.len()).expect("a frame of 4 GiB at most");
        file.extend_from_slice(&len.to_le_bytes());
        file.extend_from_slice(&time.to_le_bytes());
        file.extend_from_slice(frame);
    }

    file
}
