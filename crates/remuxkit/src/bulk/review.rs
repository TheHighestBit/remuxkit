use std::collections::{BTreeSet, HashMap};
use std::iter;
use std::path::{MAIN_SEPARATOR, Path};

use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, scrollable, text};
use iced::{Center, Fill};
use remuxkit_core::bulk::{Clash, DvOutcome, FileUse, Job, WhyNothing, clashes};
use remuxkit_core::changes::Change;
use remuxkit_core::error::Error;
use remuxkit_core::job::{JobOutcome, JobReport, Verification};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::probe::display::{codec_label, format_size};
use remuxkit_core::spec::{Destination, SpecError, TrackSelection, same_path};

use super::summary::summary;
use super::table::sessions;
use super::{Message, State, output, outputs, questions};
use crate::files::{
    Container, FileEntry, FileId, Files, JobState, Probe, Run, Session, Standing, describe,
};
use crate::focus::{Area, Focus};
use crate::jobs::{SECTION_GAP, dim_line, heading, heading_of_buttons, plural};
use crate::theme::{self, Element};
use crate::widgets::{Tone, action, card_button, glyph_button, hinted, strip};

const APPLY: Id = Id::new("review.apply");
const RESET_ALL: Id = Id::new("review.reset_all");
const OPEN_FOLDER: Id = Id::new("review.open_folder");

/// What will happen to a selected file, in the order the review lists the
/// groups
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    /// An edit waits in the file for an answer
    NeedsDecision,
    WillChange,
    CannotRun,
    /// Something is still found out that the file's job depends on
    Waiting,
    Reading,
    Running,
    Queued,
    Failed,
    /// The job ended, but its output is not surely what was asked
    CheckThese,
    Done,
    NothingToDo,
}

/// What a press does to files of a group
struct Action {
    /// On the button for the whole group. It tells how many files it
    /// reaches where that can be fewer than the group has
    words: fn(usize) -> String,
    /// The glyph on the button for one file, and what that says on hover.
    /// `None` for what is only done to the whole group
    one: Option<(char, &'static str)>,
    message: fn(Vec<FileId>) -> Message,
    /// The files of the group that it does something to
    takes: fn(&FileEntry) -> bool,
}

impl Group {
    /// What can be done to the files of the group
    fn actions(self) -> Vec<Action> {
        let edit_again = Action {
            words: |_| "Edit again".to_owned(),
            one: Some((theme::icon::CLOSE, "Edit again")),
            message: Message::EditAgain,
            takes: |_| true,
        };
        match self {
            Group::Running => vec![Action {
                words: |_| "Cancel".to_owned(),
                one: Some((theme::icon::CLOSE, "Cancel")),
                message: Message::Cancel,
                ..edit_again
            }],
            Group::Queued => vec![Action {
                words: |_| "Take out of the queue".to_owned(),
                one: Some((theme::icon::CLOSE, "Take out of the queue")),
                message: Message::Dequeue,
                ..edit_again
            }],
            Group::Failed => vec![
                Action {
                    words: |count| format!("Retry {count}"),
                    one: Some((theme::icon::PLAY, "Retry")),
                    message: Message::Retry,
                    takes: FileEntry::can_retry,
                },
                edit_again,
            ],
            Group::CheckThese | Group::Done => vec![edit_again],
            // a batch goes to one container, so no file has a button of its own
            Group::NothingToDo => {
                let to_mkv = Action {
                    words: |count| format!("Remux {count} to MKV"),
                    one: None,
                    message: |files| Message::RemuxUnchanged(files, true),
                    takes: |file| new_container(file) == Some(Container::Mkv),
                };
                let to_webm = Action {
                    words: |count| format!("Remux {count} to WebM"),
                    takes: |file| new_container(file) == Some(Container::Webm),
                    ..to_mkv
                };

                vec![to_mkv, to_webm]
            }
            Group::WillChange => vec![Action {
                words: |count| format!("Don't remux {}", plural(count, "unchanged file")),
                one: None,
                message: |files| Message::RemuxUnchanged(files, false),
                takes: |file| matches!(&file.probe, Probe::Ready(session) if only_remuxed(session)),
            }],
            _ => Vec::new(),
        }
    }

    /// The group's heading
    fn title(self) -> &'static str {
        match self {
            Group::NeedsDecision => "NEEDS A DECISION",
            Group::WillChange => "WILL CHANGE",
            Group::CannotRun => "CANNOT RUN",
            Group::Waiting => "WAITING",
            Group::Reading => "READING",
            Group::Running => "RUNNING",
            Group::Queued => "QUEUED",
            Group::Failed => "FAILED",
            Group::CheckThese => "DONE, BUT CHECK THESE",
            Group::Done => "DONE",
            Group::NothingToDo => "NOTHING TO DO",
        }
    }
}

/// A selected file in its group, and the reasons it is there. A group whose
/// title says it all has none
pub struct Placed<'a> {
    pub file: &'a FileEntry,
    pub group: Group,
    pub reasons: Vec<String>,
}

/// Puts `file` in the first group that fits it. A job comes before what is
/// known of the file, since a file that was edited in place is read again
/// while its report still stands. A file without a change is left alone
/// before anything can refuse it: no job is made for it
pub fn place(file: &FileEntry) -> Placed<'_> {
    let (group, reasons) = match (&file.job, &file.probe) {
        (Some(JobState::Running { .. }), _) => (Group::Running, Vec::new()),
        (Some(JobState::Queued(_)), _) => (Group::Queued, Vec::new()),
        (Some(JobState::Failed { error, lost, .. }), _) => {
            (Group::Failed, failure(file, error, lost.is_some()))
        }
        (Some(JobState::Done { run, report, .. }), _) => done(run, report),
        (None, Probe::Waiting | Probe::Pending) => (Group::Reading, Vec::new()),
        (None, Probe::Failed(error)) => (Group::CannotRun, vec![describe(&**error)]),
        (None, Probe::Ready(session)) => match file.standing() {
            Standing::Waiting => (Group::Waiting, Vec::new()),
            _ if !session.edits().questions.is_empty() => (Group::NeedsDecision, Vec::new()),
            _ if unchanged(session) && !session.edits().remuxes_unchanged(session.context()) => {
                (Group::NothingToDo, unmet(session))
            }
            _ if loses_all_video(session) => {
                let reason = "No video would be left. Keep a video row";
                (Group::CannotRun, vec![reason.to_owned()])
            }
            Standing::Refused(reasons) => (Group::CannotRun, refusals(session, reasons)),
            Standing::Ready | Standing::Held | Standing::Unread => {
                (Group::WillChange, unmet(session))
            }
        },
    };

    Placed {
        file,
        group,
        reasons,
    }
}

/// `reasons`, what holds the job of `session`, with one for all that a WebM
/// file cannot hold. The table of many files has no numbers of tracks to find
/// them by. Two files with the same formats say the same, in whatever order
/// their tracks come
fn refusals(session: &Session, reasons: Vec<String>) -> Vec<String> {
    let class = |track| {
        let mut tracks = session.edits().spec.tracks.iter();
        tracks
            .find(|kept| kept.track_ref() == track)
            .map(|kept| kept.kind as u8)
    };
    let mut not_in_webm = BTreeSet::new();
    let mut others = Vec::new();
    let errors = session.plan().errors.iter().map(Some);
    for (reason, error) in reasons.into_iter().zip(errors.chain(iter::repeat(None))) {
        let held = match error {
            Some(SpecError::NotInWebm { track, codec }) => {
                (class(*track), codec_label(codec).to_string())
            }
            Some(SpecError::EncodeHevcInWebm { track }) => (class(*track), "HEVC".to_owned()),
            Some(SpecError::DolbyVisionInWebm { track }) => {
                (class(*track), "Dolby Vision".to_owned())
            }
            _ => {
                others.push(reason);
                continue;
            }
        };
        not_in_webm.insert(held);
    }

    let mut not_in_webm: Vec<String> = not_in_webm.into_iter().map(|(_, held)| held).collect();
    let last = not_in_webm.pop();
    let in_webm = last.map(|last| match not_in_webm.is_empty() {
        true => format!("WebM cannot hold {last}"),
        false => format!("WebM cannot hold {} or {last}", not_in_webm.join(", ")),
    });

    in_webm.into_iter().chain(others).collect()
}

/// What the Dolby Vision goal does not do for the file's tracks, and why
fn unmet(session: &Session) -> Vec<String> {
    let unmet = goal_outcomes(session).filter_map(|outcome| match outcome {
        DvOutcome::Unmet(why) => Some(why.to_string()),
        DvOutcome::Set(_) | DvOutcome::Nothing(_) => None,
    });

    unmet.collect()
}

/// Why the Dolby Vision goal has nothing to do for the file's tracks
fn met_already(session: &Session) -> Vec<String> {
    let nothing = goal_outcomes(session).filter_map(|outcome| match outcome {
        DvOutcome::Nothing(why) => Some(why.to_string()),
        DvOutcome::Set(_) | DvOutcome::Unmet(_) => None,
    });

    nothing.collect()
}

/// Why the Dolby Vision goal leaves tracks as they are that are not what it
/// asks for
fn left_by_goal(session: &Session) -> Vec<String> {
    let left = goal_outcomes(session).filter_map(|outcome| match outcome {
        DvOutcome::Nothing(
            why @ (WhyNothing::CannotBecome { .. }
            | WhyNothing::Hdr10Plus(Some(_))
            | WhyNothing::Hdr10(Some(_))
            | WhyNothing::LeftOutByEncode),
        ) => Some(why.to_string()),
        _ => None,
    });

    left.collect()
}

fn goal_outcomes(session: &Session) -> impl Iterator<Item = &DvOutcome> {
    let asked = session.edits().asked.iter();

    asked.filter_map(|asked| asked.outcome.as_ref())
}

/// Whether the file has video and its job would keep none of it. Edited
/// alone it may, but an edit of many files does not get to take it. A job
/// that only extracts writes no output to miss it in
fn loses_all_video(session: &Session) -> bool {
    let is_video = |track: &TrackSelection| track.kind == TrackKind::Video;
    let (spec, parked) = (&session.edits().spec, &session.edits().parked);
    let writes = !matches!(spec.destination, Destination::Untouched);

    writes && parked.iter().any(is_video) && !spec.tracks.iter().any(is_video)
}

/// Whether a job of the file would change nothing in it but the container
fn unchanged(session: &Session) -> bool {
    session.plan().changes.is_empty()
}

/// Whether the file is written anew for its container alone. What the job
/// extracts changes nothing in it
fn only_remuxed(session: &Session) -> bool {
    let mut changes = session.plan().changes.iter();

    session.edits().remuxes_unchanged(session.context()) && !changes.any(Change::touches_container)
}

/// The container that a remux alone makes of the file. `None` when it is in
/// that one already
fn new_container(file: &FileEntry) -> Option<Container> {
    match &file.probe {
        Probe::Ready(session) => session.edits().new_container(session.context()),
        _ => None,
    }
}

/// The job of `file`, as the paths it uses are compared. `None` for a file
/// that is not read
fn job_of(file: &FileEntry) -> Option<Job<'_>> {
    match &file.probe {
        Probe::Ready(session) => Some(Job {
            spec: &session.edits().spec,
            context: session.context(),
        }),
        _ => None,
    }
}

/// Why the job of `file` would write over a file that is open on `rail`. The
/// switch that lets it replace files is no word on one of these: it may be a
/// source of the same batch. What a dialog asked for by name is
pub fn over_an_open_file(file: &FileEntry, rail: &Files) -> Option<String> {
    let job = job_of(file)?;
    let spec = job.spec;
    let over = (job.files_written().filter(|_| spec.overwrite)).find(|path| {
        let open = rail.at(path);
        let open = open.is_some_and(|open| open.id != file.id && !open.held_by_job());

        open && !spec.replace.iter().any(|asked| same_path(asked, path))
    })?;
    let over = over.display();

    Some(format!(
        "This writes over {over}, which is open here. Remove that file from the list to replace it"
    ))
}

/// Why the jobs of `files`, which are to be queued in this order, cannot run:
/// one would write over a file of a job that waits or runs, or of one before
/// it here, or that one over a file of its own, or over one that is open. A
/// file that can run is not in it
pub fn clashes_in_queue(files: &[FileId], rail: &Files) -> HashMap<FileId, String> {
    let held = rail.iter().filter(|file| file.held_by_job());
    let held = held.filter(|file| !files.contains(&file.id));
    let next = files.iter().filter_map(|file| rail.get(*file));
    let jobs: Vec<(&FileEntry, Job<'_>)> = (held.chain(next))
        .filter_map(|file| Some((file, job_of(file)?)))
        .collect();
    let compared: Vec<Job<'_>> = jobs.iter().map(|(_, job)| *job).collect();

    let mut reasons = HashMap::new();
    for clash in clashes(&compared) {
        let later = clash.writer.max(clash.other);
        let earlier = clash.writer.min(clash.other);
        let file = jobs[later].0.id;
        if files.contains(&file) {
            let reason = clash_reason(&clash, later, &[jobs[earlier].0.name()]);
            reasons.entry(file).or_insert(reason);
        }
    }
    for file in files.iter().filter_map(|file| rail.get(*file)) {
        if let Some(reason) = over_an_open_file(file, rail) {
            reasons.entry(file.id).or_insert(reason);
        }
    }

    reasons
}

/// Puts each of `selected`, files of `rail`, in its group. Files that would
/// write over each other's cannot run. They are compared with every job
/// that waits or runs, and with every file that is open, whether the file is
/// selected or not
pub fn place_all<'a>(selected: &[&'a FileEntry], rail: &'a Files) -> Vec<Placed<'a>> {
    let mut placed: Vec<Placed<'a>> = selected.iter().map(|file| place(file)).collect();
    let changing: Vec<usize> = (0..placed.len())
        .filter(|&at| placed[at].group == Group::WillChange)
        .collect();
    let held = rail.iter().filter(|file| file.held_by_job());
    let files: Vec<&FileEntry> = (changing.iter().map(|&at| placed[at].file))
        .chain(held)
        .collect();
    let jobs: Vec<(&FileEntry, Job<'_>)> = (files.into_iter())
        .filter_map(|file| Some((file, job_of(file)?)))
        .collect();

    let compared: Vec<Job<'_>> = jobs.iter().map(|(_, job)| *job).collect();
    // every episode may write the same file, so the clashes of a job over
    // one file are one reason
    let clashes = clashes(&compared);
    let mut shared: Vec<(usize, &Clash, Vec<String>)> = Vec::new();
    let mut places: HashMap<(usize, &Path, bool, bool), usize> = HashMap::new();
    for clash in &clashes {
        for (this, other) in [(clash.writer, clash.other), (clash.other, clash.writer)] {
            let read = clash.other_does == FileUse::Reads;
            let key = (this, clash.path.as_path(), read, clash.writer == this);
            let at = *places.entry(key).or_insert_with(|| {
                shared.push((this, clash, Vec::new()));
                shared.len() - 1
            });
            shared[at].2.push(jobs[other].0.name());
        }
    }
    for (this, clash, others) in shared {
        // the files that will change come first among the jobs, in the same
        // order
        if let Some(&at) = changing.get(this) {
            placed[at].group = Group::CannotRun;
            placed[at].reasons.push(clash_reason(clash, this, &others));
        }
    }
    for at in changing {
        let runs = placed[at].group == Group::WillChange;
        if let Some(reason) = over_an_open_file(placed[at].file, rail).filter(|_| runs) {
            placed[at].group = Group::CannotRun;
            placed[at].reasons.push(reason);
        }
    }

    placed
}

/// What `clash` is for the job at `this`. `others` names the files of the
/// other jobs
fn clash_reason(clash: &Clash, this: usize, others: &[String]) -> String {
    let path = clash.path.display();
    let one = others.len() == 1;
    let (job, writes, reads) = match one {
        true => ("job", "writes", "reads"),
        false => ("jobs", "write", "read"),
    };
    let others = match others {
        [first, rest @ ..] if !one => format!("{first} and {} more", rest.len()),
        _ => others.concat(),
    };

    match clash.other_does {
        FileUse::Writes => format!("{others} {writes} the same file: {path}"),
        FileUse::Reads if clash.writer == this => {
            format!("This writes over {path}, which the {job} of {others} {reads}")
        }
        FileUse::Reads => format!("The {job} of {others} {writes} over {path}, which this reads"),
    }
}

/// The group of a file whose job ran to its end, and what there is to check
fn done(run: &Run, report: &JobReport) -> (Group, Vec<String>) {
    let mut reasons = match &report.verification {
        Verification::Clean => Vec::new(),
        Verification::Diverged(divergences) => {
            divergences.iter().map(ToString::to_string).collect()
        }
        Verification::Failed(error) => vec![describe(error)],
    };
    reasons.extend(run.warnings.iter().cloned());

    match reasons.is_empty() && report.outcome == JobOutcome::Success {
        true => (Group::Done, reasons),
        false => (Group::CheckThese, reasons),
    }
}

/// The groups that hold a file of `placed`, each with its files in the
/// order they had
fn groups(mut placed: Vec<Placed<'_>>) -> Vec<(Group, Vec<Placed<'_>>)> {
    // a stable sort, so the files of a group stay in the order of the rail
    placed.sort_by_key(|file| file.group);

    let mut groups: Vec<(Group, Vec<Placed<'_>>)> = Vec::new();
    for file in placed {
        match groups.last_mut() {
            Some((group, files)) if *group == file.group => files.push(file),
            _ => groups.push((file.group, vec![file])),
        }
    }

    groups
}

/// The files Apply queues, and the number its button tells
pub fn changing(files: &[&FileEntry], rail: &Files) -> Vec<FileId> {
    ids_of_changing(&place_all(files, rail))
}

fn ids_of_changing(placed: &[Placed<'_>]) -> Vec<FileId> {
    let changing = placed.iter().filter(|file| file.group == Group::WillChange);

    changing.map(|placed| placed.file.id).collect()
}

/// Whether `Reset all` has something to take back in the file. Much of what
/// it takes back changes nothing in the output by itself
fn takes_reset(session: &Session) -> bool {
    let edits = session.edits();

    !session.plan().changes.is_empty()
        || !edits.questions.is_empty()
        || !edits.ignored.is_empty()
        || !edits.asked.is_empty()
        || edits.remux_unchanged
        || edits.in_place_with_others
        || edits.spec.overwrite
}

/// The right pane while `files` are selected: where the outputs go, what will
/// happen to each, and Apply. Nothing can be applied while an edit of
/// `state` waits for an answer in the table
pub fn view<'a>(
    state: &State,
    files: &[&'a FileEntry],
    rail: &'a Files,
    focus: &Focus,
) -> Element<'a, Message> {
    let waits = state.waits();
    let placed = place_all(files, rail);
    let count = ids_of_changing(&placed).len();
    let edited = sessions(files).any(|(_, session)| takes_reset(session));
    let mut reset_all = edited.then(|| {
        let reset = card_button("Reset all").on_press(Message::ResetAll);

        focus.control(Area::Right, RESET_ALL, reset)
    });
    let groups = groups(placed).into_iter().map(|(group, files)| {
        let size = (group == Group::WillChange).then(|| estimated_size(&files));
        let count = iter::once(files.len().to_string());
        let facts: Vec<String> = count.chain(size.flatten()).collect();
        let actions: Vec<_> = (group.actions().into_iter().enumerate())
            .filter_map(|(at, action)| group_button(group, at, &action, &files, focus))
            .collect();
        let title = format!("{} · {}", group.title(), facts.join(" · "));
        let title = match actions.is_empty() && reset_all.is_none() {
            true => heading(title),
            false => heading_of_buttons(title),
        };
        // the buttons go under the title where the pane is too narrow
        let title = row![title, row(actions).spacing(6)]
            .spacing(10)
            .align_y(Center)
            .wrap()
            .vertical_spacing(4);
        // it is over all the files, whatever their group
        let title = row![container(title).width(Fill)]
            .extend(reset_all.take())
            .spacing(6);
        let entries: Vec<&FileEntry> = files.iter().map(|placed| placed.file).collect();
        let together = match group {
            Group::WillChange => outputs::view(&entries),
            // each question lists its own files
            Group::NeedsDecision => {
                let questions = column(questions::view(&entries, focus)).spacing(14);

                return column![title, questions].spacing(SECTION_GAP).into();
            }
            _ => Vec::new(),
        };
        let files = alike(files).into_iter().map(|alike| lines(alike, focus));

        column![title]
            .extend(together)
            .push(column(files).spacing(6))
            .spacing(SECTION_GAP)
            .into()
    });

    let groups = scrollable(column(groups).spacing(18))
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar().spacing(4),
        ))
        .width(Fill)
        .height(Fill);

    let label = match count {
        0 => "Apply".to_owned(),
        count => format!("Apply to {}", plural(count, "file")),
    };
    let applies = count > 0 && !waits;
    let last = match all_done(files) {
        Some(first) => {
            let open = action("Open folder")
                .on_press(Message::OpenFolder(first))
                .style(theme::button::card);
            focus.control(Area::Right, OPEN_FOLDER, open)
        }
        None => {
            let apply = action(label)
                .on_press_maybe(applies.then_some(Message::Apply))
                .style(theme::button::primary);
            focus.control_if(applies, Area::Right, APPLY, apply)
        }
    };
    let waits = waits.then(|| {
        let words = "An edit waits for your answer in the table";
        strip(words.to_owned(), Tone::Warning)
    });

    column(output::view(files, state.in_place.stands(), focus))
        .push(groups)
        .extend(waits)
        .push(last)
        .spacing(18)
        .into()
}

/// The first of `files` whose job ran to its end, once no other file takes
/// edits or has a job to come
fn all_done(files: &[&FileEntry]) -> Option<FileId> {
    let ended = |file: &&FileEntry| file.job.is_some() && !file.held_by_job();
    let mut done = files
        .iter()
        .filter(|file| matches!(file.job, Some(JobState::Done { .. })));

    done.next()
        .filter(|_| files.iter().all(ended))
        .map(|file| file.id)
}

/// The button in the heading of `group` that does `action`, the group's
/// `at`th, to every file that takes it. None while no file does
fn group_button<'a>(
    group: Group,
    at: usize,
    action: &Action,
    files: &[Placed<'_>],
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let taken = files.iter().filter(|placed| (action.takes)(placed.file));
    let ids: Vec<FileId> = taken.map(|placed| placed.file.id).collect();
    if ids.is_empty() {
        return None;
    }

    let act = card_button((action.words)(ids.len())).on_press((action.message)(ids));
    let id = Id::from(format!("review.group.{at}.{group:?}"));

    Some(focus.control(Area::Right, id, act))
}

/// Why a failed job failed, and why it cannot run again as it was
fn failure(file: &FileEntry, error: &Error, lost: bool) -> Vec<String> {
    let mut reasons = vec![describe(error)];
    if lost {
        let read = matches!(file.probe, Probe::Ready(_));
        if read && !file.can_retry() {
            let gone = "The file is not as it was before the job, so its edits were lost";
            reasons.push(gone.to_owned());
        }
    } else if let Standing::Refused(refusals) = file.standing() {
        reasons.extend(refusals);
    }

    reasons
}

/// `≈ 148.2 GiB`: what the jobs of `files` write in all. None while the size
/// of one of them is not known. An edit in place writes no new file
fn estimated_size(files: &[Placed<'_>]) -> Option<String> {
    let sizes = files.iter().filter_map(|placed| match &placed.file.probe {
        Probe::Ready(session) if !session.edits().spec.in_place() => {
            Some(session.plan().estimate.output_bytes)
        }
        _ => None,
    });
    let bytes = sizes.sum::<Option<u64>>().filter(|bytes| *bytes > 0)?;

    Some(format!("≈ {}", format_size(bytes)))
}

/// `57.4 MiB → 41.0 MiB`: how big the file was and what its job wrote. An
/// edit in place leaves one file, so it has one size
fn sizes(file: &FileEntry) -> Option<String> {
    let (Some(JobState::Done { run, report, .. }), Probe::Ready(session)) =
        (&file.job, &file.probe)
    else {
        return None;
    };
    let output = report.output.as_ref()?.container.size_bytes?;
    let input = session.context().sources[0].container.size_bytes;
    let input = input.filter(|_| !run.spec.in_place());

    Some(match input {
        Some(input) => format!("{} → {}", format_size(input), format_size(output)),
        None => format!("{} · in place", format_size(output)),
    })
}

/// What a line says under the file's name: what its job does or did, or why
/// there is nothing to do
fn job_line(placed: &Placed<'_>) -> Option<String> {
    let session = match (placed.group, &placed.file.probe) {
        (Group::NothingToDo, Probe::Ready(session)) => {
            let why = met_already(session);
            return (!why.is_empty()).then(|| why.join(" · "));
        }
        (Group::Done | Group::CheckThese, _) => return sizes(placed.file),
        (Group::WillChange | Group::Queued | Group::Waiting, Probe::Ready(session)) => session,
        _ => return None,
    };

    let changes = &session.plan().changes;
    let changes = (!changes.is_empty()).then(|| summary(changes));
    let is_new_file = matches!(
        session.edits().spec.destination,
        Destination::NewFile { .. }
    );
    // an output is an MKV unless it was asked to be a WebM
    let container = new_container(placed.file).filter(|container| {
        is_new_file && (*container == Container::Webm || only_remuxed(session))
    });
    let container = container.map(|container| format!("remuxed to {container}"));
    let in_place = (session.edits().spec.in_place()).then(|| "in place".to_owned());
    let told: Vec<String> = (changes.into_iter())
        .chain(container)
        .chain(in_place)
        .chain(left_by_goal(session))
        .collect();

    (!told.is_empty()).then(|| told.join(" · "))
}

/// `line` so that it breaks between its parts, and not within `P7 → P8.1`
fn whole_parts(line: &str) -> String {
    let parts = line.split(" · ").map(|part| part.replace(' ', "\u{a0}"));

    parts.collect::<Vec<_>>().join(" · ")
}

/// The reasons of `placed` as they are of other files too: the names that
/// start as the file's own does say `*` for that
fn reasons_of_all(placed: &Placed<'_>) -> Vec<String> {
    let stem = placed.file.path.file_stem().unwrap_or_default();
    let own = format!("{MAIN_SEPARATOR}{}.", stem.to_string_lossy());
    let of_all = format!("{MAIN_SEPARATOR}*.");
    let reasons = placed.reasons.iter();

    reasons
        .map(|reason| reason.replace(&own, &of_all))
        .collect()
}

/// Files that the review says the same of
struct Alike<'a> {
    files: Vec<Placed<'a>>,
    reasons: Vec<String>,
    /// What their jobs do
    job: Option<String>,
}

/// `files` by what is said of them, each set of them where its first file is.
/// A season is told once what becomes of it, and why it cannot run
fn alike(files: Vec<Placed<'_>>) -> Vec<Alike<'_>> {
    let mut alike: Vec<Alike<'_>> = Vec::new();
    for file in files {
        let (reasons, job) = (reasons_of_all(&file), job_line(&file));
        let same = |of: &&mut Alike<'_>| of.reasons == reasons && of.job == job;
        match alike.iter_mut().find(same) {
            Some(of) => of.files.push(file),
            None => alike.push(Alike {
                files: vec![file],
                reasons,
                job,
            }),
        }
    }

    alike
}

/// The lines of files that are alike, over what their jobs do and the reasons
/// that they are in their group
fn lines<'a>(alike: Alike<'a>, focus: &Focus) -> Element<'a, Message> {
    let Alike {
        files,
        reasons,
        job,
    } = alike;
    // a reason of one file names that file
    let reasons = match &files[..] {
        [only] => only.reasons.clone(),
        _ => reasons,
    };
    let tone = match files[0].group {
        Group::CannotRun | Group::Failed => Tone::Danger,
        _ => Tone::Warning,
    };
    let reasons = reasons.into_iter().map(|reason| strip(reason, tone));
    let lines = files.iter().map(|file| file_line(file, focus));
    let job = job.map(|line| dim_line(whole_parts(&line)).into());
    let lines = column![column(lines)].extend(job).spacing(1);

    column![lines].extend(reasons).spacing(4).into()
}

/// The file's name, which opens the file alone
fn file_line<'a>(placed: &Placed<'a>, focus: &Focus) -> Element<'a, Message> {
    let file = placed.file.id;
    let name = text(placed.file.name())
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph);
    let open = button(name)
        .on_press(Message::Open(file))
        .width(Fill)
        .padding([3, 0])
        .style(theme::button::ghost);

    let open = focus.control(Area::Right, Id::from(format!("review.open.{file:?}")), open);
    let actions = placed.group.actions().into_iter().enumerate();
    let act = actions.filter(|(_, action)| (action.takes)(placed.file));
    let act = act.filter_map(|(at, action)| {
        let (glyph, hint) = action.one?;
        let id = Id::from(format!("review.act.{at}.{file:?}"));
        let act = glyph_button(glyph).on_press((action.message)(vec![file]));

        Some(hinted(focus.control(Area::Right, id, act), hint))
    });

    row![open].extend(act).spacing(4).align_y(Center).into()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use remuxkit_core::job::JobError;
    use remuxkit_core::spec::Edit;
    use remuxkit_core::testing::{audio, numbered_matroska_info};
    use remuxkit_core::tools::Tools;

    use super::*;
    use crate::files::failed_job;

    /// A file on the rail, read and not edited
    fn read_file(files: &mut Files, name: &str) -> crate::files::FileId {
        let path = Path::new("m").join(name);
        let (id, _) = files.open(path.clone());
        let probe = numbered_matroska_info(vec![audio(0), audio(1)]);
        files.get_mut(id).unwrap().probe = Probe::ready(probe, &path);

        id
    }

    fn edit(file: &mut FileEntry, edit: impl FnOnce(&mut crate::files::Edits)) {
        let Probe::Ready(session) = &mut file.probe else {
            unreachable!()
        };
        session.edit(|_, edits| edit(edits));
    }

    fn retitle(file: &mut FileEntry) {
        edit(file, |edits| edits.spec.title = Edit::Set("New".to_owned()));
    }

    /// A job that ended with `verification`
    fn done_job(outcome: JobOutcome, verification: Verification, warnings: &[&str]) -> JobState {
        let JobState::Failed { mut run, took, .. } = failed_job() else {
            unreachable!()
        };
        run.warnings = warnings.iter().map(|&w| w.to_owned()).collect();
        let report = Arc::new(JobReport {
            outcome,
            verification,
            output: None,
            extracted: Vec::new(),
        });

        JobState::Done { run, report, took }
    }

    fn cancelled() -> Error {
        Error::Job(JobError::Cancelled)
    }

    #[test]
    fn a_file_without_a_change_has_nothing_to_do_even_when_its_plan_has_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = Files::default();
        let id = read_file(&mut files, "in.mkv");
        let file = files.get_mut(id).unwrap();
        assert_eq!(place(file).group, Group::NothingToDo);

        // an old output is in the way
        let old = dir.path().join("in.remux.mkv");
        std::fs::write(&old, "old").unwrap();
        edit(file, |edits| {
            edits.spec.destination = remuxkit_core::spec::Destination::new_file(&old);
        });
        assert!(matches!(file.standing(), Standing::Refused(_)));
        assert_eq!(place(file).group, Group::NothingToDo);

        retitle(file);
        let placed = place(file);
        assert_eq!(placed.group, Group::CannotRun);
        assert_eq!(placed.reasons.len(), 1);
    }

    #[test]
    fn the_goal_says_why_a_file_is_left_and_what_it_does_not_meet() {
        use remuxkit_core::bulk::DvGoal;
        use remuxkit_core::probe::Track;
        use remuxkit_core::spec::DvTarget;
        use remuxkit_core::testing::{dolby_vision_7, hdr10};

        let mut files = Files::default();
        let mut placed_with = |name: &str, video, compressed| {
            let path = Path::new("m").join(name);
            let (id, _) = files.open(path.clone());
            let mut probe = numbered_matroska_info(vec![video, audio(1)]);
            if compressed && let Track::Video(video) = &mut probe.tracks[0] {
                video.common.content_encoding_algorithms = Some("0".to_owned());
            }
            let file = files.get_mut(id).unwrap();
            file.probe = Probe::ready(probe, &path);
            let Probe::Ready(session) = &mut file.probe else {
                unreachable!()
            };
            let goal = DvGoal::of(DvTarget::Profile81);
            session.edit(|context, edits| {
                crate::workbench::goal::ask(edits, context, Some(goal), |_| true);
            });

            let placed = place(file);
            (placed.group, job_line(&placed), placed.reasons)
        };

        let left = placed_with("hdr10.mkv", hdr10(0), false);
        let why = Some("HDR10 only".to_owned());
        assert_eq!(left, (Group::NothingToDo, why, Vec::new()));

        let (group, line, reasons) = placed_with("p7.mkv", dolby_vision_7(0), false);
        assert_eq!(group, Group::WillChange);
        assert_eq!(line.as_deref(), Some("P7 FEL → P8.1"));
        assert!(reasons.is_empty());

        let (group, _, reasons) = placed_with("compressed.mkv", dolby_vision_7(0), true);
        assert_eq!(group, Group::NothingToDo);
        assert!(reasons[0].starts_with("P7 not converted"), "{reasons:?}");
    }

    #[test]
    fn a_file_that_changes_still_says_what_the_goal_cannot_do_in_it() {
        use remuxkit_core::bulk::DvGoal;
        use remuxkit_core::spec::DvTarget;
        use remuxkit_core::testing::dolby_vision_7;

        let mut files = Files::default();
        let id = read_file(&mut files, "p7.mkv");
        let file = files.get_mut(id).unwrap();
        let path = file.path.clone();
        file.probe = Probe::ready(numbered_matroska_info(vec![dolby_vision_7(0)]), &path);
        retitle(file);
        let Probe::Ready(session) = &mut file.probe else {
            unreachable!()
        };
        session.edit(|context, edits| {
            let goal = DvGoal::of(DvTarget::Profile84);
            crate::workbench::goal::ask(edits, context, Some(goal), |_| true);
        });

        let line = job_line(&place(file));
        assert_eq!(line.as_deref(), Some("new title · P7 cannot become P8.4"));
    }

    #[test]
    fn a_file_without_a_change_is_remuxed_only_when_asked_for() {
        let mut files = Files::default();
        let id = read_file(&mut files, "in.mkv");
        let file = files.get_mut(id).unwrap();
        assert_eq!(new_container(file), None, "it is an MKV already");

        let mut mp4 = numbered_matroska_info(vec![audio(0)]);
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        file.probe = Probe::ready(mp4, Path::new("m/in.mp4"));
        assert_eq!(new_container(file), Some(Container::Mkv));
        assert_eq!(place(file).group, Group::NothingToDo);

        edit(file, |edits| edits.remux_unchanged = true);
        assert_ne!(place(file).group, Group::NothingToDo);
        assert_eq!(
            job_line(&Placed {
                file,
                group: Group::WillChange,
                reasons: Vec::new()
            })
            .as_deref(),
            Some("remuxed to MKV")
        );
    }

    #[test]
    fn files_that_share_their_reasons_are_listed_together() {
        let mut files = Files::default();
        for name in ["1.mkv", "2.mkv", "3.mkv", "4.mkv", "5.mkv"] {
            read_file(&mut files, name);
        }
        // the output of each file is called after it
        let out = |name: &str| format!("cannot write {}", Path::new("out").join(name).display());
        let (four, five) = (out("4.remux.mkv"), out("5.remux.mkv"));
        let reasons = [
            &["a", "b"][..],
            &["a"],
            &["a", "b"],
            &[four.as_str()],
            &[five.as_str()],
        ];
        let placed = files.iter().zip(reasons).map(|(file, reasons)| Placed {
            file,
            group: Group::CannotRun,
            reasons: reasons.iter().map(|why| (*why).to_owned()).collect(),
        });
        let alike = alike(placed.collect());
        let listed: Vec<Vec<String>> = alike
            .iter()
            .map(|of| of.files.iter().map(|placed| placed.file.name()).collect())
            .collect();
        let together: [&[&str]; 3] = [&["1.mkv", "3.mkv"], &["2.mkv"], &["4.mkv", "5.mkv"]];
        assert_eq!(listed, together);
        assert_eq!(alike[2].reasons, [out("*.remux.mkv")]);
    }

    #[test]
    fn what_a_webm_cannot_hold_is_one_reason() {
        use remuxkit_core::probe::Track;
        use remuxkit_core::testing::{hdr10, subtitle};

        let mut files = Files::default();
        let id = read_file(&mut files, "in.mkv");
        let file = files.get_mut(id).unwrap();
        let path = file.path.clone();
        let sound = |id, codec: &str| {
            let mut track = audio(id);
            if let Track::Audio(audio) = &mut track {
                audio.common.codec = codec.to_owned();
            }
            track
        };
        let mut image = subtitle(4);
        if let Track::Subtitle(subtitle) = &mut image {
            subtitle.common.codec = "hdmv_pgs_subtitle".to_owned();
        }
        // the same, in whatever order the tracks come
        for [a, b, c] in [["ac3", "truehd", "ac3"], ["truehd", "ac3", "ac3"]] {
            let sounds = [sound(1, a), sound(2, b), sound(3, c)];
            let mut tracks = vec![hdr10(0)];
            tracks.extend(sounds);
            tracks.push(image.clone());
            file.probe = Probe::ready(numbered_matroska_info(tracks), &path);
            edit(file, |edits| {
                edits.set_output_path(PathBuf::from("m/in.webm"));
            });
            retitle(file);

            let placed = place(file);
            assert_eq!(placed.group, Group::CannotRun);
            let expected = ["WebM cannot hold HEVC, AC-3, TrueHD or PGS"];
            assert_eq!(placed.reasons, expected);
        }
    }

    #[test]
    fn a_file_that_becomes_a_webm_says_so_beside_its_other_changes() {
        let mut files = Files::default();
        let id = read_file(&mut files, "in.mkv");
        let file = files.get_mut(id).unwrap();
        let line = |file: &FileEntry| {
            let (group, reasons) = (Group::WillChange, Vec::new());
            job_line(&Placed {
                file,
                group,
                reasons,
            })
        };
        retitle(file);
        assert_eq!(line(file).as_deref(), Some("new title"));
        edit(file, |edits| edits.set_output_path("m/in.webm".into()));
        assert_eq!(line(file).as_deref(), Some("new title · remuxed to WebM"));
    }

    #[test]
    fn an_edited_file_will_change_once_nothing_is_awaited() {
        use crate::files::CropDetection;
        use remuxkit_core::spec::TrackRef;

        let mut files = Files::default();
        let id = read_file(&mut files, "in.mkv");
        let file = files.get_mut(id).unwrap();
        retitle(file);
        assert_eq!(place(file).group, Group::WillChange);

        file.set_crop_detection(TrackRef::input(0), Some(CropDetection::Running));
        assert_eq!(place(file).group, Group::Waiting);
    }

    #[test]
    fn a_job_decides_the_group_before_the_probe_does() {
        let mut files = Files::default();
        let id = read_file(&mut files, "in.mkv");
        let file = files.get_mut(id).unwrap();
        file.probe = Probe::Pending;
        assert_eq!(place(file).group, Group::Reading);
        file.probe = Probe::Failed(Arc::new(cancelled()));
        assert_eq!(place(file).group, Group::CannotRun);

        file.job = Some(JobState::Queued(Tools::default()));
        assert_eq!(place(file).group, Group::Queued);
        file.job = Some(failed_job());
        let failed = place(file);
        assert_eq!(failed.group, Group::Failed);
        assert_eq!(failed.reasons.len(), 1, "it says why");
    }

    #[test]
    fn a_finished_job_is_checked_unless_it_is_clean_and_without_warnings() {
        let mut files = Files::default();
        let id = read_file(&mut files, "in.mkv");
        let file = files.get_mut(id).unwrap();
        let mut group_of = |job| {
            file.job = Some(job);
            place(file).group
        };
        let clean = |outcome, warnings: &[&str]| done_job(outcome, Verification::Clean, warnings);

        assert_eq!(group_of(clean(JobOutcome::Success, &[])), Group::Done);
        for job in [
            clean(JobOutcome::Success, &["a tool said so"]),
            clean(JobOutcome::SuccessWithWarnings, &[]),
            done_job(JobOutcome::Success, Verification::Failed(cancelled()), &[]),
            done_job(
                JobOutcome::Success,
                Verification::Diverged(Vec::new()),
                &["one track is missing"],
            ),
        ] {
            assert_eq!(group_of(job), Group::CheckThese);
        }
    }

    #[test]
    fn files_that_write_one_path_cannot_run_and_name_each_other() {
        use remuxkit_core::spec::Destination;

        let mut files = Files::default();
        let ids = ["1.mkv", "2.mkv", "3.mkv"].map(|name| read_file(&mut files, name));
        for id in ids {
            retitle(files.get_mut(id).unwrap());
        }
        let write_to = |files: &mut Files, id, path: &str| {
            edit(files.get_mut(id).unwrap(), |edits| {
                edits.spec.destination = Destination::new_file(path);
            });
        };
        let selected = |files: &Files, ids: &[FileId]| -> Vec<(Group, Vec<String>)> {
            let entries: Vec<&FileEntry> = files.iter().filter(|f| ids.contains(&f.id)).collect();
            let placed = place_all(&entries, files);
            placed
                .into_iter()
                .map(|file| (file.group, file.reasons))
                .collect()
        };

        write_to(&mut files, ids[0], "m/same.mkv");
        write_to(&mut files, ids[1], "m/same.mkv");
        let all = selected(&files, &ids);
        assert_eq!(all[0].0, Group::CannotRun);
        assert!(all[0].1[0].starts_with("2.mkv writes the same file"));
        assert_eq!(all[1].0, Group::CannotRun);
        assert!(all[1].1[0].starts_with("1.mkv writes the same file"));
        assert_eq!(all[2], (Group::WillChange, Vec::new()));

        // a file that is not selected counts once its job waits
        let without_the_second = [ids[0], ids[2]];
        assert_eq!(
            selected(&files, &without_the_second)[0].0,
            Group::WillChange
        );
        files.get_mut(ids[1]).unwrap().job = Some(JobState::Queued(Tools::default()));
        assert_eq!(selected(&files, &without_the_second)[0].0, Group::CannotRun);
    }

    #[test]
    fn a_file_that_many_write_is_one_reason() {
        let mut files = Files::default();
        for name in ["1.mkv", "2.mkv", "3.mkv", "4.mkv"] {
            let id = read_file(&mut files, name);
            let file = files.get_mut(id).unwrap();
            retitle(file);
            edit(file, |edits| {
                edits.spec.destination = Destination::new_file("m/out.mkv");
            });
        }
        let all: Vec<&FileEntry> = files.iter().collect();
        let first = &place_all(&all, &files)[0];

        assert_eq!(first.group, Group::CannotRun);
        assert_eq!(
            first.reasons,
            ["2.mkv and 2 more write the same file: m/out.mkv"]
        );
    }

    #[test]
    fn the_size_is_told_only_when_every_new_file_has_one() {
        let mut files = Files::default();
        let ids = ["1.mkv", "2.mkv"].map(|name| read_file(&mut files, name));
        let size_of = |files: &Files| {
            let placed: Vec<Placed<'_>> = files.iter().map(place).collect();
            estimated_size(&placed)
        };
        let known = |file: &mut FileEntry, bytes| {
            let Probe::Ready(session) = &mut file.probe else {
                unreachable!()
            };
            session.edit(|context, _| context.sources[0].container.size_bytes = bytes);
        };

        known(files.get_mut(ids[0]).unwrap(), Some(1 << 30));
        known(files.get_mut(ids[1]).unwrap(), None);
        assert_eq!(size_of(&files), None);

        known(files.get_mut(ids[1]).unwrap(), Some(1 << 30));
        assert_eq!(size_of(&files).as_deref(), Some("≈ 2.0 GiB"));
    }

    #[test]
    fn the_files_of_a_group_stay_in_the_order_of_the_rail() {
        let mut files = Files::default();
        let ids: Vec<_> = ["1.mkv", "2.mkv", "3.mkv", "4.mkv"]
            .map(|name| read_file(&mut files, name))
            .to_vec();
        retitle(files.get_mut(ids[1]).unwrap());
        retitle(files.get_mut(ids[3]).unwrap());
        let entries: Vec<&FileEntry> = files.iter().collect();

        let listed: Vec<(Group, Vec<_>)> = groups(place_all(&entries, &files))
            .into_iter()
            .map(|(group, files)| (group, files.iter().map(|placed| placed.file.id).collect()))
            .collect();
        assert_eq!(
            listed,
            [
                (Group::WillChange, vec![ids[1], ids[3]]),
                (Group::NothingToDo, vec![ids[0], ids[2]]),
            ]
        );
    }
}
