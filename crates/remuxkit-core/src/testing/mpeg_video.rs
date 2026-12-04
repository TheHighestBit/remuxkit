use bitstream_io::{BigEndian, BitWrite, BitWriter};

/// The picture_coding_type of each kind of picture (ISO/IEC 13818-2, table
/// 6-12)
pub const MPEG_I_PICTURE: u8 = 1;
pub const MPEG_P_PICTURE: u8 = 2;
pub const MPEG_B_PICTURE: u8 = 3;

/// The picture_structure of each kind of picture (ISO/IEC 13818-2, table
/// 6-14)
pub const MPEG_TOP_FIELD: u8 = 1;
pub const MPEG_BOTTOM_FIELD: u8 = 2;
pub const MPEG_FRAME: u8 = 3;

/// The frame_rate_code of each frame rate the tests write (ISO/IEC
/// 13818-2, table 6-4)
pub const MPEG_23_976: u8 = 1;
pub const MPEG_25: u8 = 3;
pub const MPEG_29_97: u8 = 4;
pub const MPEG_50: u8 = 6;
pub const MPEG_59_94: u8 = 7;

/// A sequence end code (ISO/IEC 13818-2, table 6-1)
pub const MPEG_SEQUENCE_END: [u8; 4] = [0, 0, 1, 0xB7];

/// The extension_start_code_identifier of a sequence extension and of a
/// picture coding extension (ISO/IEC 13818-2, table 6-2)
const SEQUENCE_EXTENSION: u8 = 1;
const PICTURE_CODING_EXTENSION: u8 = 8;

/// The f_code of a motion vector a picture does not have
const NO_MOTION: u8 = 15;

/// The size of every picture the tests write, in pixels
const WIDTH: u16 = 64;
const HEIGHT: u16 = 48;

/// A picture of a stream of ISO/IEC 13818-2, as its picture header and its
/// picture coding extension state it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mpeg2Picture {
    pub temporal_reference: u16,
    /// `MPEG_I_PICTURE`, `MPEG_P_PICTURE` or `MPEG_B_PICTURE`
    pub coding: u8,
    /// `MPEG_TOP_FIELD`, `MPEG_BOTTOM_FIELD` or `MPEG_FRAME`
    pub structure: u8,
    pub top_field_first: bool,
    pub repeat_first_field: bool,
    pub progressive_frame: bool,
}

impl Mpeg2Picture {
    /// A frame picture that shows two fields, top field first
    pub fn frame(temporal_reference: u16, coding: u8) -> Mpeg2Picture {
        Mpeg2Picture {
            temporal_reference,
            coding,
            structure: MPEG_FRAME,
            top_field_first: true,
            repeat_first_field: false,
            progressive_frame: true,
        }
    }

    /// A field picture of `structure`
    pub fn field(temporal_reference: u16, coding: u8, structure: u8) -> Mpeg2Picture {
        Mpeg2Picture {
            structure,
            progressive_frame: false,
            ..Mpeg2Picture::frame(temporal_reference, coding)
        }
    }

    /// The picture, which repeats its first field where `repeats` says so,
    /// with its top field first where `top_first` says so
    pub fn with_fields(self, top_first: bool, repeats: bool) -> Mpeg2Picture {
        Mpeg2Picture {
            top_field_first: top_first,
            repeat_first_field: repeats,
            ..self
        }
    }
}

/// The start code of `value`, then the bits that `bits` writes, padded with
/// zero bits to a whole byte
fn after_start_code(value: u8, bits: impl FnOnce(&mut BitWriter<Vec<u8>, BigEndian>)) -> Vec<u8> {
    let mut writer = BitWriter::endian(Vec::new(), BigEndian);
    bits(&mut writer);
    writer.byte_align().unwrap();

    [&[0, 0, 1, value][..], &writer.into_writer()].concat()
}

/// A sequence header of 64 by 48 square pixels at `frame_rate_code`, and no
/// quantiser matrix (ISO/IEC 13818-2, 6.2.2.1). It is a whole sequence
/// header of ISO/IEC 11172-2
pub fn mpeg1_sequence_header(frame_rate_code: u8) -> Vec<u8> {
    after_start_code(0xB3, |w| {
        w.write_var(12, WIDTH).unwrap();
        w.write_var(12, HEIGHT).unwrap();
        // aspect_ratio_information: square pixels
        w.write_var(4, 1u8).unwrap();
        w.write_var(4, frame_rate_code).unwrap();
        // bit_rate_value, a marker bit and vbv_buffer_size_value
        w.write_var(18, 0x3FFFFu32).unwrap();
        w.write_bit(true).unwrap();
        w.write_var(10, 112u16).unwrap();
        // constrained_parameters_flag and the two load_*_quantiser_matrix
        w.write_var(3, 0u8).unwrap();
    })
}

/// `mpeg1_sequence_header`, then a sequence extension of the Main profile
/// at the Main level that says whether the sequence is `progressive`, of
/// 4:2:0 and of no frame_rate_extension (ISO/IEC 13818-2, 6.2.2.3)
pub fn mpeg2_sequence_header(frame_rate_code: u8, progressive: bool) -> Vec<u8> {
    let extension = after_start_code(0xB5, |w| {
        w.write_var(4, SEQUENCE_EXTENSION).unwrap();
        w.write_var(8, 0x48u8).unwrap();
        w.write_bit(progressive).unwrap();
        // chroma_format 4:2:0, then no size extension
        w.write_var(2, 1u8).unwrap();
        w.write_var(4, 0u8).unwrap();
        // bit_rate_extension, a marker bit, vbv_buffer_size_extension
        w.write_var(12, 0u16).unwrap();
        w.write_bit(true).unwrap();
        w.write_var(8, 0u8).unwrap();
        // low_delay, frame_rate_extension_n and frame_rate_extension_d
        w.write_var(8, 0u8).unwrap();
    });

    [mpeg1_sequence_header(frame_rate_code), extension].concat()
}

/// A group of pictures header with a time_code of 0, `closed_gop` and no
/// broken_link (ISO/IEC 13818-2, 6.2.2.6)
pub fn mpeg_group_of_pictures(closed_gop: bool) -> Vec<u8> {
    after_start_code(0xB8, |w| {
        // drop_frame_flag, hours and minutes, a marker bit, seconds and
        // pictures
        w.write_var(12, 0u16).unwrap();
        w.write_bit(true).unwrap();
        w.write_var(12, 0u16).unwrap();
        w.write_bit(closed_gop).unwrap();
        w.write_bit(false).unwrap();
    })
}

/// A picture header (ISO/IEC 13818-2, 6.2.3), then one slice of no
/// macroblocks. The picture has no coding extension, as a picture of
/// ISO/IEC 11172-2 has none
pub fn mpeg1_picture(temporal_reference: u16, coding: u8) -> Vec<u8> {
    let header = after_start_code(0x00, |w| {
        w.write_var(10, temporal_reference).unwrap();
        w.write_var(3, coding).unwrap();
        // vbv_delay
        w.write_var(16, 0xFFFFu16).unwrap();
        // full_pel and f_code of each motion vector the picture has
        for _ in 0..(coding.min(MPEG_B_PICTURE) - 1) {
            w.write_bit(false).unwrap();
            w.write_var(3, 7u8).unwrap();
        }
        // extra_bit_picture
        w.write_bit(false).unwrap();
    });
    // quantiser_scale_code and extra_bit_slice
    let slice = [0, 0, 1, 0x01, 0x40, 0x00];

    [header, slice.to_vec()].concat()
}

/// `mpeg1_picture` with the picture coding extension of `picture`
/// (ISO/IEC 13818-2, 6.2.3.1) between its header and its slice
pub fn mpeg2_picture(picture: Mpeg2Picture) -> Vec<u8> {
    let mut bytes = mpeg1_picture(picture.temporal_reference, picture.coding);
    let slice = bytes.split_off(bytes.len() - 6);
    let f_codes = match picture.coding {
        MPEG_I_PICTURE => [NO_MOTION; 4],
        MPEG_P_PICTURE => [1, 1, NO_MOTION, NO_MOTION],
        _ => [1; 4],
    };
    let extension = after_start_code(0xB5, |w| {
        w.write_var(4, PICTURE_CODING_EXTENSION).unwrap();
        for f_code in f_codes {
            w.write_var(4, f_code).unwrap();
        }
        // intra_dc_precision
        w.write_var(2, 0u8).unwrap();
        w.write_var(2, picture.structure).unwrap();
        w.write_bit(picture.top_field_first).unwrap();
        // frame_pred_frame_dct, concealment_motion_vectors, q_scale_type,
        // intra_vlc_format and alternate_scan
        w.write_var(5, 0u8).unwrap();
        w.write_bit(picture.repeat_first_field).unwrap();
        // chroma_420_type follows progressive_frame in 4:2:0
        w.write_bit(picture.progressive_frame).unwrap();
        w.write_bit(picture.progressive_frame).unwrap();
        // composite_display_flag
        w.write_bit(false).unwrap();
    });

    [bytes, extension, slice].concat()
}
