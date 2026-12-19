use super::transform::is_interlaced;
use super::validate::parameter_problem;
use super::video_encode::chroma_halved;
use super::{
    CodecEncoder, DvTarget, EncoderParameters, EncoderSettings, Preset, RemuxSpec, RpuSource,
    SVT_AV1_PARALLELISM, SpecError, TrackRef, VideoCodec, VideoEncode, VideoEncoder, VideoIntents,
    bakes_fel, carries_hdr10plus, encode_carries_own_rpus, encode_rules_out, encodes_video_of,
    has_bakeable_layers, has_mel, implied_dolby_vision, is_pq, is_wide_gamut, mp4_bake_refusal,
};
use crate::backends::ffmpeg::decodes_full_range;
use crate::encoder_parameters::{parameter_problems, table_of};
use crate::probe::{ContainerInfo, VideoTrack};

/// What stops `encode` of the video `track`, by what the probe says of
/// the track and its container. `set` holds every intent of the track.
/// `into_webm` says whether the output is a WebM file that keeps the track
pub(super) fn video_encode_blockers(
    track: TrackRef,
    set: &VideoIntents,
    encode: &VideoEncode,
    video: &VideoTrack,
    container: &ContainerInfo,
    into_webm: bool,
) -> Vec<SpecError> {
    let VideoEncode {
        codec,
        encoder,
        settings: _,
        crop,
        scale,
        fel: _,
    } = *encode;
    let mut errors = Vec::new();

    if !encodes_video_of(container) {
        errors.push(SpecError::EncodeVideoContainer { track });
    }
    if is_interlaced(video) {
        errors.push(SpecError::EncodeInterlaced { track });
    }
    if video.turned_by_container {
        errors.push(SpecError::EncodeTurnedPicture { track });
    }
    // without a set, the encode carries the track's own RPUs, and the
    // pass has to read them. With one, the set's own rules say so
    let rpus_unread = video.rpu.is_none() && video.bitstream.as_ref().is_some_and(|b| b.dv_rpu);
    if set.dolby_vision.is_none()
        && rpus_unread
        && encode_carries_own_rpus(video, Some(set), container, into_webm)
    {
        errors.push(SpecError::DolbyVisionRpuUnread { track });
    }

    // `Hdr10PlusNeedsPq` refuses HDR10+ from a file or a measurement on a
    // picture that is not PQ
    let refused_as_not_pq = set.hdr10plus.is_some() && !is_pq(video);
    let pq_bt2020 = is_pq(video) && is_wide_gamut(video);
    let hdr10plus_carried = carries_hdr10plus(video, Some(set), container);
    if codec == VideoCodec::Av1 && hdr10plus_carried && !pq_bt2020 && !refused_as_not_pq {
        errors.push(SpecError::Av1Hdr10PlusColour { track });
    }

    // only an offered encode has formats, settings and sizes to check
    let offered = encoder.offers(codec);
    if offered {
        errors.extend(encoder_blockers(track, encode, video));
    } else {
        errors.push(SpecError::EncodeEncoderCodec {
            track,
            encoder,
            codec,
        });
    }

    let (shown_width, shown_height) = video.shown_size();
    let (width, height) = match crop {
        Some(crop) => crop.cropped_size(shown_width, shown_height),
        None => (shown_width, shown_height),
    };
    let crop_is_odd = crop.is_some_and(|crop| crop.offsets().iter().any(|offset| offset % 2 != 0));
    if crop_is_odd {
        errors.push(SpecError::CropNotEven { track });
    }
    // a picture of an unknown format is taken as 4:2:0, as nearly all are
    let pix_fmt = video.pix_fmt.as_deref().unwrap_or("yuv420p");
    if width == 0 || height == 0 {
        errors.push(SpecError::CropExceedsFrame { track });
    } else if scale.is_some_and(|scale| scale.fits(width, height)) {
        errors.push(SpecError::ScaleNotSmaller { track });
    } else if !crop_is_odd && offered {
        // an odd crop is named above, and the odd size it leaves is its
        // doing
        let (width, height) = encode.picture_size(shown_width, shown_height);
        if !encoder.takes_size(codec, width, height, pix_fmt) {
            errors.push(SpecError::EncodePictureSize {
                track,
                encoder,
                codec,
                width,
                height,
            });
        }
    }

    let (halved_width, halved_height) = chroma_halved(pix_fmt);
    let odd_container_crop = video.cropping.is_some_and(|crop| {
        let odd = |pixels: u32| pixels % 2 == 1;
        (halved_width && (odd(crop.left) || odd(crop.right)))
            || (halved_height && (odd(crop.top) || odd(crop.bottom)))
    });
    if odd_container_crop {
        errors.push(SpecError::EncodeOddContainerCrop { track });
    }

    // an encode without a Dolby Vision intent implies one
    let implied = implied_dolby_vision(video, set, container, into_webm);
    let dolby_vision = set.dolby_vision.as_ref().or(implied.as_ref());
    let source = dolby_vision.map_or(&RpuSource::Track, |dv| &dv.source);
    let target = dolby_vision.map_or(DvTarget::Keep, |dv| dv.target);
    if bakes_fel(encode, video, container) {
        errors.extend(bake_blockers(
            track, encode, source, target, video, container,
        ));
    } else if encode_rules_out(source, target, video, Some(set), container, into_webm) {
        errors.push(SpecError::EncodeDropsEnhancementLayer { track, codec });
    }

    errors
}

/// What stops the encoder of `encode` from taking the picture of the
/// video `track`, or the encode's settings. The encoder must encode the
/// codec
fn encoder_blockers(track: TrackRef, encode: &VideoEncode, video: &VideoTrack) -> Vec<SpecError> {
    let (codec, encoder) = (encode.codec, encode.encoder);
    let mut errors = Vec::new();

    let untaken = video
        .pix_fmt
        .as_deref()
        .filter(|f| !encoder.takes(codec, f));
    if let Some(pix_fmt) = untaken {
        errors.push(SpecError::EncodePixelFormat {
            track,
            encoder,
            codec,
            pix_fmt: pix_fmt.to_owned(),
        });
    } else if encoder.on_gpu() && decodes_full_range(video) {
        errors.push(SpecError::EncodeFullRange {
            track,
            encoder,
            codec,
        });
    }

    match &encode.settings {
        EncoderSettings::Simple {
            quality,
            preset,
            parallelism,
        } => errors.extend(simple_settings_blockers(
            track,
            encode,
            *quality,
            *preset,
            *parallelism,
        )),
        EncoderSettings::Expert { parameters, .. } => {
            errors.extend(expert_settings_blockers(track, encode, parameters));
        }
    }

    errors
}

/// What the table of the encoder of `encode` has against the parameters of
/// its expert setting, a sentence for each, without the track. Empty for a
/// simple setting, and for an encoder without a table
pub fn expert_parameter_problems(encode: &VideoEncode) -> Vec<String> {
    let EncoderSettings::Expert { parameters, .. } = &encode.settings else {
        return Vec::new();
    };
    let problems = worded_parameter_problems(encode.codec, encode.encoder, parameters);

    (problems.into_iter()).map(|(_, problem)| problem).collect()
}

/// What the table of `encoder` for `codec` has against `parameters`: each
/// parameter it cannot be given, by the name `parameters` call it, with a
/// sentence that says why. Empty for an encoder without a table
pub fn worded_parameter_problems(
    codec: VideoCodec,
    encoder: VideoEncoder,
    parameters: &EncoderParameters,
) -> Vec<(String, String)> {
    let Some(table) = table_of(codec, encoder) else {
        return Vec::new();
    };

    let worded = (parameter_problems(table, parameters).into_iter()).map(|(name, problem)| {
        let problem = parameter_problem(encoder, codec, &name, &problem);

        (name, problem)
    });

    worded.collect()
}

/// What the table of the encoder of `encode` has against `parameters`
fn expert_settings_blockers(
    track: TrackRef,
    encode: &VideoEncode,
    parameters: &EncoderParameters,
) -> Vec<SpecError> {
    let (codec, encoder) = (encode.codec, encode.encoder);
    let Some(table) = table_of(codec, encoder) else {
        return Vec::new();
    };

    let problems = parameter_problems(table, parameters).into_iter();

    problems
        .map(|(name, problem)| SpecError::EncoderParameter {
            track,
            encoder,
            codec,
            name,
            problem,
        })
        .collect()
}

/// What stops the encoder of `encode` from taking `quality`, `preset` or
/// `parallelism`, the simple settings of the encode of `track`
fn simple_settings_blockers(
    track: TrackRef,
    encode: &VideoEncode,
    quality: u8,
    preset: Option<Preset>,
    parallelism: Option<u8>,
) -> Vec<SpecError> {
    let (codec, encoder) = (encode.codec, encode.encoder);
    let mut errors = Vec::new();

    if !encoder.quality_scale(codec).range.contains(&quality) {
        errors.push(SpecError::EncodeQuality {
            track,
            encoder,
            codec,
            quality,
        });
    }

    let presets = encoder.presets(codec);
    let wrong_preset = match preset {
        Some(preset) => !presets.contains(&preset),
        None => !presets.is_empty(),
    };
    if wrong_preset {
        errors.push(SpecError::EncodePreset {
            track,
            encoder,
            codec,
            preset,
        });
    }

    if let Some(level) = parallelism
        && (!encoder.takes_parallelism(codec) || !SVT_AV1_PARALLELISM.contains(&level))
    {
        errors.push(SpecError::EncodeParallelism {
            track,
            encoder,
            codec,
            level,
        });
    }

    errors
}

/// What stops `encode` from baking the layers of the video `track`. Its
/// RPUs come from `source` and are written as `target`. `container` is the
/// file the track is in
fn bake_blockers(
    track: TrackRef,
    encode: &VideoEncode,
    source: &RpuSource,
    target: DvTarget,
    video: &VideoTrack,
    container: &ContainerInfo,
) -> Vec<SpecError> {
    // a MEL holds nothing to bake, whether or not its layers can be read
    if has_mel(video) {
        return vec![SpecError::BakeMel { track }];
    }

    // the missing layers stop the bake, so its RPUs are not checked
    if let Some(refusal) = mp4_bake_refusal(video, container) {
        return vec![SpecError::BakeMp4Refused { track, refusal }];
    }
    if !has_bakeable_layers(video, container) {
        return vec![SpecError::BakeWithoutLayers { track }];
    }

    let mut errors = Vec::new();
    // removed RPUs are written nowhere, wherever they come from
    if target != DvTarget::Removed {
        if *source != RpuSource::Track {
            errors.push(SpecError::BakeForeignRpus { track });
        }
        if target != DvTarget::Profile81 {
            errors.push(SpecError::BakeDolbyVisionTarget {
                track,
                codec: encode.codec,
            });
        }
    }

    errors
}

/// The error of a job whose video encodes in `spec` ask for two different
/// GPU encoders, or one GPU encoder of two codecs, whichever files their
/// tracks are of. remuxkit's muxer runs every encode of a job in one step,
/// and a step's trial runs once, of one encoder and one codec. A CPU
/// encode beside a GPU encoder is allowed
pub(super) fn mixed_gpu_encoders(spec: &RemuxSpec) -> Option<SpecError> {
    let gpu_encodes = spec.transforms.iter().filter_map(|t| {
        let encoder = t.intents.video()?.encode.as_ref()?.codec_encoder();
        encoder.on_gpu().then_some((t.track, encoder))
    });
    let mut encodes: Vec<(TrackRef, CodecEncoder)> = gpu_encodes.collect();
    encodes.sort_by_key(|(track, _)| *track);
    let first = encodes.first()?.1;
    let mixed = encodes.iter().any(|&(_, encoder)| encoder != first);

    mixed.then(|| SpecError::EncodeEncodersMixed {
        encodes: (encodes.into_iter())
            .map(|(track, encoder)| (track, encoder.encoder, encoder.codec))
            .collect(),
    })
}
