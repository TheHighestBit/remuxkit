use std::collections::HashMap;
use std::io::{self, Write};

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;
use hevc_parser::utils::clear_start_code_emulation_prevention_3_byte;

use super::DecodedFrame;
use super::golomb::{read_se, read_ue};
use crate::dovi::{Nal, NalBuf, START_CODE, length_prefixed_units};

/// An access unit delimiter that allows every slice type
const ACCESS_UNIT_DELIMITER: [u8; 2] = [0x09, 0xF0];

/// The NAL unit types the writer reads
const NAL_SLICE: u8 = 1;
const NAL_PARTITION_C: u8 = 4;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;

/// The profiles whose SPS holds the chroma format, the bit depths and the
/// scaling matrices
const HIGH_PROFILES: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

/// The bytes of a slice read for its header. A header ends long before
const SLICE_HEADER_BYTES: usize = 64;

/// What an avcC holds
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AvcConfig {
    /// Bytes in front of every NAL unit of a frame
    length_size: usize,
    sps: Vec<NalBuf>,
    pps: Vec<NalBuf>,
}

impl AvcConfig {
    /// The configuration of `avcc`. Its parameter sets are read up to the
    /// first that runs past its end
    pub(super) fn parse(avcc: &[u8]) -> Result<AvcConfig, String> {
        if avcc.len() < 6 {
            return Err(format!(
                "has an avcC of {} bytes, too short to hold one",
                avcc.len()
            ));
        }

        let mut config = AvcConfig {
            length_size: usize::from(avcc[4] & 3) + 1,
            sps: Vec::new(),
            pps: Vec::new(),
        };
        let mut at = 6;
        let sps_count = avcc[5] & 0x1F;
        if read_sets(avcc, &mut at, sps_count, &mut config.sps)
            && let Some(&pps_count) = avcc.get(at)
        {
            at += 1;
            read_sets(avcc, &mut at, pps_count, &mut config.pps);
        }

        Ok(config)
    }
}

/// Reads `count` parameter sets of `avcc` from `at`, each behind its
/// two-byte length. An empty one is left out. Returns false at the first
/// that runs past the end
fn read_sets(avcc: &[u8], at: &mut usize, count: u8, sets: &mut Vec<NalBuf>) -> bool {
    for _ in 0..count {
        let Some(length) = avcc.get(*at..*at + 2) else {
            return false;
        };
        let start = *at + 2;
        let Some(set) =
            avcc.get(start..start + usize::from(u16::from_be_bytes([length[0], length[1]])))
        else {
            return false;
        };
        *at = start + set.len();
        if !set.is_empty() {
            sets.push(set.to_vec());
        }
    }

    true
}

/// What a slice header needs of an SPS
#[derive(Debug, Clone, Copy)]
struct SpsFields {
    separate_colour_planes: bool,
    frame_num_bits: u32,
    frame_mbs_only: bool,
}

/// Writes the NAL units of an AVC track behind 4-byte start codes. The
/// avcC's parameter sets come once at the start. An IDR picture whose
/// idr_pic_id is that of the picture before gets an access unit delimiter
/// in front. Without one a decoder sees no boundary between the two
pub(super) struct AvcWriter<W> {
    pub(super) out: W,
    length_size: usize,
    sps: HashMap<u64, SpsFields>,
    /// The SPS id of each PPS
    pps: HashMap<u64, u64>,
    /// The idr_pic_id of the frame before, when it opened an IDR picture
    previous_idr: Option<u64>,
    /// Frames cut short by a unit that runs past their end
    pub(super) cut_frames: u64,
}

impl<W: Write> AvcWriter<W> {
    pub(super) fn new(out: W, config: AvcConfig) -> io::Result<AvcWriter<W>> {
        let mut writer = AvcWriter {
            out,
            length_size: config.length_size,
            sps: HashMap::new(),
            pps: HashMap::new(),
            previous_idr: None,
            cut_frames: 0,
        };
        for set in config.sps.iter().chain(&config.pps) {
            writer.out.write_all(&START_CODE)?;
            writer.out.write_all(set)?;
            writer.note_parameter_set(set);
        }

        Ok(writer)
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        let (units, cut) = length_prefixed_units(frame.data, self.length_size);
        self.cut_frames += u64::from(cut);
        if self.needs_delimiter(&units) {
            self.out.write_all(&START_CODE)?;
            self.out.write_all(&ACCESS_UNIT_DELIMITER)?;
        }

        for unit in units.into_iter().filter(|unit| !unit.is_empty()) {
            self.out.write_all(&START_CODE)?;
            self.out.write_all(unit)?;
        }

        Ok(())
    }
}

impl<W> AvcWriter<W> {
    /// Keeps the fields of an SPS or a PPS that slice headers need
    fn note_parameter_set(&mut self, nal: Nal) {
        let rbsp = clear_start_code_emulation_prevention_3_byte(nal);
        match nal.first().map(|header| header & 0x1F) {
            Some(NAL_SPS) => {
                if let Ok((id, fields)) = read_sps(&rbsp) {
                    self.sps.insert(id, fields);
                }
            }
            Some(NAL_PPS) => {
                if let Ok((id, sps_id)) = read_pps(&rbsp) {
                    self.pps.insert(id, sps_id);
                }
            }
            _ => {}
        }
    }

    /// Whether `units`, a frame's, open an IDR picture whose idr_pic_id is
    /// that of the frame before. Only the first slice is read. A frame
    /// with a delimiter of its own needs none. Nor does one with an empty
    /// unit before its first slice
    fn needs_delimiter(&mut self, units: &[Nal]) -> bool {
        let mut delimited = false;
        for &unit in units {
            let Some(&header) = unit.first() else {
                return false;
            };
            match header & 0x1F {
                NAL_SPS | NAL_PPS => self.note_parameter_set(unit),
                NAL_AUD => delimited = true,
                NAL_SLICE..=NAL_IDR if delimited => return false,
                NAL_SLICE..=NAL_PARTITION_C => {
                    self.previous_idr = None;
                    return false;
                }
                NAL_IDR => {
                    let idr = self.idr_pic_id(unit);
                    let repeated = idr.is_some() && idr == self.previous_idr;
                    self.previous_idr = idr;
                    return repeated;
                }
                _ => {}
            }
        }

        false
    }

    /// The idr_pic_id of the IDR slice `nal`. `None` when its PPS or SPS is
    /// unknown, or the header is malformed
    fn idr_pic_id(&self, nal: Nal) -> Option<u64> {
        let rbsp =
            clear_start_code_emulation_prevention_3_byte(&nal[..nal.len().min(SLICE_HEADER_BYTES)]);
        let mut r = BsIoSliceReader::from_slice(&rbsp);
        let mut header = || -> io::Result<Option<u64>> {
            r.skip_n(8)?;
            // first_mb_in_slice
            read_ue(&mut r)?;
            if read_ue(&mut r)? > 9 {
                return Ok(None);
            }

            let pps = read_ue(&mut r)?;
            let Some(sps) = self.pps.get(&pps).and_then(|id| self.sps.get(id)) else {
                return Ok(None);
            };
            if sps.separate_colour_planes {
                r.skip_n(2)?;
            }

            r.skip_n(sps.frame_num_bits)?;
            // field_pic_flag, then bottom_field_flag
            if !sps.frame_mbs_only && r.read_bit()? {
                r.skip_n(1)?;
            }

            read_ue(&mut r).map(Some)
        };

        header().ok().flatten()
    }
}

/// The id of the SPS `rbsp` and the fields slice headers need
fn read_sps(rbsp: &[u8]) -> io::Result<(u64, SpsFields)> {
    let mut r = BsIoSliceReader::from_slice(rbsp);
    r.skip_n(8)?;
    let profile = r.read::<8, u8>()?;
    // the constraint flags and the level
    r.skip_n(16)?;
    let id = read_ue(&mut r)?;
    let mut separate_colour_planes = false;
    if HIGH_PROFILES.contains(&profile) {
        let chroma_format = read_ue(&mut r)?;
        if chroma_format == 3 {
            separate_colour_planes = r.read_bit()?;
        }

        // the bit depths of luma and chroma, then the transform bypass
        read_ue(&mut r)?;
        read_ue(&mut r)?;
        r.skip_n(1)?;
        if r.read_bit()? {
            let lists = if chroma_format == 3 { 12 } else { 8 };
            for list in 0..lists {
                if r.read_bit()? {
                    skip_scaling_list(&mut r, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    // a code of at most 32 leading zeros, so at most 2^33
    let frame_num_bits = (read_ue(&mut r)? + 4) as u32;
    match read_ue(&mut r)? {
        0 => {
            read_ue(&mut r)?;
        }
        1 => {
            // delta_pic_order_always_zero_flag, the two offsets, then the
            // offset of each reference frame in the cycle
            r.skip_n(1)?;
            read_se(&mut r)?;
            read_se(&mut r)?;
            for _ in 0..read_ue(&mut r)? {
                read_se(&mut r)?;
            }
        }
        2 => {}
        kind => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pic_order_cnt_type {kind}"),
            ));
        }
    }

    // max_num_ref_frames, gaps_in_frame_num_value_allowed_flag, the width
    // and the height
    read_ue(&mut r)?;
    r.skip_n(1)?;
    read_ue(&mut r)?;
    read_ue(&mut r)?;
    let frame_mbs_only = r.read_bit()?;

    Ok((
        id,
        SpsFields {
            separate_colour_planes,
            frame_num_bits,
            frame_mbs_only,
        },
    ))
}

fn skip_scaling_list(r: &mut BsIoSliceReader, size: usize) -> io::Result<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            next = (last + read_se(r)? + 256) % 256;
        }

        if next != 0 {
            last = next;
        }
    }

    Ok(())
}

/// The id of the PPS `rbsp` and the id of its SPS
fn read_pps(rbsp: &[u8]) -> io::Result<(u64, u64)> {
    let mut r = BsIoSliceReader::from_slice(rbsp);
    r.skip_n(8)?;

    Ok((read_ue(&mut r)?, read_ue(&mut r)?))
}
