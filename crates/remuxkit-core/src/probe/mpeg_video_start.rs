use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use super::ContainerInfo;

/// The format, as ffprobe names it, of a bare MPEG-1 or MPEG-2 video stream
const MPEG_VIDEO_FORMAT: &str = "mpegvideo";

/// The bytes of a stream's head that are read for its first picture.
/// mkvmerge reads as many of a bare stream for its first frame
/// (`src/input/r_mpeg_es.cpp`)
const HEAD_BYTES: u64 = 1 << 20;

/// The first bytes of the file `input`, as many as `HEAD_BYTES` or the whole
/// file where it is shorter
fn read_head(input: &Path) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    File::open(input)?.take(HEAD_BYTES).read_to_end(&mut head)?;

    Ok(head)
}

/// Whether the file `input` starts with a sequence header and an I picture
/// (`starts_at_an_i_picture`), where `container` says it is a bare MPEG-1
/// or MPEG-2 video stream. `false` for a file of another kind, and for a
/// file that cannot be read.
///
/// Must be called from within a tokio runtime
pub(super) async fn read_mpeg_video_start(input: &Path, container: &ContainerInfo) -> bool {
    if container.format.as_deref() != Some(MPEG_VIDEO_FORMAT) {
        return false;
    }

    let input = input.to_owned();
    let head = tokio::task::spawn_blocking(move || read_head(&input)).await;

    head.ok()
        .and_then(Result::ok)
        .is_some_and(|head| crate::mux::starts_at_an_i_picture(&head))
}
