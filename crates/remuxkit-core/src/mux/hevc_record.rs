use hevc_parser::utils::add_start_code_emulation_prevention_3_byte;
use muxkit::BlockAdditionMapping;

use super::bare_entry;
use super::hevc_access_units::ParameterSets;
use super::hevc_syntax::{PPS_NUT, PREFIX_SEI_NUT, SPS_NUT, SpsFacts, VPS_NUT};
use crate::dovi::{HVCE, NalBuf, PayloadBuf};

/// The CodecID of a track of HEVC
const CODEC_ID: &[u8] = b"V_MPEGH/ISO/HEVC";

/// The configurationVersion of an HEVCDecoderConfigurationRecord (ISO/IEC
/// 14496-15, 8.3.3.1.2)
const CONFIGURATION_VERSION: u8 = 1;

/// The lengthSizeMinusOne of blocks whose units lie behind lengths of four
/// bytes
const FOUR_BYTE_LENGTHS: u8 = 3;

/// The header of the SEI that mkvmerge makes of the messages of user data
/// unregistered: a prefix SEI of layer 0 and TemporalId 0
const SEI_HEADER: [u8; 2] = [0x4E, 0x01];

/// The payloadType of user data unregistered (H.265 D.2.1)
const USER_DATA_UNREGISTERED: u8 = 5;

/// The byte of rbsp_trailing_bits that ends an RBSP whose last field ends
/// on a byte
const TRAILING_BITS: u8 = 0x80;

/// The most bytes of a unit of a record. A unit's length takes 16 bits
const MOST_UNIT_BYTES: usize = u16::MAX as usize;

/// The name mkvmerge gives the mapping of the configuration record of a
/// Dolby Vision enhancement layer
const ENHANCEMENT_LAYER_NAME: &str = "Dolby Vision enhancement-layer HEVC configuration";

/// The HEVCDecoderConfigurationRecord of `sets`, whose user data
/// unregistered is `user_data` (ISO/IEC 14496-15, 8.3.3.1.2). `None` for a
/// set too long for the record.
///
/// The general profile, the chroma format, the bit depths, the sub-layers
/// and the nesting flag are those of `sps`. The record holds each set as
/// the stream has it, a VPS array first, then SPS, then PPS. The messages
/// of user data unregistered go in one prefix SEI after them, in the order
/// of their UUIDs, as mkvmerge writes them. A message that the SEI has no
/// room for is left out.
///
/// min_spatial_segmentation_idc, parallelismType, avgFrameRate and
/// constantFrameRate are 0, as mkvmerge writes them [measured]
pub(super) fn configuration_record(
    sps: &SpsFacts,
    sets: &ParameterSets,
    user_data: &[&PayloadBuf],
) -> Option<Vec<u8>> {
    let mut record = vec![CONFIGURATION_VERSION];
    record.extend_from_slice(&sps.general_profile);
    // reserved bits of 1 ahead of min_spatial_segmentation_idc,
    // parallelismType, chroma_format_idc and the two bit depths
    record.extend([0xF0, 0x00, 0xFC]);
    record.push(0xFC | sps.chroma_format_idc);
    record.push(0xF8 | sps.bit_depth_luma_minus8);
    record.push(0xF8 | sps.bit_depth_chroma_minus8);
    // avgFrameRate
    record.extend([0, 0]);
    let temporal_layers = sps.max_sub_layers_minus1 + 1;
    let nested = u8::from(sps.temporal_id_nesting);
    record.push(temporal_layers << 3 | nested << 2 | FOUR_BYTE_LENGTHS);

    let videos: Vec<&NalBuf> = sets.video.iter().map(|(_, nal)| nal).collect();
    let sequences: Vec<&NalBuf> = sets.sequence.iter().map(|(nal, _)| nal).collect();
    let pictures: Vec<&NalBuf> = sets.picture.iter().map(|(nal, _)| nal).collect();
    let sei = user_data_sei(user_data);
    let arrays = [
        (VPS_NUT, videos),
        (SPS_NUT, sequences),
        (PPS_NUT, pictures),
        (PREFIX_SEI_NUT, sei.iter().collect()),
    ];
    let arrays: Vec<(u8, Vec<&NalBuf>)> = (arrays.into_iter())
        .filter(|(_, nals)| !nals.is_empty())
        .collect();
    record.push(u8::try_from(arrays.len()).ok()?);
    for (kind, nals) in arrays {
        // array_completeness, then a reserved bit of 0
        record.push(0x80 | kind);
        record.extend(u16::try_from(nals.len()).ok()?.to_be_bytes());
        for nal in nals {
            record.extend(u16::try_from(nal.len()).ok()?.to_be_bytes());
            record.extend_from_slice(nal);
        }
    }

    Some(record)
}

/// The prefix SEI of the messages of user data unregistered of the
/// payloads of `user_data`, in their order, that fit. A message with which
/// the SEI would pass `MOST_UNIT_BYTES` is left out. `None` where no
/// message fits
fn user_data_sei(user_data: &[&PayloadBuf]) -> Option<NalBuf> {
    let mut fitting: Vec<&PayloadBuf> = Vec::new();
    for &payload in user_data {
        fitting.push(payload);
        if sei_of(&fitting).len() > MOST_UNIT_BYTES {
            fitting.pop();
        }
    }

    (!fitting.is_empty()).then(|| sei_of(&fitting))
}

/// A prefix SEI of a message of user data unregistered for each payload of
/// `user_data`, with its emulation prevention bytes. Its type and its size
/// each take a byte of 0xFF for each whole 255, then a byte of the rest
/// (H.265 7.3.5)
fn sei_of(user_data: &[&PayloadBuf]) -> NalBuf {
    let mut nal = SEI_HEADER.to_vec();
    for payload in user_data {
        nal.push(USER_DATA_UNREGISTERED);
        nal.extend(std::iter::repeat_n(0xFF, payload.len() / 255));
        nal.push((payload.len() % 255) as u8);
        nal.extend_from_slice(payload);
    }
    nal.push(TRAILING_BITS);
    add_start_code_emulation_prevention_3_byte(&mut nal);

    nal
}

/// The mapping of the configuration record of a Dolby Vision enhancement
/// layer, of the layer's `sets` and `user_data`, as mkvmerge writes it. The
/// record's fields are those of the layer's first SPS. `None` for a layer
/// without an SPS
pub(super) fn enhancement_layer_mapping(
    sets: &ParameterSets,
    user_data: &[&PayloadBuf],
) -> Option<BlockAdditionMapping> {
    let (_, sps) = sets.sequence.first()?;

    Some(BlockAdditionMapping {
        id_value: None,
        name: Some(ENHANCEMENT_LAYER_NAME.to_owned()),
        id_type: HVCE,
        extra_data: configuration_record(sps, sets, user_data)?,
    })
}

/// The height of a frame of `sps`. A picture of a stream of fields is a
/// field, and a frame is two of them, as mkvmerge counts it
fn frame_height(sps: &SpsFacts) -> u64 {
    match sps.field_seq {
        true => 2 * u64::from(sps.height),
        false => u64::from(sps.height),
    }
}

/// The data of the TrackEntry of an HEVC stream whose configuration record
/// is `record` and which `sps` describes. A frame lasts `frame_nanos`.
/// `mappings` go ahead of the record
pub(super) fn entry_data(
    record: &[u8],
    sps: &SpsFacts,
    frame_nanos: u64,
    mappings: &[BlockAdditionMapping],
) -> Vec<u8> {
    let size = (u64::from(sps.width), frame_height(sps));

    bare_entry::entry_data(
        CODEC_ID,
        record,
        size,
        sps.sample_aspect_ratio,
        frame_nanos,
        mappings,
    )
}
