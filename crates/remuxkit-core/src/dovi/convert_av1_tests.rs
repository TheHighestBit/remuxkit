use std::fs::File;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use dolby_vision::rpu::dovi_rpu::DoviRpu;

use super::convert::{Pass, Summary};
use super::extract::Extracts;
use super::inject::Injection;
use super::ivf::IvfReader;
use super::obu::{OBU_FRAME, SequenceHeader};
use super::obu_tests::{
    delimiter, hidden, layered, sequence_header, show_existing, shown, t35_obu,
    timed_sequence_header, unit,
};
use super::rpu::Edits;
use super::writer::{UnitSink, UnitWriter};
use super::{
    Conversion, Failure, Nal, NalBuf, ObuBuf, RPU_NAL_HEADER, StreamFormat, TemporalUnit,
    TemporalUnitBuf, convert, decoder_model_warning, rpu_info, t35,
};
use crate::spec::{ActiveArea, DolbyVision, DvTarget, Hdr10Plus};
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DynamicHdrAv1Source, DynamicMetadataObu, IVF_HEADER, av1_units,
    hdr10plus_obu, obu_of_rpu_nal, rpu_level1_average, rpu_of_more_than_512_bytes,
    shown_frame_metadata, write_ivf,
};
use crate::testing::{
    self, Unit, hdr10plus_frame, hdr10plus_json, hdr10plus_json_averages, hdr10plus_sei,
    matroska_hevc_timed, nals, reading_pass, rpu_file_of, rpu_nal,
};

pub(super) const AUD: Nal = &[0x46, 0x01, 0x50];
pub(super) const IDR: Nal = &[0x26, 0x01, 0xAF];
pub(super) const TRAIL: Nal = &[0x02, 0x01, 0xD0];

/// A Matroska file of an HEVC track with a unit per RPU of `rpus`, 40 ms
/// apart. Unit n holds a delimiter, the HDR10+ SEI `seis[n]`, a slice and
/// the RPU `rpus[n]`. The first slice is an IDR
pub(super) fn matroska_hevc_twin(rpus: &[NalBuf], seis: &[NalBuf]) -> Vec<u8> {
    let slices = (0..rpus.len()).map(|n| if n == 0 { IDR } else { TRAIL });
    let hevc_units: Vec<[Nal; 4]> = (rpus.iter().zip(seis).zip(slices))
        .map(|((rpu, sei), slice)| [AUD, &sei[..], slice, &rpu[..]])
        .collect();
    let blocks: Vec<(i16, Unit)> = ((0..).zip(&hevc_units))
        .map(|(n, unit)| (40 * n, &unit[..]))
        .collect();

    matroska_hevc_timed(&[], &blocks)
}

/// The AV1 temporal units a pass writes, each with its decode number, in
/// the order it writes them
#[derive(Debug, Default)]
struct WrittenUnits(Vec<(u64, TemporalUnitBuf)>);

impl UnitWriter for WrittenUnits {
    fn begin_unit(&mut self, _decoded: u64) -> Result<(), Failure> {
        panic!("a pass over AV1 units begins no access unit")
    }

    fn nal(&mut self, _data: Nal) -> Result<(), Failure> {
        panic!("a pass over AV1 units writes no NAL unit")
    }

    fn end_unit(&mut self) -> Result<(), Failure> {
        panic!("a pass over AV1 units ends no access unit")
    }

    fn temporal_unit(&mut self, decoded: u64, unit: TemporalUnit) -> Result<(), Failure> {
        self.0.push((decoded, unit.to_vec()));
        Ok(())
    }
}

/// A pass over AV1 units with `dolby_vision` and `hdr10plus`
fn pass(dolby_vision: Option<DolbyVision>, hdr10plus: Option<Hdr10Plus>) -> Pass<WrittenUnits> {
    Pass::new(
        WrittenUnits::default(),
        dolby_vision.as_ref(),
        hdr10plus.as_ref(),
    )
}

fn target(target: DvTarget) -> Option<DolbyVision> {
    Some(DolbyVision {
        target,
        ..DolbyVision::default()
    })
}

/// What `pass` counts over `units`, and the units it writes. The pass
/// writes each unit as soon as it has it. The sequence header in force
/// starts as the default
fn run(
    mut pass: Pass<WrittenUnits>,
    units: &[TemporalUnitBuf],
) -> Result<(Summary, Vec<TemporalUnitBuf>), Failure> {
    let mut sequence = SequenceHeader::default();
    for (decoded, unit) in (0..).zip(units) {
        pass.temporal_unit(decoded, unit, &mut sequence)?;
        let written = pass.writer().0.len() as u64;
        assert_eq!(written, decoded + 1, "unit {decoded} waits for nothing");
    }

    let (summary, written) = pass.finish()?;
    let (decoded, written): (Vec<u64>, Vec<TemporalUnitBuf>) = written.0.into_iter().unzip();
    assert!(
        decoded.iter().copied().eq(0..units.len() as u64),
        "in decode order: {decoded:?}"
    );

    Ok((summary, written))
}

/// The message of the pass's stream failure over `units`. Panics when the
/// pass succeeds
fn stream_failure(pass: Pass<WrittenUnits>, units: &[TemporalUnitBuf]) -> String {
    match run(pass, units) {
        Err(Failure::Stream(message)) => message,
        other => panic!("the pass should fail as a stream: {other:?}"),
    }
}

/// The intent that sets the L5 top offset of every RPU to `top`
fn setting_level5_top(top: u16) -> DolbyVision {
    let offsets = ActiveArea::Offsets {
        left: 0,
        right: 0,
        top,
        bottom: 0,
    };

    DolbyVision {
        active_area: Some(offsets),
        ..DolbyVision::default()
    }
}

/// A profile 8 RPU NAL whose L5 top offset is `top`, so each unit's RPU
/// can be told from the next
fn rpu_with_level5_top(top: u16) -> NalBuf {
    let edits = Edits::of(&setting_level5_top(top)).unwrap();

    edits.rewrite(&rpu_nal("pianist")).unwrap()
}

/// The L5 top offset of the RPU NAL `rpu`
fn level5_top(rpu: Nal) -> u16 {
    rpu_info(rpu).unwrap().active_area.unwrap()[2]
}

/// The last RPU of each of `units`, in unit order. Panics on a unit whose
/// dynamic metadata does not end in an RPU, and on dynamic metadata
/// outside the place of its unit's shown frame
fn written_rpus(units: &[TemporalUnitBuf]) -> Vec<NalBuf> {
    let last_rpu = |found: Vec<DynamicMetadataObu>| match found.last() {
        Some(DynamicMetadataObu::Rpu(rpu)) => rpu.clone(),
        _ => panic!("a unit's metadata ends in no RPU: {found:?}"),
    };

    (shown_frame_metadata(units).into_iter())
        .map(last_rpu)
        .collect()
}

/// An HDR10+ JSON file at `path` with one entry for each of `averages`
fn write_hdr10plus_json(path: &Path, averages: impl IntoIterator<Item = u32>) {
    let frames: Vec<String> = averages.into_iter().map(hdr10plus_frame).collect();
    std::fs::write(path, hdr10plus_json(&frames)).unwrap();
}

/// Each AV1 unit's first RPU is its own, so each unit keeps its own RPU.
/// Any other RPU in the unit is a duplicate, counted and dropped. The RPU
/// file holds each unit's
#[test]
fn each_unit_keeps_its_own_rpu_and_a_second_one_in_it_is_a_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (rpu_with_level5_top(10), rpu_with_level5_top(20));
    let units = [
        unit(&[
            delimiter(),
            sequence_header(),
            obu_of_rpu_nal(&first),
            shown(),
        ]),
        unit(&[delimiter(), obu_of_rpu_nal(&second), shown()]),
    ];

    let rpu_file = dir.path().join("out.bin");
    let extracting = Extracts::new(Some(rpu_file.clone()), None, None);
    let (summary, written) = run(pass(None, None).extracting(extracting), &units).unwrap();
    assert_eq!(written, units, "every byte stays");
    assert_eq!((summary.rpus, summary.duplicates), (2, 0));
    assert_eq!(
        std::fs::read(&rpu_file).unwrap(),
        rpu_file_of(&[first.clone(), second.clone()])
    );

    let (summary, written) = run(pass(target(DvTarget::Profile81), None), &units).unwrap();
    let tops: Vec<u16> = (written_rpus(&written).iter())
        .map(|rpu| level5_top(rpu))
        .collect();
    assert_eq!(tops, [10, 20], "each unit's RPU, converted");
    assert_eq!(summary.duplicates, 0);

    // the unit's own RPU stays, alone
    let doubled = [
        unit(&[
            delimiter(),
            obu_of_rpu_nal(&first),
            obu_of_rpu_nal(&second),
            shown(),
        ]),
        units[1].clone(),
    ];
    let (summary, written) = run(pass(None, None), &doubled).unwrap();
    assert_eq!(
        written,
        [
            unit(&[delimiter(), obu_of_rpu_nal(&first), shown()]),
            units[1].clone()
        ]
    );
    assert_eq!((summary.rpus, summary.duplicates), (3, 1));
}

/// An HDR10+ JSON goes into AV1 units in place of their own HDR10+, one
/// entry a unit in display order. Each entry goes right before the unit's
/// shown frame: after a hidden frame, and before a frame header that shows
/// an earlier frame. A kept RPU of the shown frame stays after the entry.
/// With an RPU file too, the file's RPU follows the entry
#[test]
fn an_hdr10plus_json_goes_into_each_unit_before_its_shown_frame() {
    let dir = tempfile::tempdir().unwrap();
    let own_rpu = obu_of_rpu_nal(&rpu_with_level5_top(10));
    let units = [
        unit(&[
            delimiter(),
            sequence_header(),
            hdr10plus_obu(999),
            hidden(),
            own_rpu.clone(),
            shown(),
        ]),
        unit(&[
            delimiter(),
            hdr10plus_obu(999),
            own_rpu.clone(),
            show_existing(),
        ]),
    ];
    let json = dir.path().join("in.json");
    write_hdr10plus_json(&json, [100, 200]);

    let injecting = Injection::read(None, Some(&json)).unwrap();
    let (_, written) = run(pass(None, None).injecting(injecting), &units).unwrap();
    assert_eq!(
        written,
        [
            unit(&[
                delimiter(),
                sequence_header(),
                hidden(),
                hdr10plus_obu(100),
                own_rpu.clone(),
                shown(),
            ]),
            unit(&[delimiter(), hdr10plus_obu(200), own_rpu, show_existing(),]),
        ]
    );

    let rpus = dir.path().join("in.bin");
    let from_file = [rpu_with_level5_top(31), rpu_with_level5_top(32)];
    std::fs::write(&rpus, rpu_file_of(&from_file)).unwrap();
    let injecting = Injection::read(Some(&rpus), Some(&json)).unwrap();
    let extracted = dir.path().join("out.json");
    let extracting = Extracts::new(None, Some(extracted.clone()), None);
    let both = pass(None, None).injecting(injecting).extracting(extracting);
    let (_, written) = run(both, &units).unwrap();
    let expected: Vec<Vec<DynamicMetadataObu>> = (from_file.iter().zip([100, 200]))
        .map(|(rpu, average)| {
            let hdr10plus = t35::from_hdr10plus_sei(&hdr10plus_sei(average)).unwrap();
            vec![
                DynamicMetadataObu::Hdr10Plus(hdr10plus),
                DynamicMetadataObu::Rpu(rpu.clone()),
            ]
        })
        .collect();
    assert_eq!(shown_frame_metadata(&written), expected);
    assert_eq!(hdr10plus_json_averages(&extracted), [100, 200]);
}

/// An RPU at the start of a unit, before the frames the unit hides, reaches
/// the shown frame too. libdav1d hands the shown frame every T.35 payload
/// since the last shown frame. So with an HDR10+ JSON, the RPU is written
/// again after the entry, and HDR10+ stays the shown frame's first T.35
/// payload. Without HDR10+ written, the RPU stays where it is
#[test]
fn an_rpu_before_hidden_frames_goes_after_injected_hdr10plus() {
    let dir = tempfile::tempdir().unwrap();
    let rpus = [rpu_with_level5_top(10), rpu_with_level5_top(20)];
    let other_t35 = t35_obu(&[0xB5, 0x58, 0x90], 0);
    let units = [
        unit(&[
            delimiter(),
            sequence_header(),
            obu_of_rpu_nal(&rpus[0]),
            other_t35.clone(),
            hidden(),
            hidden(),
            shown(),
        ]),
        unit(&[delimiter(), obu_of_rpu_nal(&rpus[1]), show_existing()]),
    ];
    let json = dir.path().join("in.json");
    write_hdr10plus_json(&json, [100, 200]);

    let injecting = Injection::read(None, Some(&json)).unwrap();
    let (_, written) = run(pass(None, None).injecting(injecting), &units).unwrap();
    assert_eq!(
        written,
        [
            unit(&[
                delimiter(),
                sequence_header(),
                other_t35,
                hidden(),
                hidden(),
                hdr10plus_obu(100),
                obu_of_rpu_nal(&rpus[0]),
                shown(),
            ]),
            unit(&[
                delimiter(),
                hdr10plus_obu(200),
                obu_of_rpu_nal(&rpus[1]),
                show_existing(),
            ]),
        ]
    );

    let (_, written) = run(pass(None, None), &units).unwrap();
    assert_eq!(written, units, "every byte stays");
}

/// A removal takes every RPU OBU out of an AV1 unit, and an HDR10+ drop
/// every HDR10+ OBU. Every other byte stays
#[test]
fn a_drop_takes_out_the_obus_of_its_kind_alone() {
    let rpu = obu_of_rpu_nal(&rpu_with_level5_top(10));
    let hdr10plus = hdr10plus_obu(400);
    let other_t35 = t35_obu(&[0xB5, 0x58, 0x90], 0);
    let units = [
        unit(&[
            delimiter(),
            sequence_header(),
            hdr10plus.clone(),
            other_t35.clone(),
            rpu.clone(),
            shown(),
        ]),
        unit(&[delimiter(), rpu.clone(), hidden(), shown()]),
    ];

    let (summary, written) = run(pass(target(DvTarget::Removed), None), &units).unwrap();
    assert_eq!(
        written,
        [
            unit(&[
                delimiter(),
                sequence_header(),
                hdr10plus,
                other_t35.clone(),
                shown()
            ]),
            unit(&[delimiter(), hidden(), shown()]),
        ]
    );
    assert_eq!(summary.rpus, 2, "the dropped RPUs are still counted");

    let (_, written) = run(pass(None, Some(Hdr10Plus::Drop)), &units).unwrap();
    assert_eq!(
        written,
        [
            unit(&[delimiter(), sequence_header(), other_t35, rpu, shown()]),
            units[1].clone(),
        ]
    );
}

/// A conversion rewrites each AV1 unit's own RPU, and the rewritten RPU
/// goes right before the shown frame. The conversion to 8.1 drops the FEL
/// and takes an L5 edit. The RPUs of a baked picture lose their mapping
#[test]
fn each_units_rpu_is_converted_and_goes_before_its_shown_frame() {
    let fel = rpu_nal("transformers");
    let units = [
        unit(&[
            delimiter(),
            sequence_header(),
            obu_of_rpu_nal(&fel),
            hidden(),
            shown(),
        ]),
        unit(&[delimiter(), obu_of_rpu_nal(&fel), show_existing()]),
    ];
    let offsets = ActiveArea::Offsets {
        left: 1,
        right: 2,
        top: 3,
        bottom: 4,
    };
    let to_81 = DolbyVision {
        target: DvTarget::Profile81,
        active_area: Some(offsets),
        ..DolbyVision::default()
    };

    let (summary, written) = run(pass(Some(to_81.clone()), None), &units).unwrap();
    let converted = Edits::of(&to_81).unwrap().rewrite(&fel).unwrap();
    assert_eq!(
        written,
        [
            unit(&[
                delimiter(),
                sequence_header(),
                hidden(),
                obu_of_rpu_nal(&converted),
                shown(),
            ]),
            unit(&[delimiter(), obu_of_rpu_nal(&converted), show_existing()]),
        ]
    );
    let info = rpu_info(&converted).unwrap();
    assert_eq!(
        (info.profile, info.enhancement, info.active_area),
        (8, None, Some([1, 2, 3, 4]))
    );
    assert_eq!(summary.rpus, 2);

    let mapped = |baked: bool| {
        let converting = pass(target(DvTarget::Profile81Mapped), None);
        let (_, written) = run(converting.removing_every_mapping_if(baked), &units).unwrap();
        let rpus = written_rpus(&written);

        (rpus.iter())
            .map(|rpu| rpu_info(rpu).unwrap().mapped)
            .collect::<Vec<_>>()
    };
    assert_eq!(mapped(false), [true, true]);
    assert_eq!(mapped(true), [false, false]);
}

/// AV1 units wait in no queue, and still count as frames. A metadata file
/// with fewer or more entries than the units fails the pass
#[test]
fn an_hdr10plus_json_of_another_count_fails_the_pass() {
    let dir = tempfile::tempdir().unwrap();
    let units = [unit(&[delimiter(), shown()]), unit(&[delimiter(), shown()])];
    let json = dir.path().join("in.json");
    let with = |count: u32| {
        write_hdr10plus_json(&json, 100..100 + count);
        let injecting = Injection::read(None, Some(&json)).unwrap();
        run(pass(None, None).injecting(injecting), &units)
    };

    assert!(with(2).is_ok());
    for count in [1, 3] {
        let failed = with(count);
        assert!(
            matches!(failed, Err(Failure::Stream(_))),
            "{count} entries: {failed:?}"
        );
    }
}

/// An RPU file whose second RPU is past the 512 bytes that ffmpeg's AV1
/// decoders read. A pass whose units a decoder reads fails on it, and the
/// failure names its frame. An extraction keeps no unit, so it writes both
/// RPUs into its RPU file
#[test]
fn an_rpu_past_512_bytes_fails_only_a_pass_whose_units_a_decoder_reads() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        unit(&[delimiter(), sequence_header(), shown()]),
        unit(&[delimiter(), shown()]),
    ];
    let rpus = [rpu_with_level5_top(10), rpu_of_more_than_512_bytes(1)];
    let rpu_file = dir.path().join("in.bin");
    std::fs::write(&rpu_file, rpu_file_of(&rpus)).unwrap();
    let injecting = || Injection::read(Some(&rpu_file), None).unwrap();

    let written = stream_failure(pass(None, None).injecting(injecting()), &units);
    assert!(written.contains("frame 1 "), "got: {written}");

    let extracted = dir.path().join("out.bin");
    let extracting = Extracts::new(Some(extracted.clone()), None, None);
    let mut sink = Pass::new(UnitSink, None, None)
        .injecting(injecting())
        .extracting(extracting);
    let mut sequence = SequenceHeader::default();
    for (decoded, unit) in (0..).zip(&units) {
        sink.temporal_unit(decoded, unit, &mut sequence).unwrap();
    }

    sink.finish().unwrap();
    assert_eq!(std::fs::read(&extracted).unwrap(), rpu_file_of(&rpus));
}

/// An AV1 unit shows exactly one frame. A unit that shows none fails the
/// pass, with or without metadata files, and the failure names it
#[test]
fn a_unit_without_a_shown_frame_fails_and_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let units = [
        unit(&[delimiter(), shown()]),
        unit(&[delimiter(), hidden()]),
    ];

    let removing = stream_failure(pass(target(DvTarget::Removed), None), &units);
    assert!(removing.contains("frame 1 "), "got: {removing}");

    let json = dir.path().join("in.json");
    write_hdr10plus_json(&json, [100, 200]);
    let injecting = Injection::read(None, Some(&json)).unwrap();
    let injection = stream_failure(pass(None, None).injecting(injecting), &units);
    assert!(injection.contains("frame 1 "), "got: {injection}");
}

/// A frame with an extension header belongs to a scalable stream. Its unit
/// fails any pass
#[test]
fn a_unit_of_a_scalable_stream_fails() {
    let units = [unit(&[delimiter(), shown(), layered(OBU_FRAME)])];

    for (dolby_vision, hdr10plus) in [
        (target(DvTarget::Removed), None),
        (None, Some(Hdr10Plus::Drop)),
    ] {
        let failed = stream_failure(pass(dolby_vision, hdr10plus), &units);
        assert!(
            failed.contains("frame 0 ") && failed.contains("scalable"),
            "got: {failed}"
        );
    }
}

/// A conversion without an intent and without metadata files copies each
/// unit as it is. It writes a kept IVF file's track for its times, its av1C
/// and its record alone. A unit of a scalable stream and a duplicate RPU go
/// through, as mkvmerge alone takes them. With an intent the pass reads
/// each unit, and refuses the scalable one
#[test]
fn a_conversion_that_writes_nothing_copies_each_unit_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("in.ivf"), dir.path().join("out.ivf"));
    let rpu = obu_of_rpu_nal(&rpu_nal("pianist"));
    let units = [
        unit(&[delimiter(), rpu.clone(), rpu.clone(), shown()]),
        unit(&[delimiter(), rpu, layered(OBU_FRAME)]),
    ];
    write_ivf(&input, IVF_HEADER, &units);
    let copying = Conversion {
        output: Some(output.clone()),
        output_format: StreamFormat::Ivf,
        ..reading_pass(input, StreamFormat::Ivf, None)
    };
    let cancel = AtomicBool::new(false);

    let (summary, _) = convert(&copying, &mut |_| {}, &cancel).unwrap();
    assert_eq!(summary, Summary::default(), "nothing read, nothing counted");
    let mut written = IvfReader::new(File::open(&output).unwrap()).unwrap();
    for unit in &units {
        assert_eq!(&written.next_frame().unwrap().unwrap().unit, unit);
    }
    assert_eq!(written.next_frame().unwrap(), None);

    let dropping = Conversion {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..copying
    };
    let refused = convert(&dropping, &mut |_| {}, &cancel);
    assert!(matches!(refused, Err(Failure::Stream(_))));
}

/// A decoder model counts metadata OBUs in a frame's size. The pass counts
/// each unit it makes longer in a stream that signals one, for one warning.
/// A unit made shorter is not counted, nor is a unit of a stream without a
/// model
#[test]
fn units_made_longer_in_a_stream_with_a_decoder_model_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    let modelled = timed_sequence_header(Some(0), true);
    let json = dir.path().join("in.json");
    write_hdr10plus_json(&json, [100, 200]);
    let injected = |header: ObuBuf| {
        let units = [
            unit(&[delimiter(), header, shown()]),
            unit(&[delimiter(), shown()]),
        ];
        let injecting = Injection::read(None, Some(&json)).unwrap();
        let (summary, _) = run(pass(None, None).injecting(injecting), &units).unwrap();
        summary
    };

    let summary = injected(modelled.clone());
    assert_eq!(summary.grown_under_decoder_model, 2);
    assert!(decoder_model_warning("video #0", &summary).is_some());
    assert_eq!(injected(sequence_header()).grown_under_decoder_model, 0);
    let timed = timed_sequence_header(Some(0), false);
    assert_eq!(injected(timed).grown_under_decoder_model, 0);

    // an L5 block added to an RPU without one makes it longer
    let mut rpu = DoviRpu::parse_unspec62_nalu(&rpu_nal("pianist")).unwrap();
    (rpu.vdr_dm_data.as_mut().unwrap()).remove_metadata_level(5);
    rpu.modified = true;
    let without_level5 = rpu.write_hevc_unspec62_nalu().unwrap();
    let units = [
        unit(&[
            delimiter(),
            modelled,
            obu_of_rpu_nal(&without_level5),
            shown(),
        ]),
        unit(&[delimiter(), hdr10plus_obu(400), shown()]),
    ];
    let (summary, _) = run(pass(None, None), &units).unwrap();
    assert_eq!(summary.grown_under_decoder_model, 0, "nothing changed");
    let (summary, written) = run(pass(Some(setting_level5_top(5)), None), &units).unwrap();
    assert_eq!(level5_top(&written_rpus(&written[..1])[0]), 5);
    assert_eq!(summary.grown_under_decoder_model, 1);

    let (summary, written) = run(pass(None, Some(Hdr10Plus::Drop)), &units).unwrap();
    assert!(written[1].len() < units[1].len());
    assert_eq!(summary.grown_under_decoder_model, 0);
    assert_eq!(decoder_model_warning("video #0", &summary), None);
}

/// libsvtav1's units hide frames and show them later. Each unit still
/// gives its own RPU and HDR10+ to the files, in display order. A
/// conversion keeps each unit's own RPU
#[test]
fn each_svt_av1_unit_gives_its_own_metadata_to_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let units = av1_units(&source.matroska);
    let (rpu_file, json) = (dir.path().join("out.bin"), dir.path().join("out.json"));
    let extracting = Extracts::new(Some(rpu_file.clone()), Some(json.clone()), None);
    let level1_averages: Vec<u16> = (0..DYNAMIC_HDR_AV1_FRAMES)
        .map(DynamicHdrAv1Source::level1_average)
        .collect();

    let (summary, _) = run(pass(None, None).extracting(extracting), &units).unwrap();
    assert_eq!(summary.duplicates, 0);
    let extracted = std::fs::read(&rpu_file).unwrap();
    let extracted: Vec<u16> = (nals(&extracted).iter())
        .map(|rpu| rpu_level1_average(&[&RPU_NAL_HEADER[..], rpu].concat()))
        .collect();
    assert_eq!(extracted, level1_averages);
    let hdr10plus_averages =
        (0..DYNAMIC_HDR_AV1_FRAMES).map(DynamicHdrAv1Source::hdr10plus_average);
    assert!(
        hdr10plus_json_averages(&json)
            .into_iter()
            .eq(hdr10plus_averages)
    );

    let (_, written) = run(pass(target(DvTarget::Profile81), None), &units).unwrap();
    let converted: Vec<u16> = (written_rpus(&written).iter())
        .map(|rpu| rpu_level1_average(rpu))
        .collect();
    assert_eq!(converted, level1_averages);
}

/// The same RPUs and HDR10+ metadata give the same files from an HEVC
/// track and from AV1 units, as they are and converted to 8.1. No outside
/// tool reads AV1 RPUs, so the HEVC pass is the reference
#[test]
fn av1_units_extract_the_files_their_hevc_twin_extracts() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let rpus = [
        rpu_nal("transformers"),
        rpu_with_level5_top(20),
        rpu_nal("green-mile"),
    ];
    let averages = [100, 200, 300];
    let seis = averages.map(hdr10plus_sei);

    std::fs::write(path("hevc.mkv"), matroska_hevc_twin(&rpus, &seis)).unwrap();
    let av1_units: Vec<TemporalUnitBuf> = (0..3)
        .map(|n| {
            unit(&[
                delimiter(),
                hdr10plus_obu(averages[n]),
                obu_of_rpu_nal(&rpus[n]),
                shown(),
            ])
        })
        .collect();

    for dolby_vision in [None, target(DvTarget::Profile81)] {
        let hevc = Conversion {
            dolby_vision: dolby_vision.clone(),
            rpu_out: Some(path("hevc.bin")),
            hdr10plus_out: Some(path("hevc.json")),
            ..reading_pass(path("hevc.mkv"), StreamFormat::Matroska, None)
        };
        convert(&hevc, &mut |_| {}, &AtomicBool::new(false)).unwrap();

        let extracting = Extracts::new(Some(path("av1.bin")), Some(path("av1.json")), None);
        let av1 = pass(dolby_vision.clone(), None).extracting(extracting);
        run(av1, &av1_units).unwrap();

        for (ours, theirs) in [("av1.bin", "hevc.bin"), ("av1.json", "hevc.json")] {
            let same = std::fs::read(path(ours)).unwrap() == std::fs::read(path(theirs)).unwrap();
            assert!(same, "{ours} differs from {theirs} with {dolby_vision:?}");
        }
    }
}
