use super::remux_refusals::{BareH264Refusal, FileRefusal};
use crate::probe::{MediaInfo, Track};

/// The name ffprobe gives H.264
const H264: &str = "h264";

/// Whether remuxkit's framer reads the file of `probe`. `None` for a file
/// that is no bare H.264 stream of one track of H.264. The refusal of such
/// a stream that the framer does not read.
///
/// The framer reads a stream whose first SPS reads. The SPS counts its
/// pictures' order by type 0 or 2, and its pictures are frames alone. A
/// stream that allows fields may hold frames alone. Only a read of the
/// whole stream would tell, so such a stream is refused
pub(super) fn read_or_refused(probe: &MediaInfo) -> Option<Result<(), FileRefusal>> {
    let container = &probe.container;
    let one_track =
        matches!(&probe.tracks[..], [Track::Video(video)] if video.common.codec == H264);
    if !container.is_h264_stream() || !one_track {
        return None;
    }

    let refusal = match container.h264_first_sps {
        None => Some(BareH264Refusal::SpsUnread),
        Some(sps) if !matches!(sps.pic_order_cnt_type, 0 | 2) => {
            let order_type = sps.pic_order_cnt_type;
            Some(BareH264Refusal::PictureOrderType { order_type })
        }
        Some(sps) if !sps.frames_alone => Some(BareH264Refusal::FieldsAllowed),
        Some(_) => None,
    };

    Some(refusal.map_or(Ok(()), |refusal| Err(FileRefusal::BareH264(refusal))))
}

/// Whether remuxkit's framer reads the file of `probe`, a bare H.264
/// stream (`read_or_refused`)
pub(super) fn reads_file(probe: &MediaInfo) -> bool {
    matches!(read_or_refused(probe), Some(Ok(())))
}
