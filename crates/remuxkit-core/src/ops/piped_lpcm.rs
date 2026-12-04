use crate::probe::{FfprobeValue, MediaInfo, TrackCommon, member};
use crate::spec::RemuxSpec;

/// ffprobe's name of a Blu-ray's LPCM. ffmpeg's Matroska muxer has no
/// CodecID for it, so ffmpeg's pipe decodes it and writes PCM
const BLURAY_LPCM: &str = "pcm_bluray";

/// The encoder that writes a Blu-ray's LPCM as PCM, by the sample format
/// its decoder gives, as ffprobe names it. The decoder gives 16 bits as
/// `s16`, and 20 or 24 bits as `s32` (`libavcodec/pcm-bluray.c`)
// TODO: ("s32", "pcm_s24le") for 20 and 24 bits, once the bundle has the
// encoder (question 31)
const ENCODERS: [(&str, &str); 1] = [("s16", "pcm_s16le")];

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

/// The encoder of each Blu-ray LPCM stream that `spec` keeps of file
/// `source`, by the stream's index. `probe` is the file's probe. Every
/// other stream is copied
pub(super) fn lpcm_encoders(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
) -> Vec<(u64, &'static str)> {
    let kept = spec.tracks.iter().filter(|track| track.source == source);
    let encoders = kept.filter_map(|track| {
        let (_, common) = probe.track(track.id)?;
        Some((u64::from(common.index), pcm_encoder(common)?))
    });

    encoders.collect()
}
