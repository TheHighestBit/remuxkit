use super::obu::*;
use super::obu_tests::{
    delimiter, hidden, obu, rpu_t35, sequence_header, shown, t35_obu, unit, unknown_light_level,
};
use super::{ObuBuf, TemporalUnit, TemporalUnitBuf};
use crate::probe::MasteringPrimaries;
use crate::static_hdr10::tests::P3_1000_HDR10;
use crate::static_hdr10::{ContentLightLevel, MasteringDisplay, StaticHdr10};
use crate::testing;
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DecodedStaticHdr10, DynamicHdrAv1Source, IVF_HEADER, SVT_STATIC_HDR10,
    av1_units, dav1d_frame_metadata, dav1d_static_hdr10, plain_av1_ivf, shown_frame_metadata,
    write_ivf,
};

/// The static HDR10 metadata OBUs of `unit`, in order. Fails on a unit
/// whose OBUs or metadata types cannot be read
fn static_hdr10_in(unit: TemporalUnit) -> Result<Vec<ObuBuf>, String> {
    let mut found = Vec::new();
    for obu in obus(unit)? {
        if obu.is_static_hdr10()? {
            found.push(obu.bytes.to_vec());
        }
    }

    Ok(found)
}

/// The OBUs of `unit` that follow its last sequence header, at most
/// `count` of them. `None` for a unit without a sequence header. Fails on
/// a unit whose OBUs cannot be read
fn after_sequence_header(unit: TemporalUnit, count: usize) -> Result<Option<Vec<ObuBuf>>, String> {
    let found = obus(unit)?;
    let Some(header) = (found.iter()).rposition(|obu| obu.obu_type() == OBU_SEQUENCE_HEADER) else {
        return Ok(None);
    };
    let after = found[header + 1..].iter().take(count);

    Ok(Some(after.map(|obu| obu.bytes.to_vec()).collect()))
}

/// Asserts that each of `units` that holds a sequence header holds
/// `written` right after its last one. No unit holds any other metadata OBU
/// of a light level or of a mastering display. A failure names `case` and
/// the unit's index. Returns how many units hold a sequence header
pub(crate) fn assert_static_hdr10_in_key_units(
    case: &str,
    units: &[TemporalUnitBuf],
    written: &[ObuBuf],
) -> usize {
    let mut key_units = 0;
    for (index, unit) in units.iter().enumerate() {
        let held =
            static_hdr10_in(unit).unwrap_or_else(|reason| panic!("{case}: unit {index}: {reason}"));
        let after = after_sequence_header(unit, written.len())
            .unwrap_or_else(|reason| panic!("{case}: unit {index}: {reason}"));
        match after {
            Some(after) => {
                key_units += 1;
                assert_eq!(after, written, "{case}: unit {index}");
                assert_eq!(held, written, "{case}: unit {index} holds others");
            }
            None => assert_eq!(held, Vec::<ObuBuf>::new(), "{case}: unit {index}"),
        }
    }

    key_units
}

#[test]
fn the_static_values_are_written_as_svt_av1_writes_them() {
    // the light level and the mastering display that libsvtav1 writes for
    // `SVT_STATIC_HDR10`. A coordinate, a peak and a floor take their
    // nearest step: 0.292 is 19136.5 steps, and 0.0001 nits is 1.6 steps
    let light_level = [0x2A, 0x06, 0x01, 0x03, 0xE8, 0x01, 0x90, 0x80];
    #[rustfmt::skip]
    let display = [
        0x2A, 0x1A, 0x02,
        0xB5, 0x3F, 0x4A, 0xC1, 0x2B, 0x85, 0xCC, 0x08,
        0x21, 0x89, 0x0B, 0xC7, 0x50, 0x0D, 0x54, 0x39,
        0x00, 0x03, 0xE8, 0x00, 0x00, 0x00, 0x00, 0x02,
        0x80,
    ];
    assert_eq!(
        static_hdr10_obus(SVT_STATIC_HDR10),
        [light_level.to_vec(), display.to_vec()]
    );

    // a value past what its bits hold is written as their largest
    let (Some(svt_display), Some(svt_light)) = (
        SVT_STATIC_HDR10.mastering_display,
        SVT_STATIC_HDR10.light_level,
    ) else {
        unreachable!("both values");
    };
    let past = StaticHdr10 {
        mastering_display: Some(MasteringDisplay {
            primaries: MasteringPrimaries {
                red: (1.0, 0.292),
                ..svt_display.primaries
            },
            ..svt_display
        }),
        light_level: Some(ContentLightLevel {
            max_cll: 70_000,
            ..svt_light
        }),
    };
    let [light_obu, display_obu] = &static_hdr10_obus(past)[..] else {
        panic!("two OBUs");
    };
    assert_eq!(light_obu[3..5], [0xFF, 0xFF]);
    assert_eq!(display_obu[3..5], [0xFF, 0xFF]);

    // a part that is missing writes no OBU
    let display_alone = StaticHdr10 {
        light_level: None,
        ..SVT_STATIC_HDR10
    };
    assert_eq!(static_hdr10_obus(display_alone), [display.to_vec()]);
    assert!(static_hdr10_obus(StaticHdr10::default()).is_empty());
}

#[test]
fn the_static_values_go_after_the_sequence_header_of_a_key_unit_alone() {
    let written = static_hdr10_obus(SVT_STATIC_HDR10);
    let with_written =
        |before: &[ObuBuf], after: &[ObuBuf]| unit(&[before, &written, after].concat());

    let key = unit(&[delimiter(), sequence_header(), shown()]);
    assert_eq!(
        with_static_hdr10_obus(&key, &written).unwrap(),
        with_written(&[delimiter(), sequence_header()], &[shown()])
    );
    // a unit without a sequence header gets none
    let inter = unit(&[delimiter(), hidden(), shown()]);
    assert_eq!(with_static_hdr10_obus(&inter, &written).unwrap(), inter);

    // the encoder's own values go, wherever they are. Other metadata stays
    // where it is
    let zeros = [&[0; 24][..], &[TRAILING_BYTE]].concat();
    let own_display = typed_metadata_obu(METADATA_TYPE_HDR_MDCV, &zeros);
    let rpu = t35_obu(&rpu_t35(&[0x01, 0x02]), 0);
    let key_with_own = unit(&[
        delimiter(),
        sequence_header(),
        rpu.clone(),
        own_display.clone(),
        shown(),
    ]);
    assert_eq!(
        with_static_hdr10_obus(&key_with_own, &written).unwrap(),
        with_written(&[delimiter(), sequence_header()], &[rpu, shown()])
    );
    let inter_with_own = unit(&[unknown_light_level(), shown(), own_display]);
    assert_eq!(
        with_static_hdr10_obus(&inter_with_own, &written).unwrap(),
        shown()
    );

    // a sequence header that ends its unit without a size field gains one
    let unsized_header = [OBU_SEQUENCE_HEADER << 3, 0x00, 0x00, 0x00];
    assert_eq!(
        with_static_hdr10_obus(&unsized_header, &written).unwrap(),
        with_written(&[sequence_header()], &[])
    );
    // a metadata OBU whose type cannot be read fails the unit
    let unreadable = obu(OBU_METADATA, &[0x80]);
    assert!(with_static_hdr10_obus(&unit(&[unreadable, shown()]), &written).is_err());
}

/// Runs the linked ffmpeg. libsvtav1 encodes the synthetic source's
/// picture without static HDR10 metadata. Each of its two key units takes
/// the light level and the mastering display right after its sequence
/// header, and no other unit takes any. libdav1d reads them back onto
/// every frame, each value in its nearest step
#[test]
fn the_static_values_written_into_key_units_decode_onto_every_frame() {
    let dir = tempfile::tempdir().unwrap();
    let plain = plain_av1_ivf(&testing::ffmpeg(), dir.path());
    let unwritten = vec![DecodedStaticHdr10::default(); DYNAMIC_HDR_AV1_FRAMES];
    assert_eq!(dav1d_static_hdr10(&plain), unwritten);

    let written = static_hdr10_obus(P3_1000_HDR10);
    let units: Vec<TemporalUnitBuf> = (av1_units(&plain).iter())
        .map(|unit| with_static_hdr10_obus(unit, &written).unwrap())
        .collect();
    let key_units = assert_static_hdr10_in_key_units("a plain encode", &units, &written);
    assert_eq!(key_units, 2);

    let file = dir.path().join("written.ivf");
    write_ivf(&file, IVF_HEADER, &units);
    let decoded = vec![DecodedStaticHdr10::of(P3_1000_HDR10); DYNAMIC_HDR_AV1_FRAMES];
    assert_eq!(dav1d_static_hdr10(&file), decoded);
}

/// Runs the linked ffmpeg. The synthetic AV1 source's key units hold the
/// static values libsvtav1 wrote, in the bytes remuxkit writes for them.
/// Other values take their place. Each unit's dynamic metadata stays
/// before its shown frame. libdav1d reads the new values and the dynamic
/// metadata back
#[test]
fn the_static_values_an_encoder_wrote_are_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let units = av1_units(&source.ivf);
    let svt_values = static_hdr10_obus(SVT_STATIC_HDR10);
    assert_eq!(
        after_sequence_header(&units[0], svt_values.len()),
        Ok(Some(svt_values.clone()))
    );

    let written = static_hdr10_obus(P3_1000_HDR10);
    let rewritten: Vec<TemporalUnitBuf> = (units.iter())
        .map(|unit| with_static_hdr10_obus(unit, &written).unwrap())
        .collect();
    // libsvtav1 wrote its values into its key units alone
    for (unit, rewritten) in units.iter().zip(&rewritten) {
        let expected = match static_hdr10_in(unit).unwrap().is_empty() {
            true => Vec::new(),
            false => written.clone(),
        };
        assert_eq!(static_hdr10_in(rewritten), Ok(expected));
    }

    assert_eq!(
        shown_frame_metadata(&rewritten),
        shown_frame_metadata(&units)
    );

    let file = dir.path().join("rewritten.ivf");
    write_ivf(&file, IVF_HEADER, &rewritten);
    let decoded = vec![DecodedStaticHdr10::of(P3_1000_HDR10); DYNAMIC_HDR_AV1_FRAMES];
    assert_eq!(dav1d_static_hdr10(&file), decoded);
    assert_eq!(
        dav1d_frame_metadata(&file),
        dav1d_frame_metadata(&source.ivf)
    );
}
