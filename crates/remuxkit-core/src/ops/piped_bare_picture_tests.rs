//! Which bare MPEG-1 and MPEG-2 video streams ffmpeg's pipe carries into
//! the muxer, and how ffmpeg reads them: held against the table of
//! docs/design/native-muxer.md, "Files that are not Matroska, after the
//! arc", and the streams' measured reads

use std::sync::Arc;

use super::graph::anchor;
use super::mux::muxes;
use super::remux_refusals_tests::{piped_file_refused, piped_track_refused};
use super::{PipedFileRefusal, PipedTrackRefusal, Step, compile};
use crate::mux::{Remuxing, Source};
use crate::plan::PlanContext;
use crate::probe::{FfprobeValue, MediaInfo};
use crate::spec::RemuxSpec;
use crate::testing::{info, plan_context, video};

/// A bare stream of `codec` as ffprobe prints it, whose first frame
/// ffmpeg's stream puts at `start_ticks` of 90 kHz. The probe says whether
/// it starts with a sequence header and an I picture
fn bare_stream(codec: &str, start_ticks: i64, starts_at_an_i_picture: bool) -> MediaInfo {
    let mut track = video(0);
    let scalar = |value: serde_json::Value| FfprobeValue::Scalar(value);
    let members = vec![
        ("start_pts".to_owned(), scalar(start_ticks.into())),
        ("time_base".to_owned(), scalar("1/90000".into())),
        ("has_b_frames".to_owned(), scalar(1.into())),
    ];
    let common = track.common_mut().unwrap();
    common.codec = codec.to_owned();
    common.start_secs = Some(start_ticks as f64 / 90_000.0);
    common.ffprobe = Some(Arc::new(members));
    let mut stream = info(vec![track]);
    stream.container.format = Some("mpegvideo".to_owned());
    stream.container.start_secs = Some(start_ticks as f64 / 90_000.0);
    stream.container.duration_secs = Some(4.0);
    stream.container.mpeg_video_starts_at_an_i_picture = starts_at_an_i_picture;

    stream
}

/// Whether the muxer writes the output that keeps every track of `file`
fn taken(file: &MediaInfo) -> bool {
    let spec = RemuxSpec::keeping_all(file, "in", "out.mkv");

    muxes(&spec, std::slice::from_ref(file))
}

/// What ffmpeg's pipe of the output that keeps every track of `file` takes
fn remuxing(file: &MediaInfo) -> Remuxing {
    let spec = RemuxSpec::keeping_all(file, "in", "out.mkv");
    let context = PlanContext {
        sources: vec![file.clone()],
        ..plan_context(file)
    };
    let graph = compile(&spec, &context, anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    match mux.expect("the muxer writes the output").sources.remove(0) {
        Source::Remuxed(remuxing) => *remuxing,
        other => panic!("{other:?}"),
    }
}

/// A bare MPEG-1 or MPEG-2 video stream goes to the muxer where the probe
/// read a sequence header and an I picture at its start. ffmpeg's stream
/// of one that starts otherwise leaves out each picture ahead of its first
/// I picture, and mkvmerge keeps the B pictures among them [measured]. Such
/// a stream is refused
#[test]
fn a_bare_mpeg_video_stream_goes_to_the_muxer_where_it_starts_at_an_i_picture() {
    for (codec, version) in [("mpeg2video", 2), ("mpeg1video", 1)] {
        assert!(taken(&bare_stream(codec, 0, true)), "{codec}");
        let refusal = PipedFileRefusal::MpegVideoNotAtAnIPicture { version };
        let refused = piped_file_refused(&bare_stream(codec, 0, false));
        assert_eq!(refused, Some(refusal), "{codec}");
    }
    // a codec the kind was not tested with
    let h264 = PipedTrackRefusal::CodecNotCarried {
        codec: "h264".to_owned(),
        kind: "a bare MPEG video stream",
    };
    assert_eq!(
        piped_track_refused(&bare_stream("h264", 0, true)),
        Some(h264)
    );
}

/// ffmpeg's Matroska muxer stops at the first frame of a bare stream
/// without `+genpts` [measured, ffmpeg n8.1]. The read times the frames by
/// their headers, and the file keeps its own times: ffmpeg's stream starts
/// the stream a frame late, and the file is not moved by it
#[test]
fn a_bare_stream_is_read_with_genpts_and_timed_by_its_headers() {
    let stream = bare_stream("mpeg2video", 3600, true);
    let remuxing = remuxing(&stream);
    assert_eq!(remuxing.input_options, ["-fflags", "+genpts"]);
    assert!(remuxing.bare_mpeg_video);
    assert_eq!(remuxing.moved_nanos, 0);
}

/// A program stream's MPEG-2 picture keeps the times of its PES packets.
/// The read does not time it by its headers
#[test]
fn a_program_streams_picture_is_not_timed_by_its_headers() {
    let mut program_stream = bare_stream("mpeg2video", 0, false);
    program_stream.container.format = Some("mpeg".to_owned());
    assert!(!remuxing(&program_stream).bare_mpeg_video);
}
