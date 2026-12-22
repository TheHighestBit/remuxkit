//! Tracks put back as their files have them

use remuxkit_core::changes::Change;
use remuxkit_core::plan::Plan;
use remuxkit_core::spec::TrackRef;

use super::edits::settle;
use crate::files::{Edits, FileEntry, FileId, Files};
use crate::workbench;

/// What an edit of `track` made of its file, by `plan`. That a track was
/// added is not an edit of it
fn edits_of(plan: &Plan, track: TrackRef) -> impl Iterator<Item = &Change> {
    plan.changes.iter().filter(move |change| match change {
        Change::Add { .. } => false,
        // the change is one for every track of the kind
        Change::Default { from, to, .. } => from.contains(&track) != to.contains(&track),
        _ => change.track() == Some(track),
    })
}

/// Whether `track` has an edit that [`put_back`] takes back
pub fn is_edited(plan: &Plan, edits: &Edits, track: TrackRef) -> bool {
    let asked = |question: &super::Question| question.tracks.contains(&track);

    edits_of(plan, track).next().is_some() || edits.questions.iter().any(asked)
}

/// Puts each of `tracks` back as its file has it, and drops the questions
/// about it
pub fn put_back(files: &mut Files, selected: &[FileId], tracks: &[(FileId, TrackRef)]) {
    for &(file, track) in tracks {
        // an excluded track shows its other edits only once it is kept again
        for _ in 0..3 {
            let Some(session) = files.get_mut(file).and_then(FileEntry::editable) else {
                break;
            };
            if !is_edited(session.plan(), session.edits(), track) {
                break;
            }

            let changes: Vec<Change> = edits_of(session.plan(), track).cloned().collect();
            session.edit(|context, edits| {
                drop_questions_about(edits, track);
                let mut state = workbench::State::default();
                for change in &changes {
                    match change {
                        // the default went to another track of the kind with
                        // this edit, and comes back from there. Without such
                        // a track, the others keep theirs
                        Change::Default { from, to, .. }
                            if to.iter().all(|track| from.contains(track)) =>
                        {
                            clear_default(edits, track);
                        }
                        _ => workbench::reset(&mut state, edits, &context.sources, change),
                    }
                }
            });
        }
    }

    settle(files, selected);
}

/// Has `track` be a default track again as its file has it
fn clear_default(edits: &mut Edits, track: TrackRef) {
    let kept_or_parked = edits.spec.tracks.iter_mut().chain(&mut edits.parked);
    for selection in kept_or_parked.filter(|of| of.track_ref() == track) {
        selection.default = None;
    }
}

/// Ends what is asked about `track`. A question about more tracks stays for
/// the others
fn drop_questions_about(edits: &mut Edits, track: TrackRef) {
    edits.questions.retain_mut(|question| {
        question.take_out(&[track]);
        !question.tracks.is_empty()
    });
}

/// Leaves `tracks` out of the later edits of their rows, or takes them back
/// in. The edits that wait for an answer there pass them by too
pub fn leave_out(files: &mut Files, tracks: &[(FileId, TrackRef)], out: bool) {
    for (file, track) in tracks {
        let Some(file) = files.get_mut(*file) else {
            continue;
        };
        let Some(session) = file.editable() else {
            continue;
        };
        session.edit(|_, edits| {
            edits.left_out.retain(|of| of != track);
            if out {
                edits.left_out.push(*track);
                drop_questions_about(edits, *track);
            }
        });
        // its crop would still come from the press that detects them all
        if out {
            file.stop_crop_detections(|of| of == *track);
        }
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::plan::PlanContext;
    use remuxkit_core::spec::TrackFlag;
    use remuxkit_core::testing::audio;

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::Probe;
    use crate::workbench::set::Tracks;

    fn edits(files: &Files) -> &Edits {
        match &files.iter().next().unwrap().probe {
            Probe::Ready(session) => session.edits(),
            _ => unreachable!("a read file"),
        }
    }

    fn edit(files: &mut Files, edit: impl FnOnce(&mut Tracks<'_>)) {
        let session = files.iter_mut().next().unwrap().editable().unwrap();
        session.edit(|context: &mut PlanContext, edits| edit(&mut Tracks::of(edits, context)));
    }

    #[test]
    fn a_track_comes_back_with_everything_it_had() {
        let mut files = rail(&[vec![audio(1), audio(2), audio(3)]]);
        let file = files.iter().next().unwrap().id;
        let before = edits(&files).spec.clone();
        let track = TrackRef::input(2);
        edit(&mut files, |tracks| {
            tracks.set_flag(track, TrackFlag::Default, true);
            tracks.set_flag(track, TrackFlag::Forced, true);
            tracks.set_language(track, "ja".to_owned());
            tracks.set_name(track, "Main".to_owned());
            tracks.keep(track, false);
        });
        assert_ne!(edits(&files).spec, before);

        put_back(&mut files, &[file], &[(file, track)]);
        assert_eq!(edits(&files).spec, before);
        assert!(edits(&files).parked.is_empty());
    }

    #[test]
    fn the_edits_of_other_tracks_stay() {
        let mut files = rail(&[vec![audio(1), audio(2), audio(3)]]);
        let file = files.iter().next().unwrap().id;
        let (one, other) = (TrackRef::input(2), TrackRef::input(3));
        edit(&mut files, |tracks| {
            tracks.set_name(one, "One".to_owned());
            tracks.set_name(other, "Other".to_owned());
            tracks.keep(other, false);
        });

        put_back(&mut files, &[file], &[(file, one)]);
        edit(&mut files, |tracks| {
            assert_ne!(tracks.name(one).as_deref(), Some("One"));
            assert_eq!(tracks.name(other).as_deref(), Some("Other"));
            assert!(!tracks.is_kept(other));
        });
    }
}
