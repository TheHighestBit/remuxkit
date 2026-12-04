//! The probe's read of whether a bare MPEG-1 or MPEG-2 video stream
//! starts with a sequence header and an I picture

use std::path::Path;

use super::ContainerInfo;
use super::mpeg_video_start::read_mpeg_video_start;
use crate::testing::{
    MPEG_25, MPEG_I_PICTURE, MPEG_P_PICTURE, Mpeg2Picture, mpeg_group_of_pictures, mpeg2_picture,
    mpeg2_sequence_header,
};

/// A stream of a sequence header, a group of pictures and a frame picture
/// of `coding`
fn stream_of(coding: u8) -> Vec<u8> {
    [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(true),
        mpeg2_picture(Mpeg2Picture::frame(0, coding)),
    ]
    .concat()
}

/// The probe reads the head of a file ffprobe names `mpegvideo`, and of no
/// other file. A stream whose first picture is an I picture behind a
/// sequence header starts at one. A file that cannot be read does not
#[tokio::test]
async fn the_probe_reads_where_a_bare_mpeg_video_stream_starts() {
    let dir = tempfile::tempdir().unwrap();
    let intra = dir.path().join("intra.m2v");
    std::fs::write(&intra, stream_of(MPEG_I_PICTURE)).unwrap();
    let predicted = dir.path().join("predicted.m2v");
    std::fs::write(&predicted, stream_of(MPEG_P_PICTURE)).unwrap();
    let read = |format: &str, path: &Path| {
        let container = ContainerInfo {
            format: Some(format.to_owned()),
            ..ContainerInfo::default()
        };
        let path = path.to_owned();
        async move { read_mpeg_video_start(&path, &container).await }
    };

    assert!(read("mpegvideo", &intra).await);
    assert!(!read("mpegvideo", &predicted).await);
    assert!(!read("mpeg", &intra).await);
    assert!(!read("mpegvideo", &dir.path().join("missing.m2v")).await);
}
