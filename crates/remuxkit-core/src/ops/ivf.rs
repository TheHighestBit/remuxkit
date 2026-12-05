use std::path::Path;

use crate::dovi::{frame_rate_fraction, mapping_edits};
use crate::mux::IvfFile;
use crate::plan::PlanContext;
use crate::probe::{MediaInfo, Track};
use crate::spec::{DolbyVision, VideoCodec};

/// Whether remuxkit's IVF reader reads the file of `probe`: an IVF file of
/// one track of AV1 whose first frame holds a sequence header. The reader
/// makes the track's entry of that header
pub(super) fn reads_file(probe: &MediaInfo) -> bool {
    let [Track::Video(video)] = &probe.tracks[..] else {
        return false;
    };
    let av1 = VideoCodec::of(video) == Some(VideoCodec::Av1);

    probe.container.is_ivf() && av1 && video.coded.is_some()
}

/// What the mux reads the IVF file `path` with, the file of `probe`.
/// `context` holds what the metadata files hold.
///
/// The track's frame rate is the probe's, as mkvmerge's mux of the file
/// takes it on today's route. A track whose first frame holds an RPU gets
/// the record of profile 10 that the pass of that route writes
/// (`Pass::dovi`)
pub(super) fn ivf_file(probe: &MediaInfo, context: &PlanContext, path: &Path) -> IvfFile {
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
