use std::slice::from_ref;

use crate::encoder_parameters::{ParameterProblem, table_of};
use crate::plan::PlanContext;
use crate::probe::{
    BitstreamInfo, ContainerCrop, DvProfile, Enhancement, HdrFormat, HdrMetadataFile, MediaInfo,
    Mp4Answer, Mp4Facts, Mp4Refusal, RpuInfo, Track, TrackKind, VideoTrack,
};
use crate::spec::{
    ActiveArea, Destination, DolbyVision, DvTarget, EncoderParameters, EncoderSettings, Extraction,
    FelUse, Hdr10Plus, HdrMetadataFiles, Intents, KeptRpus, NvencPreset, Parameter, PeakSource,
    PictureCrop, Preset, RemuxSpec, RpuSource, ScaleToFit, SpecError, TrackRef, TrackSync,
    TrackTransform, VideoCodec, VideoEncode, VideoEncoder, VideoIntents, X265Preset,
    encode_allows_metadata_changes, worded_parameter_problems,
};
use crate::testing::{
    as_av1_track, audio, brighter_fel, dolby_vision_7, expert_encode, hdr10, matroska_info,
    mp4_bake_facts, mp4_bake_facts_behind_an_empty_edit, mp4_carry_facts, mp4_pass_facts,
    plan_context, read_as_mp4, wide_pq_dolby_vision,
};
use crate::warnings::{Warning, warnings};

const VIDEO: TrackRef = TrackRef::input(0);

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
    read_as_mp4(&mut probe);
    probe
}

fn x265(crf: u8) -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Cpu,
        settings: EncoderSettings::simple(crf, Some(Preset::X265(X265Preset::Slow))),
        crop: None,
        scale: None,
        fel: None,
    }
}

fn svt_av1(crf: u8) -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Av1,
        encoder: VideoEncoder::Cpu,
        settings: EncoderSettings::simple(crf, Some(Preset::SvtAv1(4))),
        crop: None,
        scale: None,
        fel: None,
    }
}

fn nvenc(cq: u8) -> VideoEncode {
    VideoEncode {
        encoder: VideoEncoder::Nvenc,
        settings: EncoderSettings::simple(cq, Some(Preset::Nvenc(NvencPreset::P7))),
        ..x265(18)
    }
}

fn vulkan(qp: u8) -> VideoEncode {
    VideoEncode {
        encoder: VideoEncoder::Vulkan,
        settings: EncoderSettings::simple(qp, None),
        ..x265(18)
    }
}

fn qsv(codec: VideoCodec, icq: u8) -> VideoEncode {
    VideoEncode {
        codec,
        encoder: VideoEncoder::Qsv,
        settings: EncoderSettings::simple(icq, None),
        ..x265(18)
    }
}

/// The set that asks for `encode` alone
fn encoded(encode: &VideoEncode) -> VideoIntents {
    VideoIntents {
        encode: Some(encode.clone()),
        ..VideoIntents::default()
    }
}

/// The set that asks for `encode` and a Dolby Vision pass to `target`
fn encoded_to(encode: &VideoEncode, target: DvTarget) -> VideoIntents {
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

/// `spec` with the audio, track 1, moved by 40 ms
fn beside_a_sync(mut spec: RemuxSpec) -> RemuxSpec {
    let shift = Some(TrackSync {
        shift_ms: 40,
        stretch: None,
    });
    spec.transforms.push(TrackTransform {
        track: TrackRef::input(1),
        intents: Intents::of(TrackKind::Audio).with_sync(shift),
    });

    spec
}

/// `refused` with the audio moved by 40 ms
fn refused_beside_a_sync(probe: &MediaInfo, set: VideoIntents) -> Vec<SpecError> {
    let spec = beside_a_sync(keeping(probe, set));

    spec.validate(&plan_context(probe))
        .err()
        .unwrap_or_default()
}

/// `refused` with the video alone kept, in a WebM file
fn refused_into_webm(probe: &MediaInfo, set: VideoIntents) -> Vec<SpecError> {
    let mut spec = keeping(probe, set);
    spec.destination = Destination::new_file("out.webm");
    spec.select_tracks(&[VIDEO]).unwrap();

    spec.validate(&plan_context(probe))
        .err()
        .unwrap_or_default()
}

/// `matroska` with a PQ picture of BT.2020 primaries and matrix, whose
/// first frame has HDR10+ metadata at application `version`
fn hdr10plus_at(version: u8) -> MediaInfo {
    matroska(hdr10(0), |video| {
        video.color.primaries = Some("bt2020".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            hdr10plus_version: Some(version),
            ..BitstreamInfo::default()
        });
    })
}

#[test]
fn a_video_track_of_a_matroska_or_an_mp4_file_takes_an_encode() {
    for encode in [x265(18), svt_av1(25)] {
        assert_eq!(refused(&pq(), encoded(&encode)), []);
        assert_eq!(refused(&in_mp4(pq()), encoded(&encode)), []);
    }
}

/// The file's other refusals stand beside the encode's: a file of these
/// kinds does not carry every track of `pq`
#[test]
fn a_video_is_encoded_only_from_a_matroska_or_an_mp4_file() {
    let error = SpecError::EncodeVideoContainer { track: VIDEO };
    let refused_from = |format: &str| {
        let mut probe = pq();
        probe.container.format = Some(format.to_owned());
        refused(&probe, encoded(&x265(18))).contains(&error)
    };

    assert!(refused_from("avi"));
    assert!(refused_from("mpegts"));
    assert!(refused_from("hevc"), "a bare stream has no timestamps");
    assert_eq!(
        error.to_string(),
        "track 0 cannot be encoded: a video track is encoded only from a Matroska or an MP4 file"
    );
}

#[test]
fn an_encode_of_a_bare_stream_is_refused_for_its_container_alone() {
    // an AV1 track of IVF and an HEVC stream, each with RPUs and HDR10+
    let bare_streams = [
        ("ivf", VideoCodec::Av1, DvProfile::Other(10)),
        ("hevc", VideoCodec::Hevc, DvProfile::Other(8)),
    ];
    for (format, codec, profile) in bare_streams {
        let mut bare = matroska(wide_pq_dolby_vision(0, profile, 8, None), |video| {
            if codec == VideoCodec::Av1 {
                as_av1_track(video);
            }
            video.bitstream = Some(BitstreamInfo {
                dv_rpu: true,
                hdr10plus: true,
                hdr10plus_version: Some(1),
                ..BitstreamInfo::default()
            });
        });
        bare.container.format = Some(format.to_owned());
        bare.tracks.truncate(1);
        let mut spec = RemuxSpec::keeping_all_to(&bare, "in.video", Destination::Untouched);
        spec.transforms.push(TrackTransform {
            track: VIDEO,
            intents: Intents::Video(encoded(&x265(18))),
        });
        spec.extracts.push(Extraction::track(VIDEO, "out.hevc"));
        spec.extracts.push(Extraction::rpu(VIDEO, "out.rpu.bin"));
        spec.extracts
            .push(Extraction::hdr10plus(VIDEO, "out.hdr10plus.json"));

        // the extractions would read the encode, which is never made
        let context = plan_context(&bare);
        let refused = spec.validate(&context).err().unwrap_or_default();
        assert_eq!(
            refused,
            [SpecError::EncodeVideoContainer { track: VIDEO }],
            "{format}"
        );
        // and it loses nothing
        let lost = |warning: &Warning| {
            matches!(
                warning,
                Warning::DynamicMetadataLost { .. } | Warning::IptPictureLosesDolbyVision { .. }
            )
        };
        assert!(!warnings(&spec, &context).iter().any(lost), "{format}");
    }
}

#[test]
fn a_picture_the_container_turns_is_not_encoded() {
    let turned = matroska(hdr10(0), |video| video.turned_by_container = true);
    let error = SpecError::EncodeTurnedPicture { track: VIDEO };

    assert_eq!(refused(&turned, encoded(&x265(18))), from_ref(&error));
    assert_eq!(refused(&turned, encoded(&svt_av1(30))), from_ref(&error));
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

    assert_eq!(refused(&interlaced, encoded(&x265(18))), from_ref(&error));
    assert_eq!(
        error.to_string(),
        "track 0 is interlaced, and an encode does not deinterlace it"
    );
}

#[test]
fn an_encoder_takes_only_a_picture_it_does_not_convert() {
    let with = |pix_fmt: Option<&str>, encode: &VideoEncode| {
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
    assert_eq!(with(Some("yuv422p10le"), &svt_av1(25)), from_ref(&deep_422));
    assert_eq!(with(Some("yuv422p10le"), &x265(18)), []);
    let rgb = error(VideoCodec::Hevc, "gbrp");
    assert_eq!(
        with(Some("gbrp"), &x265(18)),
        [rgb],
        "an RGB picture is not YUV"
    );

    // a full-range picture, and one the probe could not name
    for encode in [x265(18), svt_av1(25)] {
        assert_eq!(with(Some("yuvj420p"), &encode), []);
        assert_eq!(with(None, &encode), []);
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

    assert_eq!(refused(&pq(), encoded(&x265(0))), []);
    assert_eq!(refused(&pq(), encoded(&x265(51))), []);
    let over = error(VideoCodec::Hevc, 52);
    assert_eq!(refused(&pq(), encoded(&x265(52))), from_ref(&over));
    assert_eq!(refused(&pq(), encoded(&svt_av1(63))), []);
    for crf in [0, 64] {
        let outside = [error(VideoCodec::Av1, crf)];
        assert_eq!(refused(&pq(), encoded(&svt_av1(crf))), outside);
    }

    assert_eq!(
        over.to_string(),
        "track 0: x265 encodes at a CRF of 0 to 51, not 52"
    );
}

#[test]
fn a_preset_is_one_of_its_encoders_own() {
    let with = |encode: &VideoEncode, preset| {
        let mut with_preset = encode.clone();
        with_preset.settings.set_preset(Some(preset));
        refused(&pq(), encoded(&with_preset))
    };
    let error = |codec, preset| SpecError::EncodePreset {
        track: VIDEO,
        encoder: VideoEncoder::Cpu,
        codec,
        preset,
    };
    let (slow, six) = (Preset::X265(X265Preset::Slow), Preset::SvtAv1(6));

    let number = error(VideoCodec::Hevc, Some(six));
    assert_eq!(with(&x265(18), six), from_ref(&number));
    let name = error(VideoCodec::Av1, Some(slow));
    assert_eq!(with(&svt_av1(25), slow), from_ref(&name));
    let past_the_fastest = Preset::SvtAv1(14);
    assert_eq!(
        with(&svt_av1(25), past_the_fastest),
        [error(VideoCodec::Av1, Some(past_the_fastest))]
    );
    assert_eq!(with(&svt_av1(25), Preset::SvtAv1(13)), []);
    // a CPU encoder has presets, so an encode names one
    let no_preset = VideoEncode {
        settings: EncoderSettings::simple(18, None),
        ..x265(18)
    };
    assert_eq!(
        refused(&pq(), encoded(&no_preset)),
        [error(VideoCodec::Hevc, None)]
    );

    assert_eq!(number.to_string(), "track 0: x265 has no preset 6");
    assert_eq!(name.to_string(), "track 0: SVT-AV1 has no preset slow");
}

#[test]
fn an_expert_setting_is_not_held_to_a_quality_or_a_preset() {
    let expert = |encode: VideoEncode| VideoEncode {
        settings: EncoderSettings::Expert(EncoderParameters::default()),
        ..encode
    };
    // in a simple setting, x265 needs a preset and NVENC a CQ in its range
    assert_eq!(refused(&pq(), encoded(&expert(x265(18)))), []);
    assert_eq!(refused(&pq(), encoded(&expert(nvenc(22)))), []);
}

/// The parameters of an expert setting are held to the table of their
/// encoder. `profile` follows the bit depth, so no line sets it
#[test]
fn an_expert_setting_is_refused_each_parameter_its_encoders_table_does_not_take() {
    let line = [
        ("rc_mode", "cqp"),
        ("rc", "vbr"),
        ("qp", "300"),
        ("profile", "main"),
        ("tune", ""),
        ("qp", "20"),
    ];
    let found = refused(&pq(), encoded(&expert_encode(&vulkan(24), &line)));
    let problems: Vec<(&str, &ParameterProblem)> = (found.iter())
        .map(|error| match error {
            SpecError::EncoderParameter {
                track: VIDEO,
                encoder: VideoEncoder::Vulkan,
                codec: VideoCodec::Hevc,
                name,
                problem,
            } => (name.as_str(), problem),
            other => panic!("{other:?}"),
        })
        .collect();

    let [
        ("rc", ParameterProblem::Unknown { nearest }),
        ("qp", ParameterProblem::Value { value, .. }),
        ("profile", ParameterProblem::Closed { reason }),
        ("tune", ParameterProblem::NoValue),
        ("qp", ParameterProblem::Twice),
    ] = &problems[..]
    else {
        panic!("{problems:?}");
    };
    assert_eq!(nearest.as_deref(), Some("rc_mode"));
    assert_eq!(value, "300");
    assert!(!reason.is_empty());

    let taken = [
        ("rc_mode", "cqp"),
        ("qp", "20"),
        ("tune", "hq"),
        ("b", "5M"),
    ];
    assert_eq!(
        refused(&pq(), encoded(&expert_encode(&vulkan(24), &taken))),
        []
    );
}

#[test]
fn each_refused_parameter_is_worded_under_the_name_it_was_given_by() {
    let parameters = EncoderParameters::new(vec![
        Parameter::new("crf", "18"),
        Parameter::new("rdoq-level", "5"),
        Parameter::new("zzz", "1"),
    ]);

    let problems = worded_parameter_problems(VideoCodec::Hevc, VideoEncoder::Cpu, &parameters);

    let x265 = table_of(VideoCodec::Hevc, VideoEncoder::Cpu)
        .unwrap()
        .made_by();
    let expected = [
        (
            "rdoq-level".to_owned(),
            "\"rdoq-level\" takes one of 0, 1, 2, not \"5\"".to_owned(),
        ),
        ("zzz".to_owned(), format!("{x265} has no parameter \"zzz\"")),
    ];
    assert_eq!(problems, expected);
}

#[test]
fn a_refused_parameter_is_worded_by_what_is_wrong_with_it() {
    let said = |encode: &VideoEncode, name: &str, problem| {
        let error = SpecError::EncoderParameter {
            track: VIDEO,
            encoder: encode.encoder,
            codec: encode.codec,
            name: name.to_owned(),
            problem,
        };

        error.to_string()
    };
    let unknown = |nearest: Option<&str>| ParameterProblem::Unknown {
        nearest: nearest.map(str::to_owned),
    };
    let ffmpeg = remuxkit_ffmpeg::FFMPEG_VERSION;

    assert_eq!(
        said(&vulkan(24), "rc", unknown(Some("rc_mode"))),
        format!(
            "track 0: hevc_vulkan of ffmpeg {ffmpeg} has no parameter \"rc\"; the nearest is \"rc_mode\""
        )
    );
    assert_eq!(
        said(&vulkan(24), "zzz", unknown(None)),
        format!("track 0: hevc_vulkan of ffmpeg {ffmpeg} has no parameter \"zzz\"")
    );
    assert_eq!(
        said(&vulkan(24), "qp", ParameterProblem::Twice),
        "track 0: \"qp\" is given more than once"
    );
    let closed = ParameterProblem::Closed {
        reason: "the bit depth decides it".to_owned(),
    };
    assert_eq!(
        said(&vulkan(24), "profile", closed),
        "track 0: \"profile\" cannot be set: the bit depth decides it"
    );
    assert_eq!(
        said(&vulkan(24), "tune", ParameterProblem::NoValue),
        "track 0: \"tune\" has no value"
    );
    let value = ParameterProblem::Value {
        value: "300".to_owned(),
        takes: "a whole number from -1 to 255".to_owned(),
    };
    assert_eq!(
        said(&vulkan(24), "qp", value),
        "track 0: \"qp\" takes a whole number from -1 to 255, not \"300\""
    );
}

#[test]
fn svt_av1_alone_takes_a_level_of_parallelism_from_1_to_6() {
    let at = |encode: &VideoEncode, level| {
        let mut with_level = encode.clone();
        with_level.settings.set_parallelism(Some(level));
        refused(&pq(), encoded(&with_level))
    };
    let error = |encoder, codec, level| SpecError::EncodeParallelism {
        track: VIDEO,
        encoder,
        codec,
        level,
    };

    assert_eq!(at(&svt_av1(25), 1), []);
    assert_eq!(at(&svt_av1(25), 6), []);
    let past = error(VideoEncoder::Cpu, VideoCodec::Av1, 7);
    assert_eq!(at(&svt_av1(25), 7), from_ref(&past));
    assert_eq!(
        at(&svt_av1(25), 0),
        [error(VideoEncoder::Cpu, VideoCodec::Av1, 0)]
    );
    // x265 and the GPU encoders take none
    let on_x265 = error(VideoEncoder::Cpu, VideoCodec::Hevc, 3);
    assert_eq!(at(&x265(18), 3), from_ref(&on_x265));
    assert_eq!(
        at(&nvenc(22), 3),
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
        refused(probe, encoded(&encode))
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
    assert_eq!(refused(&odd, encoded(&x265(18))), [refuses(853, 479)]);
    assert_eq!(refused(&odd, encoded(&svt_av1(30))), []);
    // a 4:2:2 picture halves its chroma's width alone
    let odd_height = sized(852, 479, "yuv422p10le");
    assert_eq!(refused(&odd_height, encoded(&x265(18))), []);
    let odd_width = sized(853, 478, "yuv422p10le");
    assert_eq!(refused(&odd_width, encoded(&x265(18))), [refuses(853, 478)]);

    let four_rows = VideoEncode {
        crop: Some(PictureCrop {
            left: 0,
            right: 0,
            top: 1078,
            bottom: 1078,
        }),
        ..x265(18)
    };
    assert_eq!(refused(&pq(), encoded(&four_rows)), [refuses(3840, 4)]);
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
    let found = refused(&cropped(1), encoded(&svt_av1(30)));
    assert_eq!(found, from_ref(&error));
    assert!(refused(&cropped(1), encoded(&x265(18))).contains(&error));
    assert_eq!(refused(&cropped(2), encoded(&x265(18))), []);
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

    assert!(into_webm(encoded(&x265(18))).contains(&error));
    assert!(!into_webm(encoded(&svt_av1(30))).contains(&error));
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
        refused(&pq(), encoded(&encode))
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
    let error = SpecError::EncodeDropsEnhancementLayer {
        track: VIDEO,
        codec: VideoCodec::Hevc,
    };

    assert_eq!(refused(&p7, encoded(&x265(18))), from_ref(&error));
    assert_eq!(
        refused(&p7, encoded_to(&x265(18), DvTarget::Mel)),
        from_ref(&error)
    );
    // the RPUs kept as they are, with an edit
    let mut kept = encoded_to(&x265(18), DvTarget::Keep);
    kept.dolby_vision.as_mut().unwrap().active_area = Some(ActiveArea::Crop);
    assert_eq!(refused(&p7, kept), from_ref(&error));

    for target in [DvTarget::Profile81, DvTarget::Removed] {
        assert_eq!(refused(&p7, encoded_to(&x265(18), target)), [], "{target}");
    }

    // an AV1 encode drops the layer too. AV1 has no MEL to offer
    let into_av1 = SpecError::EncodeDropsEnhancementLayer {
        track: VIDEO,
        codec: VideoCodec::Av1,
    };
    assert_eq!(refused(&p7, encoded(&svt_av1(25))), from_ref(&into_av1));
    let no_mel = SpecError::DolbyVisionTargetUnavailable {
        track: VIDEO,
        target: DvTarget::Mel,
        allowed: vec![
            DvTarget::Profile81,
            DvTarget::Profile81Mapped,
            DvTarget::Removed,
            DvTarget::Keep,
        ],
        codec: Some(VideoCodec::Av1),
        kept: None,
    };
    let to_mel = encoded_to(&svt_av1(25), DvTarget::Mel);
    assert_eq!(refused(&p7, to_mel), [into_av1.clone(), no_mel]);
    let beside_a_sync = refused_beside_a_sync(&p7, encoded(&svt_av1(25)));
    assert_eq!(beside_a_sync, from_ref(&into_av1));

    // nothing is carried out of an MP4 track the reader does not serve for
    // the carry, and no RPU into a WebM file, so no RPU is left to name the
    // layer
    assert_eq!(refused(&in_mp4(profile_7()), encoded(&x265(18))), []);
    assert_eq!(refused_into_webm(&p7, encoded(&svt_av1(25))), []);
}

/// The first RPU of a profile 8 stream, CM v4.0, unmapped
fn profile_8_rpu() -> RpuInfo {
    RpuInfo {
        profile: 8,
        enhancement: None,
        dm_version: 2,
        active_area: None,
        level6: None,
        mapped: false,
        el_units: false,
        rpus_in_access_unit: 1,
    }
}

#[test]
fn an_av1_encode_writes_a_single_layer_track_as_profile_10() {
    let single_layer = |profile, rpu_profile| {
        matroska(wide_pq_dolby_vision(0, profile, rpu_profile, None), |_| {})
    };
    let p81 = single_layer(DvProfile::P8 { compat_id: 1 }, 8);
    let already = |profile| SpecError::DolbyVisionAlready81 {
        track: VIDEO,
        kept: KeptRpus {
            profile,
            mapped: false,
        },
    };

    // the RPUs kept come out as 10.1 in AV1, so keeping them asks for a
    // change there. In HEVC they come out as they are
    assert_eq!(refused(&p81, encoded_to(&svt_av1(25), DvTarget::Keep)), []);
    assert_eq!(
        refused(&p81, encoded_to(&x265(18), DvTarget::Keep)),
        [SpecError::DolbyVisionChangesNothing { track: VIDEO }]
    );

    // converting 8.1 RPUs to 8.1 changes nothing. The refusal names the
    // profile the output's codec writes them as
    assert_eq!(
        refused(&p81, encoded_to(&svt_av1(25), DvTarget::Profile81)),
        [already(DvProfile::P10 { compat_id: 1 })]
    );
    assert_eq!(
        refused(&p81, encoded_to(&x265(18), DvTarget::Profile81)),
        [already(DvProfile::P8 { compat_id: 1 })]
    );

    // a P5 track goes into AV1 as 10.0 kept. Its picture is IPT, which the
    // RPUs of 10.1 misread
    let p5 = single_layer(DvProfile::P5, 5);
    assert_eq!(refused(&p5, encoded_to(&svt_av1(25), DvTarget::Keep)), []);
    assert_eq!(
        refused(&p5, encoded_to(&svt_av1(25), DvTarget::Profile81)),
        [SpecError::IptPictureNeedsProfile5 {
            track: VIDEO,
            picture: DvProfile::P5,
            rpus: 8,
        }]
    );
}

#[test]
fn an_rpu_file_on_an_encoded_profile_7_track_names_no_layer() {
    let p7 = profile_7();
    let rpus = HdrMetadataFile::Rpu {
        count: 100,
        first: profile_8_rpu(),
    };
    let from_file = VideoIntents {
        dolby_vision: Some(DolbyVision {
            source: RpuSource::File("other.rpu.bin".into()),
            ..DolbyVision::default()
        }),
        ..encoded(&x265(18))
    };
    let context = PlanContext {
        sources: vec![p7.clone()],
        files: HdrMetadataFiles::from([("other.rpu.bin".into(), Ok(rpus))]),
        ..PlanContext::default()
    };

    assert_eq!(keeping(&p7, from_file).validate(&context), Ok(()));
}

/// `matroska` with `testing::brighter_fel` on a PQ picture, which an encode
/// bakes by default
fn baked_by_default() -> MediaInfo {
    matroska(brighter_fel(0), |video| {
        video.color.transfer = Some("smpte2084".to_owned());
    })
}

/// `encode` with `fel` chosen
fn choosing(encode: &VideoEncode, fel: FelUse) -> VideoEncode {
    VideoEncode {
        fel: Some(fel),
        ..encode.clone()
    }
}

#[test]
fn a_bake_writes_the_tracks_rpus_at_8_1_or_none() {
    let fel = baked_by_default();
    // an AV1 encode bakes by default, as an HEVC encode does
    for encode in [x265(18), svt_av1(25)] {
        let codec = encode.codec;
        let error = SpecError::BakeDolbyVisionTarget {
            track: VIDEO,
            codec,
        };
        let composed = choosing(&encode, FelUse::Composed);
        for target in [DvTarget::Profile81, DvTarget::Removed] {
            let by_default = refused(&fel, encoded_to(&encode, target));
            assert_eq!(by_default, [], "{codec} {target}");
            let asked = refused(&fel, encoded_to(&composed, target));
            assert_eq!(asked, [], "{codec} {target}");
        }

        // RPUs left at profile 7 name a layer the bake leaves out, and a
        // mapping would map the baked picture again
        assert_eq!(refused(&fel, encoded(&encode)), from_ref(&error), "{codec}");
        let mapped = encoded_to(&encode, DvTarget::Profile81Mapped);
        assert_eq!(refused(&fel, mapped), from_ref(&error), "{codec}");
        // AV1 also refuses MEL as a target, since it has no enhancement
        // layer
        let no_mel = SpecError::DolbyVisionTargetUnavailable {
            track: VIDEO,
            target: DvTarget::Mel,
            allowed: vec![
                DvTarget::Profile81,
                DvTarget::Profile81Mapped,
                DvTarget::Removed,
                DvTarget::Keep,
            ],
            codec: Some(codec),
            kept: None,
        };
        let refusals = match codec {
            VideoCodec::Hevc => vec![error.clone()],
            VideoCodec::Av1 => vec![error.clone(), no_mel],
        };
        let to_mel = refused(&fel, encoded_to(&encode, DvTarget::Mel));
        assert_eq!(to_mel, refusals, "{codec}");

        // an encode of the base layer alone drops the enhancement layer
        let base_layer = choosing(&encode, FelUse::BaseLayer);
        assert_eq!(
            refused(&fel, encoded(&base_layer)),
            [SpecError::EncodeDropsEnhancementLayer {
                track: VIDEO,
                codec
            }],
            "{codec}"
        );
        let set = encoded_to(&base_layer, DvTarget::Profile81Mapped);
        assert_eq!(refused(&fel, set), [], "{codec}");
    }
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
    let from_file = |encode: &VideoEncode| VideoIntents {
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
        ..PlanContext::default()
    };
    let checked = |encode: &VideoEncode| keeping(&fel, from_file(encode)).validate(&context);
    let error = SpecError::BakeForeignRpus { track: VIDEO };

    assert_eq!(checked(&x265(18)), Err(vec![error.clone()]));
    assert_eq!(checked(&choosing(&x265(18), FelUse::BaseLayer)), Ok(()));
    assert_eq!(
        error.to_string(),
        "track 0 bakes its FEL, which needs the track's own RPUs, not RPUs from a file or generated ones"
    );
}

#[test]
fn a_bake_needs_both_layers_in_the_frames() {
    let error = SpecError::BakeWithoutLayers { track: VIDEO };
    for encode in [x265(18), svt_av1(25)] {
        let codec = encode.codec;
        // the fixture's RPU alone, with no enhancement layer beside it
        let composed = choosing(&encode, FelUse::Composed);
        let set = encoded_to(&composed, DvTarget::Profile81);
        assert_eq!(refused(&profile_7(), set), from_ref(&error), "{codec}");
        // the reader of an MP4 file says so itself
        let no_layer = Mp4Refusal::NoEnhancementLayer;
        let facts = Mp4Facts {
            bake: Mp4Answer::Refused(no_layer),
            ..mp4_carry_facts()
        };
        let from_mp4 = refused(&baked_by_default_in_mp4(facts), encoded(&composed));
        let refused_by_the_reader = SpecError::BakeMp4Refused {
            track: VIDEO,
            refusal: no_layer,
        };
        assert_eq!(from_mp4, [refused_by_the_reader], "{codec}");
    }
}

/// `baked_by_default` in an MP4 file, with what remuxkit's MP4 reader says
/// of its video: `facts`
fn baked_by_default_in_mp4(facts: Mp4Facts) -> MediaInfo {
    let mut mp4 = in_mp4(baked_by_default());
    let Track::Video(video) = &mut mp4.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    video.common.mp4 = Some(facts);

    mp4
}

/// The encode of an MP4 track the reader serves for the bake bakes by
/// default, and takes the targets a bake out of Matroska takes. The carry's
/// refusal of the track's edit list does not count: the bake reads the
/// track through the reader. A bake the reader refuses names the reader's
/// reason
#[test]
fn an_mp4_track_the_reader_serves_for_the_bake_is_baked_as_a_matroska_track_is() {
    let target_error = SpecError::BakeDolbyVisionTarget {
        track: VIDEO,
        codec: VideoCodec::Hevc,
    };
    for facts in [mp4_bake_facts(), mp4_bake_facts_behind_an_empty_edit()] {
        let fel = baked_by_default_in_mp4(facts);
        // the bake keeps no RPUs at profile 7, as out of Matroska
        assert_eq!(refused(&fel, encoded(&x265(18))), from_ref(&target_error));
        for target in [DvTarget::Profile81, DvTarget::Removed] {
            assert_eq!(refused(&fel, encoded_to(&x265(18), target)), [], "{target}");
        }
    }

    // the layers the reader does not serve for the bake: its reason, for a
    // bake asked of the encode. By default the encode drops the layer
    let refusal = Mp4Refusal::NoEnhancementLayer;
    let unserved = baked_by_default_in_mp4(Mp4Facts {
        bake: Mp4Answer::Refused(refusal),
        ..mp4_bake_facts()
    });
    let composed = encoded(&choosing(&x265(18), FelUse::Composed));
    let error = SpecError::BakeMp4Refused {
        track: VIDEO,
        refusal,
    };
    assert_eq!(refused(&unserved, composed), from_ref(&error));
    let dropped = SpecError::EncodeDropsEnhancementLayer {
        track: VIDEO,
        codec: VideoCodec::Hevc,
    };
    assert_eq!(refused(&unserved, encoded(&x265(18))), from_ref(&dropped));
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

    assert_eq!(refused(&unread, encoded(&x265(18))), from_ref(&error));
    assert_eq!(
        refused(&unread, encoded_to(&x265(18), DvTarget::Profile81)),
        from_ref(&error)
    );
    // removing them reads none, and neither does a WebM file, which takes
    // none
    assert_eq!(
        refused(&unread, encoded_to(&x265(18), DvTarget::Removed)),
        []
    );
    assert_eq!(refused(&unread, encoded(&svt_av1(30))), from_ref(&error));
    assert_eq!(refused_into_webm(&unread, encoded(&svt_av1(30))), []);
}

#[test]
fn an_av1_encode_takes_dolby_vision_and_hdr10plus_beside_a_sync_or_not() {
    let p7 = profile_7();
    let to_81 = encoded_to(&svt_av1(25), DvTarget::Profile81);
    assert_eq!(refused(&p7, to_81.clone()), []);
    assert_eq!(refused_beside_a_sync(&p7, to_81), []);
    // a PQ picture of BT.2020 primaries and matrix, which takes HDR10+
    let wide = matroska(hdr10(0), |video| {
        video.color.primaries = Some("bt2020".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
    });
    let measured = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Measured),
        ..encoded(&svt_av1(25))
    };
    assert_eq!(refused_beside_a_sync(&wide, measured), []);
    let removed = encoded_to(&svt_av1(25), DvTarget::Removed);
    assert_eq!(refused_beside_a_sync(&p7, removed), []);
}

#[test]
fn dolby_vision_goes_into_no_webm_file() {
    let error = SpecError::DolbyVisionInWebm { track: VIDEO };

    let to_81 = encoded_to(&svt_av1(25), DvTarget::Profile81);
    assert_eq!(refused_into_webm(&profile_7(), to_81), from_ref(&error));
    let removed = encoded_to(&svt_av1(25), DvTarget::Removed);
    assert_eq!(refused_into_webm(&profile_7(), removed), []);
    // the track's own RPUs stay out of it. Its HDR10+ goes in
    let plus = hdr10plus_at(1);
    assert_eq!(refused_into_webm(&plus, encoded(&svt_av1(25))), []);

    // a bake writes the picture the FEL composes, and leaves the RPUs out
    let fel = baked_by_default();
    assert_eq!(refused_into_webm(&fel, encoded(&svt_av1(25))), []);
    let baked_to_81 = encoded_to(&svt_av1(25), DvTarget::Profile81);
    assert_eq!(refused_into_webm(&fel, baked_to_81), from_ref(&error));
}

#[test]
fn hdr10plus_goes_into_av1_only_on_a_pq_picture_with_bt2020_primaries_and_matrix() {
    let error = SpecError::Av1Hdr10PlusColour { track: VIDEO };
    let wide = hdr10plus_at(1);
    let narrow = matroska(hdr10(0), |video| {
        video.bitstream = wide.video(0).unwrap().bitstream.clone();
    });

    assert_eq!(refused(&wide, encoded(&svt_av1(25))), []);
    assert_eq!(refused(&narrow, encoded(&svt_av1(25))), from_ref(&error));
    assert_eq!(refused(&narrow, encoded(&x265(18))), []);
    let dropped = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..encoded(&svt_av1(25))
    };
    assert_eq!(refused(&narrow, dropped), []);
    let beside_a_sync = refused_beside_a_sync(&narrow, encoded(&svt_av1(25)));
    assert_eq!(beside_a_sync, from_ref(&error));
}

#[test]
fn hdr10plus_at_a_version_other_than_1_is_refused_for_what_asks_a_pass_to_read_it() {
    let version_0 = hdr10plus_at(0);
    let error = SpecError::Hdr10PlusVersion {
        track: VIDEO,
        version: 0,
    };

    // an encode leaves it behind, which a warning says
    for encode in [x265(18), svt_av1(25)] {
        assert_eq!(refused(&version_0, encoded(&encode)), []);
        let dropped = VideoIntents {
            hdr10plus: Some(Hdr10Plus::Drop),
            ..encoded(&encode)
        };
        assert_eq!(refused(&version_0, dropped), []);
    }

    // a pass without an encode would keep the track's own messages beside
    // the ones it writes, and drop none of them. An encode leaves them out
    let json = HdrMetadataFile::Hdr10Plus {
        count: 100,
        scenes_cover_frames: true,
    };
    let context = PlanContext {
        sources: vec![version_0.clone()],
        files: HdrMetadataFiles::from([("other.json".into(), Ok(json))]),
        ..PlanContext::default()
    };
    let rewrites = [
        Hdr10Plus::Drop,
        Hdr10Plus::File("other.json".into()),
        Hdr10Plus::Measured,
    ];
    for hdr10plus in rewrites {
        let set = |encode: Option<&VideoEncode>| VideoIntents {
            encode: encode.cloned(),
            hdr10plus: Some(hdr10plus.clone()),
            ..VideoIntents::default()
        };
        let checked = keeping(&version_0, set(None)).validate(&context);
        assert_eq!(checked, Err(vec![error.clone()]), "{hdr10plus:?}");
        let encoded = keeping(&version_0, set(Some(&x265(18)))).validate(&context);
        assert_eq!(encoded, Ok(()), "{hdr10plus:?}");
    }

    // its extraction, with an encode or without, and the RPUs generated
    // from it
    let mut extracted = RemuxSpec::keeping_all(&version_0, "in.mkv", "out.mkv");
    extracted.extracts = vec![Extraction::hdr10plus(VIDEO, "in.json")];
    let checked = extracted.validate(&plan_context(&version_0));
    assert_eq!(checked, Err(vec![error.clone()]));
    let mut encoded_extracted = keeping(&version_0, encoded(&x265(18)));
    encoded_extracted.extracts = extracted.extracts;
    let checked = encoded_extracted.validate(&plan_context(&version_0));
    assert_eq!(checked, Err(vec![error.clone()]));
    let generated = VideoIntents {
        dolby_vision: Some(DolbyVision {
            source: RpuSource::Hdr10Plus {
                peak: PeakSource::MaxScl,
                file: None,
            },
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    assert!(refused(&version_0, generated).contains(&error));
}

#[test]
fn an_encode_carries_the_dolby_vision_and_hdr10plus_of_an_av1_source() {
    // 10.1 with HDR10+, its first RPU read
    let av1 = matroska(hdr10(0), |video| {
        as_av1_track(video);
        video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
        video.color.primaries = Some("bt2020".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
        video.rpu = Some(profile_8_rpu());
        video.bitstream = Some(BitstreamInfo {
            dv_rpu: true,
            hdr10plus: true,
            hdr10plus_version: Some(1),
            ..BitstreamInfo::default()
        });
    });
    let edited = |encode: &VideoEncode| VideoIntents {
        dolby_vision: Some(DolbyVision {
            active_area: Some(ActiveArea::Crop),
            ..DolbyVision::default()
        }),
        hdr10plus: Some(Hdr10Plus::File("other.json".into())),
        ..encoded(encode)
    };
    let json = HdrMetadataFile::Hdr10Plus {
        count: 100,
        scenes_cover_frames: true,
    };
    let context = PlanContext {
        sources: vec![av1.clone()],
        files: HdrMetadataFiles::from([("other.json".into(), Ok(json))]),
        ..PlanContext::default()
    };
    for encode in [x265(18), svt_av1(30)] {
        let codec = encode.codec;
        // the track's own kept, edited, replaced and removed
        assert_eq!(refused(&av1, encoded(&encode)), [], "{codec}");
        let checked = keeping(&av1, edited(&encode)).validate(&context);
        assert_eq!(checked, Ok(()), "{codec}");
        let removed = encoded_to(&encode, DvTarget::Removed);
        assert_eq!(refused(&av1, removed), [], "{codec}");
    }

    // RPUs that say 8.1 come out of an HEVC encode as P8.1 kept
    let already = SpecError::DolbyVisionAlready81 {
        track: VIDEO,
        kept: KeptRpus {
            profile: DvProfile::P8 { compat_id: 1 },
            mapped: false,
        },
    };
    let converted = encoded_to(&x265(18), DvTarget::Profile81);
    assert_eq!(refused(&av1, converted), from_ref(&already));
    // an AV1 track bakes nothing, having no enhancement layer
    let baked = VideoEncode {
        fel: Some(FelUse::Composed),
        ..x265(18)
    };
    assert_eq!(
        refused(&av1, encoded(&baked)),
        [SpecError::BakeWithoutLayers { track: VIDEO }]
    );
}

/// An MP4 track the reader serves for the pass and not for the carry takes
/// an encode, and no Dolby Vision intent beside it. The refusal names the
/// reader's reason. A track the reader serves for the carry takes the
/// intent, and its encode then keeps its RPUs as an encode out of Matroska
/// does
#[test]
fn an_mp4_track_takes_a_dolby_vision_intent_beside_its_encode_where_the_carry_reads_it() {
    let mut mp4 = in_mp4(profile_7());
    let Track::Video(video) = &mut mp4.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    video.common.mp4 = Some(mp4_pass_facts());
    assert_eq!(refused(&mp4, encoded(&x265(18))), []);

    let converted = encoded_to(&x265(18), DvTarget::Profile81);
    let error = SpecError::TransformMp4CarryRefused {
        track: VIDEO,
        refusal: Mp4Refusal::NotHevcOrAv1,
    };
    assert_eq!(refused(&mp4, converted.clone()), from_ref(&error));

    let Track::Video(video) = &mut mp4.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    video.common.mp4 = Some(mp4_carry_facts());
    assert_eq!(refused(&mp4, converted), []);
    // the encode keeps the RPUs of profile 7, whose layer it drops
    let dropped = SpecError::EncodeDropsEnhancementLayer {
        track: VIDEO,
        codec: VideoCodec::Hevc,
    };
    assert_eq!(refused(&mp4, encoded(&x265(18))), from_ref(&dropped));
    assert_eq!(
        refused(&profile_7(), encoded(&x265(18))),
        from_ref(&dropped)
    );
}

/// Beside an encode of an MP4 track the carry refuses, the removal of the
/// track's Dolby Vision or HDR10+ is checked as across an encode of the
/// track in Matroska. A track without them takes a removal of its RPUs,
/// and refuses one of its HDR10+. The pane leaves out the sections beside
/// such an encode (`encode_allows_metadata_changes`), and validate refuses
/// any other set there
#[test]
fn a_removal_beside_an_encode_the_carry_refuses_is_checked_as_out_of_matroska() {
    let removed_rpus = encoded_to(&x265(18), DvTarget::Removed);
    let dropped_hdr10plus = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..encoded(&x265(18))
    };
    let both = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..removed_rpus.clone()
    };
    let no_hdr10plus = SpecError::NoHdr10Plus { track: VIDEO };
    // the reader refuses the track the pass too
    let refused_by_reader = [(
        Mp4Refusal::NotHevcOrAv1,
        Mp4Answer::Refused(Mp4Refusal::NotHevcOrAv1),
        SpecError::TransformMp4Refused {
            track: VIDEO,
            refusal: Mp4Refusal::NotHevcOrAv1,
        },
    )];
    for (refusal, pass, error) in refused_by_reader {
        let mut mp4 = in_mp4(pq());
        let Track::Video(video) = &mut mp4.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        video.common.mp4 = Some(Mp4Facts {
            carry: Mp4Answer::Refused(refusal),
            pass,
            ..mp4_pass_facts()
        });
        let sets = [&removed_rpus, &dropped_hdr10plus, &both];
        let checked = sets.map(|set| (refused(&mp4, set.clone()), refused(&pq(), set.clone())));
        let expected = [
            (Vec::new(), Vec::new()),
            (vec![no_hdr10plus.clone()], vec![no_hdr10plus.clone()]),
            (vec![no_hdr10plus.clone()], vec![no_hdr10plus.clone()]),
        ];
        assert_eq!(checked, expected, "{refusal}");

        let probed = mp4.video(0).unwrap();
        let allows =
            |set: &VideoIntents| encode_allows_metadata_changes(probed, Some(set), &mp4.container);
        assert!(!allows(&removed_rpus), "{refusal}");
        let converted = encoded_to(&x265(18), DvTarget::Profile81);
        assert_eq!(refused(&mp4, converted), [error], "{refusal}");
    }
}

#[test]
fn only_the_tracks_own_extraction_holds_an_encode_of_a_dropped_track() {
    let p7 = profile_7();
    let dropped = |extractions: Vec<Extraction>| {
        let mut spec = keeping(&p7, encoded_to(&x265(18), DvTarget::Profile81));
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
    let extracting = |probe: &MediaInfo, encode: &VideoEncode, name: &str| {
        let mut spec = keeping(probe, encoded(encode));
        spec.extracts = vec![Extraction::track(VIDEO, name)];
        spec.validate(&plan_context(probe))
            .err()
            .unwrap_or_default()
    };
    let error = SpecError::ExtractedAv1PixelShape { track: VIDEO };

    let found = extracting(&anamorphic, &svt_av1(30), "in.ivf");
    assert_eq!(found, from_ref(&error));
    // HEVC writes the shape into its stream, and the container holds it
    // for a kept AV1 track
    assert_eq!(extracting(&anamorphic, &x265(18), "in.hevc"), []);
    assert_eq!(refused(&anamorphic, encoded(&svt_av1(30))), []);
    assert_eq!(extracting(&pq(), &svt_av1(30), "in.ivf"), []);
    assert_eq!(
        error.to_string(),
        "track 0 has pixels that are not square, and an extracted AV1 file does not keep their shape"
    );
}

#[test]
fn an_encode_has_rpus_and_hdr10plus_to_extract_on_either_route() {
    let source = matroska(dolby_vision_7(0), |video| {
        video.color.primaries = Some("bt2020".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
        video.color.transfer = Some("smpte2084".to_owned());
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            hdr10plus_version: Some(1),
            ..BitstreamInfo::default()
        });
    });
    let extracted = |encode: &VideoEncode, synced: bool| {
        let mut spec = keeping(&source, encoded_to(encode, DvTarget::Profile81));
        spec.extracts = vec![
            Extraction::rpu(VIDEO, "in.rpu.bin"),
            Extraction::hdr10plus(VIDEO, "in.json"),
        ];
        if synced {
            spec = beside_a_sync(spec);
        }

        spec.validate(&plan_context(&source))
    };

    for encode in [x265(18), svt_av1(25)] {
        for synced in [false, true] {
            assert_eq!(extracted(&encode, synced), Ok(()), "{encode:?} {synced}");
        }
    }
}

#[test]
fn an_extracted_av1_encode_with_dynamic_metadata_needs_a_frame_rate() {
    // the probe of `profile_7` declares no frame rate
    let without_rate = profile_7();
    let with_rate = matroska(dolby_vision_7(0), |video| {
        video.color.transfer = Some("smpte2084".to_owned());
        video.frame_rate = Some(crate::probe::Rational {
            num: 24000,
            den: 1001,
        });
    });
    let extracting = |probe: &MediaInfo, set: VideoIntents, kept: bool| {
        let mut spec = keeping(probe, set);
        spec.extracts = vec![Extraction::track(VIDEO, "in.ivf")];
        if !kept {
            spec.select_tracks(&[TrackRef::input(1)]).unwrap();
        }

        spec.validate(&plan_context(probe))
            .err()
            .unwrap_or_default()
    };
    let to_81 = encoded_to(&svt_av1(25), DvTarget::Profile81);
    let error = SpecError::ExtractedAv1FrameRate { track: VIDEO };

    // the carry writes an IVF file whose times count frames, of a kept track
    // too
    for kept in [false, true] {
        let refused = extracting(&without_rate, to_81.clone(), kept);
        assert_eq!(refused, from_ref(&error), "{kept}");
        assert_eq!(extracting(&with_rate, to_81.clone(), kept), [], "{kept}");
    }
    // ffmpeg writes an extraction without metadata
    let removed = encoded_to(&svt_av1(25), DvTarget::Removed);
    assert_eq!(extracting(&without_rate, removed, false), []);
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
    assert_eq!(refused(&compressed(hdr10(0)), encoded(&x265(18))), []);
    // the pass reads the frames of a track whose RPUs it carries
    let p7 = compressed(dolby_vision_7(0));
    let carried = encoded_to(&x265(18), DvTarget::Profile81);
    assert_eq!(refused(&p7, carried), [error]);
    let removed = encoded_to(&svt_av1(25), DvTarget::Removed);
    assert_eq!(refused(&p7, removed), []);
}

#[test]
fn the_active_area_of_an_encoded_track_lies_in_the_encoded_picture() {
    let p7 = profile_7();
    let with_area = |encode: Option<&VideoEncode>, top, bottom| {
        let area = ActiveArea::Offsets {
            left: 0,
            right: 0,
            top,
            bottom,
        };
        let mut set = encoded_to(&x265(18), DvTarget::Profile81);
        set.dolby_vision.as_mut().unwrap().active_area = Some(area);
        set.encode = encode.cloned();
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
    assert_eq!(with_area(Some(&x265(18)), 850, 850), []);
    assert_eq!(with_area(Some(&cropped), 850, 850), [error]);
    assert_eq!(with_area(Some(&cropped), 100, 100), []);
}

#[test]
fn in_place_an_encode_of_a_kept_track_asks_for_the_remux() {
    let probe = pq();
    let mut spec = keeping(&probe, encoded(&x265(18)));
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
    assert_eq!(refused(&pq(), encoded(&nvenc(22))), []);
    assert_eq!(refused(&pq(), encoded(&nvenc(60))), from_ref(&outside));
    let slow = Some(Preset::X265(X265Preset::Slow));
    let x265_preset = VideoEncode {
        settings: EncoderSettings::simple(22, slow),
        ..nvenc(22)
    };
    assert_eq!(refused(&pq(), encoded(&x265_preset)), [nvenc_error(slow)]);
    let no_preset = VideoEncode {
        settings: EncoderSettings::simple(22, None),
        ..nvenc(22)
    };
    let missing = nvenc_error(None);
    assert_eq!(refused(&pq(), encoded(&no_preset)), from_ref(&missing));

    // Vulkan has a QP and no presets
    assert_eq!(refused(&pq(), encoded(&vulkan(16))), []);
    let p7 = nvenc(22).settings.preset();
    let vulkan_p7 = VideoEncode {
        settings: EncoderSettings::simple(16, p7),
        ..vulkan(16)
    };
    let foreign = SpecError::EncodePreset {
        track: VIDEO,
        encoder: VideoEncoder::Vulkan,
        codec: VideoCodec::Hevc,
        preset: p7,
    };
    assert_eq!(refused(&pq(), encoded(&vulkan_p7)), from_ref(&foreign));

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
    assert_eq!(refused(&pq(), encoded(&av1)), from_ref(&no_av1));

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
    assert_eq!(refused(&deep_422, encoded(&nvenc(22))), from_ref(&format));
    let full_range = picture(|video| video.color.range = Some("pc".to_owned()));
    let full = SpecError::EncodeFullRange {
        track: VIDEO,
        encoder: VideoEncoder::Nvenc,
        codec: VideoCodec::Hevc,
    };
    assert_eq!(refused(&full_range, encoded(&nvenc(22))), from_ref(&full));
    assert_eq!(refused(&full_range, encoded(&x265(18))), []);
    let wide = picture(|video| video.width = 9000);
    let size = SpecError::EncodePictureSize {
        track: VIDEO,
        encoder: VideoEncoder::Nvenc,
        codec: VideoCodec::Hevc,
        width: 9000,
        height: 2160,
    };
    assert_eq!(refused(&wide, encoded(&nvenc(22))), from_ref(&size));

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

/// The video encodes of one file take one GPU encoder of one codec. A
/// CPU encode beside a GPU encode takes none
#[test]
fn the_video_encodes_of_one_file_take_one_gpu_encoder_of_one_codec() {
    let mut probe = pq();
    let mut other = hdr10(2);
    other.common_mut().unwrap().number = Some(3);
    probe.tracks.push(other);
    let second = TrackRef::input(2);
    let both = |first: &VideoEncode, other: &VideoEncode| {
        let mut spec = keeping(&probe, encoded(first));
        spec.transforms.push(TrackTransform {
            track: second,
            intents: Intents::Video(encoded(other)),
        });
        spec.validate(&plan_context(&probe))
            .err()
            .unwrap_or_default()
    };
    let mixed = |first: (VideoEncoder, VideoCodec), other: (VideoEncoder, VideoCodec)| {
        SpecError::EncodeEncodersMixed {
            encodes: vec![(VIDEO, first.0, first.1), (second, other.0, other.1)],
        }
    };
    let (hevc, av1) = (VideoCodec::Hevc, VideoCodec::Av1);

    let nvenc_and_vulkan = mixed((VideoEncoder::Nvenc, hevc), (VideoEncoder::Vulkan, hevc));
    assert_eq!(both(&nvenc(22), &vulkan(16)), from_ref(&nvenc_and_vulkan));
    assert_eq!(both(&nvenc(22), &nvenc(22)), []);
    assert_eq!(both(&nvenc(22), &x265(18)), []);
    assert_eq!(both(&svt_av1(25), &qsv(hevc, 20)), []);
    // one encoder of two codecs. Quick Sync's AV1 is offered on Windows
    // alone, and is refused too elsewhere
    let two_codecs = both(&qsv(hevc, 20), &qsv(av1, 18));
    let of_two_codecs = mixed((VideoEncoder::Qsv, hevc), (VideoEncoder::Qsv, av1));
    if cfg!(windows) {
        assert_eq!(two_codecs, from_ref(&of_two_codecs));
    } else {
        assert!(two_codecs.contains(&of_two_codecs), "{two_codecs:?}");
    }
    assert_eq!(
        of_two_codecs.to_string(),
        "track 0 to HEVC on Quick Sync and track 2 to AV1 on Quick Sync: a job's GPU encodes take \
         one encoder and one codec"
    );
}

/// remuxkit's muxer runs every encode of a job in one step, which opens
/// one GPU encoder for one codec. So the GPU encodes of the tracks of two
/// files take one encoder of one codec too. The refusal names each GPU
/// encode. A CPU encode beside a GPU encode of another file takes none
#[test]
fn the_video_encodes_of_two_files_take_one_gpu_encoder_of_one_codec() {
    let input = pq();
    let extra = pq();
    let of_extra = TrackRef::new(1, 0);
    let context = PlanContext {
        sources: vec![input.clone(), extra.clone()],
        ..plan_context(&input)
    };
    let both = |first: &VideoEncode, other: &VideoEncode| {
        let mut spec = keeping(&input, encoded(first));
        spec.add_extra("second.mkv".into(), &extra).unwrap();
        spec.transforms.push(TrackTransform {
            track: of_extra,
            intents: Intents::Video(encoded(other)),
        });
        spec.validate(&context).err().unwrap_or_default()
    };
    let hevc = VideoCodec::Hevc;
    let mixed = |other: VideoEncoder| SpecError::EncodeEncodersMixed {
        encodes: vec![(VIDEO, VideoEncoder::Nvenc, hevc), (of_extra, other, hevc)],
    };
    let amf = VideoEncode {
        encoder: VideoEncoder::Amf,
        settings: EncoderSettings::simple(20, None),
        ..x265(18)
    };

    assert_eq!(both(&nvenc(22), &qsv(hevc, 20)), [mixed(VideoEncoder::Qsv)]);
    assert_eq!(both(&nvenc(22), &amf), [mixed(VideoEncoder::Amf)]);
    assert_eq!(both(&nvenc(22), &nvenc(24)), []);
    assert_eq!(both(&nvenc(22), &x265(18)), []);
    assert_eq!(both(&x265(18), &amf), []);
    assert_eq!(
        mixed(VideoEncoder::Amf).to_string(),
        "track 0 to HEVC on NVENC and track A0 to HEVC on AMF: a job's GPU encodes take one \
         encoder and one codec"
    );
}

#[test]
fn a_gpu_encode_of_av1_carries_the_metadata_and_bakes_a_fel() {
    let qsv_av1 = qsv(VideoCodec::Av1, 18);
    // Quick Sync's AV1 is offered on Windows alone. Elsewhere that is
    // refused too
    let not_offered = SpecError::EncodeEncoderCodec {
        track: VIDEO,
        encoder: VideoEncoder::Qsv,
        codec: VideoCodec::Av1,
    };
    let refused_here = |refusals: Vec<SpecError>| {
        (refusals.into_iter())
            .filter(|refusal| *refusal != not_offered)
            .collect::<Vec<_>>()
    };

    // the RPUs and the HDR10+ go into its frames, as into SVT-AV1's
    let p7 = profile_7();
    let to_81 = encoded_to(&qsv_av1, DvTarget::Profile81);
    assert_eq!(refused_here(refused(&p7, to_81.clone())), []);
    assert_eq!(refused_here(refused_beside_a_sync(&p7, to_81)), []);
    let wide = matroska(hdr10(0), |video| {
        video.color.primaries = Some("bt2020".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
    });
    let measured = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Measured),
        ..encoded(&qsv_av1)
    };
    assert_eq!(refused_here(refused(&wide, measured)), []);

    // a pass writes the baked picture's static values. A bake runs by
    // default or asked for, and so does the base layer alone
    let fel = baked_by_default();
    let fel_uses = [None, Some(FelUse::Composed), Some(FelUse::BaseLayer)];
    for fel_use in fel_uses {
        let encode = VideoEncode {
            fel: fel_use,
            ..qsv_av1.clone()
        };
        let to_81 = encoded_to(&encode, DvTarget::Profile81);
        assert_eq!(refused_here(refused(&fel, to_81)), [], "{fel_use:?}");
    }
    // with nothing to carry, too
    let removed = encoded_to(&qsv_av1, DvTarget::Removed);
    assert_eq!(refused_here(refused(&fel, removed)), []);
}

#[test]
fn quick_syncs_av1_is_checked_on_its_own_scale_on_windows() {
    let av1 = |icq| encoded(&qsv(VideoCodec::Av1, icq));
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
