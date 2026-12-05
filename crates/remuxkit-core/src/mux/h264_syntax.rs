use h264_reader::Context;
use h264_reader::nal::pps::{PicParameterSet, PpsError};
use h264_reader::nal::sei::{HeaderType, SeiReader};
use h264_reader::nal::slice::{SliceHeader, SliceHeaderError};
use h264_reader::nal::sps::{AspectRatioInfo, FrameMbsFlags, PicOrderCntType, SeqParameterSet};
use h264_reader::nal::{Nal as _, NalHeader, RefNal};
use h264_reader::rbsp::BitRead;

use crate::dovi::Nal;

/// The nal_unit_type of each unit of ITU-T H.264, table 7-1, that the
/// framer tells apart
pub(super) const UNSPECIFIED_0: u8 = 0;
pub(super) const CODED_SLICE_OF_A_NON_IDR_PICTURE: u8 = 1;
pub(super) const CODED_SLICE_DATA_PARTITION_A: u8 = 2;
pub(super) const CODED_SLICE_DATA_PARTITION_C: u8 = 4;
pub(super) const CODED_SLICE_OF_AN_IDR_PICTURE: u8 = 5;
pub(super) const SUPPLEMENTAL_ENHANCEMENT_INFORMATION: u8 = 6;
pub(super) const SEQUENCE_PARAMETER_SET: u8 = 7;
pub(super) const PICTURE_PARAMETER_SET: u8 = 8;
pub(super) const ACCESS_UNIT_DELIMITER: u8 = 9;
pub(super) const END_OF_SEQUENCE: u8 = 10;
pub(super) const END_OF_STREAM: u8 = 11;
pub(super) const FILLER_DATA: u8 = 12;
pub(super) const SUBSET_SEQUENCE_PARAMETER_SET: u8 = 15;
pub(super) const CODED_SLICE_OF_AN_AUXILIARY_CODED_PICTURE: u8 = 19;
pub(super) const CODED_SLICE_EXTENSION: u8 = 20;
pub(super) const CODED_SLICE_EXTENSION_FOR_A_DEPTH_VIEW_COMPONENT: u8 = 21;
pub(super) const RESERVED_22: u8 = 22;
pub(super) const UNSPECIFIED_31: u8 = 31;

/// The most bytes of a slice that its header is read from. h264-reader keeps
/// each operation of a header's lists that it reads, as many as the bytes
/// hold, so the read is bounded. A slice of video can hold megabytes, which
/// the read leaves alone
const SLICE_HEAD_BYTES: usize = 4096;

/// The nal_unit_type of `nal`, a unit that holds its header
pub(super) fn unit_type(nal: Nal) -> u8 {
    nal[0] & 0x1F
}

/// The nal_ref_idc of `nal`, a unit that holds its header. 0 for a unit of
/// a picture that no other picture refers to
pub(super) fn reference_idc(nal: Nal) -> u8 {
    nal[0] >> 5 & 3
}

/// `sps`, an SPS with its header and its emulation prevention bytes, as
/// h264-reader reads it. `None` for an SPS that does not read, and for one
/// whose cropping takes more than its picture holds. h264-reader reads an
/// id of 31 at the most
pub(super) fn read_sps(sps: Nal) -> Option<SeqParameterSet> {
    let nal = RefNal::new(sps, &[], true);
    let read = SeqParameterSet::from_bits(nal.rbsp_bits()).ok()?;

    read.pixel_dimensions().is_ok().then_some(read)
}

/// The sample aspect ratio mkvmerge takes from `avcc`, an H.264
/// configuration record (`avc/util.cpp`, `extract_par`). It is the ratio
/// of the first SPS whose VUI states a known aspect_ratio_idc. `None` where
/// that idc leaves the ratio unspecified, and for a ratio with a term of 0
pub(crate) fn record_sample_aspect_ratio(avcc: &[u8]) -> Option<(u32, u32)> {
    // numOfSequenceParameterSets, then each set after its length
    let count = avcc.get(5)? & 0x1F;
    let mut sets = avcc.get(6..)?;
    for _ in 0..count {
        let length = usize::from(u16::from_be_bytes(*sets.first_chunk()?));
        let sps = sets.get(2..2 + length)?;
        sets = &sets[2 + length..];
        let vui = read_sps(sps).and_then(|sps| sps.vui_parameters);
        match vui.and_then(|vui| vui.aspect_ratio_info) {
            None | Some(AspectRatioInfo::Reserved(_)) => continue,
            Some(ratio) => {
                return ratio
                    .get()
                    .map(|(across, down)| (across.into(), down.into()));
            }
        }
    }

    None
}

/// Why a PPS is not read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PpsUnread {
    /// The PPS ends ahead of its fields' end, or a field holds a value out
    /// of its range
    Unreadable,
    /// The PPS of id `pps_id` names an SPS that the stream has not given
    UnknownSps { pps_id: u8 },
}

/// `pps`, a PPS with its header and its emulation prevention bytes, as
/// h264-reader reads it by the SPS it names in `context`. h264-reader reads
/// an id of 255 at the most, and an SPS id of 31
pub(super) fn read_pps(context: &Context, pps: Nal) -> Result<PicParameterSet, PpsUnread> {
    let nal = RefNal::new(pps, &[], true);
    let read = PicParameterSet::from_bits(context, nal.rbsp_bits());
    let Err(PpsError::UnknownSeqParamSetId(_)) = read else {
        return read.map_err(|_| PpsUnread::Unreadable);
    };
    // pic_parameter_set_id is the PPS's first field. h264-reader read it in
    // range ahead of the SPS's id
    let id = nal.rbsp_bits().read_ue("pic_parameter_set_id");
    let pps_id = id.ok().and_then(|id| u8::try_from(id).ok());
    let unknown_sps = pps_id.map(|pps_id| PpsUnread::UnknownSps { pps_id });

    Err(unknown_sps.unwrap_or(PpsUnread::Unreadable))
}

/// What the framer reads of an SPS for the track's entry and its record
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SpsFacts {
    /// profile_idc, the byte of the constraint flags, and level_idc
    pub(super) profile: [u8; 3],
    /// The width and the height of a frame, less the SPS's cropping
    pub(super) width: u32,
    pub(super) height: u32,
    /// The VUI's sample aspect ratio, as its width and its height. `None`
    /// where the VUI states none
    pub(super) sample_aspect_ratio: Option<(u32, u32)>,
    /// The whole nanoseconds of a tick of the VUI's timing, which a field
    /// lasts. `None` where the VUI states no timing, or a tick of 0
    pub(super) field_nanos: Option<u64>,
}

/// What the framer reads of `sps` for the track's entry. `None` for an SPS
/// whose cropping takes more than its picture holds
pub(super) fn sps_facts(sps: &SeqParameterSet) -> Option<SpsFacts> {
    let (width, height) = sps.pixel_dimensions().ok()?;
    let vui = sps.vui_parameters.as_ref();
    let ratio = vui.and_then(|vui| vui.aspect_ratio_info.as_ref()?.get());

    Some(SpsFacts {
        profile: [
            sps.profile_idc.into(),
            sps.constraint_flags.into(),
            sps.level_idc,
        ],
        width,
        height,
        sample_aspect_ratio: ratio.map(|(across, down)| (across.into(), down.into())),
        field_nanos: tick_nanos(sps),
    })
}

/// The whole nanoseconds of a tick of the VUI's timing of `sps`. `None`
/// where the VUI states no timing, or a tick of 0
pub(super) fn tick_nanos(sps: &SeqParameterSet) -> Option<u64> {
    let vui = sps.vui_parameters.as_ref();
    let timing = vui.and_then(|vui| vui.timing_info.as_ref())?;
    let nanos = 1_000_000_000 * u64::from(timing.num_units_in_tick);

    nanos
        .checked_div(u64::from(timing.time_scale))
        .filter(|nanos| *nanos > 0)
}

/// Whether each picture of `sps` is a frame: frame_mbs_only_flag
pub(super) fn frames_alone(sps: &SeqParameterSet) -> bool {
    sps.frame_mbs_flags == FrameMbsFlags::Frames
}

/// How an SPS counts the order its pictures are shown in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OrderCountType {
    /// pic_order_cnt_type 0. pic_order_cnt_lsb takes `lsb_bits`
    Zero { lsb_bits: u32 },
    /// pic_order_cnt_type 2. frame_num takes `frame_num_bits`
    Two { frame_num_bits: u32 },
}

/// How `sps` counts its pictures' order. `None` for pic_order_cnt_type 1
pub(super) fn order_count_type(sps: &SeqParameterSet) -> Option<OrderCountType> {
    match sps.pic_order_cnt {
        PicOrderCntType::TypeZero {
            log2_max_pic_order_cnt_lsb_minus4,
        } => Some(OrderCountType::Zero {
            lsb_bits: u32::from(log2_max_pic_order_cnt_lsb_minus4) + 4,
        }),
        PicOrderCntType::TypeOne { .. } => None,
        PicOrderCntType::TypeTwo => Some(OrderCountType::Two {
            frame_num_bits: sps.log2_max_frame_num().into(),
        }),
    }
}

/// Why the head of a slice is not read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SliceUnread {
    /// The slice ends ahead of its header's end, or a field holds a value
    /// out of its range
    Unreadable,
    /// The slice names a PPS that the stream has not given
    UnknownPps(u8),
}

/// A slice's header as h264-reader reads it, with the sets it names
#[derive(Debug)]
pub(super) struct SliceRead<'c> {
    pub(super) header: SliceHeader,
    /// pic_parameter_set_id
    pub(super) pps_id: u8,
    pub(super) sps: &'c SeqParameterSet,
}

/// The header of `slice`, a slice with its header and its emulation
/// prevention bytes, as h264-reader reads it by the sets of `context`. The
/// read takes `SLICE_HEAD_BYTES` of the slice at the most
pub(super) fn read_slice_head<'c>(
    context: &'c Context,
    slice: Nal,
) -> Result<SliceRead<'c>, SliceUnread> {
    let header = NalHeader::new(slice[0]).map_err(|_| SliceUnread::Unreadable)?;
    let head = &slice[..slice.len().min(SLICE_HEAD_BYTES)];
    let nal = RefNal::new(head, &[], head.len() == slice.len());
    let read = SliceHeader::from_bits(context, &mut nal.rbsp_bits(), header, None);

    match read {
        Ok((header, sps, pps)) => Ok(SliceRead {
            header,
            pps_id: pps.pic_parameter_set_id.id(),
            sps,
        }),
        Err(SliceHeaderError::UndefinedPicParamSetId(id)) => Err(SliceUnread::UnknownPps(id.id())),
        Err(_) => Err(SliceUnread::Unreadable),
    }
}

/// The first_mb_in_slice of `slice`, a slice with its header and its
/// emulation prevention bytes. `None` for a slice that ends ahead of it
pub(super) fn first_macroblock(slice: Nal) -> Option<u32> {
    let head = &slice[..slice.len().min(SLICE_HEAD_BYTES)];
    let nal = RefNal::new(head, &[], head.len() == slice.len());

    nal.rbsp_bits().read_ue("first_mb_in_slice").ok()
}

/// Whether `sei`, an SEI with its header and its emulation prevention
/// bytes, holds a message of a recovery point. The messages are read up to
/// the first that does not read, as mkvmerge reads them
/// (`src/common/avc/es_parser.cpp`). `scratch` holds each message's payload
/// while it is read. h264-reader takes a payload of 1 MiB at the most
pub(super) fn holds_a_recovery_point(sei: Nal, scratch: &mut Vec<u8>) -> bool {
    let nal = RefNal::new(sei, &[], true);
    let mut messages = SeiReader::from_rbsp_bytes(nal.rbsp_bytes(), scratch);
    let mut found = false;
    while let Ok(Some(message)) = messages.next() {
        found |= message.payload_type == HeaderType::RecoveryPoint;
    }

    found
}
