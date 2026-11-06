use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use super::colour_names::sample_position_name;
use super::{
    Av1InBand, CodedHeaders, CodedLevel, Hdr10Info, MasteringPrimaries, Rational, TrackStart,
    some_values,
};
use crate::dovi::{
    Av1TrackStart, Av1c, IvfReader, METADATA_TYPE_HDR_CLL, METADATA_TYPE_HDR_MDCV, ObuMetadata,
    TemporalUnit, TypedMetadata, av1_unit_rpu, is_scalable_unit, obus, read_av1_track_start,
    sequence_facts, whole_ivf_frame_times,
};
use crate::static_hdr10::{
    AV1_CHROMATICITY_STEPS_PER_UNIT, AV1_FLOOR_STEPS_PER_NIT, AV1_PEAK_STEPS_PER_NIT,
};

/// The bytes of a mastering display's eight chromaticity coordinates,
/// red's, green's, blue's and the white point's
const MDCV_COORDINATES_LEN: usize = 16;

/// The start of AV1 track `number` of the Matroska file `input`, as
/// `av1_track_start` reads it out of the track's av1C and first block. One
/// read of the track's start gives them. Every value is `None` and false
/// when the file cannot be read, and when the track is not AV1
pub(crate) fn read_matroska_track_start(input: &Path, number: u64) -> TrackStart {
    let Ok(Av1TrackStart {
        codec_private,
        first_unit,
    }) = read_av1_track_start(input, number)
    else {
        return TrackStart::default();
    };

    av1_track_start(codec_private.as_deref(), first_unit.as_deref())
}

/// The start of an AV1 track whose av1C is `codec_private` and whose first
/// temporal unit is `first_unit`: its first RPU, what the track carries in
/// its own stream, whether its first unit belongs to a scalable stream,
/// its level and its coded headers.
///
/// Without a first unit, the av1C alone gives the level and the coded
/// headers. The RPU is `None` without one in the first unit. What the
/// stream carries is `None` without an av1C, and for bytes that are no
/// av1C of version 1. It is `None` too for config OBUs that cannot be
/// read, and for a unit that cannot be split into OBUs
pub(super) fn av1_track_start(
    codec_private: Option<&[u8]>,
    first_unit: Option<TemporalUnit>,
) -> TrackStart {
    let av1c = codec_private.and_then(|av1c| Av1c::read(av1c).ok());
    let config_obus = av1c.map(|av1c| av1c.config_obus);
    let (level, coded) = coded_start(config_obus, first_unit);
    // the av1C repeats the first operating point's level
    let level = level.or(av1c.map(|av1c| av1c.level));
    let Some(first_unit) = first_unit else {
        return TrackStart {
            level,
            coded,
            ..TrackStart::default()
        };
    };

    TrackStart {
        first_block: None,
        rpu: av1_unit_rpu(first_unit),
        in_band: codec_private.and_then(|av1c| in_band_of(av1c, first_unit)),
        scalable: is_scalable_unit(first_unit),
        frame_duration: None,
        level,
        coded,
    }
}

/// The level and the coded headers of an AV1 stream's start. The sequence
/// header among `config_obus`, an av1C's, comes first, else the one in
/// `first_unit`. The static values are those of the first unit's metadata
/// OBUs. Both are `None` without a sequence header that can be read
fn coded_start(
    config_obus: Option<&[u8]>,
    first_unit: Option<TemporalUnit>,
) -> (Option<CodedLevel>, Option<CodedHeaders>) {
    let config = (config_obus.and_then(|config| obus(config).ok())).unwrap_or_default();
    let unit = (first_unit.and_then(|unit| obus(unit).ok())).unwrap_or_default();
    let Some(facts) = sequence_facts(&config).or_else(|| sequence_facts(&unit)) else {
        return (None, None);
    };
    let [primaries, transfer, matrix] = facts.colour.map_or([None; 3], |colour| colour.map(Some));
    let coded = CodedHeaders {
        primaries,
        transfer,
        matrix,
        full_range: Some(facts.full_range),
        chroma_location: facts.sample_position.and_then(sample_position_name),
        hdr10: first_unit.and_then(metadata_hdr10).and_then(some_values),
    };

    (Some(facts.level), Some(coded))
}

/// The start of the AV1 IVF file `input`: the first RPU of its first frame,
/// whether that frame belongs to a scalable stream, and the level and the
/// coded headers of its sequence header. `None` and false when the file
/// cannot be read. The RPU is `None` without one in that frame
pub(crate) fn read_ivf_track_start(input: &Path) -> TrackStart {
    let first_frame = File::open(input)
        .ok()
        .and_then(|file| IvfReader::new(BufReader::new(file)).ok())
        .and_then(|mut reader| reader.next_frame().ok().flatten());
    let Some(frame) = first_frame else {
        return TrackStart::default();
    };

    let (level, coded) = coded_start(None, Some(&frame.unit));

    TrackStart {
        first_block: None,
        rpu: av1_unit_rpu(&frame.unit),
        in_band: None,
        scalable: is_scalable_unit(&frame.unit),
        frame_duration: None,
        level,
        coded,
    }
}

/// What a track whose av1C is `av1c` and whose first block holds
/// `first_unit` carries in its stream. The siting is the av1C's. The
/// static values are the first unit's alone: a stream an extraction takes
/// out of the file leaves the av1C behind. `None` for bytes that are no
/// av1C of version 1, for config OBUs that cannot be read, and for a unit
/// that cannot be split into OBUs
fn in_band_of(av1c: &[u8], first_unit: TemporalUnit) -> Option<Av1InBand> {
    let av1c = Av1c::read(av1c).ok()?;

    Some(Av1InBand {
        chroma_sample_position: av1c.chroma_sample_position,
        hdr10: metadata_hdr10(first_unit)?,
        dynamic_metadata_in_av1c: av1c.holds_dynamic_metadata().ok()?,
    })
}

/// The static HDR10 values the metadata OBUs of `unit` hold. A value they
/// leave out is `None`. `None` for a unit that cannot be split into OBUs
fn metadata_hdr10(unit: TemporalUnit) -> Option<Hdr10Info> {
    let mut values = Hdr10Info::default();
    for obu in obus(unit).ok()? {
        // a metadata OBU whose type cannot be read is passed over
        let Ok(Some(TypedMetadata {
            metadata_type,
            metadata,
        })) = obu.metadata()
        else {
            continue;
        };
        match metadata_type {
            METADATA_TYPE_HDR_CLL => {
                if let Some([max_cll, max_fall]) = big_endian::<2, 2>(metadata) {
                    (values.max_cll, values.max_fall) = (Some(max_cll), Some(max_fall));
                }
            }
            METADATA_TYPE_HDR_MDCV => {
                if let Some((primaries, peak, floor)) = mastering_display(metadata) {
                    values.mastering_primaries = Some(primaries);
                    values.max_luminance = Some(peak);
                    values.min_luminance = Some(floor);
                }
            }
            _ => {}
        }
    }

    Some(values)
}

/// The primaries, the peak and the floor of the mastering display whose
/// metadata is `metadata`. AV1 lists red, green and blue, unlike HEVC's
/// SEI. `None` when `metadata` is shorter than a display
fn mastering_display(metadata: ObuMetadata) -> Option<(MasteringPrimaries, f64, f64)> {
    let (coordinates, luminances) = metadata.split_at_checked(MDCV_COORDINATES_LEN)?;
    let coordinates = big_endian::<2, 8>(coordinates)?;
    let [peak, floor] = big_endian::<4, 2>(luminances)?;
    let point = |at: usize| {
        let steps = |coordinate: u32| f64::from(coordinate) / AV1_CHROMATICITY_STEPS_PER_UNIT;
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
        f64::from(peak) / AV1_PEAK_STEPS_PER_NIT,
        f64::from(floor) / AV1_FLOOR_STEPS_PER_NIT,
    ))
}

/// How long the IVF file `input` runs by its frames' times: from its
/// earliest frame to its latest, and one frame more. A frame lasts a frame
/// of `frame_rate`, the track's, else a step of the header's rate. The times
/// count steps of the header's rate whatever the codec. A last frame that
/// the file ends inside does not count. `None` for a file that cannot be
/// read, for one without frames, and for a header that names no rate
pub(crate) fn ivf_duration_secs(input: &Path, frame_rate: Option<Rational>) -> Option<f64> {
    let (header, steps) = whole_ivf_frame_times(input).ok()?;
    let (earliest, latest) = (*steps.iter().min()?, *steps.iter().max()?);
    let fps = frame_rate
        .and_then(Rational::to_f64)
        .filter(|fps| *fps > 0.0);
    let frame_secs = fps.map(|fps| 1.0 / fps).or(header.secs(1))?;

    Some(header.secs(latest - earliest)? + frame_secs)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dovi::{
        IvfHeader, ObuBuf, TemporalUnitBuf, av1c, delimiter, rpu_info, scalable_shown, shown,
        static_hdr10_obus, unit,
    };
    use crate::probe::RpuInfo;
    use crate::static_hdr10::StaticHdr10;
    use crate::static_hdr10::tests::{P3_1000, P3_1000_HDR10};
    use crate::testing::av1::{IVF_HEADER, hdr10plus_obu, matroska_av1, rpu_obu, write_ivf_at};
    use crate::testing::rpu_nal;

    /// The metadata OBU of `P3_1000`, as av1_qsv and SVT-AV1 write it
    fn p3_1000() -> ObuBuf {
        let display = StaticHdr10 {
            mastering_display: Some(P3_1000),
            light_level: None,
        };
        let [obu] = &static_hdr10_obus(display)[..] else {
            unreachable!("one OBU of the display");
        };

        obu.clone()
    }

    /// The metadata OBU of a content light level of 1000 and 400 nits
    fn cll_1000_400() -> ObuBuf {
        let light_level = StaticHdr10 {
            mastering_display: None,
            ..P3_1000_HDR10
        };
        let [obu] = &static_hdr10_obus(light_level)[..] else {
            unreachable!("one OBU of the light level");
        };

        obu.clone()
    }

    /// A temporal delimiter, then a shown frame
    fn frame() -> TemporalUnitBuf {
        unit(&[delimiter(), shown()])
    }

    #[test]
    fn the_stream_gives_its_siting_and_the_static_values_of_its_first_block() {
        // av1_qsv writes the mastering display into the av1C and each frame
        let block = [p3_1000(), frame()].concat();
        let qsv = in_band_of(&av1c(2, &[p3_1000()]), &block).unwrap();
        assert_eq!(qsv.chroma_sample_position, 2);
        let primaries = qsv.hdr10.mastering_primaries.unwrap();
        assert!((primaries.red.0 - 0.68).abs() < 0.0001, "{primaries:?}");
        assert!((primaries.blue.1 - 0.06).abs() < 0.0001, "{primaries:?}");
        assert_eq!(qsv.hdr10.max_luminance, Some(1000.0));
        let floor = qsv.hdr10.min_luminance.unwrap();
        assert!(
            (floor - 0.005).abs() < 1.0 / AV1_FLOOR_STEPS_PER_NIT,
            "{floor}"
        );
        assert_eq!((qsv.hdr10.max_cll, qsv.hdr10.max_fall), (None, None));

        // SVT-AV1 writes them into its keyframes alone
        let keyframe = [cll_1000_400(), p3_1000(), frame()].concat();
        let svt = in_band_of(&av1c(0, &[]), &keyframe).unwrap();
        assert_eq!(svt.chroma_sample_position, 0);
        let light = (svt.hdr10.max_cll, svt.hdr10.max_fall);
        assert_eq!(light, (Some(1000), Some(400)));
        assert!(svt.hdr10.mastering_primaries.is_some());

        // values in the av1C alone leave the stream with its frames
        let bare = in_band_of(&av1c(1, &[p3_1000()]), &frame()).unwrap();
        assert_eq!(bare.hdr10, Hdr10Info::default());
        assert_eq!(bare.chroma_sample_position, 1);

        // an av1C of another version gives nothing
        assert_eq!(in_band_of(&[0x01, 0, 0, 0], &frame()), None);
    }

    #[test]
    fn the_stream_says_whether_its_av1c_holds_an_rpu_or_hdr10plus() {
        let held = |config: &[ObuBuf]| {
            let in_band = in_band_of(&av1c(0, config), &frame());
            in_band.map(|values| values.dynamic_metadata_in_av1c)
        };
        assert_eq!(held(&[p3_1000()]), Some(false));
        assert_eq!(held(&[p3_1000(), rpu_obu("pianist")]), Some(true));
        assert_eq!(held(&[hdr10plus_obu(400)]), Some(true));

        // config OBUs that cannot be read give nothing
        let mut cut = rpu_obu("pianist");
        cut.truncate(10);
        assert_eq!(held(&[cut]), None);
    }

    #[test]
    fn a_first_block_that_cannot_be_split_into_obus_is_not_read() {
        let mut cut = p3_1000();
        cut.truncate(10);
        assert_eq!(in_band_of(&av1c(2, &[]), &cut), None);
    }

    #[test]
    fn one_read_of_a_matroska_av1_track_gives_its_first_rpu_and_its_stream_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        let write = |av1c: &[u8], units: &[TemporalUnitBuf]| {
            std::fs::write(&path, matroska_av1(av1c, units)).unwrap();
        };
        let profile = |rpu: Option<RpuInfo>| rpu.map(|rpu| rpu.profile);
        let first_block = unit(&[rpu_obu("pianist"), p3_1000(), shown()]);
        let expected_rpu = rpu_info(&rpu_nal("pianist"));

        write(&av1c(2, &[]), &[first_block.clone(), shown()]);
        let start = read_matroska_track_start(&path, 1);
        assert_eq!(start.rpu, expected_rpu);
        assert!(!start.scalable);
        let in_band = start.in_band.expect("the stream's values");
        assert_eq!(in_band.chroma_sample_position, 2);
        assert_eq!(in_band.hdr10.max_luminance, Some(1000.0));
        // track 2 is HEVC
        assert_eq!(read_matroska_track_start(&path, 2), TrackStart::default());

        // the RPU needs no av1C
        write(b"no av1C", &[first_block.clone(), shown()]);
        let start = read_matroska_track_start(&path, 1);
        assert_eq!((profile(start.rpu), start.in_band), (Some(8), None));

        // the read ends with the first block
        write(&av1c(2, &[]), &[shown(), first_block]);
        let start = read_matroska_track_start(&path, 1);
        assert_eq!(start.rpu, None);
        assert_eq!(
            start.in_band.map(|values| values.hdr10),
            Some(Hdr10Info::default())
        );

        // a frame with an extension header is a layer of a scalable stream
        let layered = unit(&[rpu_obu("pianist"), scalable_shown()]);
        write(&av1c(2, &[]), &[layered, shown()]);
        let start = read_matroska_track_start(&path, 1);
        assert_eq!((profile(start.rpu), start.scalable), (Some(8), true));
    }

    #[test]
    fn one_read_of_an_ivf_file_gives_its_first_rpu_and_whether_it_is_scalable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.ivf");
        let write = |units: &[TemporalUnitBuf]| write_ivf_at(&path, IVF_HEADER, units, &[0, 1]);
        let read = || {
            let start = read_ivf_track_start(&path);
            (start.rpu.map(|rpu| rpu.profile), start.scalable)
        };
        let rpu = rpu_obu("pianist");

        write(&[unit(&[rpu.clone(), shown()]), unit(&[shown()])]);
        assert_eq!(read(), (Some(8), false));
        // the read ends with the first frame
        write(&[unit(&[shown()]), unit(&[rpu.clone(), shown()])]);
        assert_eq!(read(), (None, false));
        // a frame with an extension header is a layer of a scalable stream
        write(&[unit(&[rpu, scalable_shown()]), unit(&[scalable_shown()])]);
        assert_eq!(read(), (Some(8), true));
        // a file cut inside its header is not read
        std::fs::write(&path, b"DKIF").unwrap();
        assert_eq!(read_ivf_track_start(&path), TrackStart::default());
    }

    #[test]
    fn an_ivf_file_lasts_as_long_as_its_frames_times_say_whatever_its_headers_rate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.ivf");
        let units = vec![frame(); 4];
        let fps = Some(Rational {
            num: 24000,
            den: 1001,
        });
        let frame_secs = 1001.0 / 24000.0;
        let lasts = |frame_rate| ivf_duration_secs(&path, frame_rate).unwrap();

        // four frames at 23.976 fps, counted in its steps
        write_ivf_at(&path, IVF_HEADER, &units, &[0, 1, 2, 3]);
        assert!((lasts(fps) - 4.0 * frame_secs).abs() < 1e-9);
        // the same frames counted in milliseconds, the third left out. The
        // header's frame count would give 3 ms
        let millis = IvfHeader {
            rate: 1000,
            scale: 1,
            ..IVF_HEADER
        };
        write_ivf_at(&path, millis, &units[..3], &[0, 42, 125]);
        assert!((lasts(fps) - (0.125 + frame_secs)).abs() < 1e-9);
        // without a frame rate, the last frame lasts a step of the header's
        assert!((lasts(None) - 0.126).abs() < 1e-9);

        // the times count steps whatever the codec. A last frame the file
        // ends inside does not count
        let mut vp9 = std::fs::read(&path).unwrap();
        vp9[8..12].copy_from_slice(b"VP90");
        std::fs::write(&path, &vp9[..vp9.len() - 1]).unwrap();
        assert!((lasts(fps) - (0.042 + frame_secs)).abs() < 1e-9);
    }
}
