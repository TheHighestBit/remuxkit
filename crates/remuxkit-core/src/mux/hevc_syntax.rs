use std::io;

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;
use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use hevc_parser::utils::clear_start_code_emulation_prevention_3_byte;

use crate::dovi::{Nal, PayloadBuf, Transcriber, copy_profile_tier_level, frame_duration_nanos};

/// The NAL unit types of ITU-T H.265, table 7-1, that the framer tells
/// apart
pub(super) const TRAIL_N: u8 = 0;
pub(super) const TSA_N: u8 = 2;
pub(super) const STSA_N: u8 = 4;
pub(super) const RADL_N: u8 = 6;
pub(super) const RADL_R: u8 = 7;
pub(super) const RASL_N: u8 = 8;
pub(super) const RASL_R: u8 = 9;
pub(super) const RSV_VCL_N10: u8 = 10;
pub(super) const RSV_VCL_N12: u8 = 12;
pub(super) const RSV_VCL_N14: u8 = 14;
pub(super) const BLA_W_LP: u8 = 16;
pub(super) const BLA_N_LP: u8 = 18;
pub(super) const IDR_W_RADL: u8 = 19;
pub(super) const IDR_N_LP: u8 = 20;
pub(super) const CRA_NUT: u8 = 21;
pub(super) const RSV_IRAP_VCL23: u8 = 23;
pub(super) const VPS_NUT: u8 = 32;
pub(super) const SPS_NUT: u8 = 33;
pub(super) const PPS_NUT: u8 = 34;
pub(super) const EOS_NUT: u8 = 36;
pub(super) const EOB_NUT: u8 = 37;
pub(super) const FD_NUT: u8 = 38;
pub(super) const PREFIX_SEI_NUT: u8 = 39;
pub(super) const SUFFIX_SEI_NUT: u8 = 40;
pub(super) const RSV_NVCL45: u8 = 45;
pub(super) const RSV_NVCL47: u8 = 47;
pub(super) const UNSPEC56: u8 = 56;
pub(super) const UNSPEC61: u8 = 61;
/// A Dolby Vision RPU
pub(super) const UNSPEC62: u8 = 62;
/// A unit of a Dolby Vision enhancement layer, behind a header of its own
pub(super) const UNSPEC63: u8 = 63;

/// The slice_type of an I slice (H.265 table 7-7)
const I_SLICE: u64 = 2;

/// The bytes of a NAL unit header (H.265 7.3.1.2)
pub(super) const HEADER_BYTES: usize = 2;

/// The bytes of a slice that its header up to its picture order count fits
/// in. Those fields take less than 8 bytes where each holds a value of its
/// range. Emulation prevention bytes add half as many again at the most
const SLICE_HEAD_BYTES: usize = 32;

/// The aspect_ratio_idc that gives the sample aspect ratio in two fields of
/// its own (H.265 table E.1)
const EXTENDED_SAR: u8 = 255;

/// The sample aspect ratio of each aspect_ratio_idc from 1 to 16 (H.265
/// table E.1)
const SAMPLE_ASPECT_RATIOS: [(u32, u32); 16] = [
    (1, 1),
    (12, 11),
    (10, 11),
    (16, 11),
    (40, 33),
    (24, 11),
    (20, 11),
    (32, 11),
    (80, 33),
    (18, 11),
    (15, 11),
    (64, 33),
    (160, 99),
    (4, 3),
    (3, 2),
    (2, 1),
];

/// The payloadType of user data unregistered
const USER_DATA_UNREGISTERED: u64 = 5;

/// The bytes of the UUID that starts the payload of user data unregistered
pub(super) const UUID_BYTES: usize = 16;

/// The longest Exp-Golomb code the framer reads, in leading zero bits. A
/// field of H.265 that the framer reads holds 32 bits at the most
const MOST_LEADING_ZEROS: u32 = 32;

/// The highest sps_seq_parameter_set_id (H.265 7.4.3.2.1)
const MOST_SPS_ID: u64 = 15;

/// The highest pps_pic_parameter_set_id (H.265 7.4.3.3.1)
const MOST_PPS_ID: u64 = 63;

/// The nal_unit_type of `nal`, a unit that holds its header
pub(super) fn unit_type(nal: Nal) -> u8 {
    nal[0] >> 1 & 0x3F
}

/// The nuh_layer_id of `nal`, a unit that holds its header
pub(super) fn layer_id(nal: Nal) -> u8 {
    (nal[0] & 1) << 5 | nal[1] >> 3
}

/// The TemporalId of `nal`, a unit that holds its header. `None` where
/// nuh_temporal_id_plus1 is 0, which H.265 does not allow
pub(super) fn temporal_id(nal: Nal) -> Option<u8> {
    (nal[1] & 0x07).checked_sub(1)
}

/// Whether a picture of slices of `kind` is a sub-layer non-reference
/// picture: one that no picture of its sub-layer refers to
pub(super) fn is_sub_layer_non_reference(kind: u8) -> bool {
    matches!(
        kind,
        TRAIL_N | TSA_N | STSA_N | RADL_N | RASL_N | RSV_VCL_N10 | RSV_VCL_N12 | RSV_VCL_N14
    )
}

/// Whether slices of `kind` are those of an IRAP picture (H.265 table 7-1)
pub(super) fn is_irap(kind: u8) -> bool {
    (BLA_W_LP..=RSV_IRAP_VCL23).contains(&kind)
}

/// What the framer reads of an SPS (H.265 7.3.2.2)
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SpsFacts {
    /// sps_seq_parameter_set_id
    pub(super) id: u64,
    pub(super) max_sub_layers_minus1: u8,
    pub(super) temporal_id_nesting: bool,
    /// The profile_tier_level ahead of its sub-layers: the general
    /// profile's space, tier and number, its compatibility flags, its
    /// constraint flags and general_level_idc, 12 bytes
    pub(super) general_profile: [u8; 12],
    pub(super) chroma_format_idc: u8,
    pub(super) separate_colour_plane: bool,
    /// The picture's width and height inside the conformance window
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) bit_depth_luma_minus8: u8,
    pub(super) bit_depth_chroma_minus8: u8,
    /// The bits of slice_pic_order_cnt_lsb
    pub(super) order_count_bits: u32,
    /// The VUI's sample aspect ratio, as its width and its height. `None`
    /// where the VUI states none
    pub(super) sample_aspect_ratio: Option<(u32, u32)>,
    /// The VUI's field_seq_flag. Each picture of a stream that sets it is a
    /// field
    pub(super) field_seq: bool,
    /// The whole nanoseconds of a tick of the VUI's timing. `None` where
    /// the VUI states no timing
    pub(super) frame_nanos: Option<u64>,
}

/// The fields of an SPS from its start to log2_max_pic_order_cnt_lsb_minus4
/// (H.265 7.3.2.2)
struct SpsHead {
    max_sub_layers_minus1: u64,
    temporal_id_nesting: bool,
    id: u64,
    chroma_format_idc: u64,
    separate_colour_plane: bool,
    width: u64,
    height: u64,
    /// conf_win_left_offset, conf_win_right_offset, conf_win_top_offset and
    /// conf_win_bottom_offset
    window: [u64; 4],
    bit_depth_luma_minus8: u64,
    bit_depth_chroma_minus8: u64,
    log2_max_pic_order_cnt_lsb_minus4: u64,
}

/// What the framer reads of `sps`, an SPS with its header and its
/// emulation prevention bytes. `None` for an SPS that ends ahead of the
/// fields, or holds a value out of their range
pub(super) fn sps_facts(sps: Nal) -> Option<SpsFacts> {
    let rbsp = clear_start_code_emulation_prevention_3_byte(sps);
    // the header, then a byte of the VPS's id, the sub-layers and the
    // nesting flag
    let general_profile = *rbsp.get(HEADER_BYTES + 1..)?.first_chunk::<12>()?;
    let head = sps_head(&rbsp).ok()?;
    let in_range = head.id <= MOST_SPS_ID
        && head.chroma_format_idc <= 3
        && head.bit_depth_luma_minus8 <= 8
        && head.bit_depth_chroma_minus8 <= 8
        && head.log2_max_pic_order_cnt_lsb_minus4 <= 12;
    if !in_range {
        return None;
    }

    // the window's offsets count in chroma samples, of these luma samples
    // each (H.265 table 6-1)
    let chroma_array = !head.separate_colour_plane;
    let sub_width = match head.chroma_format_idc {
        1 | 2 if chroma_array => 2,
        _ => 1,
    };
    let sub_height = match head.chroma_format_idc {
        1 if chroma_array => 2,
        _ => 1,
    };
    let [left, right, top, bottom] = head.window;
    let inside = |whole: u64, sub: u64, before: u64, after: u64| {
        let offsets = before.saturating_add(after);
        u32::try_from(whole.saturating_sub(sub * offsets)).ok()
    };

    Some(SpsFacts {
        id: head.id,
        max_sub_layers_minus1: head.max_sub_layers_minus1 as u8,
        temporal_id_nesting: head.temporal_id_nesting,
        general_profile,
        chroma_format_idc: head.chroma_format_idc as u8,
        separate_colour_plane: head.separate_colour_plane,
        width: inside(head.width, sub_width, left, right)?,
        height: inside(head.height, sub_height, top, bottom)?,
        bit_depth_luma_minus8: head.bit_depth_luma_minus8 as u8,
        bit_depth_chroma_minus8: head.bit_depth_chroma_minus8 as u8,
        order_count_bits: head.log2_max_pic_order_cnt_lsb_minus4 as u32 + 4,
        sample_aspect_ratio: sample_aspect_ratio(&rbsp),
        field_seq: field_seq(&rbsp),
        frame_nanos: frame_duration_nanos(sps),
    })
}

/// The head of the SPS `rbsp`, without its emulation prevention bytes
fn sps_head(rbsp: &[u8]) -> io::Result<SpsHead> {
    let mut t = Transcriber {
        read: BsIoSliceReader::from_slice(rbsp),
        written: BitstreamIoWriter::with_capacity(rbsp.len()),
    };
    t.bits(8 * HEADER_BYTES as u32)?;
    // sps_video_parameter_set_id
    t.bits(4)?;
    let max_sub_layers_minus1 = t.bits(3)?;
    let temporal_id_nesting = t.bit()?;
    copy_profile_tier_level(&mut t, max_sub_layers_minus1 as usize)?;
    let r = &mut t.read;
    let id = exp_golomb(r)?;
    let chroma_format_idc = exp_golomb(r)?;
    let separate_colour_plane = chroma_format_idc == 3 && r.read_bit()?;
    let width = exp_golomb(r)?;
    let height = exp_golomb(r)?;
    let mut window = [0; 4];
    if r.read_bit()? {
        for offset in &mut window {
            *offset = exp_golomb(r)?;
        }
    }

    Ok(SpsHead {
        max_sub_layers_minus1,
        temporal_id_nesting,
        id,
        chroma_format_idc,
        separate_colour_plane,
        width,
        height,
        window,
        bit_depth_luma_minus8: exp_golomb(r)?,
        bit_depth_chroma_minus8: exp_golomb(r)?,
        log2_max_pic_order_cnt_lsb_minus4: exp_golomb(r)?,
    })
}

/// The sample aspect ratio the VUI of the SPS `rbsp` states (H.265 E.2.1).
/// `None` without a VUI, without an aspect ratio, and for one of 0 or of a
/// reserved aspect_ratio_idc
fn sample_aspect_ratio(rbsp: &[u8]) -> Option<(u32, u32)> {
    let mut t = Transcriber::at_vui(rbsp).ok()?;
    let r = &mut t.read;
    // vui_parameters_present_flag, then aspect_ratio_info_present_flag
    if !r.read_bit().ok()? || !r.read_bit().ok()? {
        return None;
    }

    let ratio = match r.read_var::<u8>(8).ok()? {
        EXTENDED_SAR => (r.read_var(16).ok()?, r.read_var(16).ok()?),
        idc => *SAMPLE_ASPECT_RATIOS.get(usize::from(idc).checked_sub(1)?)?,
    };

    Some(ratio).filter(|(width, height)| *width > 0 && *height > 0)
}

/// The field_seq_flag of the VUI of the SPS `rbsp` (H.265 E.2.1). `false`
/// without a VUI, and for a VUI that ends ahead of the flag
fn field_seq(rbsp: &[u8]) -> bool {
    let read = || -> io::Result<bool> {
        let mut t = Transcriber::at_vui(rbsp)?;
        let r = &mut t.read;
        // vui_parameters_present_flag
        if !r.read_bit()? {
            return Ok(false);
        }

        // aspect_ratio_info_present_flag, aspect_ratio_idc, and the sample
        // aspect ratio of an idc of `EXTENDED_SAR`
        if r.read_bit()? && r.read_var::<u8>(8)? == EXTENDED_SAR {
            r.skip_n(32)?;
        }
        // overscan_info_present_flag, then overscan_appropriate_flag
        if r.read_bit()? {
            r.skip_n(1)?;
        }
        // video_signal_type_present_flag, then video_format,
        // video_full_range_flag and colour_description_present_flag
        if r.read_bit()? {
            r.skip_n(4)?;
            if r.read_bit()? {
                // colour_primaries, transfer_characteristics and
                // matrix_coeffs
                r.skip_n(24)?;
            }
        }
        // chroma_loc_info_present_flag, then the two fields' sitings
        if r.read_bit()? {
            exp_golomb(r)?;
            exp_golomb(r)?;
        }
        // neutral_chroma_indication_flag
        r.skip_n(1)?;

        r.read_bit()
    };

    read().unwrap_or(false)
}

/// What the framer reads of a PPS (H.265 7.3.2.3)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PpsFacts {
    /// pps_pic_parameter_set_id
    pub(super) id: u64,
    /// pps_seq_parameter_set_id
    pub(super) sps_id: u64,
    pub(super) output_flag_present: bool,
    pub(super) num_extra_slice_header_bits: u8,
}

/// What the framer reads of `pps`, a PPS with its header and its emulation
/// prevention bytes. `None` for a PPS that ends ahead of the fields, and
/// for one of an id out of its range or of an SPS id out of its range
/// (H.265 7.4.3.3.1)
pub(super) fn pps_facts(pps: Nal) -> Option<PpsFacts> {
    let rbsp = clear_start_code_emulation_prevention_3_byte(pps);
    let mut r = BsIoSliceReader::from_slice(rbsp.get(HEADER_BYTES..)?);
    let mut read = || -> io::Result<PpsFacts> {
        let id = exp_golomb(&mut r)?;
        let sps_id = exp_golomb(&mut r)?;
        // dependent_slice_segments_enabled_flag
        r.read_bit()?;
        let output_flag_present = r.read_bit()?;
        let num_extra_slice_header_bits = r.read_var::<u8>(3)?;

        Ok(PpsFacts {
            id,
            sps_id,
            output_flag_present,
            num_extra_slice_header_bits,
        })
    };

    read()
        .ok()
        .filter(|facts| facts.id <= MOST_PPS_ID && facts.sps_id <= MOST_SPS_ID)
}

/// What the framer reads of the first slice segment of a picture
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SliceHead {
    pub(super) pps_id: u64,
    pub(super) intra: bool,
    /// slice_pic_order_cnt_lsb. 0 for an IDR picture, whose slices have
    /// none
    pub(super) order_count_lsb: i64,
}

/// Why the head of a slice is not read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SliceUnread {
    /// The slice ends ahead of the fields, or holds a value out of their
    /// range
    Unreadable,
    /// The slice names a PPS that the stream has not given
    UnknownPps(u64),
}

/// The head of `slice`, the first slice segment of a picture with its
/// header and its emulation prevention bytes, up to its picture order count
/// (H.265 7.3.6.1). `sets` gives the PPS of an id and its SPS
pub(super) fn slice_head<'s>(
    slice: Nal,
    sets: impl Fn(u64) -> Option<(&'s PpsFacts, &'s SpsFacts)>,
) -> Result<SliceHead, SliceUnread> {
    let kind = unit_type(slice);
    let head = &slice[..slice.len().min(SLICE_HEAD_BYTES)];
    let rbsp = clear_start_code_emulation_prevention_3_byte(head);
    let body = rbsp.get(HEADER_BYTES..).ok_or(SliceUnread::Unreadable)?;
    let mut r = BsIoSliceReader::from_slice(body);
    let unreadable = |_| SliceUnread::Unreadable;
    // first_slice_segment_in_pic_flag, then no_output_of_prior_pics_flag
    r.read_bit().map_err(unreadable)?;
    if is_irap(kind) {
        r.read_bit().map_err(unreadable)?;
    }
    let pps_id = exp_golomb(&mut r).map_err(unreadable)?;
    let (pps, sps) = sets(pps_id).ok_or(SliceUnread::UnknownPps(pps_id))?;
    let mut read = || -> io::Result<SliceHead> {
        // slice_reserved_flag
        r.skip_n(pps.num_extra_slice_header_bits.into())?;
        let slice_type = exp_golomb(&mut r)?;
        // pic_output_flag
        if pps.output_flag_present {
            r.read_bit()?;
        }
        // colour_plane_id
        if sps.separate_colour_plane {
            r.skip_n(2)?;
        }
        let order_count_lsb = match kind {
            IDR_W_RADL | IDR_N_LP => 0,
            _ => r.read_var::<u32>(sps.order_count_bits)?.into(),
        };

        Ok(SliceHead {
            pps_id,
            intra: slice_type == I_SLICE,
            order_count_lsb,
        })
    };

    read().map_err(unreadable)
}

/// The vps_video_parameter_set_id of `vps`, a VPS with its header. `None`
/// for a VPS that ends ahead of it
pub(super) fn vps_id(vps: Nal) -> Option<u64> {
    vps.get(HEADER_BYTES).map(|byte| u64::from(byte >> 4))
}

/// The payload of each message of user data unregistered in `sei`, a prefix
/// SEI with its header and its emulation prevention bytes (H.265 7.3.5).
/// A payload starts with its UUID. One shorter than a UUID is left out. A
/// walk that meets a message whose size runs past the SEI ends there
pub(super) fn user_data_unregistered(sei: Nal) -> Vec<PayloadBuf> {
    let rbsp = clear_start_code_emulation_prevention_3_byte(sei);
    let mut payloads = Vec::new();
    let mut at = HEADER_BYTES;
    // the byte of rbsp_trailing_bits ends the messages
    while rbsp.len().saturating_sub(at) > 2 {
        let (Some(kind), Some(size)) = (sei_number(&rbsp, &mut at), sei_number(&rbsp, &mut at))
        else {
            break;
        };
        let Some(payload) = usize::try_from(size)
            .ok()
            .and_then(|size| rbsp.get(at..at + size))
        else {
            break;
        };
        if kind == USER_DATA_UNREGISTERED && payload.len() >= UUID_BYTES {
            payloads.push(payload.to_vec());
        }
        at += payload.len();
    }

    payloads
}

/// The payloadType or the payloadSize that starts at `at` in an SEI's
/// RBSP: a byte of 0xFF for each whole 255, then a byte of the rest. Moves
/// `at` past it
fn sei_number(rbsp: &[u8], at: &mut usize) -> Option<u64> {
    let mut number = 0;
    loop {
        let byte = *rbsp.get(*at)?;
        *at += 1;
        number += u64::from(byte);
        if byte != 0xFF {
            return Some(number);
        }
    }
}

/// An unsigned Exp-Golomb code (H.265 9.2). A code of more than
/// `MOST_LEADING_ZEROS` leading zero bits fails
fn exp_golomb(r: &mut BsIoSliceReader) -> io::Result<u64> {
    let mut zeros = 0;
    while !r.read_bit()? {
        zeros += 1;
        if zeros > MOST_LEADING_ZEROS {
            return Err(io::Error::other("an Exp-Golomb code past 32 bits"));
        }
    }
    let rest = match zeros {
        0 => 0,
        zeros => r.read_var::<u64>(zeros)?,
    };

    Ok((1 << zeros) - 1 + rest)
}
