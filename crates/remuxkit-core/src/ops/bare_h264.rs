use crate::probe::{MediaInfo, Track};

/// The name ffprobe gives H.264
const H264: &str = "h264";

/// Whether remuxkit's framer reads the file of `probe`: a bare H.264 stream
/// of one track of H.264, whose first SPS reads. The SPS counts its
/// pictures' order by type 0 or 2, and its pictures are frames alone
pub(super) fn reads_file(probe: &MediaInfo) -> bool {
    let container = &probe.container;
    let one_track =
        matches!(&probe.tracks[..], [Track::Video(video)] if video.common.codec == H264);
    let first_sps = container
        .h264_first_sps
        .filter(|_| container.is_h264_stream());
    // TODO: step 14: a stream that allows fields takes the framer; the plan refuses type 1
    let framed =
        first_sps.is_some_and(|sps| sps.frames_alone && matches!(sps.pic_order_cnt_type, 0 | 2));

    one_track && framed
}
