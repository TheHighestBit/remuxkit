use super::{DvGoal, DvOutcome, toward};
use crate::plan::{PlanContext, plan};
use crate::probe::{ContainerInfo, DoviInfo, DvProfile, Enhancement, MediaInfo, Track, VideoTrack};
use crate::spec::{
    DolbyVision, DvTarget, Intents, RemuxSpec, TrackRef, TrackTransform, VideoEncode, VideoIntents,
};
use crate::testing::{
    fixture, green_mile_in_av1, matroska_info, plan_context, video, wide_pq_dolby_vision,
    x265_encode,
};

const VIDEO: TrackRef = TrackRef::input(0);

const REMOVE: DvGoal = DvGoal {
    target: DvTarget::Removed,
};

/// The video track of `probe` as `edit` changes it
fn edited(mut probe: MediaInfo, edit: impl FnOnce(&mut VideoTrack)) -> MediaInfo {
    let Track::Video(video) = &mut probe.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    edit(video);

    probe
}

/// A Matroska file with one HEVC track of `profile` on a PQ picture, with a
/// record of the profile and an RPU of `rpu_profile`
fn recorded(profile: DvProfile, rpu_profile: u8, layer: Option<Enhancement>) -> MediaInfo {
    let compat_id = match profile {
        DvProfile::P8 { compat_id } | DvProfile::P10 { compat_id } => compat_id,
        DvProfile::P5 | DvProfile::P7 | DvProfile::Other(_) => 0,
    };
    let record = DoviInfo {
        profile: profile.number(),
        level: 6,
        rpu_present: true,
        el_present: layer.is_some(),
        bl_present: true,
        compat_id,
    };
    let track = wide_pq_dolby_vision(0, profile, rpu_profile, layer);

    edited(matroska_info(vec![track]), |video| {
        video.dovi = Some(record);
    })
}

fn p7(layer: Option<Enhancement>) -> MediaInfo {
    recorded(DvProfile::P7, 7, layer)
}

fn p8_1() -> MediaInfo {
    recorded(DvProfile::P8 { compat_id: 1 }, 8, None)
}

fn in_ts(mut probe: MediaInfo) -> MediaInfo {
    probe.container = ContainerInfo {
        format: Some("mpegts".to_owned()),
        ..ContainerInfo::default()
    };

    probe
}

/// The job that writes `probe` to `output`, whose video has the intents
/// `set`
fn job(probe: &MediaInfo, output: &str, set: VideoIntents) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", output);
    if set != VideoIntents::default() {
        spec.transforms.push(TrackTransform {
            track: VIDEO,
            intents: Intents::Video(set),
        });
    }

    spec
}

/// What `goal` comes to for the video of `spec`. A set must plan without
/// an error
fn decided(goal: DvGoal, spec: &RemuxSpec, context: &PlanContext) -> DvOutcome {
    let outcome = toward(&goal, VIDEO, spec, context);
    if let DvOutcome::Set(dolby_vision) = &outcome {
        let mut set = (spec.transform(VIDEO).and_then(Intents::video).cloned()).unwrap_or_default();
        set.dolby_vision = Some(dolby_vision.clone());
        let mut job = spec.clone();
        job.transforms = vec![TrackTransform {
            track: VIDEO,
            intents: Intents::Video(set),
        }];

        assert_eq!(plan(&job, context).errors, vec![], "of {dolby_vision:?}");
    }

    outcome
}

/// What `goal` comes to for the video of `probe`, remuxed with no other edit
fn remuxed(goal: DvGoal, probe: &MediaInfo) -> DvOutcome {
    let spec = job(probe, "out.mkv", VideoIntents::default());

    decided(goal, &spec, &plan_context(probe))
}

fn encoded(goal: DvGoal, probe: &MediaInfo, output: &str, encode: VideoEncode) -> DvOutcome {
    let set = VideoIntents {
        encode: Some(encode),
        ..VideoIntents::default()
    };

    decided(goal, &job(probe, output, set), &plan_context(probe))
}

fn set_to(target: DvTarget) -> DvOutcome {
    DvOutcome::Set(DolbyVision {
        target,
        ..DolbyVision::default()
    })
}

/// What the review says of a file with nothing to do, or of one that does
/// not meet the goal
fn said(outcome: DvOutcome) -> String {
    match outcome {
        DvOutcome::Set(set) => format!("set to {set:?}"),
        DvOutcome::Nothing(why) => why.to_string(),
        DvOutcome::Unmet(why) => format!("warns: {why}"),
    }
}

#[test]
fn every_track_with_dolby_vision_loses_it_when_it_is_removed() {
    let p5 = recorded(DvProfile::P5, 5, None);

    for probe in [p5, p7(Some(Enhancement::Fel)), p8_1(), green_mile_in_av1()] {
        assert_eq!(remuxed(REMOVE, &probe), set_to(DvTarget::Removed));
    }
}

/// The pass reads the frames as the file stores them
#[test]
fn a_track_whose_rpus_are_missing_or_unread_is_warned_of() {
    let unread = edited(fixture("transformers"), |video| video.rpu = None);
    let compressed = edited(p7(None), |video| {
        video.common.content_encoding_algorithms = Some("0".to_owned());
    });

    for (probe, why) in [
        (in_ts(unread.clone()), "not supported in this file format"),
        (unread, "its RPUs could not be read"),
        (compressed, "its frames are compressed or encrypted"),
    ] {
        let removed = said(remuxed(REMOVE, &probe));

        assert_eq!(removed, format!("warns: P7 not removed: {why}"));
    }
}

/// An encode carries the RPUs of a Matroska file's track, and none of a TS
/// file's
#[test]
fn an_encode_that_leaves_the_rpus_out_removes_them_by_itself() {
    let from_matroska = encoded(REMOVE, &p8_1(), "out.mkv", x265_encode());
    let from_ts = encoded(REMOVE, &in_ts(p8_1()), "out.mkv", x265_encode());

    assert_eq!(from_matroska, set_to(DvTarget::Removed));
    assert_eq!(said(from_ts), "the encode leaves Dolby Vision out");
}

#[test]
fn a_track_without_dolby_vision_has_none_to_remove() {
    let sdr = matroska_info(vec![video(0)]);

    assert_eq!(said(remuxed(REMOVE, &sdr)), "no Dolby Vision");
}
