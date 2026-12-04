use std::io;

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;

use super::obu::{OBU_SEQUENCE_HEADER, ParsedObu};
use crate::probe::{CodedLevel, Tier};

/// The `seq_profile` whose streams are 4:4:4
const PROFILE_HIGH: u64 = 1;

/// The `seq_profile` whose streams may have 12 bits and any subsampling
const PROFILE_PROFESSIONAL: u64 = 2;

/// `color_primaries`, `transfer_characteristics` and `matrix_coefficients`
/// of sRGB. A stream of these codes takes the full range at 4:4:4 without
/// saying so (AV1 5.5.2)
const SRGB: [u8; 3] = [1, 13, 0];

/// What an AV1 sequence header codes of the first operating point's level
/// and of the colour (AV1 5.5.1, 5.5.2)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SequenceFacts {
    /// The `seq_level_idx` and the `seq_tier` of the first operating point
    pub(crate) level: CodedLevel,
    /// The colour primaries, the transfer and the matrix. `None` without a
    /// colour description
    pub(crate) colour: Option<[u8; 3]>,
    /// `color_range`: whether the samples take the full range
    pub(crate) full_range: bool,
    /// `chroma_sample_position`: 0 for unknown, 1 for left, 2 for
    /// top-left. `None` for a stream without 4:2:0 chroma
    pub(crate) sample_position: Option<u8>,
    pub(crate) seq_profile: u8,
    /// Every frame is a shown key frame. Its header leaves out the fields
    /// that would say so
    pub(crate) reduced_still_picture_header: bool,
    /// The `operating_point_idc` of the first operating point. 0 for a
    /// reduced still picture header
    pub(crate) operating_point_idc: u16,
    /// `max_frame_width_minus_1` and `max_frame_height_minus_1`, each plus 1
    pub(crate) max_frame_size: (u32, u32),
    pub(crate) high_bitdepth: bool,
    pub(crate) twelve_bit: bool,
    pub(crate) mono_chrome: bool,
    /// `subsampling_x` and `subsampling_y`. A stream without chroma has
    /// both
    pub(crate) subsampling: (bool, bool),
}

/// What the last sequence header among `obus` codes. `None` without one,
/// and for one that cannot be read
pub(crate) fn sequence_facts(obus: &[ParsedObu]) -> Option<SequenceFacts> {
    let header = (obus.iter()).rfind(|obu| obu.obu_type() == OBU_SEQUENCE_HEADER)?;

    read_facts(header.payload()).ok()
}

/// What the sequence header OBU whose payload is `payload` codes. Each
/// field between the level and the colour config is read past
fn read_facts(payload: &[u8]) -> io::Result<SequenceFacts> {
    let mut read = BsIoSliceReader::from_slice(payload);
    let profile = read.read_var::<u64>(3)?;
    // still_picture
    read.read_bit()?;
    let reduced_still_picture_header = read.read_bit()?;

    let (level, operating_point_idc) = match reduced_still_picture_header {
        true => {
            let level = CodedLevel {
                code: read.read::<5, u8>()?,
                tier: Tier::Main,
            };
            (level, 0)
        }
        false => read_operating_points(&mut read)?,
    };

    // the maximum picture size, in sides of as many bits as the fields
    // before them say
    let width_bits = read.read_var::<u32>(4)? + 1;
    let height_bits = read.read_var::<u32>(4)? + 1;
    let max_width = read.read_var::<u32>(width_bits)? + 1;
    let max_height = read.read_var::<u32>(height_bits)? + 1;
    if !reduced_still_picture_header && read.read_bit()? {
        // delta_frame_id_length_minus_2 and additional_frame_id_length_minus_1
        read.skip_n(7)?;
    }

    // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    read.skip_n(3)?;
    if !reduced_still_picture_header {
        skip_inter_tools(&mut read)?;
    }

    // enable_superres, enable_cdef, enable_restoration
    read.skip_n(3)?;

    let colour_config = read_colour_config(&mut read, profile)?;

    Ok(SequenceFacts {
        level,
        colour: colour_config.colour,
        full_range: colour_config.full_range,
        sample_position: colour_config.sample_position,
        // `seq_profile` takes 3 bits
        seq_profile: profile as u8,
        reduced_still_picture_header,
        operating_point_idc,
        max_frame_size: (max_width, max_height),
        high_bitdepth: colour_config.high_bitdepth,
        twelve_bit: colour_config.twelve_bit,
        mono_chrome: colour_config.mono_chrome,
        subsampling: colour_config.subsampling,
    })
}

/// Reads the timing info, the decoder model info and the operating points
/// of a sequence header without a reduced still picture header, for the
/// level, the tier and the `operating_point_idc` of the first operating
/// point
fn read_operating_points(read: &mut BsIoSliceReader) -> io::Result<(CodedLevel, u16)> {
    let mut decoder_model_info_present = false;
    let mut buffer_delay_bits = 0;
    if read.read_bit()? {
        // num_units_in_display_tick and time_scale, then
        // equal_picture_interval and num_ticks_per_picture_minus_1
        read.skip_n(64)?;
        if read.read_bit()? {
            skip_uvlc(read)?;
        }

        decoder_model_info_present = read.read_bit()?;
        if decoder_model_info_present {
            buffer_delay_bits = read.read_var::<u32>(5)? + 1;
            // num_units_in_decoding_tick, buffer_removal_time_length_minus_1
            // and frame_presentation_time_length_minus_1
            read.skip_n(32 + 5 + 5)?;
        }
    }

    let initial_display_delay_present = read.read_bit()?;
    let operating_points = read.read_var::<u32>(5)? + 1;
    let mut first = None;
    for _ in 0..operating_points {
        let operating_point_idc = read.read::<12, u16>()?;
        let code = read.read::<5, u8>()?;
        // a level past 3.3 is followed by its tier
        let tier = match code > 7 && read.read_bit()? {
            true => Tier::High,
            false => Tier::Main,
        };
        first.get_or_insert((CodedLevel { code, tier }, operating_point_idc));
        // decoder_buffer_delay, encoder_buffer_delay and low_delay_mode_flag
        if decoder_model_info_present && read.read_bit()? {
            read.skip_n(2 * buffer_delay_bits + 1)?;
        }
        // initial_display_delay_minus_1
        if initial_display_delay_present && read.read_bit()? {
            read.skip_n(4)?;
        }
    }

    // there is one operating point at the least
    let level = CodedLevel {
        code: 0,
        tier: Tier::Main,
    };

    Ok(first.unwrap_or((level, 0)))
}

/// Reads past the inter coding tools of a sequence header without a
/// reduced still picture header: the flags from enable_interintra_compound
/// to order_hint_bits_minus_1
fn skip_inter_tools(read: &mut BsIoSliceReader) -> io::Result<()> {
    // enable_interintra_compound, enable_masked_compound,
    // enable_warped_motion, enable_dual_filter
    read.skip_n(4)?;
    let enable_order_hint = read.read_bit()?;
    if enable_order_hint {
        // enable_jnt_comp and enable_ref_frame_mvs
        read.skip_n(2)?;
    }

    // seq_choose_screen_content_tools set means screen content tools are
    // chosen per frame, which counts as forcing them
    let force_screen_content_tools = read.read_bit()? || read.read_bit()?;
    if force_screen_content_tools && !read.read_bit()? {
        // seq_force_integer_mv
        read.skip_n(1)?;
    }
    if enable_order_hint {
        // order_hint_bits_minus_1
        read.skip_n(3)?;
    }

    Ok(())
}

/// The colour config of a sequence header, as `SequenceFacts` holds it
/// (AV1 5.5.2)
struct ColourConfig {
    high_bitdepth: bool,
    twelve_bit: bool,
    mono_chrome: bool,
    colour: Option<[u8; 3]>,
    full_range: bool,
    subsampling: (bool, bool),
    sample_position: Option<u8>,
}

/// Reads the colour config of a stream of `seq_profile` `profile`
fn read_colour_config(read: &mut BsIoSliceReader, profile: u64) -> io::Result<ColourConfig> {
    let high_bitdepth = read.read_bit()?;
    let twelve_bit = profile == PROFILE_PROFESSIONAL && high_bitdepth && read.read_bit()?;
    let mono_chrome = profile != PROFILE_HIGH && read.read_bit()?;
    let colour = match read.read_bit()? {
        true => Some([
            read.read::<8, u8>()?,
            read.read::<8, u8>()?,
            read.read::<8, u8>()?,
        ]),
        false => None,
    };
    let config = |full_range, subsampling, sample_position| ColourConfig {
        high_bitdepth,
        twelve_bit,
        mono_chrome,
        colour,
        full_range,
        subsampling,
        sample_position,
    };

    if mono_chrome {
        return Ok(config(read.read_bit()?, (true, true), None));
    }
    if colour == Some(SRGB) {
        return Ok(config(true, (false, false), None));
    }

    let full_range = read.read_bit()?;
    let (subsampled_x, subsampled_y) = match profile {
        0 => (true, true),
        PROFILE_HIGH => (false, false),
        _ if twelve_bit => {
            let x = read.read_bit()?;
            (x, x && read.read_bit()?)
        }
        _ => (true, false),
    };
    let sample_position = match subsampled_x && subsampled_y {
        true => Some(read.read::<2, u8>()?),
        false => None,
    };

    Ok(config(
        full_range,
        (subsampled_x, subsampled_y),
        sample_position,
    ))
}

/// Reads past a uvlc() code (AV1 4.10.3)
fn skip_uvlc(read: &mut BsIoSliceReader) -> io::Result<()> {
    let mut leading_zeros = 0u32;
    while !read.read_bit()? {
        leading_zeros += 1;
    }

    if leading_zeros < 32 {
        read.skip_n(leading_zeros)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;

    use super::*;

    /// The bits of `fields`, each `(bits, value)`, then the trailing bits
    fn payload(fields: &[(u32, u64)]) -> Vec<u8> {
        let mut w = BitstreamIoWriter::with_capacity(64);
        for &(bits, value) in fields {
            w.write_var(bits, value).unwrap();
        }
        w.write_bit(true).unwrap();
        w.byte_align().unwrap();
        w.into_inner()
    }

    #[test]
    fn the_colour_is_read_past_timing_decoder_models_and_operating_points() {
        let header = payload(&[
            // profile 0, no still picture, a full header
            (3, 0),
            (1, 0),
            (1, 0),
            // timing info with equal_picture_interval and a uvlc of 0
            (1, 1),
            (32, 1001),
            (32, 24000),
            (1, 1),
            (1, 1),
            // decoder model info, with buffer delays of 5 bits
            (1, 1),
            (5, 4),
            (32, 1),
            (5, 0),
            (5, 0),
            // initial_display_delay_present_flag, then two operating points
            (1, 1),
            (5, 1),
            // level 5.1, high tier, a decoder model and a display delay
            (12, 0),
            (5, 13),
            (1, 1),
            (1, 1),
            (5, 3),
            (5, 3),
            (1, 0),
            (1, 1),
            (4, 9),
            // level 3.1, no tier, no model, no delay
            (12, 0x101),
            (5, 5),
            (1, 0),
            (1, 0),
            // 3840 by 2160 in sides of 12 bits, with frame ids
            (4, 11),
            (4, 11),
            (12, 3839),
            (12, 2159),
            (1, 1),
            (4, 0),
            (3, 0),
            // superblocks, filter intra, intra edge
            (3, 0b111),
            // the inter tools with order hints: screen content tools forced,
            // integer motion vectors not chosen
            (4, 0b1111),
            (1, 1),
            (2, 0b11),
            (1, 0),
            (1, 1),
            (1, 0),
            (1, 1),
            (3, 6),
            // superres, cdef, restoration
            (3, 0b011),
            // 10 bits, colour, BT.2020 PQ, limited range, top-left siting
            (1, 1),
            (1, 0),
            (1, 1),
            (8, 9),
            (8, 16),
            (8, 9),
            (1, 0),
            (2, 2),
            (1, 0),
            (1, 0),
        ]);

        assert_eq!(
            read_facts(&header).unwrap(),
            SequenceFacts {
                level: CodedLevel {
                    code: 13,
                    tier: Tier::High,
                },
                colour: Some([9, 16, 9]),
                full_range: false,
                sample_position: Some(2),
                seq_profile: 0,
                reduced_still_picture_header: false,
                operating_point_idc: 0,
                max_frame_size: (3840, 2160),
                high_bitdepth: true,
                twelve_bit: false,
                mono_chrome: false,
                subsampling: (true, true),
            }
        );
    }

    #[test]
    fn a_still_picture_and_srgb_code_less() {
        let still = payload(&[
            // profile 0, a reduced still picture header at level 4.0
            (3, 0),
            (1, 1),
            (1, 1),
            (5, 8),
            (4, 7),
            (4, 7),
            (8, 255),
            (8, 255),
            (3, 0),
            (3, 0),
            // 8 bits, no colour description, full range, unknown siting
            (1, 0),
            (1, 0),
            (1, 0),
            (1, 1),
            (2, 0),
            (1, 0),
            (1, 0),
        ]);
        let facts = read_facts(&still).unwrap();
        assert_eq!(
            (
                facts.level,
                facts.colour,
                facts.full_range,
                facts.sample_position
            ),
            (
                CodedLevel {
                    code: 8,
                    tier: Tier::Main
                },
                None,
                true,
                Some(0)
            )
        );

        // profile 1 is 4:4:4, and sRGB takes the full range unsaid
        let srgb = payload(&[
            (3, 1),
            (1, 1),
            (1, 1),
            (5, 4),
            (4, 7),
            (4, 7),
            (8, 255),
            (8, 255),
            (3, 0),
            (3, 0),
            (1, 0),
            (1, 1),
            (8, 1),
            (8, 13),
            (8, 0),
            (1, 0),
            (1, 0),
        ]);
        let facts = read_facts(&srgb).unwrap();
        assert_eq!(
            (facts.colour, facts.full_range, facts.sample_position),
            (Some(SRGB), true, None)
        );
        assert!(read_facts(&still[..2]).is_err(), "cut short");
    }
}
