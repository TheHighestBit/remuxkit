use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use matroska_demuxer::{Frame, MatroskaFile};

use super::{Av1InBand, Hdr10Info, MasteringPrimaries};

/// The first byte of an av1C: its marker bit, then version 1
const AV1C_MARKER_AND_VERSION: u8 = 0x81;

/// The bytes of an av1C ahead of its OBUs
const AV1C_HEADER_LEN: usize = 4;

/// AV1's OBU type of metadata
const OBU_METADATA: u8 = 5;

/// The metadata type of a content light level
const METADATA_HDR_CLL: u64 = 1;

/// The metadata type of a mastering display
const METADATA_HDR_MDCV: u64 = 2;

/// The bytes of a mastering display's eight chromaticity coordinates,
/// red's, green's, blue's and the white point's
const MDCV_COORDINATES_LEN: usize = 16;

/// How many steps make a chromaticity coordinate of 1 in AV1, 0.16 fixed
/// point
const CHROMATICITY_STEPS_PER_UNIT: f64 = 65536.0;

/// How many steps make a peak of 1 nit in AV1, 24.8 fixed point
const PEAK_STEPS_PER_NIT: f64 = 256.0;

/// How many steps make a floor of 1 nit in AV1, 18.14 fixed point
const FLOOR_STEPS_PER_NIT: f64 = 16384.0;

/// How many blocks of other tracks a read passes before it gives up on
/// finding the track's first block
const MOST_OTHER_BLOCKS: usize = 10_000;

/// What the AV1 track `number` of the Matroska file `input` carries in its
/// own stream, from its av1C and its first block. `None` when the file
/// cannot be read, the track has no av1C, or its first block is not found
pub(crate) fn in_band(input: &Path, number: u64) -> Option<Av1InBand> {
    let file = BufReader::new(File::open(input).ok()?);
    let mut demuxer = MatroskaFile::open(file).ok()?;
    let track = (demuxer.tracks().iter()).find(|track| track.track_number().get() == number)?;
    let av1c = track.codec_private()?.to_vec();
    let first_block = first_block(&mut demuxer, number)?;

    in_band_of(&av1c, &first_block)
}

/// The frame of the first block of track `number` in `demuxer`. `None`
/// when the file ends first, cannot be read further, or holds more than
/// `MOST_OTHER_BLOCKS` blocks of other tracks first
fn first_block(demuxer: &mut MatroskaFile<impl Read + Seek>, number: u64) -> Option<Vec<u8>> {
    let mut frame = Frame::default();
    for _ in 0..=MOST_OTHER_BLOCKS {
        if !demuxer.next_frame(&mut frame).ok()? {
            return None;
        }
        if frame.track == number {
            return Some(frame.data);
        }
    }

    None
}

/// What a track whose av1C is `av1c` and whose first block is
/// `first_block` carries in its stream. The siting is the av1C's. The
/// static values are the first block's alone: a stream an extraction
/// takes out of the file leaves the av1C behind. `None` for an av1C of
/// another version
fn in_band_of(av1c: &[u8], first_block: &[u8]) -> Option<Av1InBand> {
    if av1c.len() < AV1C_HEADER_LEN || av1c[0] != AV1C_MARKER_AND_VERSION {
        return None;
    }

    Some(Av1InBand {
        // the low two bits of the av1C's third byte
        chroma_sample_position: av1c[2] & 0b11,
        hdr10: metadata_hdr10(first_block),
    })
}

/// The static HDR10 values the metadata OBUs of `obus` hold. A value they
/// leave out is `None`
fn metadata_hdr10(obus: &[u8]) -> Hdr10Info {
    let mut values = Hdr10Info::default();
    for (obu_type, payload) in Obus(obus) {
        if obu_type != OBU_METADATA {
            continue;
        }
        let Some((metadata_type, read)) = leb128(payload) else {
            continue;
        };
        let metadata = &payload[read..];
        match metadata_type {
            METADATA_HDR_CLL => {
                if let Some([max_cll, max_fall]) = big_endian::<2, 2>(metadata) {
                    (values.max_cll, values.max_fall) = (Some(max_cll), Some(max_fall));
                }
            }
            METADATA_HDR_MDCV => {
                if let Some((primaries, peak, floor)) = mastering_display(metadata) {
                    values.mastering_primaries = Some(primaries);
                    values.max_luminance = Some(peak);
                    values.min_luminance = Some(floor);
                }
            }
            _ => {}
        }
    }

    values
}

/// The primaries, the peak and the floor of the mastering display whose
/// metadata is `metadata`. AV1 lists red, green and blue, unlike HEVC's
/// SEI. `None` when `metadata` is shorter than a display
fn mastering_display(metadata: &[u8]) -> Option<(MasteringPrimaries, f64, f64)> {
    let (coordinates, luminances) = metadata.split_at_checked(MDCV_COORDINATES_LEN)?;
    let coordinates = big_endian::<2, 8>(coordinates)?;
    let [peak, floor] = big_endian::<4, 2>(luminances)?;
    let point = |at: usize| {
        let steps = |coordinate: u32| f64::from(coordinate) / CHROMATICITY_STEPS_PER_UNIT;
        (steps(coordinates[at]), steps(coordinates[at + 1]))
    };
    let primaries = MasteringPrimaries {
        red: point(0),
        green: point(2),
        blue: point(4),
        white_point: point(6),
    };

    Some((
        primaries,
        f64::from(peak) / PEAK_STEPS_PER_NIT,
        f64::from(floor) / FLOOR_STEPS_PER_NIT,
    ))
}

/// The first `N` big-endian numbers of `BYTES` bytes each in `data`.
/// `None` when `data` is shorter
fn big_endian<const BYTES: usize, const N: usize>(data: &[u8]) -> Option<[u32; N]> {
    let data = data.get(..BYTES * N)?;
    let number = |at: usize| {
        let bytes = &data[at * BYTES..][..BYTES];
        bytes
            .iter()
            .fold(0, |number, &byte| (number << 8) | u32::from(byte))
    };

    Some(std::array::from_fn(number))
}

/// The OBUs of a run of AV1's low overhead bitstream, each as its type and
/// its payload. An OBU without a size runs to the end. The walk stops at
/// an OBU that runs past the end
struct Obus<'a>(&'a [u8]);

impl<'a> Iterator for Obus<'a> {
    type Item = (u8, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let (&header, rest) = self.0.split_first()?;
        let obu_type = (header >> 3) & 0b1111;
        let has_extension = header & 0b100 != 0;
        let has_size = header & 0b10 != 0;
        let rest = if has_extension { rest.get(1..)? } else { rest };

        let (payload, rest) = match has_size {
            true => {
                let (size, read) = leb128(rest)?;
                let size = usize::try_from(size).ok()?;
                rest[read..].split_at_checked(size)?
            }
            false => (rest, &[][..]),
        };
        self.0 = rest;

        Some((obu_type, payload))
    }
}

/// The unsigned LEB128 number at the start of `data`, and how many bytes it
/// takes. AV1 takes at most 8. `None` when `data` ends inside it
fn leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0;
    for (at, &byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * at);
        if byte & 0x80 == 0 {
            return Some((value, at + 1));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::static_hdr10::tests::P3_1000;

    /// An OBU of `obu_type` with a size field, holding `payload`
    fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut obu = vec![(obu_type << 3) | 0b10];
        obu.push(u8::try_from(payload.len()).unwrap());
        obu.extend_from_slice(payload);

        obu
    }

    /// The metadata OBU of `P3_1000`, in the layout av1_qsv and SVT-AV1
    /// write
    fn p3_1000() -> Vec<u8> {
        let primaries = P3_1000.primaries;
        let points = [
            primaries.red,
            primaries.green,
            primaries.blue,
            primaries.white_point,
        ];
        let mut payload = vec![METADATA_HDR_MDCV as u8];
        for (x, y) in points {
            for coordinate in [x, y] {
                let steps = (coordinate * CHROMATICITY_STEPS_PER_UNIT).round() as u16;
                payload.extend(steps.to_be_bytes());
            }
        }
        let peak = (P3_1000.max_luminance * PEAK_STEPS_PER_NIT) as u32;
        let floor = (P3_1000.min_luminance * FLOOR_STEPS_PER_NIT) as u32;
        payload.extend(peak.to_be_bytes());
        payload.extend(floor.to_be_bytes());

        obu(OBU_METADATA, &payload)
    }

    /// The metadata OBU of a content light level of 1000 and 400 nits
    fn cll_1000_400() -> Vec<u8> {
        let mut payload = vec![METADATA_HDR_CLL as u8];
        payload.extend(1000_u16.to_be_bytes());
        payload.extend(400_u16.to_be_bytes());

        obu(OBU_METADATA, &payload)
    }

    /// An av1C whose `chroma_sample_position` is `siting`, holding `obus`
    fn av1c(siting: u8, obus: &[u8]) -> Vec<u8> {
        // Main, 10-bit 4:2:0
        let mut av1c = vec![AV1C_MARKER_AND_VERSION, 0x0c, 0x4c | siting, 0x00];
        av1c.extend_from_slice(obus);

        av1c
    }

    /// A temporal delimiter, then a frame OBU of a few bytes
    fn frame() -> Vec<u8> {
        [obu(2, &[]), obu(6, &[0x10, 0x00, 0x80])].concat()
    }

    #[test]
    fn the_stream_gives_its_siting_and_the_static_values_of_its_first_block() {
        // av1_qsv writes the mastering display into the av1C and each frame
        let block = [p3_1000(), frame()].concat();
        let qsv = in_band_of(&av1c(2, &p3_1000()), &block).unwrap();
        assert_eq!(qsv.chroma_sample_position, 2);
        let primaries = qsv.hdr10.mastering_primaries.unwrap();
        assert!((primaries.red.0 - 0.68).abs() < 0.0001, "{primaries:?}");
        assert!((primaries.blue.1 - 0.06).abs() < 0.0001, "{primaries:?}");
        assert_eq!(qsv.hdr10.max_luminance, Some(1000.0));
        let floor = qsv.hdr10.min_luminance.unwrap();
        assert!((floor - 0.005).abs() < 1.0 / FLOOR_STEPS_PER_NIT, "{floor}");
        assert_eq!((qsv.hdr10.max_cll, qsv.hdr10.max_fall), (None, None));

        // SVT-AV1 writes them into its keyframes alone
        let keyframe = [cll_1000_400(), p3_1000(), frame()].concat();
        let svt = in_band_of(&av1c(0, &[]), &keyframe).unwrap();
        assert_eq!(svt.chroma_sample_position, 0);
        let light = (svt.hdr10.max_cll, svt.hdr10.max_fall);
        assert_eq!(light, (Some(1000), Some(400)));
        assert!(svt.hdr10.mastering_primaries.is_some());

        // values in the av1C alone leave the stream with its frames
        let bare = in_band_of(&av1c(1, &p3_1000()), &frame()).unwrap();
        assert_eq!(bare.hdr10, Hdr10Info::default());
        assert_eq!(bare.chroma_sample_position, 1);

        // an av1C of another version gives nothing
        assert_eq!(in_band_of(&[0x01, 0, 0, 0], &frame()), None);
    }

    #[test]
    fn an_obu_that_runs_past_the_end_ends_the_walk() {
        let mut cut = p3_1000();
        cut.truncate(10);
        assert_eq!(metadata_hdr10(&cut), Hdr10Info::default());
        let walked: Vec<u8> = Obus(&frame()).map(|(obu_type, _)| obu_type).collect();
        assert_eq!(walked, [2, 6]);
    }

    #[test]
    fn an_obu_without_a_size_runs_to_the_end() {
        let unsized_frame = [0x30, 0x10, 0x00];
        let walked: Vec<(u8, &[u8])> = Obus(&unsized_frame).collect();
        assert_eq!(walked, [(6, &[0x10, 0x00][..])]);
    }

    #[test]
    fn a_leb128_number_ends_at_its_first_byte_without_the_high_bit() {
        assert_eq!(leb128(&[0x96, 0x01]), Some((150, 2)));
        assert_eq!(leb128(&[0x05, 0xff]), Some((5, 1)));
        assert_eq!(leb128(&[0x96]), None);
    }
}
