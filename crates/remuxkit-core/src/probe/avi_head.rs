use std::path::Path;

use super::{AviStreamFacts, ContainerInfo, MediaInfo, Track};

/// The format, as ffprobe names it, of an AVI file
const AVI_FORMAT: &str = "avi";

/// The name ffprobe gives H.264
const H264: &str = "h264";

/// What the header list of the file `input` states of each of its streams,
/// and what each stream of H.264 says up to its first picture
/// (`read_avi_streams`), where `info` says it is an AVI file. `None`
/// for a file of another kind, and for a file whose header list does not
/// read.
///
/// Must be called from within a tokio runtime
pub(super) async fn read_avi_head(input: &Path, info: &MediaInfo) -> Option<Vec<AviStreamFacts>> {
    if !is_avi(&info.container) {
        return None;
    }

    let h264 = info.tracks.iter().filter_map(|track| match track {
        Track::Video(video) if video.common.codec == H264 => Some(u64::from(video.common.index)),
        _ => None,
    });
    let h264: Vec<u64> = h264.collect();
    let input = input.to_owned();
    let read = tokio::task::spawn_blocking(move || crate::mux::read_avi_streams(&input, &h264));

    read.await.ok().flatten()
}

/// Whether `container` is an AVI file's
fn is_avi(container: &ContainerInfo) -> bool {
    let names = container.format.as_deref().unwrap_or_default();

    names.split(',').any(|name| name == AVI_FORMAT)
}
