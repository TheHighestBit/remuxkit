use std::fs;
use std::path::Path;

use muxkit::MappingEdits;

use super::Step;
use super::av1_conversion_tests::{
    OFFSETS, av1_source, converting_spec, decoded_rpus_alone, run_into, video_of, written_metadata,
};
use super::bake_tests::{compiled, steps};
use super::tests::{
    assert_hdr10plus_then_rpu_on_each_frame, muxed_with_tone, render, run_clean, whole_job_tools,
};
use super::video_encode_check::AV1_FLOOR_STEP;
use super::video_encode_tests::{
    RECORD_10_1_AT_LEVEL_6, assert_record_8_1, assert_record_10_1, edit_video, encoding, film,
    kept_by_mkvmerge, the_encode, with_the_audio_synced,
};
use crate::dovi::{
    DynamicMetadata, MetadataEdit, NalBuf, SequenceHeader, StreamFormat, T35Buf, TemporalUnit,
    TemporalUnitBuf, UnitEdits, obus, rewrite_metadata,
};
use crate::error::Error;
use crate::job::{self, JobError};
use crate::probe::{self, DvProfile, HdrFormat, Level6, MediaInfo};
use crate::spec::{
    CmVersion, Destination, DolbyVision, DvTarget, Extraction, Hdr10Plus, Intents, PeakSource,
    Preset, RemuxSpec, RpuSource, SpecError, TrackRef, TrackTransform, VideoCodec, VideoEncode,
    VideoIntents, X265Preset,
};
use crate::testing::av1::{
    DYNAMIC_HDR_AV1_FRAMES, DynamicHdrAv1Source, copy_rewriting_av1_frames, dav1d_frame_metadata,
    rpu_of_more_than_512_bytes,
};
use crate::testing::{
    PQ_COLOUR, as_av1_track, hevc_source, plan_context, qsv_av1_encode, rpu_file_of,
    svt_av1_encode, x265_encode,
};
use crate::tools::Tools;
use crate::warnings::{MetadataLossCause, Warning, warnings};

const VIDEO: TrackRef = TrackRef::input(0);

/// The first bytes of a record of 8.1 at level 6, as the film's RPUs on a
/// PQ picture with BT.2020 get it in HEVC
const RECORD_8_1_AT_LEVEL_6: [u8; 5] = [0x01, 0x00, 0x10, 0x35, 0x10];

/// The film of `video_encode_tests` with its video coded as AV1, under a
/// record of 10.1
fn film_in_av1() -> MediaInfo {
    let mut film = film();
    edit_video(&mut film, |video| {
        as_av1_track(video);
        video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
        video.dovi.as_mut().expect("a record").profile = 10;
    });

    film
}

#[test]
fn the_mux_carries_the_metadata_of_an_av1_track_into_either_codec() {
    let probe = film_in_av1();
    // RPUs of profile 8 come out of HEVC under a record of 8.1, and out of
    // AV1 under one of 10.1
    let encodes = [
        (x265_encode(), RECORD_8_1_AT_LEVEL_6),
        (svt_av1_encode(), RECORD_10_1_AT_LEVEL_6),
        (qsv_av1_encode(), RECORD_10_1_AT_LEVEL_6),
    ];
    for (encode, record) in encodes {
        let case = format!("{:?} into {}", encode.encoder, encode.codec);
        let graph = compiled(&encoding(&probe, encode), &probe);
        let encoded = the_encode(&graph);
        let carry = encoded.carry.as_ref().expect("a carry");
        assert_eq!(carry.source_codec, VideoCodec::Av1, "{case}");
        assert_eq!(carry.codec, encode.codec, "{case}");
        let [mapping] = &carry.mappings[..] else {
            panic!("{case}: one mapping");
        };
        assert_eq!(mapping.extra_data[..5], record, "{case}");
        let decoded = encoded.run.decoded.map(|stream| stream.codec);
        assert_eq!(decoded, Some(VideoCodec::Av1), "{case}");
    }
}

#[test]
fn mkvmerge_takes_the_carry_of_an_av1_track_in_either_codec() {
    let probe = film_in_av1();
    let encodes = [
        (x265_encode(), "av1-source-kept-hevc-with-carry"),
        (svt_av1_encode(), "av1-source-kept-av1-with-carry"),
        (qsv_av1_encode(), "av1-source-kept-av1-qsv-with-carry"),
    ];
    for (encode, snapshot) in encodes {
        let spec = with_the_audio_synced(encoding(&probe, encode));
        let graph = compiled(&spec, &kept_by_mkvmerge(&probe));
        let expected = [
            "encode (ffmpeg)",
            "convert (dolby_vision)",
            "remux (mkvmerge)",
        ];
        assert_eq!(steps(&graph), expected, "{snapshot}");
        let order = graph.order().unwrap();
        let Step::Carry(carry) = &graph[order[1]].step else {
            panic!("{snapshot}: a carry");
        };
        assert_eq!(carry.source_codec, VideoCodec::Av1, "{snapshot}");
        // HEVC goes to mkvmerge as a bare stream, AV1 as a Matroska copy
        let format = match encode.codec {
            VideoCodec::Hevc => StreamFormat::Raw,
            VideoCodec::Av1 => StreamFormat::Matroska,
        };
        assert_eq!(carry.output_format, format, "{snapshot}");
        insta::assert_snapshot!(snapshot, render(&graph));
    }
}

/// An encode into `codec` at the encoder's fastest
pub(super) fn fast_encode(codec: VideoCodec) -> VideoEncode {
    match codec {
        VideoCodec::Hevc => VideoEncode {
            quality: 30,
            preset: Some(Preset::X265(X265Preset::UltraFast)),
            ..x265_encode()
        },
        VideoCodec::Av1 => VideoEncode {
            quality: 50,
            preset: Some(Preset::SvtAv1(12)),
            ..svt_av1_encode()
        },
    }
}

/// The RPU file and the HDR10+ JSON that a job extracts out of the video of
/// `file`, which probes as `probe`. They are written into `dir` as
/// `<name>.rpu.bin` and `<name>.json`. The job must verify clean
pub(super) async fn extracted_metadata(
    tools: &Tools,
    file: &Path,
    probe: &MediaInfo,
    dir: &Path,
    name: &str,
) -> (Vec<u8>, Vec<u8>) {
    let (rpus, json) = (
        dir.join(format!("{name}.rpu.bin")),
        dir.join(format!("{name}.json")),
    );
    let mut spec = RemuxSpec::keeping_all_to(probe, file, Destination::Untouched);
    spec.extracts = vec![
        Extraction::rpu(VIDEO, &rpus),
        Extraction::hdr10plus(VIDEO, &json),
    ];
    run_clean(tools, &spec).await;

    (fs::read(rpus).unwrap(), fs::read(json).unwrap())
}

/// `set` with a fast encode into `codec`, as `fast_encode` makes it
fn fast_encoding(codec: VideoCodec, set: VideoIntents) -> VideoIntents {
    VideoIntents {
        encode: Some(fast_encode(codec)),
        ..set
    }
}

/// Runs with MKVToolNix in tools/. The synthetic AV1 source, whose GOPs
/// hide frames, is encoded to HEVC and to AV1, beside its sound as it is
/// and synced, which the mux writes alike. Each job verifies clean. Each
/// output's frames hold the source frames' RPUs and HDR10+, which extract
/// to the source's files byte for byte. The record follows the output's
/// codec. The source's mastering display and light level stay
#[tokio::test]
async fn an_av1_source_carries_its_metadata_into_either_codec_beside_its_sound_synced_or_not() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let synthetic = DynamicHdrAv1Source::write(&tools.ffmpeg, dir.path());
    let source = muxed_with_tone(&tools, dir.path(), &synthetic.matroska);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let own = extracted_metadata(&tools, &source, &probe, dir.path(), "source").await;

    for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
        for (route, synced) in [("plain", false), ("synced", true)] {
            let case = format!("{codec}-{route}");
            let output = dir.path().join(format!("{case}.mkv"));
            let set = fast_encoding(codec, VideoIntents::default());
            let spec = converting_spec(&probe, &source, &output, set);
            let spec = if synced {
                with_the_audio_synced(spec)
            } else {
                spec
            };
            spec.validate(&plan_context(&probe)).unwrap();
            let written = run_into(&tools, &spec, &output).await;

            let carried = extracted_metadata(&tools, &output, &written, dir.path(), &case).await;
            assert!(carried == own, "{case}: the metadata read back differs");
            match codec {
                VideoCodec::Hevc => assert_record_8_1(&written, &case),
                VideoCodec::Av1 => {
                    assert_record_10_1(&written, &output, &case);
                    let averages: Vec<u32> = (0..DYNAMIC_HDR_AV1_FRAMES)
                        .map(DynamicHdrAv1Source::hdr10plus_average)
                        .collect();
                    assert_hdr10plus_then_rpu_on_each_frame(&output, &averages, |_, _| {});
                    let rpus = written_metadata(&output).into_iter().map(|(_, rpu)| rpu);
                    let own_rpus = synthetic.rpus.iter().cloned().map(Some);
                    assert!(rpus.eq(own_rpus), "{case}: each frame keeps its own RPU");
                }
            }

            // libsvtav1's values in the source: 0.0001 to 1000 nits, MaxCLL
            // 1000 and MaxFALL 400. AV1 keeps the floor to a step
            let values = video_of(&written).static_values().expect("static values");
            let floor = values.min_luminance.expect("a floor");
            assert!((floor - 0.0001).abs() < AV1_FLOOR_STEP, "{case}: {floor}");
            let peak_and_light = (values.max_luminance, values.max_cll, values.max_fall);
            assert_eq!(
                peak_and_light,
                (Some(1000.0), Some(1000), Some(400)),
                "{case}"
            );
        }
    }
}

/// Runs with MKVToolNix in tools/. An HEVC twin holds the
/// RPUs and the HDR10+ of the synthetic AV1 source: x265's encode of the
/// test pattern at the source's size and rate, given the source's RPU file
/// and JSON. Each source is encoded to HEVC and to AV1 with an L5 edit. The
/// carries of the twin and of the AV1 source write the same RPU file and
/// JSON, byte for byte
#[tokio::test]
async fn an_hevc_twin_and_an_av1_source_carry_the_same_rpus_and_hdr10plus() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let (synthetic, av1) = av1_source(&tools, dir.path()).await;
    let own = extracted_metadata(&tools, &synthetic.matroska, &av1, dir.path(), "own").await;

    let scale = "scale=256:144";
    hevc_source(&tools.ffmpeg, &[scale, PQ_COLOUR], &[], &at("plain.mkv"));
    let plain = probe::probe_with(&tools, &at("plain.mkv")).await.unwrap();
    let mut injected = RemuxSpec::keeping_all(&plain, at("plain.mkv"), at("twin.mkv"));
    injected.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                source: RpuSource::File(at("own.rpu.bin")),
                ..DolbyVision::default()
            }),
            hdr10plus: Some(Hdr10Plus::File(at("own.json"))),
            encode: None,
        }),
    }];
    let twin = run_into(&tools, &injected, &at("twin.mkv")).await;
    let twin_own = extracted_metadata(&tools, &at("twin.mkv"), &twin, dir.path(), "twin").await;
    assert!(twin_own == own, "the twin holds the AV1 source's metadata");

    let edited = VideoIntents {
        dolby_vision: Some(DolbyVision {
            active_area: Some(OFFSETS),
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
        let mut carried = Vec::new();
        for (name, source, probe) in [
            ("twin", at("twin.mkv"), &twin),
            ("av1", synthetic.matroska.clone(), &av1),
        ] {
            let case = format!("{name}-into-{codec}");
            let output = at(&format!("{case}.mkv"));
            let (rpus, json) = (at(&format!("{case}.rpu.bin")), at(&format!("{case}.json")));
            let set = fast_encoding(codec, edited.clone());
            let mut spec = converting_spec(probe, &source, &output, set);
            spec.extracts = vec![
                Extraction::rpu(VIDEO, &rpus),
                Extraction::hdr10plus(VIDEO, &json),
            ];
            run_clean(&tools, &spec).await;
            carried.push((fs::read(rpus).unwrap(), fs::read(json).unwrap()));
        }

        assert!(
            carried[0] == carried[1],
            "{codec}: the twins' carries differ"
        );
    }
}

/// Runs with MKVToolNix in tools/. The synthetic AV1 source is
/// encoded to HEVC and to AV1 under each other intent the carry takes: its
/// RPUs removed, its HDR10+ dropped, an L6 edit, the CM v4.0 blocks taken
/// out, and RPUs generated from its HDR10+. Each job verifies clean, which
/// checks the record, the RPUs' profile and edits, and HDR10+
#[tokio::test]
async fn each_intent_of_the_carry_works_from_an_av1_source() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (synthetic, probe) = av1_source(&tools, dir.path()).await;
    let dolby_vision = |dolby_vision| VideoIntents {
        dolby_vision: Some(dolby_vision),
        ..VideoIntents::default()
    };
    let removed = DolbyVision {
        target: DvTarget::Removed,
        ..DolbyVision::default()
    };
    let dropped = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..VideoIntents::default()
    };
    let level6 = DolbyVision {
        level6: Some(Level6 {
            max_display_mastering_luminance: 1000,
            min_display_mastering_luminance: 1,
            max_content_light_level: 900,
            max_frame_average_light_level: 300,
        }),
        ..DolbyVision::default()
    };
    let cm_v29 = DolbyVision {
        cm_version: Some(CmVersion::V29),
        ..DolbyVision::default()
    };
    let generated = DolbyVision {
        source: RpuSource::Hdr10Plus {
            peak: PeakSource::Histogram,
            file: None,
        },
        ..DolbyVision::default()
    };
    let intents = [
        ("removed", dolby_vision(removed)),
        ("dropped", dropped),
        ("level6", dolby_vision(level6)),
        ("cm-v29", dolby_vision(cm_v29)),
        ("generated", dolby_vision(generated)),
    ];

    for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
        for (case, set) in &intents {
            let output = dir.path().join(format!("{case}-{codec}.mkv"));
            let set = fast_encoding(codec, set.clone());
            let spec = converting_spec(&probe, &synthetic.matroska, &output, set);
            run_clean(&tools, &spec).await;
        }
    }
}

/// Runs with MKVToolNix in tools/. The synthetic AV1 source's HDR10+ starts
/// on its third frame. The probe reads no HDR10+ off its first frame. Every
/// shown frame of AV1 holds HDR10+ or none does, so an AV1 encode writes
/// none of it, beside its sound as it is and synced, which the mux writes
/// alike. Each frame keeps its RPU, and each job verifies clean
#[tokio::test]
async fn an_av1_source_whose_hdr10plus_starts_late_writes_none_of_it_into_av1() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let synthetic = DynamicHdrAv1Source::write(&tools.ffmpeg, dir.path());
    let late = dir.path().join("late.mkv");
    let mut sequence = SequenceHeader::default();
    let mappings = MappingEdits::default();
    copy_rewriting_av1_frames(&synthetic.matroska, &late, mappings, |index, unit| {
        let hdr10plus = match index {
            0 | 1 => MetadataEdit::Drop,
            _ => MetadataEdit::Keep,
        };
        let edits = UnitEdits {
            rpu: MetadataEdit::Keep,
            hdr10plus,
        };
        rewrite_metadata(unit, &mut sequence, edits).unwrap()
    });
    let source = muxed_with_tone(&tools, dir.path(), &late);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let frame = video_of(&probe)
        .bitstream
        .as_ref()
        .expect("its first frame");
    assert!(frame.dv_rpu && !frame.hdr10plus, "{frame:?}");

    for (route, synced) in [("plain", false), ("synced", true)] {
        let output = dir.path().join(format!("late-{route}.mkv"));
        let set = fast_encoding(VideoCodec::Av1, VideoIntents::default());
        let spec = converting_spec(&probe, &source, &output, set);
        let spec = if synced {
            with_the_audio_synced(spec)
        } else {
            spec
        };
        run_clean(&tools, &spec).await;
        assert_eq!(
            dav1d_frame_metadata(&output),
            decoded_rpus_alone(),
            "{route}"
        );
    }
}

/// `unit` with its HDR10+ metadata at application version 0. `sequence` is
/// the sequence header in force before the unit, and becomes the one in
/// force after it. Panics on a unit without HDR10+
fn with_hdr10plus_at_version_0(
    unit: TemporalUnit,
    sequence: &mut SequenceHeader,
) -> TemporalUnitBuf {
    let found = obus(unit).unwrap();
    let hdr10plus = (found.iter()).find_map(|obu| match obu.dynamic_metadata().unwrap() {
        Some(DynamicMetadata::Hdr10Plus(t35)) => Some(t35.to_vec()),
        _ => None,
    });
    let mut t35: T35Buf = hdr10plus.expect("the unit has HDR10+");
    // the version follows the country code, the provider codes and the
    // application identifier
    t35[6] = 0;
    let edits = UnitEdits {
        rpu: MetadataEdit::Keep,
        hdr10plus: MetadataEdit::Write(&t35),
    };

    rewrite_metadata(unit, sequence, edits).unwrap()
}

/// Runs with MKVToolNix in tools/. The synthetic AV1 source's
/// HDR10+ is at application version 0, which the probe reads off its first
/// frame. An extraction of it is refused. A plain encode into either codec
/// loses it, with a warning that names the version. Each frame keeps its
/// RPU, and each job verifies clean
#[tokio::test]
async fn an_av1_source_whose_hdr10plus_is_at_version_0_loses_it_to_a_plain_encode() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let synthetic = DynamicHdrAv1Source::write(&tools.ffmpeg, dir.path());
    let version_0 = dir.path().join("version-0.mkv");
    let mut sequence = SequenceHeader::default();
    let mappings = MappingEdits::default();
    copy_rewriting_av1_frames(&synthetic.matroska, &version_0, mappings, |_, unit| {
        with_hdr10plus_at_version_0(unit, &mut sequence)
    });
    let probe = probe::probe_with(&tools, &version_0).await.unwrap();
    let frame = video_of(&probe)
        .bitstream
        .as_ref()
        .expect("its first frame");
    assert_eq!((frame.hdr10plus, frame.hdr10plus_version), (true, Some(0)));

    let mut extracted = RemuxSpec::keeping_all_to(&probe, &version_0, Destination::Untouched);
    extracted.extracts = vec![Extraction::hdr10plus(VIDEO, dir.path().join("out.json"))];
    let refused = SpecError::Hdr10PlusVersion {
        track: VIDEO,
        version: 0,
    };
    assert_eq!(
        extracted.validate(&plan_context(&probe)),
        Err(vec![refused])
    );

    let lost_at_version_0 = |warning: &Warning| {
        let cause = MetadataLossCause::Hdr10PlusVersion(0);
        matches!(warning, Warning::DynamicMetadataLost { lost, cause: c, .. }
            if lost.hdr10plus && !lost.dolby_vision && *c == cause)
    };
    for codec in [VideoCodec::Hevc, VideoCodec::Av1] {
        let output = dir.path().join(format!("version-0-{codec}.mkv"));
        let set = fast_encoding(codec, VideoIntents::default());
        let spec = converting_spec(&probe, &version_0, &output, set);
        let warned = warnings(&spec, &plan_context(&probe));
        assert!(warned.iter().any(lost_at_version_0), "{codec}: {warned:?}");

        let written = run_into(&tools, &spec, &output).await;
        assert!(video_of(&written).rpu.is_some(), "{codec}");
        if codec == VideoCodec::Av1 {
            assert_eq!(dav1d_frame_metadata(&output), decoded_rpus_alone());
        }
    }
}

/// Runs with MKVToolNix in tools/. The synthetic AV1 source takes an RPU
/// file of RPUs past the 512 bytes that ffmpeg's AV1 decoders read. The
/// carry reads the source's units back alone, so into HEVC each job
/// verifies clean, beside its sound as it is and synced, which the mux
/// writes alike. The RPU file read back out of each output is the one
/// given. Into AV1 the job fails
#[tokio::test]
async fn rpus_past_512_bytes_go_from_an_av1_source_into_hevc_alone_beside_its_sound_synced_or_not()
{
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let synthetic = DynamicHdrAv1Source::write(&tools.ffmpeg, dir.path());
    let source = muxed_with_tone(&tools, dir.path(), &synthetic.matroska);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let long: Vec<NalBuf> = (0..DYNAMIC_HDR_AV1_FRAMES)
        .map(rpu_of_more_than_512_bytes)
        .collect();
    let rpu_file = dir.path().join("long.rpu.bin");
    fs::write(&rpu_file, rpu_file_of(&long)).unwrap();
    let from_file = VideoIntents {
        dolby_vision: Some(DolbyVision {
            source: RpuSource::File(rpu_file),
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };

    for (route, synced) in [("plain", false), ("synced", true)] {
        let output = dir.path().join(format!("long-{route}.mkv"));
        let extracted = dir.path().join(format!("long-{route}.rpu.bin"));
        let set = fast_encoding(VideoCodec::Hevc, from_file.clone());
        let mut spec = converting_spec(&probe, &source, &output, set);
        spec.extracts = vec![Extraction::rpu(VIDEO, &extracted)];
        let spec = if synced {
            with_the_audio_synced(spec)
        } else {
            spec
        };
        run_clean(&tools, &spec).await;
        assert!(
            fs::read(&extracted).unwrap() == rpu_file_of(&long),
            "{route}: the RPU file read back differs"
        );
    }

    let output = dir.path().join("long-av1.mkv");
    let set = fast_encoding(VideoCodec::Av1, from_file);
    let spec = converting_spec(&probe, &source, &output, set);
    let mut running = job::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    let failed = running.wait().await;
    assert!(
        matches!(failed, Err(Error::Job(JobError::Encode { .. }))),
        "{failed:?}"
    );
}
