use muxkit::FrameBuf;

use crate::dovi::{Nal, Unit};

/// A Matroska file with one HEVC video track, number 1: `parameter_sets`
/// in its configuration record, `blocks` as its SimpleBlocks, each block
/// the NAL units given behind four-byte lengths. The blocks' timecodes
/// count up from 0
pub fn matroska_hevc(parameter_sets: &[Nal], blocks: &[Unit]) -> Vec<u8> {
    let timed: Vec<(i16, Unit)> = blocks
        .iter()
        .enumerate()
        .map(|(n, block)| (n as i16, *block))
        .collect();

    matroska_hevc_timed(parameter_sets, &timed)
}

/// `matroska_hevc` with each block's timecode given. The cluster's
/// timestamp is 0, so a timecode is the block's timestamp. A tick lasts
/// a millisecond
pub fn matroska_hevc_timed(parameter_sets: &[Nal], blocks: &[(i16, Unit)]) -> Vec<u8> {
    matroska_hevc_with_timestamp_scale(parameter_sets, 1_000_000, blocks)
}

/// `matroska_hevc_timed` in a file whose ticks last `timestamp_scale`
/// nanoseconds
pub fn matroska_hevc_with_timestamp_scale(
    parameter_sets: &[Nal],
    timestamp_scale: u64,
    blocks: &[(i16, Unit)],
) -> Vec<u8> {
    fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        // an eight-byte size, whatever the length
        out.push(0x01);
        out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        out.extend_from_slice(body);
        out
    }
    fn uint(id: &[u8], value: u64) -> Vec<u8> {
        element(id, &value.to_be_bytes())
    }

    let header = [
        uint(&[0x42, 0x86], 1),
        uint(&[0x42, 0xF7], 1),
        element(&[0x42, 0x82], b"matroska"),
        uint(&[0x42, 0x87], 4),
        uint(&[0x42, 0x85], 2),
    ]
    .concat();
    let info = [
        uint(&[0x2A, 0xD7, 0xB1], timestamp_scale),
        element(&[0x4D, 0x80], b"test"),
        element(&[0x57, 0x41], b"test"),
    ]
    .concat();

    let entry = [
        uint(&[0xD7], 1),
        uint(&[0x73, 0xC5], 1),
        uint(&[0x83], 1),
        element(&[0x86], b"V_MPEGH/ISO/HEVC"),
        element(&[0x63, 0xA2], &hvcc(parameter_sets)),
    ]
    .concat();

    let mut cluster = uint(&[0xE7], 0);
    for (timecode, block) in blocks {
        // track 1, the timecode, the keyframe flag
        let mut data = vec![0x81];
        data.extend(timecode.to_be_bytes());
        data.push(0x80);
        data.extend(hevc_frame(block));
        cluster.extend(element(&[0xA3], &data));
    }

    let segment = [
        element(&[0x15, 0x49, 0xA9, 0x66], &info),
        element(&[0x16, 0x54, 0xAE, 0x6B], &element(&[0xAE], &entry)),
        element(&[0x1F, 0x43, 0xB6, 0x75], &cluster),
    ]
    .concat();
    [
        element(&[0x1A, 0x45, 0xDF, 0xA3], &header),
        element(&[0x18, 0x53, 0x80, 0x67], &segment),
    ]
    .concat()
}

/// An HEVC configuration record: 23 bytes of header naming four-byte
/// lengths, then one array per parameter set
pub fn hvcc(parameter_sets: &[Nal]) -> Vec<u8> {
    let mut hvcc = vec![1u8; 21];
    hvcc.push(0xFF);
    hvcc.push(parameter_sets.len() as u8);
    for set in parameter_sets {
        hvcc.push(set[0] >> 1);
        hvcc.extend(1u16.to_be_bytes());
        hvcc.extend((set.len() as u16).to_be_bytes());
        hvcc.extend_from_slice(set);
    }
    hvcc
}

/// Each NAL unit behind a four-byte length
pub fn hevc_frame(unit: Unit) -> FrameBuf {
    let mut frame = FrameBuf::new();
    for nal in unit {
        frame.extend((nal.len() as u32).to_be_bytes());
        frame.extend_from_slice(nal);
    }
    frame
}
