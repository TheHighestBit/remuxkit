use std::io::{self, Write};

use bitvec_helpers::bitstream_io_reader::BsIoSliceReader;
use hevc_parser::hevc::{
    NAL_BLA_W_LP, NAL_CRA_NUT, NAL_EOB_NUT, NAL_EOS_NUT, NAL_FD_NUT, NAL_IDR_N_LP, NAL_IDR_W_RADL,
    NAL_IRAP_VCL23, NAL_PPS, NAL_RASL_R, NAL_SEI_SUFFIX, NAL_SPS, NAL_TRAIL_N, NAL_UNSPEC63,
    NAL_VPS,
};
use hevc_parser::utils::clear_start_code_emulation_prevention_3_byte;

use super::DecodedFrame;
use super::golomb::read_ue;
use crate::dovi::{Nal, NalBuf, Record, START_CODE, length_prefixed_units, nal_type};

/// The start code in front of a unit inside an access unit that is no
/// parameter set
const SHORT_START_CODE: [u8; 3] = [0, 0, 1];

/// The slice type of an intra slice
const SLICE_I: u64 = 2;

/// The bytes of a slice read for its header. A header ends long before
const SLICE_HEADER_BYTES: usize = 64;

/// The configuration record `hvcc`. A record whose arrays are cut short
/// gives no parameter set, and the stream's own are waited for
pub(super) fn hevc_record(hvcc: &[u8]) -> Result<Record, String> {
    if hvcc.len() < 23 {
        return Err(format!(
            "has an hvcC of {} bytes, too short to hold one",
            hvcc.len()
        ));
    }

    Ok(Record::parse(hvcc).unwrap_or_else(|_| Record {
        length_size: usize::from(hvcc[21] & 3) + 1,
        parameter_sets: Vec::new(),
        prefix_seis: Vec::new(),
    }))
}

/// What a slice header needs of a PPS
#[derive(Debug, Clone, Copy)]
struct PpsFields {
    sps_id: u64,
    extra_slice_header_bits: u32,
}

/// One kind of parameter set, by id in the order the ids came
#[derive(Debug)]
struct ParameterSets<T> {
    sets: Vec<(u64, NalBuf, T)>,
}

impl<T> Default for ParameterSets<T> {
    fn default() -> ParameterSets<T> {
        ParameterSets { sets: Vec::new() }
    }
}

impl<T> ParameterSets<T> {
    fn get(&self, id: u64) -> Option<&T> {
        (self.sets.iter())
            .find(|(known, ..)| *known == id)
            .map(|(.., fields)| fields)
    }

    /// Keeps `nal` as the set of `id`, in place of an earlier one
    fn insert(&mut self, id: u64, nal: Nal, fields: T) {
        match self.sets.iter_mut().find(|(known, ..)| *known == id) {
            Some(set) => *set = (id, nal.to_vec(), fields),
            None => self.sets.push((id, nal.to_vec(), fields)),
        }
    }

    fn nals(&self) -> impl Iterator<Item = &NalBuf> {
        self.sets.iter().map(|(_, nal, _)| nal)
    }
}

/// Writes the NAL units of an HEVC track in Annex B. A keyframe whose
/// picture carries no parameter set gets the latest set of each id in
/// front. The first such keyframe also gets the record's prefix SEIs.
/// Pictures before the first keyframe are left out. So are end-of-bitstream
/// units and filler
pub(super) struct HevcWriter<W> {
    out: W,
    length_size: usize,
    vps: ParameterSets<()>,
    sps: ParameterSets<()>,
    pps: ParameterSets<PpsFields>,
    /// The record's prefix SEIs, until a keyframe takes them
    record_seis: Vec<NalBuf>,
    /// The units since the last picture that open the next one
    leading: Vec<NalBuf>,
    /// The slices of the picture being read, and the units after them
    picture: Vec<NalBuf>,
    picture_is_key: bool,
    /// The next picture opens a keyframe block
    next_is_key: bool,
    keyframe_seen: bool,
}

impl<W: Write> HevcWriter<W> {
    pub(super) fn new(out: W, record: Record) -> HevcWriter<W> {
        let mut writer = HevcWriter {
            out,
            length_size: record.length_size,
            vps: ParameterSets::default(),
            sps: ParameterSets::default(),
            pps: ParameterSets::default(),
            record_seis: record.prefix_seis,
            leading: Vec::new(),
            picture: Vec::new(),
            picture_is_key: false,
            next_is_key: false,
            keyframe_seen: false,
        };
        for set in &record.parameter_sets {
            writer.note_parameter_set(set);
        }

        writer
    }

    pub(super) fn frame(&mut self, frame: DecodedFrame) -> io::Result<()> {
        if frame.keyframe {
            self.next_is_key = true;
        }

        let (units, _) = length_prefixed_units(frame.data, self.length_size);
        for nal in units.into_iter().filter(|nal| !nal.is_empty()) {
            self.unit(nal)?;
        }

        Ok(())
    }

    /// Writes the picture read last. Returns the output
    pub(super) fn finish(mut self) -> io::Result<W> {
        self.close_picture()?;

        Ok(self.out)
    }

    /// One unit of the stream
    fn unit(&mut self, nal: Nal) -> io::Result<()> {
        let Some(kind) = nal_type(nal) else {
            return Ok(());
        };
        match kind {
            NAL_VPS | NAL_SPS | NAL_PPS => {
                self.close_picture()?;
                if self.note_parameter_set(nal) {
                    self.leading.push(nal.to_vec());
                }
            }
            NAL_EOB_NUT => self.close_picture()?,
            NAL_FD_NUT => {}
            NAL_TRAIL_N..=NAL_RASL_R | NAL_BLA_W_LP..=NAL_CRA_NUT => self.slice(nal, kind)?,
            NAL_EOS_NUT | NAL_SEI_SUFFIX | 45..=47 | 56..=NAL_UNSPEC63 => {
                self.picture.push(nal.to_vec());
            }
            // a delimiter, a prefix SEI, a reserved or unspecified unit
            _ => {
                self.close_picture()?;
                self.leading.push(nal.to_vec());
            }
        }

        Ok(())
    }

    /// A slice of type `kind`. A slice whose PPS or SPS is unknown is left
    /// out. The first slice of a picture closes the one before
    fn slice(&mut self, nal: Nal, kind: u8) -> io::Result<()> {
        let Some((first_in_picture, intra)) = self.slice_header(nal, kind) else {
            return Ok(());
        };
        if first_in_picture {
            self.close_picture()?;
        }

        if self.picture.is_empty() {
            let random_access = matches!(kind, NAL_IDR_W_RADL | NAL_IDR_N_LP | NAL_CRA_NUT);
            self.picture_is_key = self.next_is_key || (intra && random_access);
            self.next_is_key = false;
        }

        self.picture.push(nal.to_vec());

        Ok(())
    }

    /// Whether the slice `nal` of type `kind` opens its picture, and
    /// whether it opens it with an intra slice
    fn slice_header(&self, nal: Nal, kind: u8) -> Option<(bool, bool)> {
        let header_bytes = &nal[..nal.len().min(SLICE_HEADER_BYTES)];
        let rbsp = clear_start_code_emulation_prevention_3_byte(header_bytes);
        let mut r = BsIoSliceReader::from_slice(&rbsp);
        let mut header = || -> io::Result<Option<(bool, bool)>> {
            r.skip_n(16)?;
            let first_in_picture = r.read_bit()?;
            if (NAL_BLA_W_LP..=NAL_IRAP_VCL23).contains(&kind) {
                // no_output_of_prior_pics_flag
                r.skip_n(1)?;
            }

            let Some(pps) = self.pps.get(read_ue(&mut r)?) else {
                return Ok(None);
            };
            if self.sps.get(pps.sps_id).is_none() {
                return Ok(None);
            }

            if !first_in_picture {
                return Ok(Some((false, false)));
            }

            r.skip_n(pps.extra_slice_header_bits)?;
            Ok(Some((true, read_ue(&mut r)? == SLICE_I)))
        };

        header().ok().flatten()
    }

    /// Keeps the parameter set `nal` by its id. Returns false for a set
    /// that is malformed, or an SPS whose VPS is unknown, which is left out
    fn note_parameter_set(&mut self, nal: Nal) -> bool {
        let rbsp = clear_start_code_emulation_prevention_3_byte(nal);
        let mut r = BsIoSliceReader::from_slice(&rbsp);
        let mut read = || -> io::Result<bool> {
            r.skip_n(16)?;
            match nal_type(nal) {
                Some(NAL_VPS) => {
                    let id = r.read::<4, u64>()?;
                    self.vps.insert(id, nal, ());
                }
                Some(NAL_SPS) => {
                    let vps_id = r.read::<4, u64>()?;
                    let sub_layers = r.read::<3, u32>()?;
                    r.skip_n(1)?;
                    skip_profile_tier_level(&mut r, sub_layers)?;
                    let id = read_ue(&mut r)?;
                    if self.vps.get(vps_id).is_none() {
                        return Ok(false);
                    }

                    self.sps.insert(id, nal, ());
                }
                _ => {
                    let id = read_ue(&mut r)?;
                    let sps_id = read_ue(&mut r)?;
                    // dependent_slice_segments_enabled_flag, output_flag_present_flag
                    r.skip_n(2)?;
                    let extra_slice_header_bits = r.read::<3, u32>()?;
                    let fields = PpsFields {
                        sps_id,
                        extra_slice_header_bits,
                    };
                    self.pps.insert(id, nal, fields);
                }
            }

            Ok(true)
        };

        read().unwrap_or(false)
    }

    /// Writes the picture read so far, after its leading units. A keyframe
    /// whose leading units hold no parameter set gets the latest sets in
    /// front of them. Pictures before the first keyframe are left out
    fn close_picture(&mut self) -> io::Result<()> {
        if self.picture.is_empty() {
            return Ok(());
        }

        let leading = std::mem::take(&mut self.leading);
        let picture = std::mem::take(&mut self.picture);
        let key = std::mem::take(&mut self.picture_is_key);
        self.keyframe_seen |= key;
        if !self.keyframe_seen {
            return Ok(());
        }

        let carries_sets =
            (leading.iter()).any(|nal| matches!(nal_type(nal), Some(NAL_VPS | NAL_SPS | NAL_PPS)));
        let mut sets = Vec::new();
        if key && !carries_sets {
            sets.extend(
                (self.vps.nals())
                    .chain(self.sps.nals())
                    .chain(self.pps.nals())
                    .cloned(),
            );
            let seis = std::mem::take(&mut self.record_seis);
            sets.extend(seis.into_iter().filter(|sei| !leading.contains(sei)));
        }

        let units = sets.iter().chain(&leading).chain(&picture);
        for (index, nal) in units.enumerate() {
            self.write(nal, index == 0)?;
        }

        Ok(())
    }

    /// Writes `nal` behind its start code. The first unit of an access unit
    /// and a parameter set take the long code (H.265 B.2.2)
    fn write(&mut self, nal: Nal, opens_access_unit: bool) -> io::Result<()> {
        let parameter_set = matches!(nal_type(nal), Some(NAL_VPS | NAL_SPS | NAL_PPS));
        if opens_access_unit || parameter_set {
            self.out.write_all(&START_CODE)?;
        } else {
            self.out.write_all(&SHORT_START_CODE)?;
        }

        self.out.write_all(nal)
    }
}

/// Reads past a profile_tier_level of `sub_layers` sub-layers beside the
/// highest
fn skip_profile_tier_level(r: &mut BsIoSliceReader, sub_layers: u32) -> io::Result<()> {
    // the general profile, then the general level
    r.skip_n(88 + 8)?;
    let mut present = Vec::with_capacity(sub_layers as usize);
    for _ in 0..sub_layers {
        let profile = r.read_bit()?;
        let level = r.read_bit()?;
        present.push((profile, level));
    }

    if sub_layers > 0 {
        // reserved_zero_2bits up to eight sub-layers
        r.skip_n(2 * (8 - sub_layers))?;
    }

    for (profile, level) in present {
        r.skip_n(if profile { 88 } else { 0 } + if level { 8 } else { 0 })?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::test_streams::{HEVC_IDR, HEVC_PPS, HEVC_SPS, HEVC_TRAIL, HEVC_VPS};
    use crate::testing::{hevc_frame, hvcc};

    /// What a writer from an hvcC of the test stream's sets writes of
    /// `frames`, each a keyframe or not and its units
    fn written(frames: &[(bool, &[&[u8]])]) -> Vec<u8> {
        let record = hevc_record(&hvcc(&[HEVC_VPS, HEVC_SPS, HEVC_PPS])).unwrap();
        let mut writer = HevcWriter::new(Vec::new(), record);
        for &(keyframe, nals) in frames {
            let data = hevc_frame(nals);
            let frame = DecodedFrame {
                data: &data,
                keyframe,
                ..DecodedFrame::default()
            };
            writer.frame(frame).unwrap();
        }

        writer.finish().unwrap()
    }

    /// The units of an IDR picture after the record's parameter sets
    fn after_the_sets(slices: &[&[u8]]) -> Vec<u8> {
        let mut expected = Vec::new();
        for set in [HEVC_VPS, HEVC_SPS, HEVC_PPS] {
            expected.extend(START_CODE);
            expected.extend(set);
        }

        for slice in slices {
            expected.extend(SHORT_START_CODE);
            expected.extend(*slice);
        }

        expected
    }

    #[test]
    fn a_picture_of_two_slices_gets_the_parameter_sets_once() {
        // first_slice_segment_in_pic_flag 0, PPS 0
        let second: &[u8] = &[0x28, 0x01, 0x20, 0x80, 0x12];
        let out = written(&[(true, &[HEVC_IDR, second])]);
        assert_eq!(out, after_the_sets(&[HEVC_IDR, second]));
    }

    /// Each access unit opens with a start code of four bytes, whatever
    /// unit opens it. Every other unit but a parameter set takes three
    /// (H.265 B.2.2)
    #[test]
    fn each_access_unit_opens_with_a_start_code_of_four_bytes() {
        let delimiter: &[u8] = &[0x46, 0x01, 0x50];
        let suffix_sei: &[u8] = &[0x50, 0x01, 0x05, 0x02, 0xAA, 0xBB, 0x80];
        let out = written(&[
            (true, &[HEVC_IDR]),
            (false, &[HEVC_TRAIL]),
            (false, &[delimiter, HEVC_TRAIL, suffix_sei]),
        ]);

        let mut expected = after_the_sets(&[HEVC_IDR]);
        for (code, nal) in [
            (&START_CODE[..], HEVC_TRAIL),
            (&START_CODE[..], delimiter),
            (&SHORT_START_CODE[..], HEVC_TRAIL),
            (&SHORT_START_CODE[..], suffix_sei),
        ] {
            expected.extend(code);
            expected.extend(nal);
        }
        assert_eq!(out, expected);
    }

    #[test]
    fn a_slice_whose_pps_is_unknown_is_left_out() {
        // first_slice_segment_in_pic_flag 1, PPS 1
        let unknown_pps: &[u8] = &[0x28, 0x01, 0x90, 0x80, 0x12];
        let out = written(&[(true, &[HEVC_IDR]), (true, &[unknown_pps])]);
        assert_eq!(out, after_the_sets(&[HEVC_IDR]));
    }
}
