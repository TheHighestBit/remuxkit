use super::{DvGoal, DvOutcome, left_with, toward};
use crate::plan::{PlanContext, plan};
use crate::probe::{
    ContainerInfo, DoviInfo, DvProfile, Enhancement, Hdr10Info, HdrFormat, MediaInfo, Track,
    VideoTrack,
};
use crate::spec::{
    ActiveArea, CmVersion, Destination, DolbyVision, DvTarget, FelUse, Intents, Level6, PeakSource,
    RemuxSpec, RpuSource, TrackRef, TrackTransform, VideoEncode, VideoIntents,
};
use crate::testing::{
    as_av1_track, brighter_fel, fixture, green_mile_in_av1, green_mile_in_ivf, green_mile_in_p10_0,
    hdr10, matroska_info, mp4_bake_facts, mp4_carry_facts, mp4_cut_facts, plan_context,
    read_as_mp4, svt_av1_encode, video, wide_pq_dolby_vision, x265_encode,
};

const VIDEO: TrackRef = TrackRef::input(0);

const TO_81: DvGoal = DvGoal {
    target: DvTarget::Profile81,
    from_hdr10plus: None,
    by_measuring: None,
};

const REMOVE: DvGoal = DvGoal {
    target: DvTarget::Removed,
    ..TO_81
};

/// P8.1, also for the files without Dolby Vision
const EVERYWHERE: DvGoal = DvGoal {
    from_hdr10plus: Some(PeakSource::MaxScl),
    by_measuring: Some(PeakSource::BrightestBlock),
    ..TO_81
};

/// The video track of `probe` as `edit` changes it
fn edited(mut probe: MediaInfo, edit: impl FnOnce(&mut VideoTrack)) -> MediaInfo {
    let Track::Video(video) = &mut probe.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    edit(video);

    probe
}

/// A Matroska file with one HEVC track of `profile` on a PQ picture, with a
/// record of the profile and an RPU of `rpu_profile`
fn recorded(profile: DvProfile, rpu_profile: u8, layer: Option<Enhancement>) -> MediaInfo {
    let compat_id = match profile {
        DvProfile::P8 { compat_id } | DvProfile::P10 { compat_id } => compat_id,
        DvProfile::P5 | DvProfile::P7 | DvProfile::Other(_) => 0,
    };
    let record = DoviInfo {
        profile: profile.number(),
        level: 6,
        rpu_present: true,
        el_present: layer.is_some(),
        bl_present: true,
        compat_id,
    };
    let track = wide_pq_dolby_vision(0, profile, rpu_profile, layer);

    edited(matroska_info(vec![track]), |video| {
        video.dovi = Some(record);
    })
}

fn p7(layer: Option<Enhancement>) -> MediaInfo {
    recorded(DvProfile::P7, 7, layer)
}

fn p8_1() -> MediaInfo {
    recorded(DvProfile::P8 { compat_id: 1 }, 8, None)
}

fn in_ts(mut probe: MediaInfo) -> MediaInfo {
    probe.container = ContainerInfo {
        format: Some("mpegts".to_owned()),
        ..ContainerInfo::default()
    };

    probe
}

/// The job that writes `probe` to `output`, whose video has the intents
/// `set`
fn job(probe: &MediaInfo, output: &str, set: VideoIntents) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", output);
    if set != VideoIntents::default() {
        spec.transforms.push(TrackTransform {
            track: VIDEO,
            intents: Intents::Video(set),
        });
    }

    spec
}

/// What `goal` comes to for the video of `spec`. A set must plan without
/// an error
fn decided(goal: DvGoal, spec: &RemuxSpec, context: &PlanContext) -> DvOutcome {
    let outcome = toward(&goal, VIDEO, spec, context);
    if let DvOutcome::Set(dolby_vision) = &outcome {
        let mut set = (spec.transform(VIDEO).and_then(Intents::video).cloned()).unwrap_or_default();
        set.dolby_vision = Some(dolby_vision.clone());
        let mut job = spec.clone();
        job.transforms = vec![TrackTransform {
            track: VIDEO,
            intents: Intents::Video(set),
        }];

        assert_eq!(plan(&job, context).errors, vec![], "of {dolby_vision:?}");
    }

    outcome
}

/// What `goal` comes to for the video of `probe`, remuxed with no other edit
fn remuxed(goal: DvGoal, probe: &MediaInfo) -> DvOutcome {
    let spec = job(probe, "out.mkv", VideoIntents::default());

    decided(goal, &spec, &plan_context(probe))
}

fn encoded(goal: DvGoal, probe: &MediaInfo, output: &str, encode: VideoEncode) -> DvOutcome {
    let set = VideoIntents {
        encode: Some(encode),
        ..VideoIntents::default()
    };

    decided(goal, &job(probe, output, set), &plan_context(probe))
}

fn set_to(target: DvTarget) -> DvOutcome {
    DvOutcome::Set(DolbyVision {
        target,
        ..DolbyVision::default()
    })
}

/// What the review says of a file with nothing to do, or of one that does
/// not meet the goal
fn said(outcome: DvOutcome) -> String {
    match outcome {
        DvOutcome::Set(set) => format!("set to {set:?}"),
        DvOutcome::Nothing(why) => why.to_string(),
        DvOutcome::Unmet(why) => format!("warns: {why}"),
    }
}

#[test]
fn p7_becomes_p8_1_with_a_mel_a_fel_or_no_layer() {
    for layer in [Some(Enhancement::Mel), Some(Enhancement::Fel), None] {
        let probe = p7(layer);

        assert_eq!(
            remuxed(TO_81, &probe),
            set_to(DvTarget::Profile81),
            "{layer:?}"
        );
    }
}

#[test]
fn a_track_whose_record_says_p8_1_or_p10_1_has_it_already_mapped_or_not() {
    let mapped = edited(p8_1(), |video| {
        video.rpu.as_mut().expect("an RPU").mapped = true;
    });

    assert_eq!(said(remuxed(TO_81, &p8_1())), "already P8.1");
    assert_eq!(said(remuxed(TO_81, &mapped)), "already P8.1");
    assert_eq!(said(remuxed(TO_81, &green_mile_in_av1())), "already P10.1");
}

#[test]
fn a_track_without_dolby_vision_has_nothing_to_convert_or_remove() {
    let sdr = matroska_info(vec![video(0)]);
    let hlg = edited(matroska_info(vec![hdr10(0)]), |video| {
        video.hdr = HdrFormat::Sdr;
        video.color.transfer = Some("arib-std-b67".to_owned());
    });

    for probe in [sdr, hlg] {
        assert_eq!(said(remuxed(TO_81, &probe)), "no Dolby Vision");
        assert_eq!(said(remuxed(REMOVE, &probe)), "no Dolby Vision");
    }
    let hdr10 = matroska_info(vec![hdr10(0)]);
    assert_eq!(said(remuxed(REMOVE, &hdr10)), "no Dolby Vision");
}

#[test]
fn an_ipt_picture_and_another_profile_are_named_and_left() {
    let p8_2 = edited(recorded(DvProfile::P8 { compat_id: 2 }, 8, None), |video| {
        video.color.transfer = Some("bt709".to_owned());
    });
    let p8_4 = edited(recorded(DvProfile::P8 { compat_id: 4 }, 8, None), |video| {
        video.color.transfer = Some("arib-std-b67".to_owned());
    });
    let left = [
        (recorded(DvProfile::P5, 5, None), "P5 cannot become P8.1"),
        (green_mile_in_p10_0(), "P10.0 cannot become P10.1"),
        (p8_2, "P8.2 cannot become P8.1"),
        (p8_4, "P8.4 cannot become P8.1"),
        (
            recorded(DvProfile::Other(4), 4, None),
            "P4 cannot become P8.1",
        ),
    ];

    for (probe, why) in left {
        assert_eq!(said(remuxed(TO_81, &probe)), why);
    }
}

/// A player finds Dolby Vision by its record
#[test]
fn a_p8_track_without_a_record_gains_one_in_matroska() {
    let hevc = edited(recorded(DvProfile::Other(8), 8, None), |video| {
        video.dovi = None;
    });
    let av1 = edited(hevc.clone(), |video| {
        as_av1_track(video);
        video.hdr = HdrFormat::DolbyVision(DvProfile::Other(10));
    });

    for probe in [hevc, av1] {
        assert_eq!(remuxed(TO_81, &probe), set_to(DvTarget::Keep));
    }
}

#[test]
fn a_record_without_rpus_and_unread_rpus_are_warned_of() {
    let no_rpus = edited(p7(None), |video| video.rpu = None);
    let unread = edited(fixture("transformers"), |video| video.rpu = None);
    let in_ts = in_ts(unread.clone());

    for (probe, why) in [
        (no_rpus, "its record has no RPUs behind it"),
        (unread, "its RPUs could not be read"),
        (in_ts, "not supported in this file format"),
    ] {
        let converted = said(remuxed(TO_81, &probe));
        let removed = said(remuxed(REMOVE, &probe));

        assert_eq!(converted, format!("warns: P7 not converted: {why}"));
        assert_eq!(removed, format!("warns: P7 not removed: {why}"));
    }
}

/// The pass reads the frames as the file stores them
#[test]
fn a_p7_track_with_compressed_frames_is_warned_of() {
    let compressed = edited(p7(None), |video| {
        video.common.content_encoding_algorithms = Some("0".to_owned());
    });

    assert_eq!(
        said(remuxed(TO_81, &compressed)),
        "warns: P7 not converted: its frames are compressed or encrypted"
    );
}

#[test]
fn every_track_with_dolby_vision_loses_it_when_it_is_removed() {
    let p5 = recorded(DvProfile::P5, 5, None);

    for probe in [p5, p7(Some(Enhancement::Fel)), p8_1(), green_mile_in_av1()] {
        assert_eq!(remuxed(REMOVE, &probe), set_to(DvTarget::Removed));
    }
}

#[test]
fn an_encoded_p7_track_is_converted_into_either_codec() {
    let probe = fixture("transformers");

    for encode in [x265_encode(), svt_av1_encode()] {
        assert_eq!(
            encoded(TO_81, &probe, "out.mkv", encode),
            set_to(DvTarget::Profile81)
        );
    }
}

/// An encode carries the RPUs of a Matroska file's track, and none of a TS
/// file's
#[test]
fn an_encode_that_leaves_the_rpus_out_is_warned_of_and_removes_them_by_itself() {
    let probe = in_ts(p8_1());

    assert_eq!(
        said(encoded(TO_81, &probe, "out.mkv", x265_encode())),
        "warns: P8.1 not kept: the encode leaves it out"
    );
    assert_eq!(
        said(encoded(REMOVE, &probe, "out.mkv", x265_encode())),
        "the encode leaves Dolby Vision out"
    );
}

#[test]
fn a_webm_output_takes_a_removal_and_no_p8_1() {
    let av1 = green_mile_in_av1();
    let spec = job(&av1, "out.webm", VideoIntents::default());
    let context = plan_context(&av1);
    let copied = toward(&TO_81, VIDEO, &spec, &context);
    let made_av1 = encoded(TO_81, &p7(None), "out.webm", svt_av1_encode());

    assert_eq!(
        said(copied),
        "warns: P10.1 not kept: a WebM file holds no Dolby Vision"
    );
    assert_eq!(
        said(made_av1),
        "warns: P7 not converted: a WebM file holds no Dolby Vision"
    );
    assert_eq!(
        toward(&REMOVE, VIDEO, &spec, &context),
        set_to(DvTarget::Removed)
    );
}

/// The goal is the source and the target. What was set on one file for its
/// own reasons stays
#[test]
fn a_conversion_keeps_the_other_edits_of_the_track_and_a_removal_drops_them() {
    let probe = p7(None);
    let edits = DolbyVision {
        source: RpuSource::MeasuredHdr10Plus {
            peak: PeakSource::MEASUREMENT_DEFAULT,
        },
        active_area: Some(ActiveArea::Crop),
        level6: Some(Level6 {
            max_display_mastering_luminance: 1000,
            min_display_mastering_luminance: 1,
            max_content_light_level: 900,
            max_frame_average_light_level: 100,
        }),
        cm_version: Some(CmVersion::V29),
        ..DolbyVision::default()
    };
    let set = VideoIntents {
        dolby_vision: Some(edits.clone()),
        ..VideoIntents::default()
    };
    let spec = job(&probe, "out.mkv", set);

    let converted = decided(TO_81, &spec, &plan_context(&probe));
    let removed = decided(REMOVE, &spec, &plan_context(&probe));

    let expected = DolbyVision {
        source: RpuSource::Track,
        target: DvTarget::Profile81,
        ..edits
    };
    assert_eq!(converted, DvOutcome::Set(expected));
    assert_eq!(removed, set_to(DvTarget::Removed));
}

/// RPUs at CM v2.9 have no CM v4.0 blocks to take off, which generated ones
/// have
#[test]
fn an_edit_of_the_cm_version_goes_where_the_tracks_own_rpus_refuse_it() {
    let probe = edited(p7(None), |video| {
        video.rpu.as_mut().expect("an RPU").dm_version = 1;
    });
    let set = VideoIntents {
        dolby_vision: Some(DolbyVision {
            cm_version: Some(CmVersion::V29),
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };

    let outcome = decided(TO_81, &job(&probe, "out.mkv", set), &plan_context(&probe));

    assert_eq!(outcome, set_to(DvTarget::Profile81));
}

#[test]
fn a_job_in_place_comes_to_what_a_new_file_does() {
    let probe = p7(None);
    let spec = RemuxSpec {
        destination: Destination::InPlace,
        ..job(&probe, "out.mkv", VideoIntents::default())
    };

    let outcome = toward(&TO_81, VIDEO, &spec, &plan_context(&probe));

    assert_eq!(outcome, set_to(DvTarget::Profile81));
}

/// A 10-bit HEVC track on a PQ picture with BT.2020 colour, mastered at
/// 1000 nits. It has HDR10+ at version `hdr10plus`, if any
fn mastered(hdr10plus: Option<u8>) -> MediaInfo {
    edited(fixture("expanse-s02e01"), |video| {
        video.hdr10 = Some(Hdr10Info {
            max_luminance: Some(1000.0),
            min_luminance: Some(0.0001),
            ..Hdr10Info::default()
        });
        let first_frame = video.bitstream.as_mut().expect("a first frame");
        first_frame.hdr10plus = hdr10plus.is_some();
        first_frame.hdr10plus_version = hdr10plus;
        if hdr10plus.is_none() {
            video.hdr = HdrFormat::Hdr10;
        }
    })
}

fn made_from(source: RpuSource) -> DvOutcome {
    DvOutcome::Set(DolbyVision {
        source,
        ..DolbyVision::default()
    })
}

#[test]
fn hdr10plus_and_hdr10_alone_become_p8_1_when_that_is_switched_on() {
    let (hdr10plus, hdr10) = (mastered(Some(1)), mastered(None));
    let peak = PeakSource::MaxScl;
    let from_hdr10plus = RpuSource::Hdr10Plus { peak, file: None };
    let peak = PeakSource::BrightestBlock;
    let by_measuring = RpuSource::MeasuredHdr10Plus { peak };

    assert_eq!(said(remuxed(TO_81, &hdr10plus)), "HDR10+ only");
    assert_eq!(said(remuxed(TO_81, &hdr10)), "HDR10 only");
    assert_eq!(remuxed(EVERYWHERE, &hdr10plus), made_from(from_hdr10plus));
    assert_eq!(remuxed(EVERYWHERE, &hdr10), made_from(by_measuring));
}

/// Each switch is for its own files. The second decodes the whole picture
#[test]
fn a_switch_does_not_reach_the_files_of_the_other() {
    let measuring = DvGoal {
        from_hdr10plus: None,
        ..EVERYWHERE
    };
    let from_hdr10plus = DvGoal {
        by_measuring: None,
        ..EVERYWHERE
    };

    assert_eq!(said(remuxed(measuring, &mastered(Some(1)))), "HDR10+ only");
    assert_eq!(said(remuxed(from_hdr10plus, &mastered(None))), "HDR10 only");
}

#[test]
fn what_keeps_p8_1_from_being_made_is_said() {
    let unmastered = |version| {
        edited(mastered(version), |video| {
            video.hdr10 = None;
            video.bitstream.as_mut().expect("a first frame").hdr10 = None;
        })
    };
    let eight_bit = edited(mastered(None), |video| {
        video.pix_fmt = Some("yuv420p".to_owned());
    });

    for (probe, why) in [
        (
            unmastered(Some(1)),
            "HDR10+ only: no mastering display values",
        ),
        (unmastered(None), "HDR10 only: no mastering display values"),
        (mastered(Some(0)), "HDR10+ only: version 0 is not supported"),
        (eight_bit, "HDR10 only: it is 8-bit, not 10-bit"),
        (
            in_ts(mastered(Some(1))),
            "HDR10+ only: not supported in this file format",
        ),
    ] {
        assert_eq!(said(remuxed(EVERYWHERE, &probe)), why);
    }
}

/// The level 6 set on one file stands in for the values the track lacks
#[test]
fn a_level_6_of_the_files_own_makes_p8_1_without_mastering_display_values() {
    let probe = edited(mastered(Some(1)), |video| {
        video.hdr10 = None;
        video.bitstream.as_mut().expect("a first frame").hdr10 = None;
    });
    let level6 = Some(Level6 {
        max_display_mastering_luminance: 1000,
        min_display_mastering_luminance: 1,
        max_content_light_level: 0,
        max_frame_average_light_level: 0,
    });
    let set = VideoIntents {
        dolby_vision: Some(DolbyVision {
            level6,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };

    let spec = job(&probe, "out.mkv", set);
    let outcome = decided(EVERYWHERE, &spec, &plan_context(&probe));

    let DvOutcome::Set(made) = outcome else {
        panic!("{}", said(outcome));
    };
    assert_eq!(made.level6, level6);
    assert!(matches!(made.source, RpuSource::Hdr10Plus { .. }));
}

#[test]
fn a_file_with_dolby_vision_takes_its_own_rpus_whatever_is_switched_on() {
    let p7_with_hdr10plus = edited(fixture("transformers"), |video| {
        let first_frame = video.bitstream.as_mut().expect("a first frame");
        (first_frame.hdr10plus, first_frame.hdr10plus_version) = (true, Some(1));
    });

    assert_eq!(
        remuxed(EVERYWHERE, &p7_with_hdr10plus),
        set_to(DvTarget::Profile81)
    );
    assert_eq!(said(remuxed(EVERYWHERE, &p8_1())), "already P8.1");
}

#[test]
fn another_target_goes_to_the_tracks_whose_own_rpus_offer_it() {
    let (fel, mel) = (p7(Some(Enhancement::Fel)), p7(Some(Enhancement::Mel)));
    let hlg = |probe| {
        edited(probe, |video| {
            video.color.transfer = Some("arib-std-b67".to_owned());
        })
    };

    for (target, probe) in [
        (DvTarget::Mel, &fel),
        (DvTarget::Profile81Mapped, &fel),
        (DvTarget::Profile81Mapped, &mel),
        (DvTarget::Profile84, &hlg(p7(None))),
    ] {
        assert_eq!(remuxed(DvGoal::of(target), probe), set_to(target));
    }
}

#[test]
fn another_target_leaves_the_tracks_that_have_it_or_cannot_take_it() {
    let mapped = edited(p8_1(), |video| {
        video.rpu.as_mut().expect("an RPU").mapped = true;
    });
    let p8_4 = edited(recorded(DvProfile::P8 { compat_id: 4 }, 8, None), |video| {
        video.color.transfer = Some("arib-std-b67".to_owned());
    });
    let mel = p7(Some(Enhancement::Mel));
    let (to_mapped, to_84) = (DvTarget::Profile81Mapped, DvTarget::Profile84);

    for (target, probe, why) in [
        (DvTarget::Mel, &mel, "already P7"),
        (to_mapped, &mapped, "already P8.1"),
        (to_84, &p8_4, "already P8.4"),
        (DvTarget::Keep, &mel, "already P7"),
        (DvTarget::Mel, &p8_1(), "P8.1 cannot become P7 MEL"),
        (to_mapped, &p8_1(), "P8.1 cannot become P8.1 mapped"),
        (to_84, &mel, "P7 cannot become P8.4"),
        (DvTarget::Mel, &mastered(Some(1)), "no Dolby Vision"),
    ] {
        assert_eq!(said(remuxed(DvGoal::of(target), probe)), why, "{target:?}");
    }
}

/// The view of one file offers P8.1 alone with a bake
#[test]
fn an_encode_that_bakes_the_enhancement_layer_makes_p8_1_of_p8_1_mapped() {
    let mapped = DvGoal::of(DvTarget::Profile81Mapped);
    let probe = matroska_info(vec![brighter_fel(0)]);
    let bakes = |fel| VideoEncode {
        fel: Some(fel),
        ..x265_encode()
    };

    let baked = encoded(mapped, &probe, "out.mkv", bakes(FelUse::Composed));
    assert_eq!(baked, set_to(DvTarget::Profile81));
    let left_out = encoded(mapped, &probe, "out.mkv", bakes(FelUse::BaseLayer));
    assert_eq!(left_out, set_to(DvTarget::Profile81Mapped));
}

#[test]
fn an_encode_is_warned_to_leave_the_enhancement_layer_out() {
    let mel = DvGoal::of(DvTarget::Mel);

    for (layer, said_of_it) in [
        (Enhancement::Mel, "P7 not kept"),
        (Enhancement::Fel, "P7 not converted"),
    ] {
        let outcome = encoded(mel, &p7(Some(layer)), "out.mkv", x265_encode());

        let why = "an encode keeps no enhancement layer";
        assert_eq!(said(outcome), format!("warns: {said_of_it}: {why}"));
    }
}

/// A set that validation refuses would hold back every other edit of its
/// file. So no goal makes one, whatever the file, the encode and the output
#[test]
fn a_set_adds_no_error_to_the_plan_of_its_file() {
    let layered = [Some(Enhancement::Fel), Some(Enhancement::Mel), None];
    let mut probes: Vec<MediaInfo> = layered.map(p7).to_vec();
    probes.extend([
        p8_1(),
        recorded(DvProfile::P5, 5, None),
        recorded(DvProfile::P8 { compat_id: 4 }, 8, None),
        recorded(DvProfile::P8 { compat_id: 2 }, 8, None),
        matroska_info(vec![video(0)]),
        matroska_info(vec![brighter_fel(0)]),
        green_mile_in_av1(),
        green_mile_in_p10_0(),
        green_mile_in_ivf(),
        mastered(Some(1)),
        mastered(Some(0)),
        mastered(None),
        fixture("transformers"),
        fixture("pianist"),
        fixture("fireflies"),
    ]);
    // each of them again with another transfer, without its record, with a
    // record alone, as a scalable stream, compressed, in TS and in MP4
    let changes: [fn(&mut VideoTrack); 6] = [
        |video| video.color.transfer = Some("arib-std-b67".to_owned()),
        |video| video.color.transfer = Some("bt709".to_owned()),
        |video| {
            let number = video.rpu.map_or(8, |rpu| rpu.profile);
            video.dovi = None;
            if video.hdr.dolby_vision_profile().is_some() && number == 8 {
                video.hdr = HdrFormat::DolbyVision(DvProfile::Other(number));
            }
        },
        |video| video.rpu = None,
        |video| video.av1_scalable = true,
        |video| video.common.content_encoding_algorithms = Some("0".to_owned()),
    ];
    for probe in probes.clone() {
        probes.extend(changes.map(|change| edited(probe.clone(), change)));
        probes.push(in_ts(probe.clone()));
        for facts in [mp4_cut_facts(), mp4_carry_facts(), mp4_bake_facts()] {
            let mut mp4 = edited(probe.clone(), |video| video.common.mp4 = Some(facts));
            read_as_mp4(&mut mp4);
            probes.push(mp4);
        }
    }

    let encodes = [None, Some(x265_encode()), Some(svt_av1_encode())];
    let edits = DolbyVision {
        active_area: Some(ActiveArea::Crop),
        cm_version: Some(CmVersion::V29),
        ..DolbyVision::default()
    };
    let mut sets = 0;
    for (probe, encode) in (probes.iter()).flat_map(|probe| encodes.iter().map(move |e| (probe, e)))
    {
        let context = plan_context(probe);
        for (output, own) in [
            ("out.mkv", None),
            ("out.mkv", Some(&edits)),
            ("out.webm", None),
        ] {
            let without = VideoIntents {
                encode: encode.clone(),
                ..VideoIntents::default()
            };
            let errors = |set: VideoIntents| {
                (job(probe, output, set).validate(&context).err()).unwrap_or_default()
            };
            let before = errors(without.clone());
            let spec = job(
                probe,
                output,
                VideoIntents {
                    dolby_vision: own.cloned(),
                    ..without.clone()
                },
            );
            for target in DvTarget::ALL {
                let goal = DvGoal {
                    target,
                    ..EVERYWHERE
                };
                let DvOutcome::Set(set) = toward(&goal, VIDEO, &spec, &context) else {
                    continue;
                };
                sets += 1;

                let with = VideoIntents {
                    dolby_vision: Some(set.clone()),
                    ..without.clone()
                };
                let mut added = errors(with);
                added.retain(|error| !before.contains(error));
                assert_eq!(added, vec![], "{set:?} of {:?}", probe.tracks[0]);
            }
        }
    }
    assert!(sets > 500, "only {sets} sets were made");
}

/// Goals replace a source and a target that were set on one file. Where they
/// then have nothing to do, the file is back to its own
#[test]
fn a_file_left_alone_has_its_own_rpus_with_its_other_edits() {
    let left = |probe: &MediaInfo, own: DolbyVision| {
        let set = VideoIntents {
            dolby_vision: Some(own),
            ..VideoIntents::default()
        };

        left_with(VIDEO, &job(probe, "out.mkv", set), &plan_context(probe))
    };
    let removed = DolbyVision {
        target: DvTarget::Removed,
        ..DolbyVision::default()
    };
    let measured = DolbyVision {
        source: RpuSource::MeasuredHdr10Plus {
            peak: PeakSource::BrightestBlock,
        },
        active_area: Some(ActiveArea::Crop),
        ..DolbyVision::default()
    };
    let own_area = DolbyVision {
        active_area: Some(ActiveArea::Crop),
        ..DolbyVision::default()
    };

    assert_eq!(left(&p8_1(), removed), None);
    assert_eq!(left(&p8_1(), measured.clone()), Some(own_area));
    assert_eq!(left(&mastered(None), measured), None);
}
