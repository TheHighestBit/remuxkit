//! Which transport streams and program streams the muxer writes through
//! ffmpeg's pipe, and which it refuses, by what the probe found of their
//! tracks: VC-1, and a Blu-ray's LPCM by the sample format its decoder gives

use std::sync::Arc;

use super::graph::anchor;
use super::mux::muxes;
use super::{Step, compile};
use crate::mux::{Mux, Remuxing, Source};
use crate::plan::PlanContext;
use crate::probe::{FfprobeValue, MediaInfo, Track};
use crate::spec::RemuxSpec;
use crate::testing::{audio, info, plan_context, video};

/// `track` of `codec`, from 0, as ffprobe prints it with `members` beside
/// its start
fn printed(mut track: Track, codec: &str, members: &[(&str, &str)]) -> Track {
    let scalar = |value: serde_json::Value| FfprobeValue::Scalar(value);
    let mut printed = vec![
        ("start_pts".to_owned(), scalar(0.into())),
        ("time_base".to_owned(), scalar("1/90000".into())),
    ];
    printed
        .extend((members.iter()).map(|(key, value)| ((*key).to_owned(), scalar((*value).into()))));
    let common = track.common_mut().unwrap();
    common.codec = codec.to_owned();
    common.start_secs = Some(0.0);
    common.ffprobe = Some(Arc::new(printed));

    track
}

/// A transport stream of `tracks`
fn transport_stream(tracks: Vec<Track>) -> MediaInfo {
    let mut file = info(tracks);
    file.container.format = Some("mpegts".to_owned());
    file.container.start_secs = Some(0.0);
    file.container.duration_secs = Some(60.0);

    file
}

/// The spec that keeps every track of `file`
fn keeping_all(file: &MediaInfo) -> RemuxSpec {
    RemuxSpec::keeping_all(file, "in", "out.mkv")
}

/// What ffmpeg's pipe of the job that keeps every track of `file` takes
fn remuxing(file: &MediaInfo) -> Remuxing {
    let spec = keeping_all(file);
    let context = PlanContext {
        sources: vec![file.clone()],
        ..plan_context(file)
    };
    let graph = compile(&spec, &context, anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux: Option<Mux> = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });

    match mux.expect("the muxer writes the output").sources.remove(0) {
        Source::Remuxed(remuxing) => *remuxing,
        other => panic!("{other:?}"),
    }
}

/// mkvmerge writes a transport stream's VC-1 at the times its frames are
/// decoded at, as ffmpeg's pipe has them [measured]. Its frames are copied
#[test]
fn a_transport_stream_with_vc1_goes_to_the_muxer() {
    let film = transport_stream(vec![
        printed(video(0), "vc1", &[]),
        printed(audio(1), "ac3", &[]),
    ]);

    assert!(muxes(&keeping_all(&film), std::slice::from_ref(&film)));
    assert_eq!(remuxing(&film).codecs, Vec::new());
}

/// ffmpeg's decoder of a Blu-ray's LPCM gives 16 bits as `s16`, and 24 bits
/// as `s32` (`libavcodec/pcm-bluray.c`). The pipe writes 16 bits with the
/// `pcm_s16le` encoder and 24 bits with `pcm_s24le`, and copies every other
/// stream. A track whose sample format ffprobe did not read is refused
#[test]
fn bluray_lpcm_of_16_or_24_bits_goes_to_the_muxer_as_pcm_of_its_bits() {
    let film = |sample_format: &str| {
        transport_stream(vec![
            printed(video(0), "h264", &[]),
            printed(audio(1), "pcm_bluray", &[("sample_fmt", sample_format)]),
            printed(audio(2), "ac3", &[("sample_fmt", "fltp")]),
        ])
    };

    for (sample_format, encoder) in [("s16", "pcm_s16le"), ("s32", "pcm_s24le")] {
        let file = film(sample_format);
        assert!(muxes(&keeping_all(&file), std::slice::from_ref(&file)));
        assert_eq!(remuxing(&file).codecs, [(1, encoder)]);
    }

    let unread = film("unknown");
    assert!(!muxes(&keeping_all(&unread), std::slice::from_ref(&unread)));
}
