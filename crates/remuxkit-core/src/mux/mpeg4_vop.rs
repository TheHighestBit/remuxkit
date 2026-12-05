use bitstream_io::{BigEndian, BitRead, BitReader};

/// The start code of a VOP, a picture of MPEG-4 part 2 (ISO/IEC 14496-2,
/// 6.2.5)
const VOP_START: u8 = 0xB6;

/// The start codes of video object layers, 0x120 to 0x12F, less their last
/// 4 bits, which number the layer (ISO/IEC 14496-2, 6.2.3)
const VIDEO_OBJECT_LAYER_STARTS: u8 = 0x20 >> 4;

/// The vop_coding_type of an I-VOP (ISO/IEC 14496-2, table 6-20)
const INTRA_CODED: u8 = 0;

/// The aspect_ratio_info of a pixel aspect ratio stated in two bytes
/// (ISO/IEC 14496-2, table 6-12)
const EXTENDED_PIXEL_ASPECT: u8 = 15;

/// The video_object_layer_shape of a layer of grey shapes (ISO/IEC
/// 14496-2, table 6-14)
const GRAYSCALE_SHAPE: u8 = 3;

/// The bits of a layer's vbv_parameters: the bit rate, the buffer's size
/// and its occupancy, each in two halves behind marker bits (ISO/IEC
/// 14496-2, 6.2.3)
const VBV_PARAMETER_BITS: u32 = 79;

/// The most `modulo_time_base` bits a VOP is read with. Each counts a
/// second (ISO/IEC 14496-2, 6.3.5)
const MOST_SECONDS_AHEAD: u32 = 64;

/// The bits of each VOP's vop_time_increment, which the stream's video
/// object layer states. A layer read in a chunk counts for the VOPs after
/// it
#[derive(Debug, Default)]
pub(super) struct VopTimes {
    time_increment_bits: Option<u32>,
}

/// The bits of vop_time_increment that a video object layer states, whose
/// bits after its start code are `layer`: those of its
/// vop_time_increment_resolution less one, 1 at the least (ISO/IEC
/// 14496-2, 6.3.3). `None` for a layer that does not read so
fn time_increment_bits(layer: &[u8]) -> Option<u32> {
    let mut r = BitReader::endian(layer, BigEndian);
    // random_accessible_vol and video_object_type_indication
    r.skip(9).ok()?;
    let mut verid = 1;
    if r.read_bit().ok()? {
        verid = r.read::<4, u8>().ok()?;
        // video_object_layer_priority
        r.skip(3).ok()?;
    }
    if r.read::<4, u8>().ok()? == EXTENDED_PIXEL_ASPECT {
        r.skip(16).ok()?;
    }
    if r.read_bit().ok()? {
        // chroma_format and low_delay
        r.skip(3).ok()?;
        if r.read_bit().ok()? {
            r.skip(VBV_PARAMETER_BITS).ok()?;
        }
    }
    let shape = r.read::<2, u8>().ok()?;
    if shape == GRAYSCALE_SHAPE && verid != 1 {
        // video_object_layer_shape_extension
        r.skip(4).ok()?;
    }
    // a marker bit
    r.skip(1).ok()?;
    let resolution = r.read::<16, u32>().ok()?;

    match resolution {
        0 => None,
        1 => Some(1),
        resolution => Some(u32::BITS - (resolution - 1).leading_zeros()),
    }
}

/// Whether the VOP whose bits after its start code are `vop` is an I-VOP
/// that is coded. Its vop_time_increment takes `time_increment_bits`.
/// Where those are not known, every I-VOP counts as coded (ISO/IEC
/// 14496-2, 6.2.5)
fn is_a_coded_i_vop(vop: &[u8], time_increment_bits: Option<u32>) -> bool {
    let mut r = BitReader::endian(vop, BigEndian);
    if r.read::<2, u8>().ok() != Some(INTRA_CODED) {
        return false;
    }
    let Some(bits) = time_increment_bits else {
        return true;
    };

    let mut seconds = 0;
    while r.read_bit().ok() == Some(true) {
        seconds += 1;
        if seconds > MOST_SECONDS_AHEAD {
            return false;
        }
    }
    // a marker bit, vop_time_increment and a marker bit, then vop_coded
    let coded = r.skip(1 + bits + 1).and_then(|()| r.read_bit());

    coded.unwrap_or(false)
}

impl VopTimes {
    /// The times of a stream whose format's bytes behind its
    /// BITMAPINFOHEADER are `codec_header`. A video object layer among them
    /// states the bits of the VOPs' times
    pub(super) fn new(codec_header: &[u8]) -> VopTimes {
        let mut times = VopTimes::default();
        times.read_layers(codec_header);

        times
    }

    /// Reads the video object layers among the units of `data` ahead of its
    /// first VOP. The bytes behind that VOP's start code, if one is there
    fn read_layers<'d>(&mut self, data: &'d [u8]) -> Option<&'d [u8]> {
        let mut at = 0;
        while let Some(found) = data[at..].windows(3).position(|code| code == [0, 0, 1]) {
            let code_at = at + found + 3;
            let code = *data.get(code_at)?;
            let after = &data[code_at + 1..];
            if code == VOP_START {
                return Some(after);
            }
            if code >> 4 == VIDEO_OBJECT_LAYER_STARTS {
                self.time_increment_bits = time_increment_bits(after).or(self.time_increment_bits);
            }
            at = code_at;
        }

        None
    }

    /// Whether `chunk`, a frame of the stream, is a keyframe: whether its
    /// first VOP is an I-VOP that is coded. A not-coded VOP stands for a
    /// frame that repeats the one before. A packed bitstream holds one in
    /// the chunk behind a frame that carries a B-VOP (ISO/IEC 14496-2, 6.3.5)
    pub(super) fn is_keyframe(&mut self, chunk: &[u8]) -> bool {
        let vop = self.read_layers(chunk);

        vop.is_some_and(|vop| is_a_coded_i_vop(vop, self.time_increment_bits))
    }
}
