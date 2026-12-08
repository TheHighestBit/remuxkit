use crate::plan::PlanContext;
use crate::probe::{
    ColorInfo, DoviInfo, DvProfile, HdrFormat, HdrMetadataFile, MediaInfo, Rational, RpuInfo,
    Track, TrackKind, VideoTrack,
};
use crate::spec::{
    ActiveArea, Destination, DolbyVision, DvTarget, Extraction, Hdr10Plus, HdrMetadataFiles,
    Intents, MeasureBlocker, Offer, PeakSource, RemuxSpec, RpuSource, SpecError, TrackRef,
    TrackSync, TrackTransform, VideoCodec, VideoIntents, offers, targets,
};
use crate::testing::{
    as_av1_track, audio, matroska_info, svt_av1_encode, wide_pq_dolby_vision, x265_encode,
};
use crate::warnings::{Warning, warnings};

const VIDEO: TrackRef = TrackRef::input(0);

const AUDIO: TrackRef = TrackRef::input(1);

/// The RPU file of profile 8 that `files` holds
const RPU_FILE: &str = "other.rpu.bin";

/// The RPU file of profile 5 that `files` holds
const P5_RPU_FILE: &str = "p5.rpu.bin";

/// A Matroska file whose track 0 is a P5 HEVC track that declares no
/// colour, as P5 tracks do. Track 1 is audio
fn p5_hevc() -> MediaInfo {
    ipt_source(DvProfile::P5, |video| video.color = ColorInfo::default())
}

/// A Matroska file whose track 0 is a P10.0 AV1 track on a PQ picture with
/// BT.2020 primaries and matrix, as an encode of a P5 track declares it.
/// Track 1 is audio
fn p10_0_av1() -> MediaInfo {
    ipt_source(DvProfile::P10 { compat_id: 0 }, as_av1_track)
}

/// The track of `p10_0_av1` alone, in an IVF file. It has no record. The
/// probe read the sequence header of its first frame
fn p10_0_ivf() -> MediaInfo {
    let mut probe = p10_0_av1();
    probe.tracks.truncate(1);
    probe.container.format = Some("ivf".to_owned());
    let Track::Video(video) = &mut probe.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    (video.hdr, video.dovi) = (HdrFormat::DolbyVision(DvProfile::Other(10)), None);
    video.coded.get_or_insert_default();

    probe
}

/// A Matroska file whose track 0 is a 1080p track of `profile` at 23.976
/// fps with RPUs of profile 5, and whose track 1 is audio. `edit` changes
/// the video track
fn ipt_source(profile: DvProfile, edit: impl FnOnce(&mut VideoTrack)) -> MediaInfo {
    let mut probe = matroska_info(vec![wide_pq_dolby_vision(0, profile, 5, None), audio(1)]);
    let Track::Video(video) = &mut probe.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    video.pix_fmt = Some("yuv420p10le".to_owned());
    video.frame_rate = Some(Rational {
        num: 24000,
        den: 1001,
    });
    video.dovi = Some(DoviInfo {
        profile: profile.number(),
        level: 3,
        rpu_present: true,
        el_present: false,
        bl_present: true,
        compat_id: 0,
    });
    edit(video);

    probe
}

/// Where a job writes the stream of track 0
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Kept in a new Matroska file
    Kept,
    /// Kept in a new Matroska file beside the audio, which the job syncs
    KeptBesideSyncedAudio,
    /// Extracted as a file of its own, and not kept
    Extracted,
    /// Encoded to the codec and kept
    Encoded(VideoCodec),
    /// Encoded to the codec and extracted as a file of its own
    EncodedAndExtracted(VideoCodec),
}

/// Every route of a Matroska source
const ROUTES: [Route; 7] = [
    Route::Kept,
    Route::KeptBesideSyncedAudio,
    Route::Extracted,
    Route::Encoded(VideoCodec::Hevc),
    Route::Encoded(VideoCodec::Av1),
    Route::EncodedAndExtracted(VideoCodec::Hevc),
    Route::EncodedAndExtracted(VideoCodec::Av1),
];

/// The routes of a Matroska source without an encode, which the offers see
const ROUTES_WITHOUT_AN_ENCODE: [Route; 3] =
    [Route::Kept, Route::KeptBesideSyncedAudio, Route::Extracted];

/// The routes of an IVF file, which is never encoded
const IVF_ROUTES: [Route; 2] = [Route::Kept, Route::Extracted];

/// Each source with an IPT picture, its routes and its profile
fn ipt_sources() -> [(MediaInfo, &'static [Route], DvProfile); 3] {
    let p10_0 = DvProfile::P10 { compat_id: 0 };

    [
        (p5_hevc(), &ROUTES, DvProfile::P5),
        (p10_0_av1(), &ROUTES, p10_0),
        (p10_0_ivf(), &IVF_ROUTES, p10_0),
    ]
}

/// The job that writes track 0 of `probe` on `route`, with `dolby_vision`
fn on_route(probe: &MediaInfo, route: Route, dolby_vision: DolbyVision) -> RemuxSpec {
    let encode = match route {
        Route::Encoded(codec) | Route::EncodedAndExtracted(codec) => Some(match codec {
            VideoCodec::Hevc => x265_encode(),
            VideoCodec::Av1 => svt_av1_encode(),
        }),
        Route::Kept | Route::KeptBesideSyncedAudio | Route::Extracted => None,
    };
    let set = VideoIntents {
        dolby_vision: Some(dolby_vision),
        hdr10plus: None,
        encode,
    };
    let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
    spec.transforms.push(TrackTransform {
        track: VIDEO,
        intents: Intents::Video(set),
    });
    match route {
        Route::KeptBesideSyncedAudio => spec.transforms.push(TrackTransform {
            track: AUDIO,
            intents: Intents::of(TrackKind::Audio).with_sync(Some(TrackSync {
                shift_ms: 40,
                stretch: None,
            })),
        }),
        Route::Extracted | Route::EncodedAndExtracted(_) => {
            spec.destination = Destination::Untouched;
            spec.extracts.push(Extraction::track(VIDEO, "out.video"));
        }
        Route::Kept | Route::Encoded(_) => {}
    }

    spec
}

/// The RPU files the jobs may read: one of profile 8, and one of profile 5
fn files() -> HdrMetadataFiles {
    let rpu = |profile| RpuInfo {
        profile,
        enhancement: None,
        dm_version: 2,
        active_area: None,
        level6: None,
        mapped: profile == 5,
        el_units: false,
        rpus_in_access_unit: 1,
    };
    let file = |profile| {
        Ok(HdrMetadataFile::Rpu {
            count: 10,
            first: rpu(profile),
        })
    };

    HdrMetadataFiles::from([(RPU_FILE.into(), file(8)), (P5_RPU_FILE.into(), file(5))])
}

/// What validation says of `spec` on `probe`, with `files` read
fn validated(spec: &RemuxSpec, probe: &MediaInfo) -> Result<(), Vec<SpecError>> {
    let context = PlanContext {
        sources: vec![probe.clone()],
        files: files(),
        ..PlanContext::default()
    };

    spec.validate(&context)
}

/// The warnings of `spec` on `probe` about lost Dolby Vision: an IPT
/// picture's, and any other track's
fn loss_warnings(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<Warning> {
    let context = PlanContext {
        sources: vec![probe.clone()],
        files: files(),
        ..PlanContext::default()
    };
    let mut all = warnings(spec, &context);
    all.retain(|warning| {
        matches!(
            warning,
            Warning::IptPictureLosesDolbyVision { .. } | Warning::DynamicMetadataLost { .. }
        )
    });

    all
}

/// `target` on the track's own RPUs. `Keep` zeroes the active area, so the
/// pass has an edit to make
fn own(target: DvTarget) -> DolbyVision {
    DolbyVision {
        target,
        active_area: (target == DvTarget::Keep).then_some(ActiveArea::Crop),
        ..DolbyVision::default()
    }
}

/// Every Dolby Vision intent that writes RPUs of another profile than 5,
/// with the profile of those RPUs
fn foreign_rpus() -> Vec<(DolbyVision, u8)> {
    let conversions = [
        (DvTarget::Profile81, 8),
        (DvTarget::Profile81Mapped, 8),
        (DvTarget::Profile84, 8),
        (DvTarget::Mel, 7),
    ];
    let from = |source| DolbyVision {
        source,
        ..DolbyVision::default()
    };
    let generated = [
        RpuSource::File(RPU_FILE.into()),
        RpuSource::Hdr10Plus {
            peak: PeakSource::default(),
            file: Some("in.hdr10plus.json".into()),
        },
        RpuSource::MeasuredHdr10Plus {
            peak: PeakSource::MEASUREMENT_DEFAULT,
        },
    ];

    (conversions.into_iter())
        .map(|(target, rpus)| (own(target), rpus))
        .chain(generated.into_iter().map(|source| (from(source), 8)))
        .collect()
}

#[test]
fn an_ipt_picture_takes_no_rpus_of_another_profile_in_a_stream_the_job_writes() {
    for (probe, routes, picture) in ipt_sources() {
        for &route in routes {
            for (dolby_vision, rpus) in foreign_rpus() {
                let spec = on_route(&probe, route, dolby_vision.clone());
                let refusal = SpecError::IptPictureNeedsProfile5 {
                    track: VIDEO,
                    picture,
                    rpus,
                };
                let errors = validated(&spec, &probe).err().unwrap_or_default();
                assert!(
                    errors.contains(&refusal),
                    "{picture} {route:?} {dolby_vision:?}: {errors:?}"
                );
            }

            // its own RPUs kept, into either codec, and removed
            for target in [DvTarget::Keep, DvTarget::Removed] {
                let spec = on_route(&probe, route, own(target));
                assert_eq!(
                    validated(&spec, &probe),
                    Ok(()),
                    "{picture} {route:?} {target}"
                );
            }
        }
    }
}

#[test]
fn an_ipt_pictures_rpus_converted_go_into_an_rpu_file_written_alone() {
    for (probe, _, picture) in ipt_sources() {
        let converted = VideoIntents {
            dolby_vision: Some(own(DvTarget::Profile81)),
            ..VideoIntents::default()
        };
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.transforms.push(TrackTransform {
            track: VIDEO,
            intents: Intents::Video(converted),
        });
        spec.extracts.push(Extraction::rpu(VIDEO, "out.rpu.bin"));
        assert_eq!(validated(&spec, &probe), Ok(()), "{:?}", probe.container);

        // the file beside a stream that keeps the picture is refused
        spec.extracts.push(Extraction::track(VIDEO, "out.video"));
        let refusal = SpecError::IptPictureNeedsProfile5 {
            track: VIDEO,
            picture,
            rpus: 8,
        };
        let errors = validated(&spec, &probe).err().unwrap_or_default();
        assert!(errors.contains(&refusal), "{picture}: {errors:?}");
    }

    // a remux that leaves the track out writes its RPU file alone
    let probe = p5_hevc();
    let mut spec = on_route(&probe, Route::Kept, own(DvTarget::Profile81));
    spec.select_tracks(&[AUDIO]).unwrap();
    spec.extracts.push(Extraction::rpu(VIDEO, "out.rpu.bin"));
    assert_eq!(validated(&spec, &probe), Ok(()));
}

#[test]
fn a_measurement_of_an_ipt_picture_is_refused_as_ipt_whatever_its_transfer() {
    // the P5 track declares no transfer, as real P5 tracks do
    for (probe, _, picture) in ipt_sources() {
        let measured = VideoIntents {
            hdr10plus: Some(Hdr10Plus::Measured),
            ..VideoIntents::default()
        };
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.transforms.push(TrackTransform {
            track: VIDEO,
            intents: Intents::Video(measured),
        });
        spec.extracts
            .push(Extraction::hdr10plus(VIDEO, "out.hdr10plus.json"));
        let refusal = SpecError::MeasureBlocked {
            track: VIDEO,
            blocker: MeasureBlocker::IptPicture(picture),
        };
        assert_eq!(validated(&spec, &probe), Err(vec![refusal]), "{picture}");
    }
}

#[test]
fn the_rpus_of_an_ipt_picture_converted_take_the_name_of_the_target() {
    // this P10.0 picture declares no colour, as a P5 one does
    let p10_0 = ipt_source(DvProfile::P10 { compat_id: 0 }, |video| {
        as_av1_track(video);
        video.color = ColorInfo::default();
    });
    let named = |probe: &MediaInfo, target: DvTarget, codec| {
        let video = probe.video(0).expect("track 0 is the video");
        let from = video.hdr.dolby_vision_profile().expect("a record");
        target.output_profile(from, Some(codec), video)
    };

    // an RPU file written alone holds no record whose id the colour would
    // give. Kept RPUs are recorded over the picture
    for (probe, codec, converted, kept) in [
        (
            p5_hevc(),
            VideoCodec::Hevc,
            DvProfile::P8 { compat_id: 1 },
            DvProfile::P5,
        ),
        (
            p10_0,
            VideoCodec::Av1,
            DvProfile::P10 { compat_id: 1 },
            DvProfile::P10 { compat_id: 0 },
        ),
    ] {
        assert_eq!(named(&probe, DvTarget::Profile81, codec), Some(converted));
        assert_eq!(named(&probe, DvTarget::Keep, codec), Some(kept));
    }
}

/// The Dolby Vision offer of track 0 of `probe`: its targets, and whether
/// it takes an RPU file, generates RPUs and measures the picture
fn offered(probe: &MediaInfo) -> (Vec<DvTarget>, bool, bool, bool) {
    let offer = offers(VIDEO, probe)
        .into_iter()
        .find_map(|offer| match offer {
            Offer::DolbyVision {
                targets,
                takes_rpu_file,
                generate,
                measurable,
            } => Some((targets, takes_rpu_file, generate, measurable)),
            _ => None,
        });

    offer.expect("the track is offered Dolby Vision")
}

#[test]
fn the_offers_leave_out_what_validation_refuses_in_a_written_stream() {
    let sources = [
        (p5_hevc(), &ROUTES_WITHOUT_AN_ENCODE[..]),
        (p10_0_av1(), &ROUTES_WITHOUT_AN_ENCODE[..]),
        (p10_0_ivf(), &IVF_ROUTES[..]),
    ];
    for (probe, routes) in sources {
        let video = probe.video(0).expect("track 0 is the video");
        let (offered, takes_rpu_file, generate, measurable) = offered(&probe);
        // no RPU file, generation or measurement brings RPUs of profile 5
        let sources = (takes_rpu_file, generate, measurable);
        assert_eq!(sources, (false, false, false));
        assert_eq!(offered, [DvTarget::Removed, DvTarget::Keep]);

        // each target the RPUs allow runs where it is offered. A converted
        // target still runs into an RPU file written alone
        let codec = VideoCodec::of(video);
        let none = HdrMetadataFiles::new();
        let allowed = targets(video, &RpuSource::Track, &none, codec);
        assert!(allowed.contains(&DvTarget::Profile81));
        for target in allowed {
            for &route in routes {
                let spec = on_route(&probe, route, own(target));
                let runs = validated(&spec, &probe).is_ok();
                assert_eq!(runs, offered.contains(&target), "{route:?} {target}");
            }
        }
    }
}

/// The job that encodes track 0 of `probe` to `codec` and keeps it, with
/// no Dolby Vision intent
fn encoded_alone(probe: &MediaInfo, codec: VideoCodec) -> RemuxSpec {
    let mut spec = on_route(probe, Route::Encoded(codec), own(DvTarget::Keep));
    let Some(Intents::Video(set)) = spec.transforms.first_mut().map(|t| &mut t.intents) else {
        unreachable!("the video's transform comes first");
    };
    set.dolby_vision = None;

    spec
}

#[test]
fn an_ipt_picture_written_without_its_dolby_vision_warns_once() {
    for (probe, routes, picture) in ipt_sources() {
        let lost = Warning::IptPictureLosesDolbyVision {
            track: VIDEO,
            picture,
        };
        for &route in routes {
            let removed = on_route(&probe, route, own(DvTarget::Removed));
            assert_eq!(
                loss_warnings(&removed, &probe),
                std::slice::from_ref(&lost),
                "{route:?}"
            );
            // the track's own RPUs kept, or replaced by a file of profile 5
            let kept = on_route(&probe, route, own(DvTarget::Keep));
            assert_eq!(loss_warnings(&kept, &probe), [], "{route:?}");
            let from_file = DolbyVision {
                source: RpuSource::File(P5_RPU_FILE.into()),
                ..DolbyVision::default()
            };
            let replaced = on_route(&probe, route, from_file);
            assert_eq!(loss_warnings(&replaced, &probe), [], "{route:?}");
        }
    }

    // an encode into WebM leaves the RPUs out without a removal. The IPT
    // picture's warning names that loss alone
    let probe = p10_0_av1();
    let lost = [Warning::IptPictureLosesDolbyVision {
        track: VIDEO,
        picture: DvProfile::P10 { compat_id: 0 },
    }];
    let mut encoded = encoded_alone(&probe, VideoCodec::Av1);
    assert_eq!(loss_warnings(&encoded, &probe), []);
    encoded.destination = Destination::new_file("out.webm");
    assert_eq!(loss_warnings(&encoded, &probe), lost);

    // a copy into WebM would keep the RPUs in the frames, without the record
    // a player needs to apply them
    let mut copied = RemuxSpec::keeping_all(&probe, "in.mkv", "out.webm");
    copied.tracks.retain(|t| t.track_ref() == VIDEO);
    let in_webm = SpecError::DolbyVisionInWebm { track: VIDEO };
    assert_eq!(validated(&copied, &probe), Err(vec![in_webm]));

    // nothing reads the RPUs of an MP4 file into an encode
    let mut mp4 = p5_hevc();
    mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let lost = Warning::IptPictureLosesDolbyVision {
        track: VIDEO,
        picture: DvProfile::P5,
    };
    let encoded = encoded_alone(&mp4, VideoCodec::Hevc);
    assert_eq!(loss_warnings(&encoded, &mp4), [lost]);
}
