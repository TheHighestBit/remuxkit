use super::mkvmerge_move::reader_starts_kept_tracks;
use crate::probe::{MediaInfo, TrackKind};
use crate::spec::{RemuxSpec, TrackRef, TrackSelection};

/// An input of mkvmerge that reads one video track of an MP4 file alone
#[derive(Debug)]
pub(super) struct VideoInput {
    /// The input's file id in the lowered spec
    pub(super) file: usize,
    /// The file id of the MP4 file that the input reads again
    pub(super) source: usize,
}

/// Adds an extra to `lowered`, and its probe to `probes`, for each video
/// track that `lowered` copies from an MP4 file of `spec` beside another
/// copied track of that file. Returns the added inputs.
///
/// mkvmerge's MP4 reader flushes every track of an input when one of them
/// runs out of samples (`r_qtmp4.cpp:1798-1811`). The HEVC packetizer then
/// loses the frames after the video's last keyframe. A video read alone
/// ends with its own samples.
///
/// mkvmerge moves each input by its own earliest track. A sync puts the
/// tracks of each input of the file where one input would put them. The
/// sync is the difference of two moves. Each is right on the clock of
/// remuxkit's reader alone. So a file is read again only when the reader
/// starts every track of it that `spec` keeps and mkvmerge reads.
///
/// A track mkvmerge does not read is not another track. A file whose
/// copied tracks are all video keeps the first of them in its own input
pub(super) fn read_mp4_videos_alone(
    spec: &RemuxSpec,
    lowered: &mut RemuxSpec,
    probes: &mut Vec<MediaInfo>,
) -> Vec<VideoInput> {
    let mut inputs = Vec::new();
    for source in 0..=spec.extras.len() {
        let mp4 = probes.get(source).filter(|p| p.container.is_mp4());
        let (Some(probe), Some(path)) = (mp4, spec.source_path(source)) else {
            continue;
        };
        if !reader_starts_kept_tracks(spec, probe, source) {
            continue;
        }

        let read_by_mkvmerge = |track: &&TrackSelection| {
            let facts = probe.track(track.id).and_then(|(_, common)| common.mp4);
            track.source == source && facts.is_some_and(|f| f.unread_by_mkvmerge.is_none())
        };
        let read: Vec<&TrackSelection> = lowered.tracks.iter().filter(read_by_mkvmerge).collect();
        let videos: Vec<TrackRef> = (read.iter())
            .filter(|t| t.kind == TrackKind::Video)
            .map(|t| t.track_ref())
            .collect();
        let kept_in_file = usize::from(read.len() == videos.len());
        let alone = videos.get(kept_in_file..).unwrap_or_default();
        for &video in alone {
            lowered.extras.push(path.to_owned());
            let file = lowered.extras.len();
            probes.push(probes[source].clone());
            if let Some(selection) = lowered.track_mut(video) {
                selection.source = file;
            }

            inputs.push(VideoInput { file, source });
        }
    }

    inputs
}
