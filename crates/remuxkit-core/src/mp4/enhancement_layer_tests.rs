use std::io::Cursor;

use hevc_parser::hevc::{NAL_AUD, NAL_UNSPEC63, NAL_VPS};

use super::clock::{Move, TrackClock};
use super::enhancement_layer::{EnhancementLayerSets, with_enhancement_layer_sets};
use super::entry::MatroskaEntry;
use super::file_order::{FileOrderReader, TrackBlocks};
use super::movie::Movie;
use crate::dovi::{EL_WRAPPER, Nal, NalBuf, length_prefixed_units, nal_type};
use crate::fel::compose_track_tests::{DualLayerSource, ElParameterSets, wraps_el_parameter_set};
use crate::testing::{self, hvcc};

const EL_VPS: Nal = &[0x40, 0x01, 0x0C, 0xE1];
const EL_SPS: Nal = &[0x42, 0x01, 0x01, 0xE2];
const EL_PPS: Nal = &[0x44, 0x01, 0xC1, 0xE3];

fn sets() -> EnhancementLayerSets {
    EnhancementLayerSets::of_hvce(&hvcc(&[EL_VPS, EL_SPS, EL_PPS]))
        .unwrap()
        .unwrap()
}

fn wrap(nal: Nal) -> NalBuf {
    [&EL_WRAPPER[..], nal].concat()
}

/// The units of a sample: an AUD, a VPS and a slice of type `slice` in
/// the BL, then in the EL an AUD when `el_aud`, the units of
/// `el_units`, and a slice of `slice`. An RPU ends it
fn sample(slice: u8, el_aud: bool, el_units: &[Nal]) -> Vec<NalBuf> {
    let header = |kind: u8| vec![kind << 1, 0x01, 0xAA];
    let mut units = vec![header(NAL_AUD), header(NAL_VPS), header(slice)];
    if el_aud {
        units.push(wrap(&header(NAL_AUD)));
    }

    units.extend(el_units.iter().map(|nal| wrap(nal)));
    units.push(wrap(&header(slice)));
    units.push(vec![0x7C, 0x01, 0x19]);
    units
}

fn with_sets(units: &[NalBuf], first: bool, sets: &EnhancementLayerSets) -> Vec<NalBuf> {
    let nals: Vec<Nal> = units.iter().map(Vec::as_slice).collect();
    (with_enhancement_layer_sets(nals, first, sets).into_iter())
        .map(<[u8]>::to_vec)
        .collect()
}

#[test]
fn an_irap_whose_el_lacks_its_sets_gets_them_after_the_el_delimiter() {
    let sets = sets();
    let units = sample(19, true, &[]);
    let expected = [
        &units[..4],
        &[wrap(EL_VPS), wrap(EL_SPS), wrap(EL_PPS)],
        &units[4..],
    ]
    .concat();
    assert_eq!(with_sets(&units, false, &sets), expected);

    // without an EL delimiter they go before the first type 63 unit
    let units = sample(21, false, &[]);
    let expected = [&units[..3], sets.wrapped(), &units[3..]].concat();
    assert_eq!(with_sets(&units, false, &sets), expected);
}

#[test]
fn a_sample_that_needs_no_sets_or_has_them_stays_as_it_is() {
    let sets = sets();
    // a trailing picture, not the first
    let trailing = sample(1, true, &[]);
    assert_eq!(with_sets(&trailing, false, &sets), trailing);
    // the first sample needs them, IRAP or not
    assert_eq!(with_sets(&trailing, true, &sets).len(), trailing.len() + 3);

    // the EL carries its own SPS: the outer type is 63, the wrapped one
    // is read
    let own = sample(19, true, &[EL_SPS]);
    assert_eq!(with_sets(&own, true, &sets), own);

    // no EL at all
    let base_only: Vec<NalBuf> = sample(19, false, &[])
        .into_iter()
        .filter(|nal| nal_type(nal) != Some(NAL_UNSPEC63))
        .collect();
    assert_eq!(with_sets(&base_only, true, &sets), base_only);
}

#[test]
fn an_hvce_without_sets_gives_none() {
    assert_eq!(EnhancementLayerSets::of_hvce(&hvcc(&[])).unwrap(), None);
    assert!(EnhancementLayerSets::of_hvce(&[1, 2, 3]).is_err());
}

/// A profile 7 source of real layers, its EL's parameter sets moved out of
/// its samples into an `hvcE`, as no measured file has them. The reader
/// and `with_enhancement_layer_sets` give each sample back as it was
#[test]
fn a_filled_hvce_puts_the_els_sets_back_where_the_source_had_them() {
    let dir = tempfile::tempdir().unwrap();
    let source = DualLayerSource::write(&testing::ffmpeg(), dir.path());
    let blocks = source.blocks();
    let el_sets = (blocks[0].1.iter()).filter(|nal| wraps_el_parameter_set(nal));
    assert_eq!(el_sets.count(), 3, "x265 writes one set of each");
    let stripped_blocks = blocks
        .iter()
        .filter(|(_, nals)| nals.iter().any(|nal| wraps_el_parameter_set(nal)));
    assert!(stripped_blocks.count() > 1, "the sets come at every IRAP");

    let mp4 = source.write_mp4(dir.path(), "in-hvce.mp4", ElParameterSets::InHvce);
    let file = std::fs::read(mp4).unwrap();
    let movie = Movie::read(&mut Cursor::new(&file)).unwrap();
    let read = MatroskaEntry::read(&movie, &movie.tracks[0], &mut Cursor::new(&file)).unwrap();
    let sets = EnhancementLayerSets::of_hvce(read.enhancement_layer.as_deref().unwrap())
        .unwrap()
        .unwrap();
    let clock = TrackClock::of(&movie.tracks[0], movie.timescale, read.packing).unwrap();
    let tracks = vec![TrackBlocks::new(1, &clock, Move::default(), read.payload)];
    let mut reader = FileOrderReader::new(Cursor::new(&file), movie.file_length, tracks).unwrap();

    let mut n = 0;
    while let Some(frame) = reader.next().unwrap() {
        let (nals, cut) = length_prefixed_units(frame.data, 4);
        assert!(!cut);
        let restored: Vec<NalBuf> = (with_enhancement_layer_sets(nals, n == 0, &sets).into_iter())
            .map(<[u8]>::to_vec)
            .collect();
        assert_eq!(restored, blocks[n].1, "block {n}");
        assert_eq!(frame.time, blocks[n].0 as i64 * 1_000_000, "block {n}");
        n += 1;
    }

    assert_eq!(n, blocks.len());
}
