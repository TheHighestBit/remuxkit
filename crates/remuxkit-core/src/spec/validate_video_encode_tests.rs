use std::slice::from_ref;

use crate::plan::PlanContext;
use crate::probe::{
    BitstreamInfo, ContainerCrop, Enhancement, HdrMetadataFile, MediaInfo, RpuInfo, Track,
    VideoTrack,
};
use crate::spec::{
    ActiveArea, Destination, DolbyVision, DvTarget, ExtractRef, Extraction, FelUse, Hdr10Plus,
    HdrMetadataFiles, Intents, NvencPreset, PictureCrop, Preset, RemuxSpec, RpuSource, ScaleToFit,
    SpecError, TrackRef, TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
    X265Preset,
};
use crate::testing::{audio, brighter_fel, dolby_vision_7, hdr10, matroska_info, plan_context};

const VIDEO: TrackRef = TrackRef::input(0);

const MP4: &str = "mov,mp4,m4a,3gp,3g2,mj2";

/// A Matroska file whose track 0 is `video` as 3840 by 2160 pixels at 10
/// bits, and whose track 1 is audio. `edit` changes the video track
fn matroska(video: Track, edit: impl Fn(&mut VideoTrack)) -> MediaInfo {
    let mut probe = matroska_info(vec![video, audio(1)]);
    let Track::Video(video) = &mut probe.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    (video.width, video.height) = (3840, 2160);
    video.pix_fmt = Some("yuv420p10le".to_owned());
    edit(video);

    probe
}

/// `matroska` with a PQ picture and no dynamic metadata
fn pq() -> MediaInfo {
    matroska(hdr10(0), |_| {})
}

/// `matroska` with a profile 7 FEL picture
fn profile_7() -> MediaInfo {
    matroska(dolby_vision_7(0), |video| {
        video.color.transfer = Some("smpte2084".to_owned());
    })
}

fn in_mp4(mut probe: MediaInfo) -> MediaInfo {
    probe.container.format = Some(MP4.to_owned());
    probe
}

fn x265(crf: u8) -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Cpu,
        quality: crf,
        preset: Some(Preset::X265(X265Preset::Slow)),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    }
}

fn svt_av1(crf: u8) -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Av1,
        encoder: VideoEncoder::Cpu,
        quality: crf,
        preset: Some(Preset::SvtAv1(4)),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    }
}

fn nvenc(cq: u8) -> VideoEncode {
    VideoEncode {
        encoder: VideoEncoder::Nvenc,
        quality: cq,
        preset: Some(Preset::Nvenc(NvencPreset::P7)),
        ..x265(18)
    }
}

fn vulkan(qp: u8) -> VideoEncode {
    VideoEncode {
        encoder: VideoEncoder::Vulkan,
        quality: qp,
        preset: None,
        ..x265(18)
    }
}

fn qsv(codec: VideoCodec, icq: u8) -> VideoEncode {
    VideoEncode {
        codec,
        encoder: VideoEncoder::Qsv,
        quality: icq,
        preset: None,
        ..x265(18)
    }
}

/// The set that asks for `encode` alone
fn encoded(encode: VideoEncode) -> VideoIntents {
    VideoIntents {
        encode: Some(encode),
        ..VideoIntents::default()
    }
}

/// The set that asks for `encode` and a Dolby Vision pass to `target`
fn encoded_to(encode: VideoEncode, target: DvTarget) -> VideoIntents {
    VideoIntents {
        dolby_vision: Some(DolbyVision {
            target,
            ..DolbyVision::default()
        }),
        ..encoded(encode)
    }
}

/// The spec that keeps every track of `probe` and gives its video `set`
fn keeping(probe: &MediaInfo, set: VideoIntents) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
    spec.transforms.push(TrackTransform {
        track: VIDEO,
        intents: Intents::Video(set),
    });

    spec
}

/// The errors validate reports when every track of `probe` is kept and
/// its video is given `set`. Empty for a valid spec
fn refused(probe: &MediaInfo, set: VideoIntents) -> Vec<SpecError> {
    let checked = keeping(probe, set).validate(&plan_context(probe));
    checked.err().unwrap_or_default()
}

#[test]
fn a_video_track_of_a_matroska_or_an_mp4_file_takes_an_encode() {
    for encode in [x265(18), svt_av1(25)] {
        assert_eq!(refused(&pq(), encoded(encode)), []);
        assert_eq!(refused(&in_mp4(pq()), encoded(encode)), []);
    }
}

#[test]
fn a_video_is_encoded_only_from_a_matroska_or_an_mp4_file() {
    let from = |format: &str| {
        let mut probe = pq();
        probe.container.format = Some(format.to_owned());
        refused(&probe, encoded(x265(18)))
    };
    let error = SpecError::EncodeVideoContainer { track: VIDEO };

    assert_eq!(from("avi"), from_ref(&error));
    assert_eq!(from("mpegts"), from_ref(&error));
    assert_eq!(
        from("hevc"),
        from_ref(&error),
        "a bare stream has no timestamps"
    );
    assert_eq!(
        error.to_string(),
        "track 0 cannot be encoded: a video track is encoded only from a Matroska or an MP4 file"
    );
}

#[test]
fn a_picture_the_container_turns_is_not_encoded() {
    let turned = matroska(hdr10(0), |video| video.turned_by_container = true);
    let error = SpecError::EncodeTurnedPicture { track: VIDEO };

    assert_eq!(refused(&turned, encoded(x265(18))), from_ref(&error));
    assert_eq!(refused(&turned, encoded(svt_av1(30))), from_ref(&error));
    assert_eq!(
        error.to_string(),
        "track 0 is rotated or flipped by its container, and an encode does not keep that"
    );
}

#[test]
fn an_interlaced_track_is_not_encoded() {
    let interlaced = matroska(hdr10(0), |video| {
        video.bitstream = Some(BitstreamInfo {
            interlaced: true,
            ..BitstreamInfo::default()
        });
    });
    let error = SpecError::EncodeInterlaced { track: VIDEO };

    assert_eq!(refused(&interlaced, encoded(x265(18))), from_ref(&error));
    assert_eq!(
        error.to_string(),
        "track 0 is interlaced, and an encode does not deinterlace it"
    );
}

#[test]
fn an_encoder_takes_only_a_picture_it_does_not_convert() {
    let with = |pix_fmt: Option<&str>, encode: VideoEncode| {
        let probe = matroska(hdr10(0), |video| video.pix_fmt = pix_fmt.map(str::to_owned));
        refused(&probe, encoded(encode))
    };
    let error = |codec, pix_fmt: &str| SpecError::EncodePixelFormat {
        track: VIDEO,
        encoder: VideoEncoder::Cpu,
        codec,
        pix_fmt: pix_fmt.to_owned(),
    };

    let deep_422 = error(VideoCodec::Av1, "yuv422p10le");
    assert_eq!(with(Some("yuv422p10le"), svt_av1(25)), from_ref(&deep_422));
    assert_eq!(with(Some("yuv422p10le"), x265(18)), []);
    let rgb = error(VideoCodec::Hevc, "gbrp");
    assert_eq!(
        with(Some("gbrp"), x265(18)),
        [rgb],
        "an RGB picture is not YUV"
    );

    // a full-range picture, and one the probe could not name
    for encode in [x265(18), svt_av1(25)] {
        assert_eq!(with(Some("yuvj420p"), encode), []);
        assert_eq!(with(None, encode), []);
    }
    assert_eq!(
        deep_422.to_string(),
        "track 0 is yuv422p10le, a picture SVT-AV1 does not take"
    );
}

#[test]
fn a_crf_is_one_the_encoder_takes() {
    let error = |codec, quality| SpecError::EncodeQuality {
        track: VIDEO,
        encoder: VideoEncoder::Cpu,
        codec,
        quality,
    };

    assert_eq!(refused(&pq(), encoded(x265(0))), []);
    assert_eq!(refused(&pq(), encoded(x265(51))), []);
    let over = error(VideoCodec::Hevc, 52);
    assert_eq!(refused(&pq(), encoded(x265(52))), from_ref(&over));
    assert_eq!(refused(&pq(), encoded(svt_av1(63))), []);
    for crf in [0, 64] {
        let outside = [error(VideoCodec::Av1, crf)];
        assert_eq!(refused(&pq(), encoded(svt_av1(crf))), outside);
    }

    assert_eq!(
        over.to_string(),
        "track 0: x265 encodes at a CRF of 0 to 51, not 52"
    );
}

#[test]
fn a_preset_is_one_of_its_encoders_own() {
    let with = |encode: VideoEncode, preset| {
        let with_preset = VideoEncode {
            preset: Some(preset),
            ..encode
        };
        refused(&pq(), encoded(with_preset))
    };
    let error = |codec, preset| SpecError::EncodePreset {
        track: VIDEO,
        encoder: VideoEncoder::Cpu,
        codec,
        preset,
    };
    let (slow, six) = (Preset::X265(X265Preset::Slow), Preset::SvtAv1(6));

    let number = error(VideoCodec::Hevc, Some(six));
    assert_eq!(with(x265(18), six), from_ref(&number));
    let name = error(VideoCodec::Av1, Some(slow));
    assert_eq!(with(svt_av1(25), slow), from_ref(&name));
    let past_the_fastest = Preset::SvtAv1(14);
    assert_eq!(
        with(svt_av1(25), past_the_fastest),
        [error(VideoCodec::Av1, Some(past_the_fastest))]
    );
    assert_eq!(with(svt_av1(25), Preset::SvtAv1(13)), []);
    // a CPU encoder has presets, so an encode names one
    let no_preset = VideoEncode {
        preset: None,
        ..x265(18)
    };
    assert_eq!(
        refused(&pq(), encoded(no_preset)),
        [error(VideoCodec::Hevc, None)]
    );

    assert_eq!(number.to_string(), "track 0: x265 has no preset 6");
    assert_eq!(name.to_string(), "track 0: SVT-AV1 has no preset slow");
}

#[test]
fn svt_av1_alone_takes_a_level_of_parallelism_from_1_to_6() {
    let at = |encode: VideoEncode, level| {
        let with_level = VideoEncode {
            parallelism: Some(level),
            ..encode
        };
        refused(&pq(), encoded(with_level))
    };
    let error = |encoder, codec, level| SpecError::EncodeParallelism {
        track: VIDEO,
        encoder,
        codec,
        level,
    };

    assert_eq!(at(svt_av1(25), 1), []);
    assert_eq!(at(svt_av1(25), 6), []);
    let past = error(VideoEncoder::Cpu, VideoCodec::Av1, 7);
    assert_eq!(at(svt_av1(25), 7), from_ref(&past));
    assert_eq!(
        at(svt_av1(25), 0),
        [error(VideoEncoder::Cpu, VideoCodec::Av1, 0)]
    );
    // x265 and the GPU encoders take none
    let on_x265 = error(VideoEncoder::Cpu, VideoCodec::Hevc, 3);
    assert_eq!(at(x265(18), 3), from_ref(&on_x265));
    assert_eq!(
        at(nvenc(22), 3),
        [error(VideoEncoder::Nvenc, VideoCodec::Hevc, 3)]
    );

    assert_eq!(
        past.to_string(),
        "track 0: SVT-AV1 has no level of parallelism 7. Its levels go from 1 to 6"
    );
    assert_eq!(
        on_x265.to_string(),
        "track 0: x265 takes no level of parallelism. SVT-AV1 alone does"
    );
}

#[test]
fn a_crop_has_even_offsets_that_leave_a_picture() {
    let cropped = |probe: &MediaInfo, left, right, top, bottom| {
        let crop = PictureCrop {
            left,
            right,
            top,
            bottom,
        };
        let encode = VideoEncode {
            crop: Some(crop),
            ..x265(18)
        };
        refused(probe, encoded(encode))
    };
    let uhd = pq();

    assert_eq!(cropped(&uhd, 0, 0, 276, 276), []);
    let odd = SpecError::CropNotEven { track: VIDEO };
    assert_eq!(cropped(&uhd, 0, 0, 277, 276), from_ref(&odd));
    assert_eq!(cropped(&uhd, 1, 1, 0, 0), from_ref(&odd));

    let exceeds = SpecError::CropExceedsFrame { track: VIDEO };
    assert_eq!(cropped(&uhd, 0, 0, 1080, 1080), from_ref(&exceeds));
    assert_eq!(cropped(&uhd, 1920, 1920, 0, 0), from_ref(&exceeds));
    assert_eq!(cropped(&uhd, 0, 0, 1072, 1072), []);

    // the offsets count in the picture the container shows
    let letterboxed = matroska(hdr10(0), |video| {
        video.cropping = Some(ContainerCrop {
            left: 0,
            right: 0,
            top: 280,
            bottom: 280,
        });
    });
    assert_eq!(cropped(&letterboxed, 0, 0, 800, 800), from_ref(&exceeds));

    assert_eq!(
        odd.to_string(),
        "track 0: each crop offset must be an even number"
    );
    assert_eq!(
        exceeds.to_string(),
        "track 0: the crop offsets leave no picture"
    );
}

#[test]
fn x265_takes_no_odd_side_and_no_side_under_16_pixels() {
    let sized = |width, height, pix_fmt: &str| {
        matroska(hdr10(0), |video| {
            (video.width, video.height) = (width, height);
            video.pix_fmt = Some(pix_fmt.to_owned());
        })
    };
    let refuses = |width, height| SpecError::EncodePictureSize {
        track: VIDEO,
        encoder: VideoEncoder::Cpu,
        codec: VideoCodec::Hevc,
        width,
        height,
    };

    let odd = sized(853, 479, "yuv420p10le");
    assert_eq!(refused(&odd, encoded(x265(18))), [refuses(853, 479)]);
    assert_eq!(refused(&odd, encoded(svt_av1(30))), []);
    // a 4:2:2 picture halves its chroma's width alone
    let odd_height = sized(852, 479, "yuv422p10le");
    assert_eq!(refused(&odd_height, encoded(x265(18))), []);
    let odd_width = sized(853, 478, "yuv422p10le");
    assert_eq!(refused(&odd_width, encoded(x265(18))), [refuses(853, 478)]);

    let four_rows = VideoEncode {
        crop: Some(PictureCrop {
            left: 0,
            right: 0,
            top: 1078,
            bottom: 1078,
        }),
        ..x265(18)
    };
    assert_eq!(refused(&pq(), encoded(four_rows)), [refuses(3840, 4)]);
    assert_eq!(
        refuses(3840, 4).to_string(),
        "track 0 would be encoded at 3840×4, a size x265 does not take"
    );
}

#[test]
fn a_container_crop_of_an_odd_number_of_pixels_is_not_encoded() {
    let cropped = |top: u32| {
        matroska(hdr10(0), |video| {
            video.cropping = Some(ContainerCrop {
                left: 0,
                right: 0,
                top,
                bottom: 0,
            });
        })
    };
    let error = SpecError::EncodeOddContainerCrop { track: VIDEO };

    // ffmpeg cuts 0 rows for the 1 the container names, so the size
    // counted here is one the encoder never sees
    let found = refused(&cropped(1), encoded(svt_av1(30)));
    assert_eq!(found, from_ref(&error));
    assert!(refused(&cropped(1), encoded(x265(18))).contains(&error));
    assert_eq!(refused(&cropped(2), encoded(x265(18))), []);
    assert_eq!(
        error.to_string(),
        "track 0 has a container crop of an odd number of pixels, which an encode rounds"
    );
}

#[test]
fn an_hevc_encode_is_not_kept_in_a_webm_file() {
    let into_webm = |set: VideoIntents| {
        let probe = pq();
        let mut spec = keeping(&probe, set);
        spec.destination = Destination::new_file("out.webm");
        spec.validate(&plan_context(&probe))
            .err()
            .unwrap_or_default()
    };
    let error = SpecError::EncodeHevcInWebm { track: VIDEO };

    assert!(into_webm(encoded(x265(18))).contains(&error));
    assert!(!into_webm(encoded(svt_av1(30))).contains(&error));
    assert_eq!(
        error.to_string(),
        "track 0 is encoded to HEVC, which a WebM file does not hold"
    );
}

#[test]
fn a_scale_makes_the_cropped_picture_smaller() {
    let scaled = |crop: Option<PictureCrop>, width, height| {
        let encode = VideoEncode {
            crop,
            scale: Some(ScaleToFit { width, height }),
            ..x265(18)
        };
        refused(&pq(), encoded(encode))
    };
    let error = SpecError::ScaleNotSmaller { track: VIDEO };

    assert_eq!(scaled(None, 1920, 1080), []);
    assert_eq!(scaled(None, 3840, 2160), from_ref(&error));
    assert_eq!(scaled(None, 4096, 2304), from_ref(&error));
    // the width still has to shrink
    assert_eq!(scaled(None, 1920, 2160), []);

    // cropped to 1920 by 1080, the picture already fits the size
    let sides = PictureCrop {
        left: 960,
        right: 960,
        top: 540,
        bottom: 540,
    };
    assert_eq!(scaled(Some(sides), 1920, 1080), from_ref(&error));

    assert_eq!(
        error.to_string(),
        "track 0: the picture already fits the size it is scaled down to"
    );
}

#[test]
fn an_hevc_encode_of_a_profile_7_track_needs_a_target_without_the_layer() {
    let p7 = profile_7();
    let error = SpecError::EncodeDropsEnhancementLayer { track: VIDEO };

    assert_eq!(refused(&p7, encoded(x265(18))), from_ref(&error));
    assert_eq!(
        refused(&p7, encoded_to(x265(18), DvTarget::Mel)),
        from_ref(&error)
    );
    // the RPUs kept as they are, with an edit
    let mut kept = encoded_to(x265(18), DvTarget::Keep);
    kept.dolby_vision.as_mut().unwrap().active_area = Some(ActiveArea::Crop);
    assert_eq!(refused(&p7, kept), from_ref(&error));

    for target in [DvTarget::Profile81, DvTarget::Removed] {
        assert_eq!(refused(&p7, encoded_to(x265(18), target)), [], "{target}");
    }

    // nothing is carried into AV1 or out of an MP4 file, so no RPU is
    // left to name the layer
    assert_eq!(refused(&p7, encoded(svt_av1(25))), []);
    assert_eq!(refused(&in_mp4(profile_7()), encoded(x265(18))), []);

    assert_eq!(
        error.to_string(),
        "track 0 is encoded, which drops its enhancement layer: convert its Dolby Vision to 8.1 or remove it"
    );
}

#[test]
fn an_rpu_file_on_an_encoded_profile_7_track_names_no_layer() {
    let p7 = profile_7();
    let rpus = HdrMetadataFile::Rpu {
        count: 100,
        first: RpuInfo {
            profile: 8,
            enhancement: None,
            dm_version: 2,
            active_area: None,
            level6: None,
            mapped: false,
            el_units: false,
            rpus_in_access_unit: 1,
        },
    };
    let from_file = VideoIntents {
        dolby_vision: Some(DolbyVision {
            source: RpuSource::File("other.rpu.bin".into()),
            ..DolbyVision::default()
        }),
        ..encoded(x265(18))
    };
    let context = PlanContext {
        sources: vec![p7.clone()],
        files: HdrMetadataFiles::from([("other.rpu.bin".into(), Ok(rpus))]),
    };

    assert_eq!(keeping(&p7, from_file).validate(&context), Ok(()));
}

/// `matroska` with `testing::brighter_fel` on a PQ picture, which an HEVC
/// encode bakes by default
fn baked_by_default() -> MediaInfo {
    matroska(brighter_fel(0), |video| {
        video.color.transfer = Some("smpte2084".to_owned());
    })
}

/// `encode` with `fel` chosen
fn choosing(encode: VideoEncode, fel: FelUse) -> VideoEncode {
    VideoEncode {
        fel: Some(fel),
        ..encode
    }
}

#[test]
fn a_bake_writes_the_tracks_rpus_at_8_1_or_none() {
    let fel = baked_by_default();
    for target in [DvTarget::Profile81, DvTarget::Removed] {
        assert_eq!(refused(&fel, encoded_to(x265(18), target)), [], "{target}");
    }

    // RPUs left at profile 7 name a layer the bake leaves out, and a
    // mapping would map the baked picture again
    let error = SpecError::BakeDolbyVisionTarget { track: VIDEO };
    assert_eq!(refused(&fel, encoded(x265(18))), from_ref(&error));
    for target in [DvTarget::Mel, DvTarget::Profile81Mapped] {
        let set = encoded_to(x265(18), target);
        assert_eq!(refused(&fel, set), from_ref(&error), "{target}");
    }

    // an encode of the base layer alone drops the enhancement layer
    let base_layer = choosing(x265(18), FelUse::BaseLayer);
    assert_eq!(
        refused(&fel, encoded(base_layer)),
        [SpecError::EncodeDropsEnhancementLayer { track: VIDEO }]
    );
    let set = encoded_to(base_layer, DvTarget::Profile81Mapped);
    assert_eq!(refused(&fel, set), []);

    assert_eq!(
        error.to_string(),
        "track 0 bakes its FEL into one layer: convert its Dolby Vision to 8.1 or remove it"
    );
}

#[test]
fn a_bake_composes_by_the_tracks_own_rpus() {
    let fel = baked_by_default();
    let rpus = HdrMetadataFile::Rpu {
        count: 100,
        first: RpuInfo {
            profile: 7,
            enhancement: Some(Enhancement::Fel),
            dm_version: 2,
            active_area: None,
            level6: None,
            mapped: true,
            el_units: false,
            rpus_in_access_unit: 1,
        },
    };
    let from_file = |encode| VideoIntents {
        dolby_vision: Some(DolbyVision {
            source: RpuSource::File("other.rpu.bin".into()),
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        }),
        ..encoded(encode)
    };
    let context = PlanContext {
        sources: vec![fel.clone()],
        files: HdrMetadataFiles::from([("other.rpu.bin".into(), Ok(rpus))]),
    };
    let checked = |encode| keeping(&fel, from_file(encode)).validate(&context);
    let error = SpecError::BakeForeignRpus { track: VIDEO };

    assert_eq!(checked(x265(18)), Err(vec![error.clone()]));
    assert_eq!(checked(choosing(x265(18), FelUse::BaseLayer)), Ok(()));
    assert_eq!(
        error.to_string(),
        "track 0 bakes its FEL, which needs the track's own RPUs, not RPUs from a file or generated ones"
    );
}

#[test]
fn a_bake_needs_both_layers_in_the_frames_and_an_hevc_encode() {
    // the fixture's RPU alone, with no enhancement layer beside it
    let composed = choosing(x265(18), FelUse::Composed);
    let set = encoded_to(composed, DvTarget::Profile81);
    let error = SpecError::BakeWithoutLayers { track: VIDEO };
    assert_eq!(refused(&profile_7(), set), from_ref(&error));
    let from_mp4 = refused(&in_mp4(baked_by_default()), encoded(composed));
    assert_eq!(from_mp4, from_ref(&error));
    assert_eq!(
        error.to_string(),
        "track 0 bakes its FEL, and a bake reads both layers only out of the frames of a profile 7 HEVC track in a Matroska file"
    );

    // AV1 is baked only when asked to, and then refused
    assert_eq!(refused(&baked_by_default(), encoded(svt_av1(25))), []);
    let av1 = choosing(svt_av1(25), FelUse::Composed);
    let error = SpecError::BakeCodec {
        track: VIDEO,
        codec: VideoCodec::Av1,
    };
    assert_eq!(refused(&baked_by_default(), encoded(av1)), from_ref(&error));
    assert_eq!(
        error.to_string(),
        "track 0 bakes its FEL into AV1, and only an HEVC encode takes a bake"
    );
}

#[test]
fn an_encode_does_not_drop_rpus_the_probe_could_not_read() {
    // the frames show RPUs, and the probe read none of them
    let unread = matroska(hdr10(0), |video| {
        video.bitstream = Some(BitstreamInfo {
            dv_rpu: true,
            ..BitstreamInfo::default()
        });
    });
    let error = SpecError::DolbyVisionRpuUnread { track: VIDEO };

    assert_eq!(refused(&unread, encoded(x265(18))), from_ref(&error));
    assert_eq!(
        refused(&unread, encoded_to(x265(18), DvTarget::Profile81)),
        from_ref(&error)
    );
    // removing them reads none, and neither does AV1, which carries none
    assert_eq!(
        refused(&unread, encoded_to(x265(18), DvTarget::Removed)),
        []
    );
    assert_eq!(refused(&unread, encoded(svt_av1(30))), []);
}

#[test]
fn an_av1_encode_takes_no_dolby_vision_or_hdr10plus_intent() {
    let error = SpecError::EncodeCannotCarry {
        track: VIDEO,
        codec: VideoCodec::Av1,
    };
    let p7 = profile_7();

    for target in [DvTarget::Profile81, DvTarget::Removed] {
        let set = encoded_to(svt_av1(25), target);
        assert_eq!(refused(&p7, set), from_ref(&error), "{target}");
    }
    let dropped = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..encoded(svt_av1(25))
    };
    assert_eq!(refused(&pq(), dropped), from_ref(&error));

    assert_eq!(
        error.to_string(),
        "track 0 is encoded to AV1, and nothing writes Dolby Vision or HDR10+ into AV1"
    );
}

#[test]
fn an_mp4_track_takes_an_encode_and_no_dolby_vision_intent() {
    let mp4 = in_mp4(profile_7());
    assert_eq!(refused(&mp4, encoded(x265(18))), []);

    let converted = encoded_to(x265(18), DvTarget::Profile81);
    let error = SpecError::TransformNotMatroska { track: VIDEO };
    assert_eq!(refused(&mp4, converted), from_ref(&error));
    assert_eq!(
        error.to_string(),
        "track 0: Dolby Vision and HDR10+ are read and written only in a Matroska file or a bare HEVC stream"
    );
}

#[test]
fn only_the_tracks_own_extraction_holds_an_encode_of_a_dropped_track() {
    let p7 = profile_7();
    let dropped = |extractions: Vec<Extraction>| {
        let mut spec = keeping(&p7, encoded_to(x265(18), DvTarget::Profile81));
        spec.select_tracks(&[TrackRef::input(1)]).unwrap();
        spec.extracts = extractions;
        spec.validate(&plan_context(&p7))
    };
    let unused = Err(vec![SpecError::TransformUnused { track: VIDEO }]);

    assert_eq!(dropped(Vec::new()), unused);
    // an RPU file alone is not worth a whole encode
    assert_eq!(dropped(vec![Extraction::rpu(VIDEO, "in.rpu.bin")]), unused);
    let track = Extraction::track(VIDEO, "in.hevc");
    assert_eq!(dropped(vec![track.clone()]), Ok(()));
    assert_eq!(
        dropped(vec![track, Extraction::rpu(VIDEO, "in.rpu.bin")]),
        Ok(())
    );
}

#[test]
fn an_extracted_av1_file_holds_square_pixels_only() {
    let anamorphic = matroska(hdr10(0), |video| {
        video.sample_aspect = Some(crate::probe::Rational { num: 4, den: 3 });
    });
    let extracting = |probe: &MediaInfo, encode: VideoEncode, name: &str| {
        let mut spec = keeping(probe, encoded(encode));
        spec.extracts = vec![Extraction::track(VIDEO, name)];
        spec.validate(&plan_context(probe))
            .err()
            .unwrap_or_default()
    };
    let error = SpecError::ExtractedAv1PixelShape { track: VIDEO };

    let found = extracting(&anamorphic, svt_av1(30), "in.ivf");
    assert_eq!(found, from_ref(&error));
    // HEVC writes the shape into its stream, and the container holds it
    // for a kept AV1 track
    assert_eq!(extracting(&anamorphic, x265(18), "in.hevc"), []);
    assert_eq!(refused(&anamorphic, encoded(svt_av1(30))), []);
    assert_eq!(extracting(&pq(), svt_av1(30), "in.ivf"), []);
    assert_eq!(
        error.to_string(),
        "track 0 has pixels that are not square, and an extracted AV1 file does not keep their shape"
    );
}

#[test]
fn an_av1_encode_has_no_rpus_and_no_hdr10plus_to_extract() {
    let source = matroska(dolby_vision_7(0), |video| {
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            ..BitstreamInfo::default()
        });
    });
    let extracted = |encode: VideoEncode| {
        let set = match encode.codec {
            VideoCodec::Hevc => encoded_to(encode, DvTarget::Profile81),
            VideoCodec::Av1 => encoded(encode),
        };
        let mut spec = keeping(&source, set);
        spec.extracts = vec![
            Extraction::rpu(VIDEO, "in.rpu.bin"),
            Extraction::hdr10plus(VIDEO, "in.json"),
        ];
        spec.validate(&plan_context(&source))
    };
    let nothing = |subject| SpecError::NothingToExtract { subject };

    assert_eq!(extracted(x265(18)), Ok(()));
    assert_eq!(
        extracted(svt_av1(25)),
        Err(vec![
            nothing(ExtractRef::Rpu(VIDEO)),
            nothing(ExtractRef::Hdr10Plus(VIDEO)),
        ])
    );
}

#[test]
fn a_track_with_encoded_frames_is_encoded_unless_the_pass_reads_it() {
    let compressed = |video: Track| {
        let mut probe = matroska(video, |_| {});
        let common = probe.tracks[0].common_mut().unwrap();
        common.content_encoding_algorithms = Some("3".to_owned());
        probe
    };
    let error = SpecError::EncodedFrames { track: VIDEO };

    // ffmpeg decodes the frames of a track without dynamic metadata
    assert_eq!(refused(&compressed(hdr10(0)), encoded(x265(18))), []);
    // the pass reads the frames of a track whose RPUs it carries
    let p7 = compressed(dolby_vision_7(0));
    let carried = encoded_to(x265(18), DvTarget::Profile81);
    assert_eq!(refused(&p7, carried), [error]);
    assert_eq!(refused(&p7, encoded(svt_av1(25))), []);
}

#[test]
fn the_active_area_of_an_encoded_track_lies_in_the_encoded_picture() {
    let p7 = profile_7();
    let with_area = |encode: Option<VideoEncode>, top, bottom| {
        let area = ActiveArea::Offsets {
            left: 0,
            right: 0,
            top,
            bottom,
        };
        let mut set = encoded_to(x265(18), DvTarget::Profile81);
        set.dolby_vision.as_mut().unwrap().active_area = Some(area);
        set.encode = encode;
        refused(&p7, set)
    };
    let letterbox = PictureCrop {
        left: 0,
        right: 0,
        top: 276,
        bottom: 276,
    };
    let cropped = VideoEncode {
        crop: Some(letterbox),
        ..x265(18)
    };
    let error = SpecError::ActiveAreaExceedsFrame { track: VIDEO };

    // 1700 rows fit in the source's 2160, and not in the encode's 1608
    assert_eq!(with_area(None, 850, 850), []);
    assert_eq!(with_area(Some(x265(18)), 850, 850), []);
    assert_eq!(with_area(Some(cropped), 850, 850), [error]);
    assert_eq!(with_area(Some(cropped), 100, 100), []);
}

#[test]
fn in_place_an_encode_of_a_kept_track_asks_for_the_remux() {
    let probe = pq();
    let mut spec = keeping(&probe, encoded(x265(18)));
    spec.destination = Destination::InPlace;
    let needs_remux = SpecError::InPlaceNeedsRemux {
        change: "video #0 encode: hevc → hevc · crf 18 · slow".to_owned(),
    };
    assert_eq!(spec.validate(&plan_context(&probe)), Err(vec![needs_remux]));

    // the encode run writes the extraction beside the untouched container
    spec.extracts.push(Extraction::track(VIDEO, "in.hevc"));
    spec.tracks[1].forced = Some(true);
    assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
}

#[test]
fn a_gpu_encode_is_checked_on_its_encoders_own_scale_and_presets() {
    let nvenc_error = |preset| SpecError::EncodePreset {
        track: VIDEO,
        encoder: VideoEncoder::Nvenc,
        codec: VideoCodec::Hevc,
        preset,
    };
    let outside = SpecError::EncodeQuality {
        track: VIDEO,
        encoder: VideoEncoder::Nvenc,
        codec: VideoCodec::Hevc,
        quality: 60,
    };
    assert_eq!(refused(&pq(), encoded(nvenc(22))), []);
    assert_eq!(refused(&pq(), encoded(nvenc(60))), from_ref(&outside));
    let slow = Some(Preset::X265(X265Preset::Slow));
    let x265_preset = VideoEncode {
        preset: slow,
        ..nvenc(22)
    };
    assert_eq!(refused(&pq(), encoded(x265_preset)), [nvenc_error(slow)]);
    let no_preset = VideoEncode {
        preset: None,
        ..nvenc(22)
    };
    let missing = nvenc_error(None);
    assert_eq!(refused(&pq(), encoded(no_preset)), from_ref(&missing));

    // Vulkan has a QP and no presets
    assert_eq!(refused(&pq(), encoded(vulkan(16))), []);
    let vulkan_p7 = VideoEncode {
        preset: nvenc(22).preset,
        ..vulkan(16)
    };
    let foreign = SpecError::EncodePreset {
        track: VIDEO,
        encoder: VideoEncoder::Vulkan,
        codec: VideoCodec::Hevc,
        preset: vulkan_p7.preset,
    };
    assert_eq!(refused(&pq(), encoded(vulkan_p7)), from_ref(&foreign));

    // Vulkan has no AV1 encoder here
    let av1 = VideoEncode {
        codec: VideoCodec::Av1,
        ..vulkan(16)
    };
    let no_av1 = SpecError::EncodeEncoderCodec {
        track: VIDEO,
        encoder: VideoEncoder::Vulkan,
        codec: VideoCodec::Av1,
    };
    assert_eq!(refused(&pq(), encoded(av1)), from_ref(&no_av1));

    assert_eq!(
        outside.to_string(),
        "track 0: NVENC encodes at a CQ of 1 to 51, not 60"
    );
    assert_eq!(missing.to_string(), "track 0: NVENC needs a preset");
    assert_eq!(foreign.to_string(), "track 0: Vulkan has no preset p7");
    assert_eq!(
        no_av1.to_string(),
        "track 0: Vulkan does not encode AV1 here"
    );
}

#[test]
fn a_gpu_encode_takes_limited_range_4_2_0_up_to_8192_wide() {
    let picture = |edit: fn(&mut VideoTrack)| matroska(hdr10(0), edit);

    let deep_422 = picture(|video| video.pix_fmt = Some("yuv422p10le".to_owned()));
    let format = SpecError::EncodePixelFormat {
        track: VIDEO,
        encoder: VideoEncoder::Nvenc,
        codec: VideoCodec::Hevc,
        pix_fmt: "yuv422p10le".to_owned(),
    };
    assert_eq!(refused(&deep_422, encoded(nvenc(22))), from_ref(&format));
    let full_range = picture(|video| video.color.range = Some("pc".to_owned()));
    let full = SpecError::EncodeFullRange {
        track: VIDEO,
        encoder: VideoEncoder::Nvenc,
        codec: VideoCodec::Hevc,
    };
    assert_eq!(refused(&full_range, encoded(nvenc(22))), from_ref(&full));
    assert_eq!(refused(&full_range, encoded(x265(18))), []);
    let wide = picture(|video| video.width = 9000);
    let size = SpecError::EncodePictureSize {
        track: VIDEO,
        encoder: VideoEncoder::Nvenc,
        codec: VideoCodec::Hevc,
        width: 9000,
        height: 2160,
    };
    assert_eq!(refused(&wide, encoded(nvenc(22))), from_ref(&size));

    assert_eq!(
        format.to_string(),
        "track 0 is yuv422p10le, a picture NVENC does not take"
    );
    assert_eq!(
        full.to_string(),
        "track 0 is full range, a picture NVENC does not take"
    );
    assert_eq!(
        size.to_string(),
        "track 0 would be encoded at 9000×2160, a size NVENC does not take"
    );
}

#[test]
fn the_video_encodes_of_one_file_take_one_gpu_encoder_of_one_codec() {
    let mut probe = pq();
    probe.tracks.push(hdr10(2));
    let second = TrackRef::input(2);
    let both = |first: VideoEncode, other: VideoEncode| {
        let mut spec = keeping(&probe, encoded(first));
        spec.transforms.push(TrackTransform {
            track: second,
            intents: Intents::Video(encoded(other)),
        });
        spec.validate(&plan_context(&probe))
            .err()
            .unwrap_or_default()
    };
    let mixed = SpecError::EncodeEncodersMixed {
        tracks: vec![VIDEO, second],
    };

    assert_eq!(both(nvenc(22), vulkan(16)), from_ref(&mixed));
    assert_eq!(both(nvenc(22), nvenc(22)), []);
    assert_eq!(both(nvenc(22), x265(18)), []);
    assert_eq!(both(svt_av1(25), qsv(VideoCodec::Hevc, 20)), []);
    // one encoder of two codecs. Quick Sync's AV1 is offered on Windows
    // alone, and is refused too elsewhere
    let two_codecs = both(qsv(VideoCodec::Hevc, 20), qsv(VideoCodec::Av1, 18));
    if cfg!(windows) {
        assert_eq!(two_codecs, from_ref(&mixed));
    } else {
        assert!(two_codecs.contains(&mixed), "{two_codecs:?}");
    }
    assert_eq!(
        mixed.to_string(),
        "tracks 0, 2: one file's GPU encodes take one encoder and one codec"
    );
}

#[test]
fn a_gpu_encode_of_av1_carries_no_rpus_and_takes_no_bake() {
    // as on the CPU. Where Quick Sync's AV1 is not offered, that is refused
    // too
    let cannot_carry = SpecError::EncodeCannotCarry {
        track: VIDEO,
        codec: VideoCodec::Av1,
    };
    let set = encoded_to(qsv(VideoCodec::Av1, 18), DvTarget::Profile81);
    let carried = refused(&profile_7(), set);
    assert!(carried.contains(&cannot_carry), "{carried:?}");
    let baked = choosing(qsv(VideoCodec::Av1, 18), FelUse::Composed);
    let bake_codec = SpecError::BakeCodec {
        track: VIDEO,
        codec: VideoCodec::Av1,
    };
    let baking = refused(&baked_by_default(), encoded(baked));
    assert!(baking.contains(&bake_codec), "{baking:?}");
}

#[test]
fn quick_syncs_av1_is_checked_on_its_own_scale_on_windows() {
    let av1 = |icq| encoded(qsv(VideoCodec::Av1, icq));
    // Quick Sync's AV1 is offered on Windows alone
    if !cfg!(windows) {
        let not_offered = SpecError::EncodeEncoderCodec {
            track: VIDEO,
            encoder: VideoEncoder::Qsv,
            codec: VideoCodec::Av1,
        };
        assert_eq!(refused(&pq(), av1(18)), from_ref(&not_offered));
        return;
    }

    assert_eq!(refused(&pq(), av1(18)), []);
    assert_eq!(refused(&pq(), av1(51)), []);
    let outside = SpecError::EncodeQuality {
        track: VIDEO,
        encoder: VideoEncoder::Qsv,
        codec: VideoCodec::Av1,
        quality: 52,
    };
    assert_eq!(refused(&pq(), av1(52)), from_ref(&outside));
    assert_eq!(
        outside.to_string(),
        "track 0: Quick Sync encodes at an ICQ of 1 to 51, not 52"
    );
}
