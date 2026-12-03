use crate::probe::{FfprobeValue, MediaInfo, TrackCommon, member};
use crate::spec::RemuxSpec;

/// Whether the probe says that each frame of `common` is shown in the order
/// it is decoded in. ffprobe prints how many frames the decoder holds back
/// before it shows one, as `has_b_frames`. A track that is not printed so
/// is not taken to be in that order
pub(super) fn shown_in_decode_order(common: &TrackCommon) -> bool {
    let printed = common.ffprobe.as_deref();
    let held_back = printed.and_then(|printed| match member(printed, "has_b_frames")? {
        FfprobeValue::Scalar(value) => value.as_u64(),
        FfprobeValue::Array(_) | FfprobeValue::Object(_) => None,
    });

    held_back == Some(0)
}

/// The index of each stream that `spec` keeps of file `source`, whose probe
/// is `probe`, where the pipe carries the stream only because each of its
/// frames is shown in the order it is decoded in. That is a stream of a
/// codec of `in_decode_order`.
///
/// ffprobe tells that order by the first headers of the stream alone. A
/// file joined of two parts can have B pictures in its second part
pub(super) fn carried_in_decode_order(
    spec: &RemuxSpec,
    probe: &MediaInfo,
    source: usize,
    in_decode_order: &[&str],
) -> Vec<u64> {
    let kept = |common: &TrackCommon| {
        let mut tracks = spec.tracks.iter().filter(|track| track.source == source);
        tracks.any(|track| track.id == u64::from(common.index))
    };
    let of_such_a_codec = |common: &TrackCommon| in_decode_order.contains(&common.codec.as_str());
    let streams =
        (probe.selectable()).filter(|(_, common)| kept(common) && of_such_a_codec(common));

    streams.map(|(_, common)| u64::from(common.index)).collect()
}
