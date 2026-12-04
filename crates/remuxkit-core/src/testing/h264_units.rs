use std::io::Write as _;

use h264_reader::rbsp::{BitWrite, BitWriter, ByteWriter};

use crate::dovi::NalBuf;

/// The nal_unit_type of each unit the tests write (H.264, table 7-1)
pub const H264_NON_IDR_SLICE: u8 = 1;
pub const H264_IDR_SLICE: u8 = 5;
pub const H264_SEI: u8 = 6;
pub const H264_SPS: u8 = 7;
pub const H264_PPS: u8 = 8;
pub const H264_ACCESS_UNIT_DELIMITER: u8 = 9;
pub const H264_END_OF_SEQUENCE: u8 = 10;
pub const H264_END_OF_STREAM: u8 = 11;
pub const H264_FILLER_DATA: u8 = 12;

/// The slice_type of each kind of slice, of the values that say nothing of
/// the picture's other slices
pub const H264_P_SLICE: u32 = 0;
pub const H264_B_SLICE: u32 = 1;
pub const H264_I_SLICE: u32 = 2;
pub const H264_SI_SLICE: u32 = 4;

/// The profile_idc of the High profile, whose SPS states its chroma format
const HIGH: u8 = 100;

/// The payloadType of a recovery point SEI message
pub const H264_RECOVERY_POINT: u8 = 6;

/// A unit of `kind` and `nal_ref_idc`, whose RBSP `bits` writes ahead of
/// rbsp_trailing_bits, with its emulation prevention bytes
fn unit(nal_ref_idc: u8, kind: u8, bits: impl FnOnce(&mut BitWriter<Vec<u8>>)) -> NalBuf {
    let mut writer = BitWriter::new(Vec::new());
    bits(&mut writer);
    writer.write_rbsp_trailing_bits().unwrap();
    let rbsp = writer.into_writer();
    let mut nal = vec![nal_ref_idc << 5 | kind];
    ByteWriter::new(&mut nal).write_all(&rbsp).unwrap();

    nal
}

/// A unit of `kind`, whose nal_ref_idc is 0, of the bytes `body` after its
/// header as they are
pub fn h264_unit(kind: u8, body: &[u8]) -> NalBuf {
    [&[kind][..], body].concat()
}

/// How an SPS counts its pictures' order
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264OrderCount {
    /// pic_order_cnt_type 0, with log2_max_pic_order_cnt_lsb_minus4
    Zero { lsb_bits_minus4: u32 },
    /// pic_order_cnt_type 1, with delta_pic_order_always_zero_flag set
    One,
    /// pic_order_cnt_type 2
    Two,
}

/// The fields of an SPS that the tests choose
#[derive(Debug, Clone)]
pub struct H264Sps {
    pub id: u32,
    pub profile_idc: u8,
    /// constraint_set0_flag to constraint_set5_flag and two bits of 0
    pub constraint_flags: u8,
    pub level_idc: u8,
    /// Written for the High profile
    pub chroma_format_idc: u32,
    /// separate_colour_plane_flag, written for a chroma_format_idc of 3
    pub separate_colour_planes: bool,
    pub log2_max_frame_num_minus4: u32,
    pub order_count: H264OrderCount,
    pub width_in_mbs: u32,
    /// pic_height_in_map_units_minus1 + 1: macroblocks of a frame down, or
    /// of a field where `frames_alone` is false
    pub height_in_map_units: u32,
    /// frame_mbs_only_flag. Where it is false, mb_adaptive_frame_field_flag
    /// is set
    pub frames_alone: bool,
    /// frame_crop_left_offset, right, top and bottom
    pub cropping: Option<[u32; 4]>,
    /// aspect_ratio_idc, and the sample aspect ratio of an idc of 255.
    /// `None` without aspect ratio info
    pub aspect_ratio: Option<(u8, (u16, u16))>,
    /// num_units_in_tick and time_scale. `None` without timing
    pub timing: Option<(u32, u32)>,
    /// Whether the SPS has a VUI
    pub vui: bool,
}

impl Default for H264Sps {
    /// High at level 4, a frame of 1920 by 1080 coded as 1920 by 1088 in
    /// 4:2:0, a sample aspect ratio of 1:1, and fields of 1001/48000 of a
    /// second
    fn default() -> H264Sps {
        H264Sps {
            id: 0,
            profile_idc: HIGH,
            constraint_flags: 0,
            level_idc: 40,
            chroma_format_idc: 1,
            separate_colour_planes: false,
            log2_max_frame_num_minus4: 0,
            order_count: H264OrderCount::Zero { lsb_bits_minus4: 4 },
            width_in_mbs: 120,
            height_in_map_units: 68,
            frames_alone: true,
            cropping: Some([0, 0, 0, 4]),
            aspect_ratio: Some((1, (0, 0))),
            timing: Some((1001, 48000)),
            vui: true,
        }
    }
}

impl H264Sps {
    /// The SPS, as H.264 lays out seq_parameter_set_data and the VUI
    pub fn nal(&self) -> NalBuf {
        unit(3, H264_SPS, |w| {
            w.write::<8, u8>(self.profile_idc).unwrap();
            w.write::<8, u8>(self.constraint_flags).unwrap();
            w.write::<8, u8>(self.level_idc).unwrap();
            w.write_ue(self.id).unwrap();
            if self.profile_idc == HIGH {
                w.write_ue(self.chroma_format_idc).unwrap();
                if self.chroma_format_idc == 3 {
                    w.write_bit(self.separate_colour_planes).unwrap();
                }
                // the bit depths of 8, no transform bypass, no scaling
                // matrix
                w.write_ue(0).unwrap();
                w.write_ue(0).unwrap();
                w.write_bit(false).unwrap();
                w.write_bit(false).unwrap();
            }
            w.write_ue(self.log2_max_frame_num_minus4).unwrap();
            match self.order_count {
                H264OrderCount::Zero { lsb_bits_minus4 } => {
                    w.write_ue(0).unwrap();
                    w.write_ue(lsb_bits_minus4).unwrap();
                }
                H264OrderCount::One => {
                    // delta_pic_order_always_zero_flag, the two offsets
                    // and no reference frames in the cycle
                    w.write_ue(1).unwrap();
                    w.write_bit(true).unwrap();
                    w.write_se(0).unwrap();
                    w.write_se(0).unwrap();
                    w.write_ue(0).unwrap();
                }
                H264OrderCount::Two => w.write_ue(2).unwrap(),
            }
            // max_num_ref_frames, no gaps in frame_num
            w.write_ue(4).unwrap();
            w.write_bit(false).unwrap();
            w.write_ue(self.width_in_mbs - 1).unwrap();
            w.write_ue(self.height_in_map_units - 1).unwrap();
            w.write_bit(self.frames_alone).unwrap();
            if !self.frames_alone {
                w.write_bit(true).unwrap();
            }
            // direct_8x8_inference_flag
            w.write_bit(true).unwrap();
            w.write_bit(self.cropping.is_some()).unwrap();
            for offset in self.cropping.into_iter().flatten() {
                w.write_ue(offset).unwrap();
            }
            w.write_bit(self.vui).unwrap();
            if self.vui {
                self.write_vui(w);
            }
        })
    }

    fn write_vui(&self, w: &mut BitWriter<Vec<u8>>) {
        w.write_bit(self.aspect_ratio.is_some()).unwrap();
        if let Some((idc, (width, height))) = self.aspect_ratio {
            w.write::<8, u8>(idc).unwrap();
            if idc == 255 {
                w.write::<16, u16>(width).unwrap();
                w.write::<16, u16>(height).unwrap();
            }
        }
        // no overscan info, video signal type or chroma location
        for _ in 0..3 {
            w.write_bit(false).unwrap();
        }
        w.write_bit(self.timing.is_some()).unwrap();
        if let Some((units, scale)) = self.timing {
            // fixed_frame_rate_flag
            w.write::<32, u32>(units).unwrap();
            w.write::<32, u32>(scale).unwrap();
            w.write_bit(true).unwrap();
        }
        // no HRD of either kind, no pic_struct, no bitstream restriction
        for _ in 0..4 {
            w.write_bit(false).unwrap();
        }
    }
}

/// A PPS of `id` that names SPS `sps_id`, of CAVLC, without weighted
/// prediction or a deblocking filter control. Where `bottom_order` is set,
/// a frame's slices state delta_pic_order_cnt_bottom:
/// bottom_field_pic_order_in_frame_present_flag
pub fn h264_pps(id: u32, sps_id: u32, bottom_order: bool) -> NalBuf {
    pps(id, sps_id, bottom_order, false)
}

/// A PPS of `id` that names SPS `sps_id`, as `h264_pps` writes one whose
/// frames' slices state no bottom's count. Its slices state
/// redundant_pic_cnt: redundant_pic_cnt_present_flag
pub fn h264_pps_of_redundant_pictures(id: u32, sps_id: u32) -> NalBuf {
    pps(id, sps_id, false, true)
}

/// A PPS of `id` that names SPS `sps_id`. `bottom_order` is
/// bottom_field_pic_order_in_frame_present_flag. `redundant` is
/// redundant_pic_cnt_present_flag
fn pps(id: u32, sps_id: u32, bottom_order: bool, redundant: bool) -> NalBuf {
    unit(3, H264_PPS, |w| {
        w.write_ue(id).unwrap();
        w.write_ue(sps_id).unwrap();
        // entropy_coding_mode_flag
        w.write_bit(false).unwrap();
        w.write_bit(bottom_order).unwrap();
        // one slice group, one reference in each list by default, no
        // weighted prediction, a QP of 26 and no chroma offset
        w.write_ue(0).unwrap();
        w.write_ue(0).unwrap();
        w.write_ue(0).unwrap();
        w.write_bit(false).unwrap();
        w.write::<2, u8>(0).unwrap();
        w.write_se(0).unwrap();
        w.write_se(0).unwrap();
        w.write_se(0).unwrap();
        // no deblocking filter control or constrained intra prediction
        w.write_bit(false).unwrap();
        w.write_bit(false).unwrap();
        w.write_bit(redundant).unwrap();
    })
}

/// The fields of a slice that the tests choose
#[derive(Debug, Clone, Copy)]
pub struct H264Slice {
    /// idr_pic_id of a slice of an IDR picture. `None` for a slice of
    /// another picture
    pub idr: Option<u32>,
    /// Whether nal_ref_idc is 2. It is 0 otherwise
    pub reference: bool,
    pub slice_type: u32,
    pub pps_id: u32,
    /// colour_plane_id, where the SPS codes the colour planes apart
    pub colour_plane: u8,
    pub first_macroblock: u32,
    pub frame_num: u32,
    /// bottom_field_flag of a field. `None` for a frame
    pub field: Option<bool>,
    /// pic_order_cnt_lsb, of a count of type 0
    pub order_count_lsb: u32,
    /// delta_pic_order_cnt_bottom, where the PPS has the slice state it
    pub below: i32,
    /// redundant_pic_cnt. It is written where it is `Some`, which a PPS of
    /// redundant_pic_cnt_present_flag needs
    pub redundant_count: Option<u32>,
    /// Whether the slice holds memory_management_control_operation 5
    pub ends_references: bool,
    /// The operations of memory_management_control_operation 1 that the
    /// slice holds ahead of operation 5
    pub unmarked_ahead: u32,
    /// A byte of the slice's data, which makes it the test's own
    pub tag: u8,
}

impl Default for H264Slice {
    /// The first slice of a P picture that others refer to, of PPS 0
    fn default() -> H264Slice {
        H264Slice {
            idr: None,
            reference: true,
            slice_type: H264_P_SLICE,
            pps_id: 0,
            colour_plane: 0,
            first_macroblock: 0,
            frame_num: 0,
            field: None,
            order_count_lsb: 0,
            below: 0,
            redundant_count: None,
            ends_references: false,
            unmarked_ahead: 0,
            tag: 0,
        }
    }
}

impl H264Slice {
    /// The slice, as H.264 lays out slice_header, for `sps` and a PPS of
    /// CAVLC whose `bottom_order` says whether a frame's slice states
    /// delta_pic_order_cnt_bottom. Its data is `tag` and a byte of 0xA5
    pub fn nal(&self, sps: &H264Sps, bottom_order: bool) -> NalBuf {
        let kind = match self.idr {
            Some(_) => H264_IDR_SLICE,
            None => H264_NON_IDR_SLICE,
        };
        let nal_ref_idc = if self.reference { 2 } else { 0 };
        let p_or_b = matches!(self.slice_type % 5, 0 | 1);

        unit(nal_ref_idc, kind, |w| {
            w.write_ue(self.first_macroblock).unwrap();
            w.write_ue(self.slice_type).unwrap();
            w.write_ue(self.pps_id).unwrap();
            if sps.separate_colour_planes && sps.chroma_format_idc == 3 {
                w.write::<2, u8>(self.colour_plane).unwrap();
            }
            let frame_num_bits = sps.log2_max_frame_num_minus4 + 4;
            w.write_var(frame_num_bits, self.frame_num).unwrap();
            if !sps.frames_alone {
                w.write_bit(self.field.is_some()).unwrap();
                if let Some(bottom) = self.field {
                    w.write_bit(bottom).unwrap();
                }
            }
            if let Some(idr_pic_id) = self.idr {
                w.write_ue(idr_pic_id).unwrap();
            }
            if let H264OrderCount::Zero { lsb_bits_minus4 } = sps.order_count {
                w.write_var(lsb_bits_minus4 + 4, self.order_count_lsb)
                    .unwrap();
                if bottom_order && self.field.is_none() {
                    w.write_se(self.below).unwrap();
                }
            }
            if let Some(count) = self.redundant_count {
                w.write_ue(count).unwrap();
            }
            if self.slice_type % 5 == H264_B_SLICE {
                // direct_spatial_mv_pred_flag
                w.write_bit(true).unwrap();
            }
            if p_or_b {
                // num_ref_idx_active_override_flag, then
                // ref_pic_list_modification_flag_l0 and of a B slice l1
                w.write_bit(false).unwrap();
                w.write_bit(false).unwrap();
                if self.slice_type % 5 == H264_B_SLICE {
                    w.write_bit(false).unwrap();
                }
            }
            if self.reference {
                self.write_reference_marking(w);
            }
            // slice_qp_delta, and slice_qs_delta of an SI slice
            w.write_se(0).unwrap();
            if self.slice_type % 5 == H264_SI_SLICE {
                w.write_se(0).unwrap();
            }
            w.write::<8, u8>(self.tag).unwrap();
            w.write::<8, u8>(0xA5).unwrap();
        })
    }

    /// dec_ref_pic_marking: an IDR picture's two flags, or the adaptive
    /// marking of memory_management_control_operation 5 where the slice
    /// ends the references. Operations of 1 go ahead of operation 5, each
    /// of difference_of_pic_nums_minus1 0
    fn write_reference_marking(&self, w: &mut BitWriter<Vec<u8>>) {
        if self.idr.is_some() {
            w.write_bit(false).unwrap();
            w.write_bit(false).unwrap();
            return;
        }

        w.write_bit(self.ends_references).unwrap();
        if self.ends_references {
            for _ in 0..self.unmarked_ahead {
                w.write_ue(1).unwrap();
                w.write_ue(0).unwrap();
            }
            w.write_ue(5).unwrap();
            w.write_ue(0).unwrap();
        }
    }
}

/// An SEI of messages of `payload_type` each with its payload. Each type
/// and size takes a byte
pub fn h264_sei(messages: &[(u8, &[u8])]) -> NalBuf {
    unit(0, H264_SEI, |w| {
        for (payload_type, payload) in messages {
            w.write::<8, u8>(*payload_type).unwrap();
            w.write::<8, u8>(payload.len() as u8).unwrap();
            for byte in *payload {
                w.write::<8, u8>(*byte).unwrap();
            }
        }
    })
}

/// The payload of a recovery point message: recovery_frame_cnt 0, an exact
/// match, no broken link, and changing_slice_group_idc 0, then the bits
/// that end the payload
pub const H264_RECOVERY_POINT_PAYLOAD: [u8; 1] = [0b1100_0100];
