use std::borrow::Cow;

use bitvec_helpers::bitstream_io_writer::BitstreamIoWriter;

use super::obu::*;
use super::sei::HDR10PLUS;
use super::t35::{self, DOLBY_VISION_RPU};
use super::{Obu, ObuBuf, T35, T35Buf, TemporalUnitBuf};
use crate::testing;
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DecodedFrameMetadata, DynamicHdrAv1Source, DynamicMetadataObu,
    av1_units, dav1d_frame_metadata, matroska_av1_codec_private, rpu_level1_average,
    shown_frame_metadata,
};

/// An OBU of `obu_type` with a size field and `payload`
pub(crate) fn obu(obu_type: u8, payload: &[u8]) -> ObuBuf {
    let mut obu = vec![(obu_type << 3) | HAS_SIZE_FIELD];
    write_leb128(payload.len() as u64, &mut obu);
    obu.extend_from_slice(payload);
    obu
}

/// A key frame with `show_frame` 1
pub(crate) fn shown() -> ObuBuf {
    obu(OBU_FRAME, &[0x10, 0xAA])
}

/// An inter frame with `show_frame` 0, shown later from its slot
pub(crate) fn hidden() -> ObuBuf {
    obu(OBU_FRAME, &[0x20, 0xBB])
}

/// A frame header with `show_existing_frame` 1
pub(crate) fn show_existing() -> ObuBuf {
    obu(OBU_FRAME_HEADER, &[0x80])
}

/// An OBU of `obu_type` with an extension header, as each layer of a
/// scalable stream has it. As a frame, it shows its picture
pub(super) fn layered(obu_type: u8) -> ObuBuf {
    let header = (obu_type << 3) | EXTENSION_FLAG | HAS_SIZE_FIELD;
    vec![header, 0x08, 2, 0x10, 0xAA]
}

/// A key frame with an extension header: a frame of a scalable stream
pub(crate) fn scalable_shown() -> ObuBuf {
    layered(OBU_FRAME)
}

pub(crate) fn delimiter() -> ObuBuf {
    TEMPORAL_DELIMITER.to_vec()
}

/// A sequence header without timing info
pub(super) fn sequence_header() -> ObuBuf {
    obu(OBU_SEQUENCE_HEADER, &[0x00, 0x00, 0x00])
}

/// A sequence header of a still picture with `reduced_still_picture_header`
/// 1
pub(super) fn reduced_sequence_header() -> ObuBuf {
    obu(OBU_SEQUENCE_HEADER, &[0x18, 0x00])
}

/// A sequence header with timing info. With `ticks_zeros`, it has
/// `equal_picture_interval` 1. Its `num_ticks_per_picture_minus_1` is then
/// a uvlc() code that starts with `ticks_zeros` zero bits
pub(super) fn timed_sequence_header(ticks_zeros: Option<u32>, decoder_model: bool) -> ObuBuf {
    let mut bits = BitstreamIoWriter::with_capacity(32);
    // `seq_profile`, `still_picture` and `reduced_still_picture_header`,
    // then `timing_info_present_flag`
    bits.write_var(5, 0u8).unwrap();
    bits.write_bit(true).unwrap();
    bits.write::<32, u32>(1001).unwrap();
    bits.write::<32, u32>(24000).unwrap();
    bits.write_bit(ticks_zeros.is_some()).unwrap();
    if let Some(zeros) = ticks_zeros {
        // the zero bits and the bit that ends them. Below 32 zeros, as many
        // value bits follow (AV1 4.10.3)
        bits.pad(zeros).unwrap();
        bits.write_bit(true).unwrap();
        if zeros < 32 {
            bits.pad(zeros).unwrap();
        }
    }

    bits.write_bit(decoder_model).unwrap();
    // the rest of the header, which the read stops before
    bits.write_var(9, 0x1FFu16).unwrap();
    bits.byte_align().unwrap();

    obu(OBU_SEQUENCE_HEADER, &bits.into_inner())
}

/// A metadata OBU of a content light level of 0 and 0
pub(super) fn unknown_light_level() -> ObuBuf {
    typed_metadata_obu(METADATA_TYPE_HDR_CLL, &[0, 0, 0, 0, TRAILING_BYTE])
}

/// A metadata OBU of ITU-T T.35 with `t35`, its trailing byte and `zeros`
/// zero bytes after it
pub(super) fn t35_obu(t35: T35, zeros: usize) -> ObuBuf {
    let payload = [&[0x04], t35, &[TRAILING_BYTE], &vec![0; zeros]].concat();
    obu(OBU_METADATA, &payload)
}

pub(super) fn rpu_t35(body: &[u8]) -> T35Buf {
    [&DOLBY_VISION_RPU[..], body].concat()
}

fn hdr10plus_t35(body: &[u8]) -> T35Buf {
    [&HDR10PLUS[..], body].concat()
}

pub(crate) fn unit(obus: &[ObuBuf]) -> TemporalUnitBuf {
    obus.concat()
}

/// An av1C of a 10-bit 4:2:0 stream whose `chroma_sample_position` is
/// `siting`, with the config OBUs `config`
pub(crate) fn av1c(siting: u8, config: &[ObuBuf]) -> Vec<u8> {
    [&[0x81, 0x08, 0x0C | siting, 0x00][..], &unit(config)].concat()
}

#[test]
fn a_unit_splits_into_its_obus_by_their_sizes() {
    let whole = unit(&[delimiter(), sequence_header(), hidden(), shown()]);
    let found = obus(&whole).unwrap();
    let bytes: Vec<Obu> = found.iter().map(|obu| obu.bytes).collect();
    assert_eq!(
        bytes,
        [&delimiter()[..], &sequence_header(), &hidden(), &shown()]
    );
    assert_eq!(found[3].payload(), [0x10, 0xAA]);
    assert!(obus(&[]).unwrap().is_empty());

    // a last OBU without a size field runs to the end
    let unsized_frame = [OBU_FRAME << 3, 0x10, 0xAA, 0xBB];
    let whole = [&delimiter()[..], &unsized_frame].concat();
    let found = obus(&whole).unwrap();
    assert_eq!(found[1].bytes, unsized_frame);
    assert_eq!(found[1].payload(), [0x10, 0xAA, 0xBB]);

    // an extension byte comes before the size
    let extended = [
        (OBU_METADATA << 3) | EXTENSION_FLAG | HAS_SIZE_FIELD,
        0x28,
        2,
        9,
        9,
    ];
    let found = obus(&extended).unwrap();
    assert!(found[0].has_extension());
    assert_eq!(found[0].payload(), [9, 9]);

    // a size of 2 in three bytes
    let padded = [
        (OBU_FRAME << 3) | HAS_SIZE_FIELD,
        0x82,
        0x80,
        0x00,
        0x10,
        0xAA,
    ];
    let whole = [&padded[..], &shown()].concat();
    let found = obus(&whole).unwrap();
    assert_eq!(found[0].bytes, padded);
    assert_eq!(found[0].payload(), [0x10, 0xAA]);
    assert_eq!(found[1].bytes, shown());
}

#[test]
fn a_unit_that_runs_off_its_end_or_sets_the_forbidden_bit_fails() {
    let mut long = shown();
    long[1] += 1;
    let forbidden = [
        &[0x80 | (OBU_FRAME << 3) | HAS_SIZE_FIELD][..],
        &shown()[1..],
    ]
    .concat();
    let failed = [
        // the size runs past the unit
        long,
        // the size field itself does
        vec![(OBU_FRAME << 3) | HAS_SIZE_FIELD, 0x80],
        // the extension byte does
        vec![(OBU_FRAME << 3) | EXTENSION_FLAG],
        forbidden,
    ];
    for whole in failed {
        assert!(obus(&whole).is_err(), "{whole:02X?}");
    }
}

#[test]
fn a_leb128_is_read_in_any_length_up_to_8_bytes_and_written_in_the_fewest() {
    assert_eq!(read_leb128(&[0x05, 0xFF]), Ok((5, 1)));
    assert_eq!(read_leb128(&[0x85, 0x80, 0x00]), Ok((5, 3)));
    let eight = [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00];
    assert_eq!(read_leb128(&eight), Ok((0, 8)));
    assert_eq!(
        read_leb128(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]),
        Ok((u32::MAX, 5))
    );

    // past 2^32 - 1, past 8 bytes, and past the end
    assert!(read_leb128(&[0x80, 0x80, 0x80, 0x80, 0x10]).is_err());
    assert!(read_leb128(&[0x80; 9]).is_err());
    assert!(read_leb128(&[0x80, 0x80]).is_err());
    assert!(read_leb128(&[]).is_err());

    let written = |value| {
        let mut out = ObuBuf::new();
        write_leb128(value, &mut out);
        out
    };
    assert_eq!(written(0), [0x00]);
    assert_eq!(written(127), [0x7F]);
    assert_eq!(written(128), [0x80, 0x01]);
    assert_eq!(written(300), [0xAC, 0x02]);
    assert_eq!(
        read_leb128(&written(u64::from(u32::MAX))),
        Ok((u32::MAX, 5))
    );
}

#[test]
fn the_sequence_header_is_read_past_its_timing_info() {
    let read = |header: ObuBuf| SequenceHeader::default().in_force_after(&obus(&header).unwrap());

    assert_eq!(read(sequence_header()), Ok(SequenceHeader::default()));
    let reduced = SequenceHeader {
        reduced_still_picture_header: true,
        decoder_model_info_present: false,
    };
    assert_eq!(read(reduced_sequence_header()), Ok(reduced));
    let modelled = SequenceHeader {
        reduced_still_picture_header: false,
        decoder_model_info_present: true,
    };
    // a uvlc() code of 32 zero bits or more has no value bits
    for zeros in [0, 2, 31, 32, 64] {
        let header = timed_sequence_header(Some(zeros), true);
        assert_eq!(read(header), Ok(modelled), "{zeros} zero bits");
    }
    // none is read without `equal_picture_interval`
    assert_eq!(read(timed_sequence_header(None, true)), Ok(modelled));
    assert_eq!(
        read(timed_sequence_header(Some(2), false)),
        Ok(SequenceHeader::default())
    );
    // timing info cut short
    assert!(read(obu(OBU_SEQUENCE_HEADER, &[0x04, 0x00])).is_err());

    // a unit without one keeps the one in force, and the last one counts
    let frames = unit(&[delimiter(), shown()]);
    assert_eq!(reduced.in_force_after(&obus(&frames).unwrap()), Ok(reduced));
    let both = unit(&[reduced_sequence_header(), sequence_header()]);
    assert_eq!(
        reduced.in_force_after(&obus(&both).unwrap()),
        Ok(SequenceHeader::default())
    );
}

#[test]
fn an_av1c_holds_its_sequence_header_among_its_config_obus() {
    let reduced = SequenceHeader {
        reduced_still_picture_header: true,
        decoder_model_info_present: false,
    };

    let in_av1c = SequenceHeader::in_encoded_av1c(&av1c(0, &[reduced_sequence_header()]));
    assert_eq!(in_av1c, Ok(reduced));
    assert_eq!(
        SequenceHeader::in_encoded_av1c(&av1c(0, &[])),
        Ok(SequenceHeader::default())
    );
    // an hvcC starts with its version, 1
    assert!(SequenceHeader::in_encoded_av1c(&[0x01, 0x02, 0x20, 0x00]).is_err());
    assert!(SequenceHeader::in_encoded_av1c(&[0x81]).is_err());
}

#[test]
fn an_encodes_av1c_may_hold_static_values_and_no_dynamic_metadata() {
    // static values may stand among the config OBUs, as Quick Sync's AV1
    // writes them. An RPU or HDR10+ may not
    let lit = av1c(0, &[sequence_header(), unknown_light_level()]);
    assert_eq!(
        SequenceHeader::in_encoded_av1c(&lit),
        Ok(SequenceHeader::default())
    );
    for dynamic in [
        t35_obu(&rpu_t35(&[0x80]), 0),
        t35_obu(&hdr10plus_t35(&[1]), 0),
    ] {
        let held = av1c(0, &[sequence_header(), dynamic]);
        assert!(SequenceHeader::in_encoded_av1c(&held).is_err());
    }
}

#[test]
fn a_sources_av1c_gives_its_sequence_header_past_its_dynamic_metadata() {
    // mkvmerge copies the first unit's metadata OBUs there from an IVF
    // file
    let reduced = SequenceHeader {
        reduced_still_picture_header: true,
        decoder_model_info_present: false,
    };
    let held = av1c(
        0,
        &[
            reduced_sequence_header(),
            t35_obu(&hdr10plus_t35(&[1]), 0),
            t35_obu(&rpu_t35(&[0x80]), 0),
        ],
    );
    assert_eq!(SequenceHeader::in_source_av1c(&held), Ok(reduced));
    assert_eq!(
        SequenceHeader::in_source_av1c(&av1c(0, &[])),
        Ok(SequenceHeader::default())
    );
    assert!(SequenceHeader::in_source_av1c(&[0x01, 0x02, 0x20, 0x00]).is_err());
}

#[test]
fn an_av1c_gives_its_chroma_sample_position_and_its_config_obus() {
    let sited = av1c(2, &[sequence_header()]);
    let read = Av1c::read(&sited).unwrap();
    assert_eq!(read.chroma_sample_position, 2);
    assert_eq!(read.config_obus, &sequence_header()[..]);
    assert!(Av1c::read(&[0x81, 0x08]).is_err());
}

#[test]
fn the_shown_frame_is_the_one_that_shows_a_picture() {
    let shown_in = |listed: &[ObuBuf], sequence| {
        let whole = unit(listed);
        shown_frame(&obus(&whole).unwrap(), sequence)
    };
    let plain = SequenceHeader::default();

    assert_eq!(
        shown_in(&[delimiter(), sequence_header(), shown()], plain),
        Ok(2)
    );
    assert_eq!(shown_in(&[hidden(), hidden(), shown()], plain), Ok(2));
    assert_eq!(shown_in(&[delimiter(), show_existing()], plain), Ok(1));
    // a frame header and its tile groups
    let header = obu(OBU_FRAME_HEADER, &[0x10]);
    let tiles = obu(OBU_TILE_GROUP, &[0xCC]);
    assert_eq!(shown_in(&[header, tiles.clone(), tiles], plain), Ok(0));
    // a redundant frame header repeats one, and shows nothing
    let redundant = obu(OBU_REDUNDANT_FRAME_HEADER, &[0x10]);
    assert_eq!(shown_in(&[shown(), redundant.clone()], plain), Ok(0));
    assert!(shown_in(&[hidden(), redundant], plain).is_err());

    // a reduced still picture header leaves out `show_frame`
    let still = obu(OBU_FRAME, &[0x00, 0xAA]);
    let reduced = plain
        .in_force_after(&obus(&reduced_sequence_header()).unwrap())
        .unwrap();
    assert_eq!(shown_in(std::slice::from_ref(&still), reduced), Ok(0));
    assert!(shown_in(&[still], plain).is_err());

    assert!(shown_in(&[hidden()], plain).is_err(), "nothing shown");
    assert!(
        shown_in(&[shown(), show_existing()], plain).is_err(),
        "two shown"
    );
    assert!(shown_in(&[obu(OBU_FRAME_HEADER, &[])], plain).is_err());
}

#[test]
fn a_frame_or_tile_group_with_an_extension_header_is_refused() {
    let plain = SequenceHeader::default();
    for obu_type in [OBU_FRAME_HEADER, OBU_TILE_GROUP, OBU_FRAME] {
        let whole = unit(&[shown(), layered(obu_type)]);
        let found = shown_frame(&obus(&whole).unwrap(), plain);
        assert!(found.is_err(), "type {obu_type}");
    }

    let whole = unit(&[layered(OBU_METADATA), shown()]);
    assert_eq!(shown_frame(&obus(&whole).unwrap(), plain), Ok(1));
}

/// The dynamic metadata of the one OBU `obu`
fn metadata(obu: Obu<'_>) -> Result<Option<DynamicMetadata<'_>>, String> {
    obus(obu).unwrap()[0].dynamic_metadata()
}

#[test]
fn rpus_and_hdr10plus_are_told_apart_by_their_payloads() {
    let rpu = rpu_t35(&[0x12, 0x34]);
    // a payload that ends in a zero byte keeps it
    let hdr10plus = hdr10plus_t35(&[0x40, 0x00]);

    let found = t35_obu(&rpu, 0);
    assert_eq!(metadata(&found), Ok(Some(DynamicMetadata::Rpu(&rpu))));
    let found = t35_obu(&hdr10plus, 3);
    assert_eq!(
        metadata(&found),
        Ok(Some(DynamicMetadata::Hdr10Plus(&hdr10plus))),
        "zero bytes after the trailing byte"
    );
    // `metadata_type` in two bytes
    let found = obu(
        OBU_METADATA,
        &[&[0x84, 0x00], &rpu[..], &[TRAILING_BYTE]].concat(),
    );
    assert_eq!(metadata(&found), Ok(Some(DynamicMetadata::Rpu(&rpu))));

    // all 10 bytes of the Dolby header must match
    let mut near = rpu.clone();
    near[9] = 0x09;
    assert_eq!(metadata(&t35_obu(&near, 0)), Ok(None));
    // HDR10+ at application version 0
    let mut version_0 = hdr10plus.clone();
    version_0[6] = 0;
    assert_eq!(metadata(&t35_obu(&version_0, 0)), Ok(None));
    // another T.35 provider, another metadata type, another OBU
    assert_eq!(metadata(&t35_obu(&[0xB5, 0x58, 0x90], 0)), Ok(None));
    let light_level = typed_metadata_obu(
        METADATA_TYPE_HDR_CLL,
        &[&hdr10plus[..], &[TRAILING_BYTE]].concat(),
    );
    assert_eq!(metadata(&light_level), Ok(None));
    assert_eq!(metadata(&shown()), Ok(None));

    // a payload of either without its trailing byte
    let cut = obu(OBU_METADATA, &[&[0x04], &rpu[..]].concat());
    assert!(metadata(&cut).is_err());
}

#[test]
fn an_rpu_obu_the_crate_cannot_read_fails() {
    let junk = rpu_t35(&[0x55; 40]);
    let found = t35_obu(&junk, 0);
    assert_eq!(metadata(&found), Ok(Some(DynamicMetadata::Rpu(&junk))));
    assert!(t35::to_rpu_nal(&junk).is_err());
}

#[test]
fn a_metadata_obu_is_written_with_its_size_in_the_fewest_bytes() {
    assert_eq!(
        metadata_obu(&[0xB5, 0x01, 0x02]),
        [0x2A, 0x05, 0x04, 0xB5, 0x01, 0x02, 0x80]
    );
    let long = hdr10plus_t35(&[0x07; 193]);
    let written = metadata_obu(&long);
    assert_eq!(written[..4], [0x2A, 0xCA, 0x01, 0x04], "202 in two bytes");
    assert_eq!(written.len(), 3 + 202);

    let hdr10plus = hdr10plus_t35(&[0x40, 0x00]);
    let written = metadata_obu(&hdr10plus);
    assert_eq!(
        metadata(&written),
        Ok(Some(DynamicMetadata::Hdr10Plus(&hdr10plus)))
    );
}

#[test]
fn written_obus_go_before_the_shown_frame_hdr10plus_first() {
    let rpu = rpu_t35(&[0x12, 0x34]);
    let hdr10plus = hdr10plus_t35(&[0x40, 0x00]);
    let writing = UnitEdits {
        rpu: MetadataEdit::Write(&rpu),
        hdr10plus: MetadataEdit::Write(&hdr10plus),
    };
    let rewritten = |listed: &[ObuBuf]| {
        let mut sequence = SequenceHeader::default();
        rewrite_metadata(&unit(listed), &mut sequence, writing).unwrap()
    };
    let written = [metadata_obu(&hdr10plus), metadata_obu(&rpu)];
    let light_level = unknown_light_level();

    // after the sequence header, the static metadata and the hidden frames
    let key = [
        delimiter(),
        sequence_header(),
        light_level.clone(),
        hidden(),
        shown(),
    ];
    assert_eq!(
        rewritten(&key),
        unit(&[&key[..4], &written, &[shown()]].concat())
    );
    assert_eq!(
        rewritten(&[delimiter(), show_existing()]),
        unit(&[&[delimiter()][..], &written, &[show_existing()]].concat())
    );
    // before a frame header, never between it and its tile groups
    let header = obu(OBU_FRAME_HEADER, &[0x10]);
    let tiles = obu(OBU_TILE_GROUP, &[0xCC]);
    let framed = [header, tiles.clone(), tiles];
    assert_eq!(rewritten(&framed), unit(&[&written[..], &framed].concat()));

    // a sequence header in the unit holds for its frames, and after it
    let still = obu(OBU_FRAME, &[0x00, 0xAA]);
    let mut sequence = SequenceHeader::default();
    let only_rpu = UnitEdits {
        hdr10plus: MetadataEdit::Keep,
        ..writing
    };
    let whole = unit(&[reduced_sequence_header(), still.clone()]);
    assert_eq!(
        rewrite_metadata(&whole, &mut sequence, only_rpu),
        Ok(unit(&[
            reduced_sequence_header(),
            metadata_obu(&rpu),
            still
        ]))
    );
    assert!(sequence.reduced_still_picture_header);

    let mut sequence = SequenceHeader::default();
    assert!(rewrite_metadata(&unit(&[hidden()]), &mut sequence, writing).is_err());
}

#[test]
fn written_hdr10plus_goes_before_a_kept_rpu_of_the_shown_frame() {
    let rpu = t35_obu(&rpu_t35(&[0x01]), 0);
    let hdr10plus = hdr10plus_t35(&[0x40, 0x00]);
    let edits = UnitEdits {
        rpu: MetadataEdit::Keep,
        hdr10plus: MetadataEdit::Write(&hdr10plus),
    };
    let rewritten = |listed: &[ObuBuf]| {
        rewrite_metadata(&unit(listed), &mut SequenceHeader::default(), edits).unwrap()
    };
    let written = metadata_obu(&hdr10plus);

    assert_eq!(
        rewritten(&[delimiter(), sequence_header(), rpu.clone(), shown()]),
        unit(&[
            delimiter(),
            sequence_header(),
            written.clone(),
            rpu.clone(),
            shown()
        ])
    );
    // HDR10+ follows the frames before the shown one. An RPU kept before
    // them stays where it is
    assert_eq!(
        rewritten(&[delimiter(), rpu.clone(), hidden(), shown()]),
        unit(&[delimiter(), rpu, hidden(), written, shown()])
    );
}

#[test]
fn a_rewrite_moves_or_drops_only_the_kinds_it_is_given() {
    let old_rpu = t35_obu(&rpu_t35(&[0x01]), 0);
    let old_hdr10plus = t35_obu(&hdr10plus_t35(&[0x02]), 2);
    let other = t35_obu(&[0xB5, 0x58, 0x90], 0);
    let new_rpu = rpu_t35(&[0x03]);
    let whole = unit(&[
        delimiter(),
        old_rpu,
        old_hdr10plus.clone(),
        other.clone(),
        shown(),
    ]);
    let rewritten = |rpu, hdr10plus| {
        let edits = UnitEdits { rpu, hdr10plus };
        rewrite_metadata(&whole, &mut SequenceHeader::default(), edits).unwrap()
    };

    assert_eq!(
        rewritten(MetadataEdit::Keep, MetadataEdit::Keep),
        whole,
        "every byte stays"
    );
    assert_eq!(
        rewritten(MetadataEdit::Write(&new_rpu), MetadataEdit::Keep),
        unit(&[
            delimiter(),
            old_hdr10plus,
            other.clone(),
            metadata_obu(&new_rpu),
            shown()
        ])
    );
    assert_eq!(
        rewritten(MetadataEdit::Drop, MetadataEdit::Drop),
        unit(&[delimiter(), other, shown()])
    );
}

#[test]
fn the_last_obu_without_its_size_field_stays_last_or_goes() {
    let rpu = rpu_t35(&[0x12, 0x34]);
    let unsized_frame = vec![OBU_FRAME << 3, 0x10, 0xAA];
    let whole = unit(&[delimiter(), unsized_frame.clone()]);
    let writing = UnitEdits {
        rpu: MetadataEdit::Write(&rpu),
        hdr10plus: MetadataEdit::Keep,
    };
    assert_eq!(
        rewrite_metadata(&whole, &mut SequenceHeader::default(), writing),
        Ok(unit(&[delimiter(), metadata_obu(&rpu), unsized_frame]))
    );

    // the RPU's OBU without its size field
    let unsized_rpu = [&[OBU_METADATA << 3, 0x04], &rpu[..], &[TRAILING_BYTE]].concat();
    let whole = unit(&[delimiter(), shown(), unsized_rpu]);
    let dropping = UnitEdits {
        rpu: MetadataEdit::Drop,
        hdr10plus: MetadataEdit::Keep,
    };
    assert_eq!(
        rewrite_metadata(&whole, &mut SequenceHeader::default(), dropping),
        Ok(unit(&[delimiter(), shown()]))
    );
}

#[test]
fn a_last_obu_without_its_size_field_gains_one_for_a_bare_stream() {
    let sized = unit(&[delimiter(), shown()]);
    assert!(matches!(with_size_fields(&sized), Ok(Cow::Borrowed(_))));

    let unsized_frame = [OBU_FRAME << 3, 0x10, 0xAA];
    let whole = [&delimiter()[..], &unsized_frame].concat();
    assert_eq!(with_size_fields(&whole).unwrap(), sized);
    // its extension byte stays before the size
    let extended = [(OBU_FRAME << 3) | EXTENSION_FLAG, 0x08, 0x10, 0xAA];
    assert_eq!(
        with_size_fields(&extended).unwrap().as_ref(),
        [
            (OBU_FRAME << 3) | EXTENSION_FLAG | HAS_SIZE_FIELD,
            0x08,
            0x02,
            0x10,
            0xAA
        ]
    );

    assert!(with_size_fields(&[0x80]).is_err());
}

#[test]
fn a_unit_of_a_bare_stream_starts_with_a_temporal_delimiter() {
    assert!(starts_with_temporal_delimiter(&unit(&[
        delimiter(),
        shown()
    ])));
    // one without its size field
    assert!(starts_with_temporal_delimiter(&[
        OBU_TEMPORAL_DELIMITER << 3
    ]));
    assert!(!starts_with_temporal_delimiter(&shown()));
    assert!(!starts_with_temporal_delimiter(&[]));
}

/// libsvtav1 hides frames of the synthetic AV1 source and shows them later.
/// Its units hold hidden frames before their shown frame, and frame
/// headers that show a hidden frame of an earlier unit. Each unit shows one
/// frame
#[test]
fn svt_av1_units_show_one_frame_each_with_hidden_and_existing_frames() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());

    let mut sequence = SequenceHeader::default();
    let (mut with_hidden_frames, mut showing_existing) = (0, 0);
    for unit in av1_units(&source.matroska) {
        let found = obus(&unit).unwrap();
        sequence = sequence.in_force_after(&found).unwrap();
        let shown = shown_frame(&found, sequence).unwrap();
        if found[..shown].iter().any(|obu| obu.obu_type() == OBU_FRAME) {
            with_hidden_frames += 1;
        }

        let frame = found[shown];
        if frame.obu_type() == OBU_FRAME_HEADER && frame.payload()[0] & SHOW_EXISTING_FRAME != 0 {
            showing_existing += 1;
        }
    }

    assert!(with_hidden_frames > 0, "no unit holds a hidden frame");
    assert!(showing_existing > 0, "no unit shows an earlier frame");
}

/// A decoder model counts the metadata OBUs that a pass adds in a frame's
/// size. libsvtav1 signals none, in the av1C or in the units' sequence
/// headers
#[test]
fn svt_av1_sequence_headers_signal_no_decoder_model() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());

    let av1c = matroska_av1_codec_private(&source.matroska);
    let config_obus = Av1c::read(&av1c).unwrap().config_obus;
    let units = av1_units(&source.matroska);
    let headers: Vec<SequenceHeader> = (std::iter::once(config_obus))
        .chain(units.iter().map(Vec::as_slice))
        .flat_map(|unit| obus(unit).unwrap())
        .filter(|obu| obu.obu_type() == OBU_SEQUENCE_HEADER)
        .map(|obu| SequenceHeader::default().in_force_after(&[obu]).unwrap())
        .collect();

    // the av1C's, and one in each of the two key units
    assert_eq!(headers.len(), 3);
    assert!(
        (headers.iter()).all(|header| !header.decoder_model_info_present),
        "{headers:?}"
    );
}

/// Each unit of the synthetic AV1 source holds its frame's HDR10+ metadata
/// and RPU, HDR10+ first. Both sit after the unit's sequence header and
/// hidden frames, before its shown frame. The RPUs differ in their L1
/// averages. libdav1d decodes one HDR10+ and one Dolby Vision entry onto
/// each frame, in display order, with the frame's own average maxRGB. In
/// Matroska and in IVF
#[test]
fn metadata_written_before_each_shown_frame_decodes_onto_that_frame() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let level1: Vec<u16> = (source.rpus.iter())
        .map(|rpu| rpu_level1_average(rpu))
        .collect();
    let expected_level1: Vec<u16> = (0..DYNAMIC_HDR_AV1_FRAMES)
        .map(DynamicHdrAv1Source::level1_average)
        .collect();
    assert_eq!(level1, expected_level1);

    let written: Vec<Vec<DynamicMetadataObu>> = (source.hdr10plus.iter().zip(&source.rpus))
        .map(|(sei, rpu)| {
            let hdr10plus = t35::from_hdr10plus_sei(sei).unwrap();
            vec![
                DynamicMetadataObu::Hdr10Plus(hdr10plus),
                DynamicMetadataObu::Rpu(rpu.clone()),
            ]
        })
        .collect();
    let decoded: Vec<DecodedFrameMetadata> = (0..DYNAMIC_HDR_AV1_FRAMES)
        .map(|index| DecodedFrameMetadata {
            hdr10plus_averages: vec![DynamicHdrAv1Source::hdr10plus_average(index)],
            dolby_vision_entries: 1,
        })
        .collect();
    for file in [&source.matroska, &source.ivf] {
        let read = shown_frame_metadata(&av1_units(file));
        assert_eq!(read, written, "{}", file.display());
        assert_eq!(dav1d_frame_metadata(file), decoded, "{}", file.display());
    }
}

#[test]
fn an_av1c_loses_its_rpu_and_its_hdr10plus_alone() {
    use crate::dovi::static_hdr10_obus;
    use crate::testing::av1::{SVT_STATIC_HDR10, hdr10plus_obu, rpu_obu};

    let statics = static_hdr10_obus(SVT_STATIC_HDR10);
    let dynamic = [hdr10plus_obu(400), rpu_obu("pianist")];
    // mkvmerge copies the first unit's metadata into the av1C
    let muxed = crate::dovi::av1c(0, &[&statics[..], &dynamic].concat());
    let static_alone = crate::dovi::av1c(0, &statics);

    let stripped = av1c_without_dynamic_metadata(&muxed);
    assert_eq!(stripped, Ok(static_alone.clone()));
    // with nothing to take out, the av1C stays byte for byte
    let unchanged = av1c_without_dynamic_metadata(&static_alone);
    assert_eq!(unchanged, Ok(static_alone));
    // bytes that are no av1C fail
    let failed = av1c_without_dynamic_metadata(&[1, 2]);
    assert!(failed.is_err(), "got: {failed:?}");

    // a converted track gets the same av1C, and a message that names the
    // track
    assert_eq!(converted_av1c(3, &muxed), stripped);
    let message = converted_av1c(3, &[1, 2]).unwrap_err();
    let start = "the av1C of track 3 cannot be read: ";
    assert!(message.starts_with(start), "got: {message}");
}
