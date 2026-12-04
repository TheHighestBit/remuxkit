//! Verify counts the frames of a track that remuxkit's muxer converts, as it
//! counts a kept track's. The muxer gives the track's pass each frame of the
//! track, and the pass gives one frame back for each it takes. A track is
//! short where it lacks more than one frame, and more than a quarter of a
//! second of them. A track without a count is short where it ends more than
//! a quarter of a second early. Each case is worked out by hand from the
//! source's probe

use std::slice::from_ref;

use super::mp4_pass_tests::{VIDEO, mp4_of, video_mut};
use super::mux::muxes;
use super::remux::verify;
use crate::probe::{MediaInfo, Track};
use crate::spec::{
    DolbyVision, DvTarget, Hdr10Plus, Intents, RemuxSpec, TrackTransform, VideoIntents,
};
use crate::testing::{as_av1_track, audio, dolby_vision_7, matroska_info, plan_context, video};

/// `probe` whose video starts at 0, lasts `duration` seconds and counts
/// `frames`
fn with_video_of(mut probe: MediaInfo, frames: Option<u64>, duration: f64) -> MediaInfo {
    let common = &mut video_mut(&mut probe).common;
    (common.frames, common.duration_secs) = (frames, Some(duration));
    common.start_secs = Some(0.0);

    probe
}

/// The job that keeps every track of `probe` and converts its video by
/// `set`
fn converting(probe: &MediaInfo, input: &str, set: VideoIntents) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, input, "out.mkv");
    spec.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(set),
    }];
    assert!(muxes(&spec, from_ref(probe)), "the muxer writes the job");

    spec
}

/// A profile 7 video of a Matroska file converted to 8.1, and an AV1 video
/// of a Matroska file without its HDR10+. Each sits beside an audio track,
/// and its statistics count `frames` over `duration` seconds
fn matroska_conversions(frames: Option<u64>, duration: f64) -> Vec<(MediaInfo, RemuxSpec)> {
    let to_81 = VideoIntents {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    let without_hdr10plus = VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..VideoIntents::default()
    };
    let mut av1 = video(0);
    let Track::Video(as_av1) = &mut av1 else {
        unreachable!("a video track")
    };
    as_av1_track(as_av1);

    [(dolby_vision_7(0), to_81), (av1, without_hdr10plus)]
        .into_iter()
        .map(|(video, set)| {
            let probe = matroska_info(vec![video, audio(1)]);
            let probe = with_video_of(probe, frames, duration);
            let spec = converting(&probe, "in.mkv", set);
            (probe, spec)
        })
        .collect()
}

/// The lines of the frames and the length that verify finds of the job of
/// `spec` on `source`, where the output's video counts `frames` and lasts
/// `duration` seconds
fn counted(
    spec: &RemuxSpec,
    source: &MediaInfo,
    frames: Option<u64>,
    duration: f64,
) -> Vec<String> {
    let mut written = with_video_of(source.clone(), frames, duration);
    written.container.format = Some("matroska,webm".to_owned());
    let found = verify(spec, &plan_context(source), &written, &[]);
    let of_counts = found
        .into_iter()
        .filter(|divergence| matches!(divergence.field.as_str(), "frames" | "duration"));

    of_counts.map(|divergence| divergence.to_string()).collect()
}

/// A converted video of 72 frames over 3 s lacks 0.25 s with 6 frames, which
/// the rule allows. It is short with 7. A video of 3 frames over 1.5 s
/// lacks 0.5 s with one frame, which the rule allows. It is short with 2
#[test]
fn verify_counts_the_frames_of_a_matroska_track_the_mux_converts() {
    for (source, spec) in matroska_conversions(Some(72), 3.0) {
        assert_eq!(counted(&spec, &source, Some(72), 3.0), Vec::<String>::new());
        assert_eq!(counted(&spec, &source, Some(66), 3.0), Vec::<String>::new());
        assert_eq!(
            counted(&spec, &source, Some(65), 3.0),
            ["track 0 frames: expected 72, got 65"]
        );
        assert_eq!(
            counted(&spec, &source, Some(59), 3.0),
            ["track 0 frames: expected 72, got 59"]
        );
    }

    for (source, spec) in matroska_conversions(Some(3), 1.5) {
        assert_eq!(counted(&spec, &source, Some(2), 1.5), Vec::<String>::new());
        assert_eq!(
            counted(&spec, &source, Some(1), 1.5),
            ["track 0 frames: expected 3, got 1"]
        );
    }
}

/// A converted video whose statistics count no frames is held to its
/// length. One that ends 0.25 s early is whole by the rule. One that ends
/// 0.3 s early is short
#[test]
fn verify_checks_the_length_of_a_matroska_track_the_mux_converts_without_a_count() {
    for (source, spec) in matroska_conversions(None, 3.0) {
        assert_eq!(counted(&spec, &source, None, 2.75), Vec::<String>::new());
        assert_eq!(
            counted(&spec, &source, None, 2.7),
            ["track 0 duration: expected 3.000 s, got 2.700 s"]
        );
    }
}

/// A converted video of an MP4 file whose reader counts no blocks of it is
/// held to its length, as a kept one is
#[test]
fn verify_checks_the_length_of_an_mp4_track_the_mux_converts_without_the_readers_count() {
    let probe = mp4_of(vec![dolby_vision_7(0), audio(1)], &[0, 0]);
    let source = with_video_of(probe, None, 3.0);
    let to_81 = VideoIntents {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    let spec = converting(&source, "in.mp4", to_81);

    assert_eq!(counted(&spec, &source, None, 2.75), Vec::<String>::new());
    assert_eq!(
        counted(&spec, &source, None, 2.7),
        ["track 0 duration: expected 3.000 s, got 2.700 s"]
    );
}
