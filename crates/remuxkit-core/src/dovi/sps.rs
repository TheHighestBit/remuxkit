use std::io;

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;
use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;
use hevc_parser::utils::{
    add_start_code_emulation_prevention_3_byte, clear_start_code_emulation_prevention_3_byte,
};

use super::{Failure, Nal, NalBuf};
use crate::gpu_stream::{SpsColour, UNSPECIFIED_COLOUR};
use crate::probe::{CodedLevel, Tier};

/// The most short-term reference picture sets an SPS holds
const MOST_SHORT_TERM_SETS: u64 = 64;

/// The most pictures a short-term reference picture set names on one side
const MOST_PICTURES_A_SIDE: u64 = 16;

/// The most long-term reference pictures an SPS names
const MOST_LONG_TERM_PICTURES: u64 = 32;

/// The deltas of a short-term reference picture set, in picture order
/// counts
#[derive(Debug, Default)]
struct ShortTermSet {
    /// The pictures before the current one, the nearest first
    before: Vec<i64>,
    /// The pictures after the current one, the nearest first
    after: Vec<i64>,
}

/// Reads an SPS and writes each field it reads to a new SPS. A changed
/// field is read from `read` and written to `written` directly
pub(crate) struct Transcriber<'a> {
    pub(crate) read: BsIoSliceReader<'a>,
    pub(crate) written: BitstreamIoWriter,
}

impl Transcriber<'_> {
    /// A transcriber of the SPS `rbsp` that has copied the NAL header and
    /// the SPS up to its `vui_parameters_present_flag`
    pub(crate) fn at_vui(rbsp: &[u8]) -> io::Result<Transcriber<'_>> {
        let mut t = Transcriber {
            read: BsIoSliceReader::from_slice(rbsp),
            written: BitstreamIoWriter::with_capacity(rbsp.len() + 8),
        };
        // the NAL header
        t.bits(16)?;
        copy_to_vui(&mut t)?;

        Ok(t)
    }

    pub(crate) fn bit(&mut self) -> io::Result<bool> {
        let bit = self.read.read_bit()?;
        self.written.write_bit(bit)?;

        Ok(bit)
    }

    /// Copies `count` bits, at most 64, and returns them
    pub(crate) fn bits(&mut self, count: u32) -> io::Result<u64> {
        let value = self.read.read_var::<u64>(count)?;
        self.written.write_var(count, value)?;

        Ok(value)
    }

    /// Copies an Exp-Golomb code and returns its code number. A signed
    /// code copies the same way
    pub(crate) fn code(&mut self) -> io::Result<u64> {
        let value = self.read.read_ue()?;
        self.written.write_ue(value)?;

        Ok(value)
    }

    /// Copies an Exp-Golomb code. Fails when its value is past `most`
    fn code_up_to(&mut self, most: u64) -> io::Result<u64> {
        let value = self.code()?;
        match value <= most {
            true => Ok(value),
            false => Err(io::Error::other(format!("{value} is past {most}"))),
        }
    }
}

/// `sps`, an SPS NAL with prevention bytes, with `colour` written into its
/// VUI. A VUI is added when the SPS has none and `colour` names a siting.
/// The bits after the changed fields stay as they were
pub(crate) fn with_colour(sps: Nal, colour: SpsColour) -> Result<NalBuf, Failure> {
    let rbsp = clear_start_code_emulation_prevention_3_byte(sps);
    let unreadable = |error: io::Error| Failure::Stream(format!("an SPS cannot be read: {error}"));

    let Some(mut nal) = rbsp_with_colour(&rbsp, colour).map_err(unreadable)? else {
        return Ok(sps.to_vec());
    };

    add_start_code_emulation_prevention_3_byte(&mut nal);

    Ok(nal)
}

/// The SPS `rbsp`, without prevention bytes, with `colour` written into
/// its VUI. `None` when it needs no change
fn rbsp_with_colour(rbsp: &[u8], colour: SpsColour) -> io::Result<Option<Vec<u8>>> {
    let mut t = Transcriber::at_vui(rbsp)?;
    let has_vui = t.read.read_bit()?;
    match (has_vui, colour.siting) {
        (true, _) => {
            t.written.write_bit(true)?;
            rewrite_vui(&mut t, colour)?;
        }
        (false, Some(siting)) => {
            t.written.write_bit(true)?;
            write_vui(&mut t, siting)?;
        }
        (false, None) => return Ok(None),
    }

    // the rest as it was, then the bits that end the payload
    let end = stop_bit(rbsp).ok_or_else(|| io::Error::other("no stop bit"))?;
    let read = t.read.position_in_bits()?;
    let mut left =
        (end.checked_sub(read)).ok_or_else(|| io::Error::other("the SPS ends inside its VUI"))?;
    while left > 0 {
        let count = left.min(32) as u32;
        t.bits(count)?;
        left -= u64::from(count);
    }
    t.written.write_bit(true)?;
    t.written.byte_align()?;

    Ok(Some(t.written.into_inner()))
}

/// Copies the SPS up to its `vui_parameters_present_flag` (H.265 7.3.2.2)
fn copy_to_vui(t: &mut Transcriber) -> io::Result<()> {
    // sps_video_parameter_set_id
    t.bits(4)?;
    let max_sub_layers_minus1 = t.bits(3)? as usize;
    // sps_temporal_id_nesting_flag
    t.bit()?;
    copy_profile_tier_level(t, max_sub_layers_minus1)?;
    // sps_seq_parameter_set_id
    t.code()?;
    let chroma_format_idc = t.code()?;
    if chroma_format_idc == 3 {
        // separate_colour_plane_flag
        t.bit()?;
    }

    // the width and the height
    t.code()?;
    t.code()?;
    // conformance_window_flag and its four offsets
    if t.bit()? {
        for _ in 0..4 {
            t.code()?;
        }
    }

    // the luma and the chroma bit depths
    t.code()?;
    t.code()?;
    let log2_max_poc_lsb = t.code()? + 4;
    let sub_layer_ordering_info = t.bit()?;
    let first_ordered = if sub_layer_ordering_info {
        0
    } else {
        max_sub_layers_minus1
    };
    for _ in first_ordered..=max_sub_layers_minus1 {
        for _ in 0..3 {
            t.code()?;
        }
    }

    // the coding and transform block sizes and transform depths
    for _ in 0..6 {
        t.code()?;
    }

    // scaling_list_enabled_flag, then sps_scaling_list_data_present_flag
    if t.bit()? && t.bit()? {
        copy_scaling_list_data(t)?;
    }

    // amp_enabled_flag and sample_adaptive_offset_enabled_flag
    t.bit()?;
    t.bit()?;
    // pcm_enabled_flag and the PCM sizes and depths
    if t.bit()? {
        t.bits(4)?;
        t.bits(4)?;
        t.code()?;
        t.code()?;
        t.bit()?;
    }

    let short_term_sets = t.code_up_to(MOST_SHORT_TERM_SETS)?;
    let mut sets: Vec<ShortTermSet> = Vec::new();
    for index in 0..short_term_sets {
        let set = copy_short_term_set(t, index, &sets)?;
        sets.push(set);
    }

    // long_term_ref_pics_present_flag and the long-term pictures
    if t.bit()? {
        let pictures = t.code_up_to(MOST_LONG_TERM_PICTURES)?;
        for _ in 0..pictures {
            t.bits(log2_max_poc_lsb as u32)?;
            t.bit()?;
        }
    }

    // sps_temporal_mvp_enabled_flag and strong_intra_smoothing_enabled_flag
    t.bit()?;
    t.bit()?;

    Ok(())
}

/// Copies a `profile_tier_level` with its sub-layers (H.265 7.3.3)
pub(crate) fn copy_profile_tier_level(
    t: &mut Transcriber,
    max_sub_layers_minus1: usize,
) -> io::Result<()> {
    // the profile's space, tier and number, its 32 compatibility flags,
    // and its 48 bits of constraints
    let profile = |t: &mut Transcriber| -> io::Result<()> {
        t.bits(8)?;
        t.bits(32)?;
        t.bits(48)?;
        Ok(())
    };
    profile(t)?;
    // general_level_idc
    t.bits(8)?;

    let mut present = Vec::with_capacity(max_sub_layers_minus1);
    for _ in 0..max_sub_layers_minus1 {
        // sub_layer_profile_present_flag and sub_layer_level_present_flag
        present.push((t.bit()?, t.bit()?));
    }

    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            // reserved_zero_2bits
            t.bits(2)?;
        }
    }

    for (has_profile, has_level) in present {
        if has_profile {
            profile(t)?;
        }

        if has_level {
            t.bits(8)?;
        }
    }

    Ok(())
}

/// Copies a `scaling_list_data` (H.265 7.3.4)
fn copy_scaling_list_data(t: &mut Transcriber) -> io::Result<()> {
    for size_id in 0..4 {
        let matrices = if size_id == 3 { 2 } else { 6 };
        for _ in 0..matrices {
            // scaling_list_pred_mode_flag
            if !t.bit()? {
                // scaling_list_pred_matrix_id_delta
                t.code()?;
                continue;
            }

            let coefficients = 64.min(1 << (4 + (size_id << 1)));
            if size_id > 1 {
                // scaling_list_dc_coef_minus8
                t.code()?;
            }

            for _ in 0..coefficients {
                // scaling_list_delta_coef
                t.code()?;
            }
        }
    }

    Ok(())
}

/// Copies the short-term reference picture set `index` of an SPS
/// (H.265 7.3.7) and returns its deltas. `sets` holds the SPS's sets
/// before it. A predicted set takes its deltas by the derivation of 7.4.8
fn copy_short_term_set(
    t: &mut Transcriber,
    index: u64,
    sets: &[ShortTermSet],
) -> io::Result<ShortTermSet> {
    // inter_ref_pic_set_prediction_flag
    let predicted = index != 0 && t.bit()?;
    if !predicted {
        let before = t.code_up_to(MOST_PICTURES_A_SIDE)?;
        let after = t.code_up_to(MOST_PICTURES_A_SIDE)?;
        let mut set = ShortTermSet::default();
        let mut delta = 0;
        for _ in 0..before {
            // delta_poc_s0_minus1, then used_by_curr_pic_s0_flag
            delta -= t.code()? as i64 + 1;
            t.bit()?;
            set.before.push(delta);
        }

        delta = 0;
        for _ in 0..after {
            // delta_poc_s1_minus1, then used_by_curr_pic_s1_flag
            delta += t.code()? as i64 + 1;
            t.bit()?;
            set.after.push(delta);
        }

        return Ok(set);
    }

    // inside an SPS the set is predicted from the one before it
    let reference = &sets[index as usize - 1];
    let negative = t.bit()?;
    let magnitude = t.code()? as i64 + 1;
    let delta_rps = if negative { -magnitude } else { magnitude };
    let pictures = reference.before.len() + reference.after.len();
    let mut use_delta = Vec::with_capacity(pictures + 1);
    for _ in 0..=pictures {
        // used_by_curr_pic_flag, else use_delta_flag
        let used = t.bit()?;
        use_delta.push(used || t.bit()?);
    }

    let (before, after) = (&reference.before, &reference.after);
    let kept_before = |j: usize| use_delta[j];
    let kept_after = |j: usize| use_delta[before.len() + j];
    let mut set = ShortTermSet::default();
    for j in (0..after.len()).rev() {
        let delta = after[j] + delta_rps;
        if delta < 0 && kept_after(j) {
            set.before.push(delta);
        }
    }

    if delta_rps < 0 && use_delta[pictures] {
        set.before.push(delta_rps);
    }

    for (j, &own) in before.iter().enumerate() {
        let delta = own + delta_rps;
        if delta < 0 && kept_before(j) {
            set.before.push(delta);
        }
    }

    for j in (0..before.len()).rev() {
        let delta = before[j] + delta_rps;
        if delta > 0 && kept_before(j) {
            set.after.push(delta);
        }
    }

    if delta_rps > 0 && use_delta[pictures] {
        set.after.push(delta_rps);
    }

    for (j, &own) in after.iter().enumerate() {
        let delta = own + delta_rps;
        if delta > 0 && kept_after(j) {
            set.after.push(delta);
        }
    }

    Ok(set)
}

/// Copies a VUI (H.265 E.2.1) up to its chroma siting, and writes
/// `colour` in place of its colour values and its siting
fn rewrite_vui(t: &mut Transcriber, colour: SpsColour) -> io::Result<()> {
    // aspect_ratio_info_present_flag, aspect_ratio_idc, and the sample
    // aspect ratio of `EXTENDED_SAR`
    if t.bit()? && t.bits(8)? == 255 {
        t.bits(32)?;
    }

    // overscan_info_present_flag, then overscan_appropriate_flag
    if t.bit()? {
        t.bit()?;
    }

    // video_signal_type_present_flag, video_format, video_full_range_flag
    // and colour_description_present_flag
    if t.bit()? {
        t.bits(4)?;
        if t.bit()? {
            // the colour primaries, the transfer and the matrix
            for unspecified in colour.unspecified.in_vui_order() {
                let read = t.read.read_var::<u8>(8)?;
                let value = if unspecified {
                    UNSPECIFIED_COLOUR
                } else {
                    read
                };
                t.written.write_var(8, value)?;
            }
        }
    }

    // chroma_loc_info_present_flag and the two fields' sitings
    let had_siting = t.read.read_bit()?;
    let old_siting = match had_siting {
        true => Some((t.read.read_ue()?, t.read.read_ue()?)),
        false => None,
    };
    let siting = colour
        .siting
        .map(|siting| (u64::from(siting), u64::from(siting)));
    match siting.or(old_siting) {
        Some((top, bottom)) => {
            t.written.write_bit(true)?;
            t.written.write_ue(top)?;
            t.written.write_ue(bottom)?;
        }
        None => t.written.write_bit(false)?,
    }

    Ok(())
}

/// Writes a VUI into an SPS that has none. It holds `siting` for both
/// fields and nothing else
fn write_vui(t: &mut Transcriber, siting: u8) -> io::Result<()> {
    let w = &mut t.written;
    // no aspect ratio, overscan or video signal type
    for _ in 0..3 {
        w.write_bit(false)?;
    }

    w.write_bit(true)?;
    w.write_ue(u64::from(siting))?;
    w.write_ue(u64::from(siting))?;
    // no neutral chroma, field sequence, frame field info, default display
    // window, timing or bitstream restriction
    for _ in 0..6 {
        w.write_bit(false)?;
    }

    Ok(())
}

/// The whole nanoseconds of one tick of the VUI timing of `sps`, an SPS
/// NAL with prevention bytes. A frame lasts a tick. `None` when the SPS has
/// no timing or cannot be read
pub(crate) fn frame_duration_nanos(sps: Nal) -> Option<u64> {
    let rbsp = clear_start_code_emulation_prevention_3_byte(sps);
    let mut t = Transcriber::at_vui(&rbsp).ok()?;
    let (units_in_tick, time_scale) = vui_timing(&mut t).ok()??;
    if units_in_tick == 0 || time_scale == 0 {
        return None;
    }

    Some(1_000_000_000 * units_in_tick / time_scale)
}

/// What the VUI of an SPS signals of its samples (H.265 E.2.1)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VuiSignal {
    /// `video_full_range_flag`. `None` without a video signal type
    pub(crate) full_range: Option<bool>,
    /// The colour primaries, the transfer and the matrix. `None` without a
    /// colour description
    pub(crate) colour: Option<[u8; 3]>,
    /// `chroma_sample_loc_type_top_field`. `None` without chroma location
    /// info
    pub(crate) siting: Option<u64>,
}

/// What the VUI of `sps`, an SPS NAL with prevention bytes, signals. Each
/// value is `None` without a VUI. `None` for an SPS that cannot be read up
/// to the end of its chroma location info
pub(crate) fn vui_signal(sps: Nal) -> Option<VuiSignal> {
    fn read(t: &mut Transcriber) -> io::Result<VuiSignal> {
        if !t.bit()? {
            return Ok(VuiSignal::default());
        }

        // aspect_ratio_idc 255 is followed by the sample aspect's two sides
        if t.bit()? && t.bits(8)? == 255 {
            t.bits(32)?;
        }
        // overscan_appropriate_flag follows overscan_info_present_flag
        if t.bit()? {
            t.bit()?;
        }
        let mut signal = VuiSignal::default();
        if t.bit()? {
            // video_format
            t.bits(3)?;
            signal.full_range = Some(t.bit()?);
            if t.bit()? {
                let mut code = || t.bits(8).map(|code| code as u8);
                signal.colour = Some([code()?, code()?, code()?]);
            }
        }
        if t.bit()? {
            signal.siting = Some(t.code()?);
            // chroma_sample_loc_type_bottom_field
            t.code()?;
        }

        Ok(signal)
    }

    let rbsp = clear_start_code_emulation_prevention_3_byte(sps);
    let mut t = Transcriber::at_vui(&rbsp).ok()?;

    read(&mut t).ok()
}

/// The byte of an SPS's RBSP that holds `general_tier_flag`. The NAL
/// header comes first, then a byte of the VPS id, the sub-layer count and
/// the nesting flag (H.265 7.3.2.2)
const TIER_BYTE: usize = 3;

/// The bit of [`TIER_BYTE`] that is `general_tier_flag`, after the two bits
/// of `general_profile_space`
const TIER_BIT: u8 = 0x20;

/// The byte of an SPS's RBSP that holds `general_level_idc`. The general
/// profile's 88 bits come before it (H.265 7.3.3)
const LEVEL_BYTE: usize = 14;

/// The tier and the `general_level_idc` of `sps`, an SPS NAL with
/// prevention bytes. `None` for an SPS too short to hold them
pub(crate) fn coded_level(sps: Nal) -> Option<CodedLevel> {
    let rbsp = clear_start_code_emulation_prevention_3_byte(sps);
    let tier = match rbsp.get(TIER_BYTE)? & TIER_BIT {
        0 => Tier::Main,
        _ => Tier::High,
    };

    Some(CodedLevel {
        code: *rbsp.get(LEVEL_BYTE)?,
        tier,
    })
}

/// The `vui_num_units_in_tick` and the `vui_time_scale` of the VUI (H.265
/// E.2.1) that `t` reads next. `t` is at the VUI's presence flag. `None`
/// without a VUI, and without timing
fn vui_timing(t: &mut Transcriber) -> io::Result<Option<(u64, u64)>> {
    let r = &mut t.read;
    if !r.read_bit()? {
        return Ok(None);
    }

    // the aspect ratio, and the sample aspect ratio of `EXTENDED_SAR`
    if r.read_bit()? && r.read_var::<u64>(8)? == 255 {
        r.read_var::<u64>(32)?;
    }
    // the overscan
    if r.read_bit()? {
        r.read_bit()?;
    }
    // the video signal type, and its colour description
    if r.read_bit()? {
        r.read_var::<u64>(4)?;
        if r.read_bit()? {
            r.read_var::<u64>(24)?;
        }
    }
    // the two fields' chroma sitings
    if r.read_bit()? {
        r.read_ue()?;
        r.read_ue()?;
    }
    // neutral_chroma_indication_flag, field_seq_flag and
    // frame_field_info_present_flag
    r.read_var::<u64>(3)?;
    // the default display window's four offsets
    if r.read_bit()? {
        for _ in 0..4 {
            r.read_ue()?;
        }
    }

    // vui_timing_info_present_flag
    if !r.read_bit()? {
        return Ok(None);
    }

    Ok(Some((r.read_var::<u64>(32)?, r.read_var::<u64>(32)?)))
}

/// The place of `rbsp`'s stop bit, the last bit set, in bits from its
/// start. `None` when no bit is set
fn stop_bit(rbsp: &[u8]) -> Option<u64> {
    let (at, &last) = rbsp
        .iter()
        .enumerate()
        .rev()
        .find(|(_, byte)| **byte != 0)?;

    Some(at as u64 * 8 + 7 - u64::from(last.trailing_zeros()))
}

#[cfg(test)]
pub(crate) mod tests {
    use hevc_parser::HevcParser;

    use super::*;
    use crate::gpu_stream::UnspecifiedColour;
    use crate::gpu_stream::tests::CENTER_UNSPECIFIED;

    /// The SPS that AMF wrote for a 3840 by 2160 picture at 10 bits of a
    /// source that declares bt2020nc. It has a VUI with that matrix, and
    /// without a siting
    pub(crate) const AMF_SPS: Nal = &[
        0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x9C, 0xA0, 0x01, 0xE0, 0x20, 0x02, 0x1C, 0x4D, 0xCB, 0x92, 0x42, 0x95, 0x92,
        0xE3, 0xFF, 0x00, 0x01, 0x00, 0x01, 0x6A, 0x12, 0x20, 0x12, 0x08, 0x00, 0x00, 0x1F, 0x48,
        0x00, 0x02, 0xEE, 0x06, 0x20,
    ];

    /// The colour primaries, the transfer and the matrix in the VUI of
    /// `sps`, then the top field's siting. Each is `None` when the VUI
    /// leaves it out
    pub(crate) fn vui_colour(sps: Nal) -> (Option<[u8; 3]>, Option<u64>) {
        let signal = vui_signal(sps).unwrap();

        (signal.colour, signal.siting)
    }

    #[test]
    fn amfs_sps_takes_the_siting_and_unspecified_colour() {
        assert_eq!(vui_colour(AMF_SPS), (Some([9, 16, 9]), None));

        let written = with_colour(AMF_SPS, CENTER_UNSPECIFIED).unwrap();
        assert_eq!(
            vui_colour(&written),
            (Some([UNSPECIFIED_COLOUR; 3]), Some(1))
        );
        // hevc_parser reads the whole SPS
        let stream = [&[0, 0, 1][..], &written].concat();
        let parsed = HevcParser::default().split_nals(&stream, &[0], 0, true);
        assert!(parsed.is_ok(), "{parsed:?}");

        // declared values stay
        let unspecified_transfer = SpsColour {
            siting: Some(0),
            unspecified: UnspecifiedColour {
                transfer: true,
                ..UnspecifiedColour::default()
            },
        };
        let written = with_colour(AMF_SPS, unspecified_transfer).unwrap();
        let colour = [9, UNSPECIFIED_COLOUR, 9];
        assert_eq!(vui_colour(&written), (Some(colour), Some(0)));
    }

    /// AMF's SPS up to its VUI flag, then no VUI, no extension and the
    /// stop bit
    fn amfs_sps_without_a_vui() -> NalBuf {
        let rbsp = clear_start_code_emulation_prevention_3_byte(AMF_SPS);
        let mut t = Transcriber::at_vui(&rbsp).unwrap();
        for bit in [false, false, true] {
            t.written.write_bit(bit).unwrap();
        }
        t.written.byte_align().unwrap();
        let mut bare = t.written.into_inner();
        add_start_code_emulation_prevention_3_byte(&mut bare);

        bare
    }

    #[test]
    fn an_sps_without_a_vui_gets_one_for_its_siting_alone() {
        let bare = amfs_sps_without_a_vui();
        assert_eq!(vui_colour(&bare), (None, None));

        let left = SpsColour {
            siting: Some(0),
            ..CENTER_UNSPECIFIED
        };
        let written = with_colour(&bare, left).unwrap();
        assert_eq!(vui_colour(&written), (None, Some(0)));
        // without a siting to write, the SPS stays
        let colour_alone = SpsColour {
            siting: None,
            ..CENTER_UNSPECIFIED
        };
        assert_eq!(with_colour(&bare, colour_alone).unwrap(), bare);
    }

    #[test]
    fn a_frame_lasts_a_tick_of_the_vui_timing() {
        // 1001/24000 s, in whole nanoseconds
        assert_eq!(frame_duration_nanos(AMF_SPS), Some(41_708_333));
        assert_eq!(frame_duration_nanos(&amfs_sps_without_a_vui()), None);
        // a VUI that the siting alone was written into has no timing
        let sited = with_colour(&amfs_sps_without_a_vui(), CENTER_UNSPECIFIED).unwrap();
        assert_eq!(frame_duration_nanos(&sited), None);
    }

    #[test]
    fn the_tier_and_level_are_read_past_the_prevention_bytes() {
        // three prevention bytes stand in the general profile
        let main = CodedLevel {
            code: 156,
            tier: Tier::Main,
        };
        assert_eq!(coded_level(AMF_SPS), Some(main));

        let mut high = AMF_SPS.to_vec();
        high[3] |= TIER_BIT;
        let high_tier = coded_level(&high).map(|level| level.tier);
        assert_eq!(high_tier, Some(Tier::High));
        assert_eq!(coded_level(&AMF_SPS[..16]), None, "cut before the level");
    }

    #[test]
    fn the_stop_bit_is_the_last_bit_set() {
        assert_eq!(stop_bit(&[0x12, 0x80]), Some(8));
        assert_eq!(stop_bit(&[0x12, 0x30, 0x00]), Some(11));
        assert_eq!(stop_bit(&[0x00]), None);
    }
}
