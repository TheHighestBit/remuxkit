use super::h264_access_units::ParameterSets;

/// The configurationVersion of an AVCDecoderConfigurationRecord (ISO/IEC
/// 14496-15, 5.3.3)
const CONFIGURATION_VERSION: u8 = 1;

/// The lengthSizeMinusOne of blocks whose units lie behind lengths of four
/// bytes, behind six reserved bits of 1
const FOUR_BYTE_LENGTHS: u8 = 0xFF;

/// The three reserved bits of 1 ahead of numOfSequenceParameterSets
const RESERVED_AHEAD_OF_THE_SPS_COUNT: u8 = 0xE0;

/// The most SPS a record counts. numOfSequenceParameterSets takes 5 bits
const MOST_SEQUENCE_SETS: usize = 31;

/// The AVCDecoderConfigurationRecord of `sets` (ISO/IEC 14496-15, 5.3.3).
/// `profile` holds AVCProfileIndication, profile_compatibility and
/// AVCLevelIndication, which are profile_idc, the byte of the constraint
/// flags and level_idc of an SPS. `None` for more SPS or PPS than the
/// record counts, and for a set too long for it.
///
/// The record holds each SPS, then each PPS, as the stream has them. It
/// holds none of the fields that the high profiles add after the sets, as
/// mkvmerge writes none [measured]
pub(super) fn configuration_record(profile: [u8; 3], sets: &ParameterSets) -> Option<Vec<u8>> {
    let mut record = vec![CONFIGURATION_VERSION];
    record.extend(profile);
    record.push(FOUR_BYTE_LENGTHS);
    let sequences = sets.sequence.len();
    let sequences = u8::try_from(sequences)
        .ok()
        .filter(|_| sequences <= MOST_SEQUENCE_SETS)?;
    record.push(RESERVED_AHEAD_OF_THE_SPS_COUNT | sequences);
    for (_, nal) in &sets.sequence {
        record.extend(u16::try_from(nal.len()).ok()?.to_be_bytes());
        record.extend_from_slice(nal);
    }
    record.push(u8::try_from(sets.picture.len()).ok()?);
    for (_, nal) in &sets.picture {
        record.extend(u16::try_from(nal.len()).ok()?.to_be_bytes());
        record.extend_from_slice(nal);
    }

    Some(record)
}
