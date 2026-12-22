use remuxkit_core::bulk::{DvGoal, DvOutcome, WhyNothing, toward};
use remuxkit_core::ops::probe_as_the_job_reads;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{
    Destination, DolbyVision, DvTarget, Intents, RemuxSpec, RpuSource, TrackRef, TrackSelection,
    VideoIntents,
};

use super::processing::match_dolby_vision_to_output;
use super::update::set_intents;
use crate::files::Edits;

/// The Dolby Vision that a bulk edit asked for in a file, and what that came
/// to there
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub goal: DvGoal,
    /// By kept video track, as of the last refresh
    pub outcomes: Vec<(TrackRef, DvOutcome)>,
}

/// Has the kept video tracks go toward `goal`, in place of the Dolby Vision
/// edits they have. `None` gives each track its own Dolby Vision back. The
/// active area, the level 6 and the CM version stay as they are
pub fn ask(edits: &mut Edits, context: &PlanContext, goal: Option<DvGoal>) {
    let tracks = kept_video_tracks(edits);
    // a set parked for WebM is of an edit that the goal takes the place of
    edits
        .dv_parked_for_webm
        .retain(|(track, _)| !tracks.contains(track));

    match goal {
        Some(goal) => {
            let outcomes = Vec::new();
            edits.asked = Some(Asked { goal, outcomes });
            follow(edits, context);
        }
        None => {
            edits.asked = None;
            for track in tracks {
                give_own_back(edits, context, track, true);
            }
        }
    }
}

/// Decides the goal again, since any edit can change what it comes to: an
/// encode leaves the RPUs out, a WebM file holds none. Every edit of a file
/// ends here (`Session::refresh`)
pub fn follow(edits: &mut Edits, context: &PlanContext) {
    let Some(goal) = edits.asked.as_ref().map(|asked| asked.goal) else {
        return;
    };

    let mut outcomes = Vec::new();
    for track in kept_video_tracks(edits) {
        let outcome = toward(&goal, track, &with_container(edits), context);
        match &outcome {
            DvOutcome::Set(set) => {
                let mut video = video_intents(&edits.spec, track);
                video.dolby_vision = Some(set.clone());
                set_intents(&mut edits.spec, track, Intents::Video(video));
            }
            DvOutcome::Nothing(why) => {
                let has_its_own = !matches!(
                    why,
                    WhyNothing::NoDolbyVision | WhyNothing::Hdr10Plus(_) | WhyNothing::Hdr10(_)
                );
                give_own_back(edits, context, track, has_its_own);
            }
            DvOutcome::Unmet(_) => give_own_back(edits, context, track, true),
        }
        outcomes.push((track, outcome));
    }

    edits.asked = Some(Asked { goal, outcomes });
}

/// Has `track` keep the Dolby Vision it came with, as far as its encode and
/// the output take it. A track that `has_its_own` keeps the edits of the
/// active area, the level 6 and the CM version. Without RPUs these have
/// nothing to change
fn give_own_back(edits: &mut Edits, context: &PlanContext, track: TrackRef, has_its_own: bool) {
    let before = video_intents(&edits.spec, track);
    let mut video = before.clone();
    video.dolby_vision = (before.dolby_vision.clone())
        .filter(|_| has_its_own)
        .map(|set| DolbyVision {
            source: RpuSource::Track,
            target: DvTarget::Keep,
            ..set
        })
        .filter(|set| !set.asks_nothing());

    let edited = video.dolby_vision.is_some();
    let into_webm = edits.keeps_in_webm(track);
    let intents = Intents::Video(video.clone());
    let read = probe_as_the_job_reads(&edits.spec, context, track, Some(&intents));
    if let Some(probe) = read.as_deref() {
        match_dolby_vision_to_output(&mut video, probe, track, &context.files, into_webm);
    }

    // a set that the encode needed is the encode's own, and goes with it
    edits.dv_by_encode.retain(|(of, _)| *of != track);
    if let Some(set) = video.dolby_vision.clone().filter(|_| !edited) {
        edits.dv_by_encode.push((track, set));
    }
    if video != before {
        set_intents(&mut edits.spec, track, Intents::Video(video));
    }
}

/// The spec with the destination it has once the container changes. A job
/// that only extracts has none, and a Dolby Vision set brings it back
fn with_container(edits: &Edits) -> RemuxSpec {
    match edits.parked_destination() {
        Some(parked) if matches!(edits.spec.destination, Destination::Untouched) => RemuxSpec {
            destination: parked.clone(),
            ..edits.spec.clone()
        },
        _ => edits.spec.clone(),
    }
}

fn kept_video_tracks(edits: &Edits) -> Vec<TrackRef> {
    let kept = edits.spec.tracks.iter();

    kept.filter(|track| track.kind == TrackKind::Video)
        .map(TrackSelection::track_ref)
        .collect()
}

fn video_intents(spec: &RemuxSpec, track: TrackRef) -> VideoIntents {
    let intents = spec.transform(track).and_then(Intents::video);

    intents.cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use iced::Task;
    use remuxkit_core::changes::Change;
    use remuxkit_core::probe::{DvProfile, HdrFormat, Track};
    use remuxkit_core::testing::{audio, dolby_vision_7, hdr10, numbered_matroska_info};

    use super::*;
    use crate::files::Session;
    use crate::workbench::processing::VideoEdit;
    use crate::workbench::{Message, State, reset, update};

    const VIDEO: TrackRef = TrackRef::input(0);

    fn session(video: Track) -> Session {
        let probe = numbered_matroska_info(vec![video, audio(1)]);

        Session::new(probe, Path::new("in.mkv"))
    }

    fn set_goal(session: &mut Session, target: Option<DvTarget>) {
        session.edit(|context, edits| ask(edits, context, target.map(DvGoal::of)));
    }

    /// An edit made on the file alone
    fn send(session: &mut Session, message: Message) {
        session.edit(|context, edits| {
            let _: Task<Message> = update(&mut State::default(), edits, context, message);
        });
    }

    fn set_of(session: &Session) -> Option<DolbyVision> {
        video_intents(&session.edits().spec, VIDEO).dolby_vision
    }

    fn target_of(session: &Session) -> Option<DvTarget> {
        set_of(session).map(|set| set.target)
    }

    #[test]
    fn a_goal_is_set_once_and_twice_is_the_same_as_once() {
        let mut session = session(dolby_vision_7(0));
        set_goal(&mut session, Some(DvTarget::Profile81));
        let once = session.edits().spec.clone();
        assert_eq!(target_of(&session), Some(DvTarget::Profile81));
        assert_eq!(session.plan().errors, []);

        set_goal(&mut session, Some(DvTarget::Profile81));
        assert_eq!(session.edits().spec, once);
    }

    #[test]
    fn no_goal_gives_the_track_its_own_dolby_vision_back() {
        let mut session = session(dolby_vision_7(0));
        let untouched = session.edits().spec.clone();
        for target in [DvTarget::Profile81, DvTarget::Removed] {
            set_goal(&mut session, Some(target));
            assert_ne!(session.edits().spec, untouched);
            set_goal(&mut session, None);
            assert_eq!(session.edits().spec, untouched);
        }
    }

    #[test]
    fn a_goal_replaces_the_files_own_edit_also_where_it_has_nothing_to_do() {
        let mut p81 = dolby_vision_7(0);
        let Track::Video(video) = &mut p81 else {
            unreachable!()
        };
        video.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
        let dovi = video.dovi.as_mut().unwrap();
        (dovi.profile, dovi.compat_id, dovi.el_present) = (8, 1, false);
        let rpu = video.rpu.as_mut().unwrap();
        (rpu.profile, rpu.enhancement) = (8, None);
        let mut session = session(p81);
        send(
            &mut session,
            Message::VideoEdit(VIDEO, VideoEdit::DolbyVision(true)),
        );
        send(
            &mut session,
            Message::VideoEdit(VIDEO, VideoEdit::Target(DvTarget::Removed)),
        );
        assert_eq!(target_of(&session), Some(DvTarget::Removed));

        set_goal(&mut session, Some(DvTarget::Profile81));
        let asked = session.edits().asked.clone().unwrap();
        assert!(matches!(
            asked.outcomes[..],
            [(VIDEO, DvOutcome::Nothing(WhyNothing::Already(_)))]
        ));
        assert_eq!(set_of(&session), None);
        assert!(session.plan().changes.is_empty());
    }

    #[test]
    fn a_track_without_dolby_vision_is_left_and_the_goal_is_still_held() {
        let mut session = session(hdr10(0));
        set_goal(&mut session, Some(DvTarget::Profile81));
        assert_eq!(set_of(&session), None);
        assert!(session.plan().changes.is_empty());
        assert!(session.edits().asked.is_some());
    }

    #[test]
    fn an_encode_that_starts_and_ends_leaves_the_goal_met() {
        let mut session = session(dolby_vision_7(0));
        set_goal(&mut session, Some(DvTarget::Profile81));
        let met = session.edits().spec.clone();
        for encodes in [true, false] {
            let encode = VideoEdit::Encode(encodes);
            send(&mut session, Message::VideoEdit(VIDEO, encode));
            assert!(session.edits().asked.is_some());
            assert_eq!(session.plan().errors, []);
        }
        assert_eq!(session.edits().spec, met);
    }

    #[test]
    fn an_edit_of_the_files_own_dolby_vision_ends_the_goal() {
        let edits = [
            VideoEdit::Target(DvTarget::Mel),
            VideoEdit::DolbyVision(false),
        ];
        for edit in edits {
            let mut session = session(dolby_vision_7(0));
            set_goal(&mut session, Some(DvTarget::Profile81));
            send(&mut session, Message::VideoEdit(VIDEO, edit));
            assert_eq!(session.edits().asked, None);
            assert_ne!(target_of(&session), Some(DvTarget::Profile81));
        }
    }

    #[test]
    fn a_change_taken_back_ends_the_goal() {
        let mut session = session(dolby_vision_7(0));
        set_goal(&mut session, Some(DvTarget::Profile81));
        let [change @ Change::Transform { .. }] = &session.plan().changes[..] else {
            panic!("the conversion alone")
        };
        let change = change.clone();
        session.edit(|context, edits| {
            reset(&mut State::default(), edits, &context.sources, &change);
        });
        assert_eq!(session.edits().asked, None);
        assert!(session.plan().changes.is_empty());
    }

    #[test]
    fn an_excluded_track_meets_the_goal_once_it_is_back() {
        let mut session = session(dolby_vision_7(0));
        send(&mut session, Message::Toggle(VIDEO));
        set_goal(&mut session, Some(DvTarget::Profile81));
        assert_eq!(set_of(&session), None);

        send(&mut session, Message::Toggle(VIDEO));
        assert_eq!(target_of(&session), Some(DvTarget::Profile81));
    }
}
