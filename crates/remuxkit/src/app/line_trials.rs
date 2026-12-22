use std::sync::Arc;
use std::time::Duration;

use iced::Task;
use remuxkit_core::error::Error;
use remuxkit_core::ops::{self, TriedParameters, TriedTrack};
use remuxkit_core::spec::EncoderSettings;
use remuxkit_core::tools::Tools;

use super::{App, Message};
use crate::files::{FileEntry, FileId, LineTrial, LineTrialState, Probe};

/// How long a file's edits are still before the trial of its lines starts
const STILL: Duration = Duration::from_secs(1);

/// What a trial of the file's lines tries, on the GPUs `tools` names.
/// `None` for a file no trial is due for: one without a line, one whose
/// plan has an error, and one that has a job
fn tried_by(tools: &Tools, file: &FileEntry) -> Option<TriedParameters> {
    let Probe::Ready(session) = &file.probe else {
        return None;
    };
    let spec = &session.edits().spec;
    let has_a_line = spec.transforms.iter().any(|transform| {
        (transform.intents.video_encode())
            .is_some_and(|encode| matches!(encode.settings, EncoderSettings::Expert { .. }))
    });
    if !has_a_line || file.job.is_some() || !session.plan().errors.is_empty() {
        return None;
    }

    let tries = TriedParameters::of(tools, spec, session.context());

    (!tries.is_empty()).then_some(tries)
}

impl App {
    /// Brings each file's trial in step with its edits and the picked
    /// GPUs. A trial stays while it tries what the edits give. Edits that
    /// give something else replace it, which stops it if it runs. The new
    /// trial waits for the edits to be still, and the returned task tells
    /// when they have been.
    ///
    /// Files that are edited together share the trials of like lines, so
    /// that a season does not open an encoder for each episode. The first
    /// of them tries, and the others take what it finds
    pub(super) fn sync_line_trials(&mut self) -> Task<Message> {
        let mut timers = Vec::new();
        let mut trying: Vec<FileId> = Vec::new();
        let ids: Vec<FileId> = self.files.iter().map(|file| file.id).collect();
        for id in ids {
            let Some(file) = self.files.get(id) else {
                continue;
            };
            let tries = tried_by(&self.tools, file);
            let stands = file.line_trial.as_ref().is_some_and(|trial| {
                Some(&trial.tries) == tries.as_ref()
                    && !matches!(trial.state, LineTrialState::Awaited)
            });
            let together = self.bulk.holds(id);
            if stands {
                trying.extend(together.then_some(id));
                continue;
            }

            let like = tries.as_ref().filter(|_| together).and_then(|tries| {
                let mut trials =
                    (trying.iter()).filter_map(|other| self.files.get(*other)?.line_trial.as_ref());
                let trial = trials.find(|trial| tries.is_like(&trial.tries))?;

                Some(match &trial.state {
                    LineTrialState::Done(tried) => {
                        LineTrialState::Done(tries.take_result(&trial.tries, tried))
                    }
                    LineTrialState::Failed(error) => LineTrialState::Failed(error.clone()),
                    _ => LineTrialState::Awaited,
                })
            });
            let Some(file) = self.files.get_mut(id) else {
                continue;
            };
            let Some(tries) = tries else {
                file.line_trial = None;
                continue;
            };

            file.line_trial_turns += 1;
            let turn = file.line_trial_turns;
            let shares = like.is_some();
            file.line_trial = Some(LineTrial {
                tries,
                turn,
                state: like.unwrap_or(LineTrialState::Waiting),
            });
            if shares {
                continue;
            }
            trying.extend(together.then_some(id));
            // the timer is made on the runtime, once the task runs
            let still = async { tokio::time::sleep(STILL).await };
            timers.push(Task::perform(still, move |()| Message::LineStill(id, turn)));
        }

        Task::batch(timers)
    }

    /// Starts the file's trial of `turn`, if it still waits
    pub(super) fn on_line_still(&mut self, id: FileId, turn: u64) -> Task<Message> {
        let Some(file) = self.files.get_mut(id) else {
            return Task::none();
        };
        let Probe::Ready(session) = &file.probe else {
            return Task::none();
        };
        let waiting = (file.line_trial.as_mut())
            .filter(|trial| trial.turn == turn && matches!(trial.state, LineTrialState::Waiting));
        let Some(trial) = waiting else {
            return Task::none();
        };

        let tools = self.tools.clone();
        let (spec, context) = (session.edits().spec.clone(), session.context().clone());
        let trying = async move {
            let tried = ops::try_parameters(&tools, &spec, &context).await;

            tried.map_err(Arc::new)
        };
        let tried = move |tried| Message::LinesTried(id, turn, tried);
        let (task, handle) = Task::perform(trying, tried).abortable();
        trial.state = LineTrialState::Running {
            _stops_when_dropped: handle.abort_on_drop(),
        };

        task
    }

    /// Keeps what the file's trial of `turn` made of its lines. The result
    /// of a trial that was replaced is dropped
    pub(super) fn on_lines_tried(
        &mut self,
        id: FileId,
        turn: u64,
        tried: Result<Vec<TriedTrack>, Arc<Error>>,
    ) {
        let trial = (self.files.get_mut(id))
            .and_then(|file| file.line_trial.as_mut())
            .filter(|trial| trial.turn == turn);
        if let Some(trial) = trial {
            trial.state = match tried {
                Ok(tried) => LineTrialState::Done(tried),
                Err(error) => LineTrialState::Failed(error),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use iced::widget::text_editor::{Action, Edit, Motion};
    use remuxkit_core::job::JobError;
    use remuxkit_core::ops::ParameterTrial;
    use remuxkit_core::spec::TrackRef;
    use remuxkit_core::testing::{hdr10, numbered_matroska_info};

    use super::*;
    use crate::app::Shown;
    use crate::files::{JobState, LineStanding};
    use crate::jobs;
    use crate::workbench::{self, Scope, VideoEdit};

    const TRACK: TrackRef = TrackRef::input(0);

    /// An app whose one file has a video track. Its PROCESSING pane is
    /// open on the track, whose encode is in expert mode. A queued job
    /// waits
    fn app_with_a_line() -> (App, FileId) {
        let mut app = App::new(Tools::default());
        let (id, _) = app.files.open("m/in.mkv".into());
        let probe = numbered_matroska_info(vec![hdr10(0)]);
        app.files.get_mut(id).unwrap().probe = Probe::ready(probe, Path::new("m/in.mkv"));
        app.shown = Shown::File(id);
        app.paused = true;
        // the workbench takes the file with the first message, which
        // closes a pane opened before
        let _ = app.update(Message::Tick);
        send(
            &mut app,
            workbench::Message::Processing(Some(Scope::Track(TRACK))),
        );
        send(
            &mut app,
            workbench::Message::VideoEdit(TRACK, VideoEdit::Encode(true)),
        );
        let expert = VideoEdit::Expert(true, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, expert));

        (app, id)
    }

    fn send(app: &mut App, message: workbench::Message) {
        let _ = app.update(Message::Workbench(message));
    }

    /// Types `text` over the whole line of parameters of the track
    fn type_line(app: &mut App, text: &str) {
        let paste = Edit::Paste(Arc::new(text.to_owned()));
        send(
            app,
            workbench::Message::EncoderLine(TRACK, Action::SelectAll),
        );
        send(
            app,
            workbench::Message::EncoderLine(TRACK, Action::Edit(paste)),
        );
    }

    fn file(app: &App, id: FileId) -> &FileEntry {
        app.files.get(id).unwrap()
    }

    /// The turn of the file's trial
    fn turn(app: &App, id: FileId) -> Option<u64> {
        Some(file(app, id).line_trial.as_ref()?.turn)
    }

    /// How the track's line stands by the file's trial
    fn standing(app: &App, id: FileId) -> Option<LineStanding> {
        Some(file(app, id).line_trial.as_ref()?.at_line(TRACK))
    }

    /// Ends the file's trial of `turn` with what x265 made of the line
    fn end_trial(app: &mut App, id: FileId, turn: u64, trial: ParameterTrial) {
        let tried = TriedTrack {
            track: TRACK,
            encoder: "x265",
            trial,
        };
        let _ = app.update(Message::LineStill(id, turn));
        let _ = app.update(Message::LinesTried(id, turn, Ok(vec![tried])));
    }

    fn press_apply(app: &mut App) {
        let _ = app.update(Message::Jobs(jobs::Message::Remux));
    }

    fn queued(app: &App, id: FileId) -> bool {
        matches!(file(app, id).job, Some(JobState::Queued(_)))
    }

    #[test]
    fn apply_waits_for_the_trial_of_a_line_and_runs_once_it_passed() {
        let (mut app, id) = app_with_a_line();
        // the field shows nothing while the edits may go on
        assert_eq!(standing(&app, id), Some(LineStanding::Quiet));
        assert!(file(&app, id).trying_lines());
        press_apply(&mut app);
        assert!(!queued(&app, id));

        // the trial runs once the edits have been still, and Apply waits on
        let first = turn(&app, id).unwrap();
        let _ = app.update(Message::LineStill(id, first));
        assert_eq!(standing(&app, id), Some(LineStanding::Trying));
        press_apply(&mut app);
        assert!(!queued(&app, id));

        let passed = ParameterTrial::Passed { notes: Vec::new() };
        end_trial(&mut app, id, first, passed);
        assert_eq!(standing(&app, id), Some(LineStanding::Quiet));
        press_apply(&mut app);
        assert!(queued(&app, id));
        // the job tries the line itself
        assert_eq!(standing(&app, id), None);
    }

    #[test]
    fn a_line_its_encoder_refused_holds_apply_until_the_line_changes() {
        let (mut app, id) = app_with_a_line();
        let first = turn(&app, id).unwrap();
        let reasons = vec!["no such preset".to_owned()];
        let refused = ParameterTrial::Refused {
            reasons: reasons.clone(),
        };
        end_trial(&mut app, id, first, refused.clone());
        // the field's strip and the Jobs pane word it as the job would
        let as_a_job_words_it = JobError::ParameterTrial {
            track: TRACK,
            encoder: "x265",
            reasons,
        };
        let refusal = as_a_job_words_it.to_string();
        assert_eq!(
            standing(&app, id),
            Some(LineStanding::RefusedByEncoder(refusal.clone()))
        );
        assert_eq!(file(&app, id).line_refusals(), [refusal]);
        press_apply(&mut app);
        assert!(!queued(&app, id));

        // another line is tried anew
        type_line(&mut app, "--preset fast --crf 20");
        let second = turn(&app, id).unwrap();
        assert_ne!(second, first);
        assert_eq!(standing(&app, id), Some(LineStanding::Quiet));
        assert!(file(&app, id).trying_lines());
        assert_eq!(file(&app, id).line_refusals(), [""; 0]);

        // what the replaced trial made of the old line is dropped, and
        // its timer starts nothing
        end_trial(&mut app, id, first, refused);
        assert_eq!(standing(&app, id), Some(LineStanding::Quiet));
        assert!(file(&app, id).trying_lines());
    }

    #[test]
    fn a_trial_stands_while_the_edits_give_it_the_same_to_try() {
        let (mut app, id) = app_with_a_line();
        type_line(&mut app, "--preset fast --crf 20");
        let typed = turn(&app, id).unwrap();
        let notes = vec!["--rd-refine disabled".to_owned()];
        let noted = ParameterTrial::Passed {
            notes: notes.clone(),
        };
        end_trial(&mut app, id, typed, noted);
        // the strip names who says it
        let said = "x265 on video #0: --rd-refine disabled".to_owned();
        let stands = Some(LineStanding::Noted(vec![said]));
        assert_eq!(standing(&app, id), stands);

        // the same parameters typed with other spaces, and a message that
        // edits nothing
        type_line(&mut app, "--preset  fast   --crf 20");
        let _ = app.update(Message::Tick);
        assert_eq!(turn(&app, id), Some(typed));
        assert_eq!(standing(&app, id), stands);

        // another picture is another trial
        let crop = VideoEdit::CropSide(workbench::Side::Top, 20);
        send(&mut app, workbench::Message::VideoEdit(TRACK, crop));
        assert_ne!(turn(&app, id), Some(typed));
        assert_eq!(standing(&app, id), Some(LineStanding::Quiet));
        assert!(file(&app, id).trying_lines());
    }

    #[test]
    fn a_line_that_keeps_the_plan_from_a_job_is_not_tried() {
        let (mut app, id) = app_with_a_line();
        assert!(turn(&app, id).is_some());

        // remuxkit sets the frame rate itself
        type_line(&mut app, "--crf 18 --fps 25");
        assert_eq!(turn(&app, id), None);
        assert!(!file(&app, id).trying_lines());

        type_line(&mut app, "--crf 18");
        assert!(file(&app, id).trying_lines());

        // an encode without a line has nothing to try
        let simple = VideoEdit::Expert(false, None);
        send(&mut app, workbench::Message::VideoEdit(TRACK, simple));
        assert_eq!(turn(&app, id), None);
    }

    #[test]
    fn a_line_that_does_not_read_holds_the_job_with_that_reason_alone() {
        fn held(app: &App, id: FileId) -> Vec<String> {
            let Probe::Ready(session) = &file(app, id).probe else {
                unreachable!()
            };

            (session.plan().errors.iter())
                .map(ToString::to_string)
                .collect()
        }

        let (mut app, id) = app_with_a_line();
        // x265 has no such parameter
        type_line(&mut app, "--crf 18 --aq-mod 3");
        let of_the_name = held(&app, id);
        assert_eq!(of_the_name.len(), 1, "{of_the_name:?}");
        assert!(of_the_name[0].contains("\"aq-mod\""), "{of_the_name:?}");

        // the encode keeps the parameters that read last, and the name
        // among them is no longer in the field
        type_line(&mut app, "--crf 18 --aq-mode");
        let unread = held(&app, id);
        assert_eq!(unread.len(), 1, "{unread:?}");
        assert!(
            unread[0].contains("invalid encoder parameters"),
            "{unread:?}"
        );
        assert!(!unread[0].contains("\"aq-mod\""), "{unread:?}");

        type_line(&mut app, "--crf 18 --aq-mode 3");
        assert_eq!(held(&app, id), [""; 0]);
    }

    /// A line that does not read leaves the spec as it was. It is an edit
    /// all the same, and a key that changes no text is none
    #[test]
    fn a_line_typed_over_a_report_takes_the_report_away() {
        let (mut app, id) = app_with_a_line();
        app.files.get_mut(id).unwrap().job = Some(crate::files::failed_job());

        let to_the_start = Action::Move(Motion::DocumentStart);
        for action in [to_the_start, Action::Edit(Edit::Backspace)] {
            send(&mut app, workbench::Message::EncoderLine(TRACK, action));
        }
        assert!(file(&app, id).job.is_some(), "there is no text to remove");

        type_line(&mut app, "--crf 18 --aq-mode");
        assert!(file(&app, id).job.is_none());
    }

    #[test]
    fn a_trial_that_did_not_run_to_its_end_holds_no_job() {
        let (mut app, id) = app_with_a_line();
        let first = turn(&app, id).unwrap();
        let error = Error::Job(JobError::Encode {
            errors: vec!["the encoder did not open".to_owned()],
        });
        let said = error.to_string();
        let _ = app.update(Message::LineStill(id, first));
        let _ = app.update(Message::LinesTried(id, first, Err(Arc::new(error))));
        assert_eq!(standing(&app, id), Some(LineStanding::Noted(vec![said])));
        assert_eq!(file(&app, id).line_refusals(), [""; 0]);

        press_apply(&mut app);
        assert!(queued(&app, id));
    }
}
