use crate::probe::{FfprobeValue, MediaInfo, TrackCommon, member};

/// ffprobe's name of a Blu-ray's LPCM. ffmpeg's Matroska muxer has no
/// CodecID for it, so ffmpeg's pipe decodes it and writes PCM
const BLURAY_LPCM: &str = "pcm_bluray";

/// The encoder that writes a Blu-ray's LPCM as PCM, by the sample format
/// its decoder gives, as ffprobe names it. The decoder gives 16 bits as
/// `s16`, and 24 bits as `s32` in their top 24 bits. It decodes no LPCM of
/// 20 bits (`libavcodec/pcm-bluray.c`)
const ENCODERS: [(&str, &str); 2] = [("s16", "pcm_s16le"), ("s32", "pcm_s24le")];

/// The encoder that writes `common`, a Blu-ray's LPCM, as PCM. `None` for a
/// track of another codec, and for LPCM of a sample format that no encoder
/// is listed for
fn pcm_encoder(common: &TrackCommon) -> Option<&'static str> {
    if common.codec != BLURAY_LPCM {
        return None;
    }

    let printed = common.ffprobe.as_deref()?;
    let sample_format = match member(printed, "sample_fmt")? {
        FfprobeValue::Scalar(value) => value.as_str()?,
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => return None,
    };
    let mut encoders = ENCODERS.iter();

    encoders
        .find(|(format, _)| *format == sample_format)
        .map(|(_, encoder)| *encoder)
}

/// Whether `common` is a Blu-ray's LPCM that ffmpeg's pipe has no encoder
/// for
pub(super) fn lpcm_without_an_encoder(common: &TrackCommon) -> bool {
    common.codec == BLURAY_LPCM && pcm_encoder(common).is_none()
}

/// The encoder of each Blu-ray LPCM stream of `read`, by the stream's
/// index. `read` holds the indexes of the streams that ffmpeg's pipe reads
/// of the file of `probe`. Every other stream is copied
pub(super) fn lpcm_encoders(probe: &MediaInfo, read: &[u64]) -> Vec<(u64, &'static str)> {
    let encoders = read.iter().filter_map(|id| {
        let (_, common) = probe.track(*id)?;
        Some((u64::from(common.index), pcm_encoder(common)?))
    });

    encoders.collect()
}
