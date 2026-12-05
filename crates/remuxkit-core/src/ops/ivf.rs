use std::path::Path;

use crate::dovi::{frame_rate_fraction, mapping_edits};
use crate::mux::{IvfFile, Source, VpxCodec, VpxIvfFile};
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, Track};
use crate::spec::{DolbyVision, VideoCodec};

/// Whether remuxkit's IVF reader reads the file of `probe`: an IVF file of
/// one track whose frames the probe timed. The track is AV1 whose first
/// frame holds a sequence header, or it is VP8 or VP9. The reader makes an
/// AV1 track's entry of that header.
///
/// The reader fails on a file whose header names no frame rate, and on one
/// that holds no whole frame. The probe's read of the frames' times tells
/// of both (`ContainerInfo::ivf_frames_timed`). The reader fails on a frame
/// that does not follow the frame ahead of it, which the same read finds
/// (`ContainerInfo::ivf_frame_out_of_order`). It fails on a frame whose
/// time does not fit 64 bits of nanoseconds too
/// (`ContainerInfo::ivf_frame_time_too_large`).
///
/// The reader fails on a file of VP8 or VP9 whose header states a side of
/// 0 and that holds no key frame that states a size. The probe reads the
/// first frame of such a file alone (`ContainerInfo::ivf_size_unstated`).
/// A file whose first key frame lies later is refused too
pub(super) fn reads_file(probe: &MediaInfo) -> bool {
    let [Track::Video(video)] = &probe.tracks[..] else {
        return false;
    };
    let av1 = VideoCodec::of(video) == Some(VideoCodec::Av1) && video.coded.is_some();
    let vpx = VpxCodec::of(&video.common.codec).is_some();
    let container = &probe.container;
    let frames_read = container.ivf_frames_timed
        && container.ivf_frame_out_of_order.is_none()
        && container.ivf_frame_time_too_large.is_none()
        && !container.ivf_size_unstated;

    container.is_ivf() && frames_read && (av1 || vpx)
}

/// What the mux reads the IVF file `path` as, the file of `probe`, which
/// remuxkit's IVF reader reads (`reads_file`). `context` holds what the
/// metadata files hold. A file of VP8 or VP9 is read at the probe's frame
/// rate, as one of AV1 is (`ivf_file`)
pub(super) fn ivf_source(probe: &MediaInfo, context: &PlanContext, path: &Path) -> Source {
    let video = probe.tracks.iter().find_map(|track| match track {
        Track::Video(video) => Some(video.as_ref()),
        _ => None,
    });
    let vpx = video.and_then(|video| Some((VpxCodec::of(&video.common.codec)?, video)));

    match vpx {
        Some((codec, video)) => Source::VpxIvf(VpxIvfFile {
            path: path.to_owned(),
            codec,
            frame_rate: frame_rate_fraction(video),
        }),
        None => Source::Ivf(ivf_file(probe, context, path)),
    }
}

/// What the mux reads the IVF file `path` of AV1 with, the file of `probe`.
/// `context` holds what the metadata files hold.
///
/// The track's frame rate is the probe's, as mkvmerge's mux of the file
/// takes it on today's route. A track whose first frame holds an RPU gets
/// the record of profile 10 that the pass of that route writes
/// (`Pass::dovi`)
fn ivf_file(probe: &MediaInfo, context: &PlanContext, path: &Path) -> IvfFile {
    let video = probe.tracks.iter().find_map(|track| match track {
        Track::Video(video) => Some(video.as_ref()),
        _ => None,
    });
    let recorded = video.filter(|video| video.rpu.is_some()).and_then(|video| {
        let dolby_vision = DolbyVision::default();
        mapping_edits(
            Some(&dolby_vision),
            None,
            video,
            VideoCodec::Av1,
            &context.files,
        )
    });

    IvfFile {
        path: path.to_owned(),
        frame_rate: video.and_then(frame_rate_fraction),
        mappings: recorded.map(|edits| edits.add).unwrap_or_default(),
        times: None,
    }
}
