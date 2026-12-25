use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iced::widget::text::Wrapping;
use iced::widget::{
    Id, Row, button, column, container, progress_bar, row, scrollable, space, text,
};
use iced::{Center, Color, Fill, Padding, Right};
use remuxkit_core::changes::Change;
use remuxkit_core::error::Error;
use remuxkit_core::job::{Extracted, JobReport, Verification};
use remuxkit_core::plan::{JobSteps, Plan, StepInfo, StepKind, StepState};
use remuxkit_core::probe::display::{format_duration, format_size};
use remuxkit_core::span::{Part, Role};
use remuxkit_core::spec::{
    ChapterChange, Hdr10Plus, RemuxSpec, RpuSource, SpecError, VideoEncoder, VideoIntents,
};
use remuxkit_core::tools::{DecodeOn, Tools};

use crate::files::{FileEntry, FileId, JobState, Probe, Run, Session, describe};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Theme};
use crate::widgets::{self, Tone, hairline, hinted, mono, selectable, selectable_mono, strip};
use crate::workbench::{encode_on_label, has_edit_behind};

mod queue;

pub use queue::{queue, queue_row_id, scroll};

/// A change's glyph, behind a nested line's `↳`
const VERB_COLUMN: f32 = 30.0;
/// A fact grid's labels
const LABEL_COLUMN: f32 = 52.0;
/// The column of a step's glyph
const STEP_MARKER: f32 = 12.0;
/// The column of a step's number. It fits two digits
const STEP_NUMBER: f32 = 16.0;
/// Between a step's glyph, number, title and time
const STEP_GAP: f32 = 8.0;
/// Where a step's title starts, past its glyph and its number
const STEP_TITLE_X: f32 = STEP_MARKER + STEP_GAP + STEP_NUMBER + STEP_GAP;
/// Between a section's heading and what the section holds
pub const SECTION_GAP: f32 = 6.0;
/// Between stacked strips, and between a heading and the first of them
const STRIP_GAP: f32 = 6.0;

const IN_PLACE: Id = Id::new("jobs.in_place");
const OVERWRITE: Id = Id::new("jobs.overwrite");
const CHOOSE_OUTPUT: Id = Id::new("jobs.choose_output");
const RESET_ALL: Id = Id::new("jobs.reset_all");
const APPLY: Id = Id::new("jobs.apply");
const DEQUEUE: Id = Id::new("jobs.dequeue");
const CANCEL: Id = Id::new("jobs.cancel");
const OPEN_FOLDER: Id = Id::new("jobs.open_folder");
const RETRY: Id = Id::new("jobs.retry");
const CLOSE_REPORT: Id = Id::new("jobs.close_report");

/// The stop of the `↺` of the change at `index` in CHANGES
fn reset_id(index: usize) -> Id {
    Id::from(format!("jobs.reset.{index}"))
}

/// The job pane: what the active file's spec will do, before it runs
#[derive(Debug, Clone)]
pub enum Message {
    /// Open the save dialog for the output path
    ChooseOutput,
    /// The dialog closed; `None` when cancelled
    OutputChosen(FileId, Option<PathBuf>),
    /// Undo the edit behind this change
    Reset(Change),
    /// Undo every edit, back to the identity remux
    ResetAll,
    /// Allow replacing an existing output file
    Overwrite(bool),
    /// Edit the source file itself instead of writing a new one
    InPlace(bool),
    /// Queue the job
    Remux,
    /// Stop the running job; the driver removes what it created
    Cancel,
    /// Take the queued job back out
    Dequeue,
    /// Show the last run's target in the file manager
    OpenFolder,
    /// The report's `×`: back to the output, the changes and Apply
    CloseReport,
    /// A QUEUE row: show that file
    Select(FileId),
    /// Pause the job queue, running job continues
    Pause(bool),
    /// A queued row dragged to this place in the queue
    Move(FileId, usize),
    /// A drag near the QUEUE list's edge asks it to scroll by this much
    Scroll(f32),
}

/// The right most pane. `clash` says why the job of `file` cannot join those
/// that wait or run
pub fn view<'a>(
    file: Option<&'a FileEntry>,
    clash: Option<String>,
    palette: &Theme,
    focus: &Focus,
) -> Element<'a, Message> {
    // the centre pane says why there is no job
    let Some(file) = file else {
        return nothing_to_run();
    };

    let session = match &file.probe {
        Probe::Waiting => return probing(false),
        Probe::Pending => return probing(true),
        Probe::Failed(_) => return nothing_to_run(),
        Probe::Ready(session) => session,
    };
    let (edits, plan) = (session.edits(), session.plan());
    let waiting = file.waits();
    // what keeps the job from running, beside the plan's errors
    let refusals: Vec<String> = file.line_refusals().into_iter().chain(clash).collect();

    match &file.job {
        Some(JobState::Running {
            run,
            started,
            canceller,
            cancelling,
        }) => {
            let mut details = Vec::new();
            if !run.warnings.is_empty() {
                details.push(heading(format!("WARNINGS · {}", run.warnings.len())).into());
                details.extend(run.warnings.iter().map(|w| strip(w.clone(), Tone::Warning)));
            }

            column![
                output_section(&run.spec, false, false, focus),
                progress_section(run, *started),
                middle(details),
                cancel_section(
                    run.steps.running().is_none_or(|(_, s)| s.interruptible),
                    canceller.is_some() && !cancelling,
                    *cancelling,
                    focus,
                ),
            ]
            .spacing(18)
            .into()
        }
        Some(JobState::Queued(tools)) => queued(&edits.spec, plan, tools, focus),
        Some(JobState::Done { run, report, took }) => {
            let result = Ok(report.as_ref());
            let stands = (waiting, refusals);
            finished(session, run, result, *took, stands, palette, focus)
        }
        Some(JobState::Failed {
            run, error, took, ..
        }) => {
            let result = Err(error.as_ref());
            let stands = (waiting, refusals);
            finished(session, run, result, *took, stands, palette, focus)
        }
        None => preview(
            &edits.spec,
            plan,
            edits.in_place_possible(session.context()),
            waiting,
            refusals,
            focus,
        ),
    }
}

/// The pane without a job to show
fn nothing_to_run<'a>() -> Element<'a, Message> {
    widgets::nothing_here(theme::icon::PLAY, "Nothing to run", None)
}

/// The pane until the probe is done
fn probing<'a>(busy: bool) -> Element<'a, Message> {
    let line = if busy { "probing…" } else { "waiting…" };
    container(
        column![
            widgets::spinner(18.0, busy),
            mono(line.to_owned())
                .size(theme::text::SMALL)
                .style(theme::text::dim),
        ]
        .spacing(10)
        .align_x(Center),
    )
    .center(Fill)
    .into()
}

/// The pane of a file without a job: the output, the changes, the plan and
/// Apply. Apply waits while `waiting` holds. `refusals` keep the job from
/// running as the plan's errors do
fn preview<'a>(
    spec: &'a RemuxSpec,
    plan: &'a Plan,
    can_in_place: bool,
    waiting: bool,
    refusals: Vec<String>,
    focus: &Focus,
) -> Element<'a, Message> {
    let mut pane = column![
        output_section(spec, true, can_in_place, focus),
        changes_section(&plan.changes, spec, true, focus).height(Fill),
        footer(plan),
    ]
    .spacing(18);

    let ready = plan.errors.is_empty() && refusals.is_empty() && !waiting;
    let blocked_by: Vec<String> = (plan.errors.iter().map(SpecError::to_string))
        .chain(refusals)
        .collect();
    if !blocked_by.is_empty() {
        pane = pane.push(blockers(blocked_by));
    }

    let remux = widgets::action("Apply")
        .on_press_maybe(ready.then_some(Message::Remux))
        .style(theme::button::primary);

    pane.push(focus.control_if(ready, Area::Right, APPLY, remux))
        .into()
}

/// The job as it waits its turn: the preview, read-only, and Remove. Below
/// the plan stands what the job decodes and encodes on. `tools` holds the
/// picks the job was queued with
fn queued<'a>(
    spec: &'a RemuxSpec,
    plan: &'a Plan,
    tools: &Tools,
    focus: &Focus,
) -> Element<'a, Message> {
    let dequeue = widgets::action("Remove from queue")
        .on_press(Message::Dequeue)
        .style(theme::button::card);
    let runs_on = queued_on(spec, tools)
        .into_iter()
        .map(|s| dim_line(s).into());

    column![
        output_section(spec, false, false, focus),
        changes_section(&plan.changes, spec, false, focus).height(Fill),
        column![footer(plan)].extend(runs_on).spacing(3),
        focus.control(Area::Right, DEQUEUE, dequeue),
    ]
    .spacing(18)
    .into()
}

/// What a job of `spec` decodes and encodes on, by the picks in `tools`:
/// `decode on: CPU`, `encode on: GPU A · NVENC`. An encoder without a
/// picked GPU goes by its name. Empty for a job that decodes no video
fn queued_on(spec: &RemuxSpec, tools: &Tools) -> Vec<String> {
    let videos: Vec<&VideoIntents> = (spec.transforms.iter())
        .filter_map(|transform| transform.intents.video())
        .collect();
    let measures = |video: &VideoIntents| {
        let measured_rpus = (video.dolby_vision.as_ref())
            .is_some_and(|dv| matches!(dv.source, RpuSource::MeasuredHdr10Plus { .. }));
        measured_rpus || video.hdr10plus == Some(Hdr10Plus::Measured)
    };
    let decodes = (videos.iter()).any(|video| video.encode.is_some() || measures(video));
    if !decodes {
        return Vec::new();
    }

    // the default decoder is found when the job runs
    let decode_on = match &tools.decode_on {
        DecodeOn::Default => "automatic",
        DecodeOn::Cpu => "CPU",
        DecodeOn::Gpu(gpu) => gpu,
    };
    let encoders: BTreeSet<VideoEncoder> = (videos.iter())
        .filter_map(|video| video.encode.as_ref())
        .map(|encode| encode.encoder)
        .collect();
    let encode_on = encoders.into_iter().map(|encoder| {
        let gpu = tools.encode_gpus.get(&encoder).map(String::as_str);
        format!("encode on: {}", encode_on_label(gpu, encoder))
    });

    std::iter::once(format!("decode on: {decode_on}"))
        .chain(encode_on)
        .collect()
}

/// The last run's report, until the first edit or its `×`. `session` is the
/// file's, as it is now. Retry waits while `waiting` holds, and while there
/// are `refusals`
fn finished<'a>(
    session: &'a Session,
    run: &'a Run,
    result: Result<&'a JobReport, &'a Error>,
    took: Duration,
    (waiting, refusals): (bool, Vec<String>),
    palette: &Theme,
    focus: &Focus,
) -> Element<'a, Message> {
    let (info, edits, plan) = (
        &session.context().sources[0],
        session.edits(),
        session.plan(),
    );
    let in_place = run.spec.in_place();
    let (word, color) = match result {
        Ok(report) => {
            let word = match report.verification {
                Verification::Clean => "Success",
                Verification::Diverged(_) => "Diverged",
                Verification::Failed(_) => "Unverified",
            };
            (word, palette.finished_color(&report.verification))
        }
        Err(_) => ("Failed", palette.danger_text),
    };

    let mut headline = row![
        container(space())
            .width(9)
            .height(9)
            .style(theme::container::dot(color)),
        text(word)
            .size(theme::text::HEADING)
            .font(theme::font::UI_SEMIBOLD)
            .color(color),
    ]
    .spacing(8)
    .align_y(Center);
    // a run that never got going has no useful time
    if took.as_secs() > 0 {
        let took = mono(format_duration(took.as_secs_f64()))
            .size(theme::text::SMALL)
            .style(theme::text::soft);
        headline = headline.push(space().width(Fill)).push(took);
    }

    let mut facts: Vec<Fact> = Vec::new();
    if let Ok(report) = result {
        let output = report.output.as_ref().and_then(|o| o.container.size_bytes);
        if in_place {
            if let Some(size) = output {
                facts.push(("Size", format_size(size), |t| t.text_soft));
            }
        } else {
            let input = info.container.size_bytes;
            if let Some(input) = input {
                facts.push(("In", format_size(input), |t| t.text_soft));
            }
            if let Some(output) = output {
                facts.push(("Out", format_size(output), |t| t.text_soft));
            }
            if let (Some(input), Some(output)) = (input, output)
                && input > output
            {
                facts.push(("Saved", format_size(input - output), |t| t.success));
            }
        }
        if let Some(summary) = extracted_summary(&report.extracted) {
            facts.push(("Extract", summary, |t| t.text_soft));
        }
    }

    let close = widgets::close().on_press(Message::CloseReport);
    let result_heading = heading("RESULT".to_owned())
        .push(space().width(Fill))
        .push(focus.control(Area::Right, CLOSE_REPORT, close));
    let result_section = column![result_heading, headline, facts_grid(facts)].spacing(SECTION_GAP);
    let steps_section =
        column![heading("STEPS".to_owned()), finished_steps(run, result)].spacing(SECTION_GAP);

    let mut details: Vec<Element<'a, Message>> = Vec::new();
    match result {
        Err(e) => {
            details.push(heading("ERROR".to_owned()).into());
            details.push(strip(describe(e), Tone::Danger));
        }
        Ok(report) => match &report.verification {
            Verification::Diverged(divergences) => {
                details.push(heading(format!("DIVERGENCES · {}", divergences.len())).into());
                details.extend(
                    divergences
                        .iter()
                        .map(|d| strip(d.to_string(), Tone::Warning)),
                );
            }
            Verification::Failed(e) => {
                details.push(heading("VERIFICATION".to_owned()).into());
                details.push(strip(describe(e), Tone::Danger));
            }
            Verification::Clean => {}
        },
    }
    if !run.warnings.is_empty() {
        details.push(heading(format!("WARNINGS · {}", run.warnings.len())).into());
        details.extend(run.warnings.iter().map(|w| strip(w.clone(), Tone::Warning)));
    }

    let retry = result.is_err() && edits.spec == run.spec;
    let open_folder = widgets::action("Open folder")
        .on_press(Message::OpenFolder)
        .style(theme::button::card);
    let mut actions = row![focus.control(Area::Right, OPEN_FOLDER, open_folder)].spacing(6);
    if retry {
        let ready = plan.errors.is_empty() && refusals.is_empty() && !waiting;
        let retry = widgets::action("Retry")
            .on_press_maybe(ready.then_some(Message::Remux))
            .style(theme::button::card);
        actions = actions.push(focus.control_if(ready, Area::Right, RETRY, retry));
    }

    let mut pane = column![
        output_section(&run.spec, false, false, focus),
        result_section,
        steps_section,
        middle(details)
    ]
    .spacing(18);
    // a refused job's error already names its blockers
    let refused = matches!(result, Err(Error::InvalidSpec { .. }));
    let errors = plan.errors.iter().filter(|_| !refused);
    let reasons: Vec<String> = (errors.map(SpecError::to_string)).chain(refusals).collect();
    if retry && !reasons.is_empty() {
        pane = pane.push(blockers(reasons));
    }

    pane.push(actions).into()
}

/// `3 files · 412 MiB` for the extractions
fn extracted_summary(extracted: &[Extracted]) -> Option<String> {
    // A missing file is a divergence
    let landed: Vec<u64> = extracted.iter().filter_map(|e| e.size).collect();
    if landed.is_empty() {
        return None;
    }

    Some(format!(
        "{} · {}",
        plural(landed.len(), "file"),
        format_size(landed.iter().sum::<u64>())
    ))
}

/// Which step of the plan is running, `1/2` for the first of two. `None`
/// for a plan of one step, and while no step runs
pub fn step_count(steps: &JobSteps) -> Option<String> {
    let total = steps.steps().len();
    let (at, _) = steps.running()?;

    (total > 1).then(|| format!("{}/{total}", at + 1))
}

/// How full a running job's bar is: the running step's share. The bar is
/// full while the verify runs, since every step is done by then
pub fn bar_share(steps: &JobSteps) -> f32 {
    match steps.progress() {
        _ if steps.verifying() => 1.0,
        progress => progress.unwrap_or(0.0),
    }
}

/// `1 file`, `2 files`
pub fn plural(n: usize, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        n if noun.ends_with('x') => format!("{n} {noun}es"),
        n => format!("{n} {noun}s"),
    }
}

/// Right most pane middle area
fn middle<'a>(details: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    if details.is_empty() {
        return space().height(Fill).into();
    }

    scrollable(column(details).spacing(STRIP_GAP))
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .height(Fill)
        .into()
}

/// The bar, the status line, and every step with the running one
/// highlighted
fn progress_section(run: &Run, started: Instant) -> Element<'_, Message> {
    let steps = &run.steps;
    let now = Instant::now();
    let running = steps.running().map(|(_, step)| step);
    let phase = match running {
        _ if steps.verifying() => "VERIFYING".to_owned(),
        Some(step) => step.verb.to_uppercase(),
        // the driver probes and validates the sources first
        None => "STARTING".to_owned(),
    };
    let phase = heading_of(title(phase).style(theme::text::color(|t| t.running)));
    let bar = progress_bar(0.0..=1.0, bar_share(steps)).girth(6);

    let elapsed = format_duration(now.duration_since(started).as_secs_f64());
    let status = match steps.progress() {
        _ if steps.verifying() => format!("{elapsed} elapsed"),
        // an edit in place that has reported no progress
        None => match running {
            Some(step) if step.kind == StepKind::EditInPlace => format!("{}…", step.verb),
            _ => "starting…".to_owned(),
        },
        Some(p) => {
            let mut s = format!("{:.0}% · {elapsed} elapsed", p * 100.0);
            if p > 0.01
                && let Some(in_step) = steps.running_for(now)
            {
                // linear within the step, whose progress runs 0 to 1 on its own
                let in_step = in_step.as_secs_f64();
                let left = in_step * (1.0 - f64::from(p)) / f64::from(p);
                s.push_str(&format!(" · about {} left", format_duration(left)));
            }
            s
        }
    };

    column![
        phase,
        bar,
        mono(status)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::soft),
        step_list(steps, "verify".to_owned(), now),
    ]
    .spacing(8)
    .into()
}

/// Every step of the plan in order, then the verify. Under a step's title
/// stand its decoder, the device that measures and its encoder, once the
/// step has named them. A
/// finished step shows how long it took. The one that runs shows how long
/// it has run at `now`
fn step_list(steps: &JobSteps, verify: String, now: Instant) -> Element<'_, Message> {
    let time = |state: StepState, took: Option<Duration>| {
        let took = match state {
            StepState::Running => steps.running_for(now),
            StepState::Done | StepState::Failed | StepState::Pending => took,
        };

        Some(format_duration(took?.as_secs_f64()))
    };
    let rows = steps.steps().iter().enumerate().map(|(i, s)| {
        let state = steps.state(i);
        let mut coders = Vec::new();
        coders.extend(steps.decoder(i).map(|d| format!("decoding: {d}")));
        coders.extend(steps.measuring_device(i).map(|m| format!("measuring: {m}")));
        coders.extend(steps.encoder(i).map(|e| format!("encoding: {e}")));
        let took = time(state, steps.took(i));
        step_row(Some(i + 1), s.title.clone(), coders, state, took)
    });
    let state = steps.verify_state();
    let verify_took = time(state, steps.verify_took());
    let verify = step_row(None, verify, Vec::new(), state, verify_took);

    column(rows.chain([verify])).spacing(2).into()
}

/// Every step of a finished job with how long it took, then the verify and
/// what it found
fn finished_steps<'a>(
    run: &'a Run,
    result: Result<&'a JobReport, &'a Error>,
) -> Element<'a, Message> {
    let verify = match result.map(|report| &report.verification) {
        Ok(Verification::Clean) => "verify · clean".to_owned(),
        Ok(Verification::Diverged(d)) => format!("verify · {}", plural(d.len(), "divergence")),
        Ok(Verification::Failed(_)) => "verify · failed".to_owned(),
        Err(_) => "verify".to_owned(),
    };

    // no step runs once the job has ended, so the moment is only a formality
    step_list(&run.steps, verify, Instant::now())
}

/// One step of a job, with its glyph, its number and title, and how
/// long it has run or took. Each of `coders` is a line of its own under the
/// title. The verify has no number, and its word stands in line with the
/// steps' titles
fn step_row<'a>(
    number: Option<usize>,
    label: String,
    coders: Vec<String>,
    state: StepState,
    time: Option<String>,
) -> Element<'a, Message> {
    let marker: Element<'a, Message> = match state {
        StepState::Done => theme::icon::glyph(theme::icon::CHECK)
            .size(theme::text::SMALL)
            .style(theme::text::dim)
            .into(),
        StepState::Running => widgets::spinner(10.0, true),
        StepState::Failed => theme::icon::glyph(theme::icon::CLOSE)
            .size(theme::text::SMALL)
            .style(theme::text::danger)
            .into(),
        StepState::Pending => space().into(),
    };
    let ink = match state {
        StepState::Done => theme::text::dim,
        StepState::Running => theme::text::soft,
        StepState::Failed => theme::text::danger,
        StepState::Pending => theme::text::faint,
    };
    let number = mono(number.map(|n| n.to_string()).unwrap_or_default())
        .size(theme::text::SMALL)
        .style(ink)
        .width(STEP_NUMBER)
        .align_x(Right);
    let label = mono(label)
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph)
        .style(ink)
        .width(Fill);
    let time = time.map(|time| mono(time).size(theme::text::SMALL).style(ink).into());
    let line = row![container(marker).center_x(STEP_MARKER), number, label]
        .extend(time)
        .spacing(STEP_GAP)
        .align_y(Center);

    let coders = coders.into_iter().map(|coder| {
        // a GPU's name can be wider than the pane
        let coder = mono(coder)
            .size(theme::text::SMALL)
            .style(theme::text::dim)
            .wrapping(Wrapping::WordOrGlyph);
        container(coder)
            .padding(Padding::ZERO.left(STEP_TITLE_X))
            .into()
    });
    let lines = column![line].extend(coders).spacing(2);
    let padding = Padding::from([4, 8]);

    match state {
        StepState::Running => widgets::strip_with(lines.into(), |t| t.running, padding),
        StepState::Failed => widgets::strip_with(lines.into(), |t| t.danger, padding),
        // in line with a strip's text, past its rule
        StepState::Done | StepState::Pending => container(lines)
            .padding(padding.left(8.0 + widgets::STRIP_RULE))
            .into(),
    }
}

/// Cancel and its one-line caption; a step that cannot be killed shows
/// why instead
fn cancel_section<'a>(
    interruptible: bool,
    can_cancel: bool,
    cancelling: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let caption = |s: &'static str| {
        text(s)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::dim)
            .width(Fill)
            .center()
    };
    if !interruptible {
        return caption("An in-place edit cannot be cancelled").into();
    }

    let cancel = widgets::action(if cancelling {
        "Cancelling…"
    } else {
        "Cancel"
    })
    .on_press_maybe(can_cancel.then_some(Message::Cancel))
    .style(theme::button::card);

    column![
        focus.control_if(can_cancel, Area::Right, CANCEL, cancel),
        caption("Stops the job and removes any partial output")
    ]
    .spacing(6)
    .into()
}

/// A label, its value, and the value's colour
type Fact = (&'static str, String, fn(&Theme) -> Color);

/// `In  4.6 GiB` / `Out  4.2 GiB`, labels in one column and values
/// right-aligned in the next, so their units line up
fn facts_grid<'a>(facts: Vec<Fact>) -> Element<'a, Message> {
    // as wide as the longest value; every mono glyph has the same advance
    let longest = (facts.iter())
        .map(|(_, value, _)| value.chars().count())
        .max()
        .unwrap_or(0);
    let values = (longest as f32 * theme::font::MONO_ADVANCE * theme::text::SMALL).ceil();

    column(facts.into_iter().map(|(label, value, color)| {
        row![
            text(label)
                .size(theme::text::SMALL)
                .style(theme::text::dim)
                .width(LABEL_COLUMN),
            mono(value)
                .size(theme::text::SMALL)
                .style(theme::text::color(color))
                .width(values)
                .align_x(Right)
        ]
        .spacing(8)
        .into()
    }))
    .spacing(3)
    .into()
}

/// Output specific options
fn output_section<'a>(
    spec: &'a RemuxSpec,
    controls: bool,
    can_in_place: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let writes_container = spec.destination.writes_container();
    let mut header = heading_of_buttons("OUTPUT".to_owned()).push(space().width(Fill));
    if controls && writes_container && (can_in_place || spec.in_place()) {
        let in_place = hinted(
            widgets::card_button("In place")
                .on_press(Message::InPlace(!spec.in_place()))
                .style(theme::button::in_place(spec.in_place())),
            "Edits the source file in place",
        );
        header = header.push(focus.control(Area::Right, IN_PLACE, in_place));
    }

    // Show the appropriate buttons depending on what the spec does
    if controls && (!spec.in_place() || !spec.extracts.is_empty()) {
        let overwrite = hinted(
            widgets::card_button("Overwrite")
                .on_press(Message::Overwrite(!spec.overwrite))
                .style(theme::button::card_toggle(Some(spec.overwrite))),
            "Replaces an output that is there already",
        );
        header = header.push(focus.control(Area::Right, OVERWRITE, overwrite));
    }
    if controls && writes_container && !spec.in_place() {
        let choose = widgets::card_button("Choose…").on_press(Message::ChooseOutput);
        header = header.push(focus.control(Area::Right, CHOOSE_OUTPUT, choose));
    }

    let mut target = column![].spacing(2);
    if writes_container {
        // in place, the source is the target
        let path = spec.target();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let directory = path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        target = target
            .push(
                selectable(name)
                    .font(theme::font::UI_MEDIUM)
                    .wrapping(Wrapping::WordOrGlyph),
            )
            .push(
                selectable_mono(directory)
                    .style(theme::text::dim)
                    .wrapping(Wrapping::WordOrGlyph),
            );
    } else {
        target = target.push(
            text("Extractions only")
                .size(theme::text::SMALL)
                .style(theme::text::dim)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }

    let mut section = column![header, target].spacing(SECTION_GAP);
    if spec.in_place() {
        section = section.push(
            text("Edits the source file directly")
                .size(theme::text::SMALL)
                .style(theme::text::warning)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }

    section.into()
}

/// The plan's changes of `spec`, each with its `↺` while `editable`. A
/// plan without a change says so in the middle of the section's room
fn changes_section<'a>(
    changes: &'a [Change],
    spec: &RemuxSpec,
    editable: bool,
    focus: &Focus,
) -> iced::widget::Column<'a, Message, Theme> {
    if changes.is_empty() {
        let none = widgets::nothing_here(theme::icon::EQUAL, "No changes", None);

        return column![none];
    }

    let mut header = heading_of_buttons(format!("CHANGES · {}", changes.len()));
    if editable {
        let reset_all = widgets::card_button("Reset all").on_press(Message::ResetAll);
        header =
            header
                .push(space().width(Fill))
                .push(focus.control(Area::Right, RESET_ALL, reset_all));
    }

    // consecutive changes on one track share its subject
    let mut previous = None;
    let mut lines: Vec<Element<'a, Message>> = changes
        .iter()
        .enumerate()
        .flat_map(|(index, c)| {
            let track = c.track();
            let nested = track.is_some() && track == previous;
            previous = track;
            // the ↺ keeps its place in the list as lines come and go. A
            // line the output's container gives has no edit to take back
            let undoable = editable && has_edit_behind(spec, c);
            let reset = undoable.then(|| (focus, reset_id(index)));
            [change_line(c, nested, reset), hairline(|t| t.border_subtle)]
        })
        .collect();
    lines.pop();

    // the lines end in their ↺, so the scrollbar keeps a lane of its own
    let lines = scrollable(column(lines)).direction(scrollable::Direction::Vertical(
        theme::scrollable::thin_scrollbar().spacing(4),
    ));

    column![header, lines].spacing(SECTION_GAP)
}

/// One change as glyph · subject · detail, and its `↺`, which undoes the
/// edit behind it. A nested line leaves the subject to the line above it.
/// The `↺` shows while `reset` is set. `reset` holds where the keys go and
/// the id of the `↺`'s stop
fn change_line<'a>(
    c: &'a Change,
    nested: bool,
    reset: Option<(&Focus, Id)>,
) -> Element<'a, Message> {
    let (word, subject, detail) = parts(c, nested);
    let verb = hinted(
        theme::icon::glyph(theme::icon::verb(c))
            .size(theme::text::SMALL)
            .style(theme::text::dim),
        widgets::capitalised(&word),
    );
    // a change on the same track as the line above hangs off it
    let verb: Element<'_, Message> = if nested {
        let corner = theme::icon::glyph(theme::icon::CORNER)
            .size(theme::text::SMALL)
            .style(theme::text::dim);
        row![corner, verb].spacing(4).align_y(Center).into()
    } else {
        verb
    };
    let verb = container(verb).width(VERB_COLUMN);
    let content = row(subject.into_iter().chain(detail))
        .spacing(5)
        .align_y(Center)
        .wrap();

    let mut line = row![verb, container(content).width(Fill)]
        .spacing(6)
        .align_y(Center);
    if let Some((focus, id)) = reset {
        let reset = button(theme::icon::glyph(theme::icon::RESET).size(theme::text::SMALL))
            .on_press_with(|| Message::Reset(c.clone()))
            .padding([2, 4])
            .style(theme::button::ghost);
        line = line.push(focus.control(Area::Right, id, reset));
    }

    container(line).padding([5, 0]).into()
}

type Parts<'a> = (String, Vec<Element<'a, Message>>, Vec<Element<'a, Message>>);

/// The change's spans regrouped for the columns: the verb, the track it
/// is about (left out when nested) and the rest
fn parts<'a>(c: &Change, nested: bool) -> Parts<'a> {
    let mut verb = String::new();
    let mut subject = Vec::new();
    let mut detail = Vec::new();
    // every transform shares the wand, so its line names the transform
    let names_verb = matches!(c, Change::Transform { .. });
    // a list of chapters shares the pencil with a track's name, and its
    // line has no track, so the line says the word
    let verb_is_subject = matches!(
        c,
        Change::Chapters(ChapterChange::Edited { .. } | ChapterChange::OfFile { .. })
    );
    for s in c.spans() {
        let into = match s.part {
            Part::Verb if names_verb => {
                let name = text(s.text.clone())
                    .size(theme::text::SMALL)
                    .style(theme::text::dim);
                detail.push(name.into());
                verb = s.text;
                continue;
            }
            Part::Verb if verb_is_subject => {
                verb.clone_from(&s.text);
                &mut subject
            }
            Part::Verb => {
                verb = s.text;
                continue;
            }
            Part::Joiner => continue,
            Part::Subject if nested => continue,
            Part::Subject => &mut subject,
            Part::Detail => &mut detail,
        };

        // a long file name breaks rather than run under the `↺`
        let line = text(s.text)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph);
        match s.role {
            Role::Kind(kind) => into.push(line.style(theme::text::class(kind)).into()),
            Role::Quiet => into.push(line.style(theme::text::dim).into()),
            _ => into.push(line.into()),
        }
    }

    (verb, subject, detail)
}

/// Why the job cannot run yet, a strip for each reason
fn blockers<'a>(reasons: Vec<String>) -> Element<'a, Message> {
    column(
        reasons
            .into_iter()
            .map(|reason| strip(reason, Tone::Danger)),
    )
    .spacing(STRIP_GAP)
    .into()
}

/// A dim mono line under the changes: a step of the plan, or what the job
/// runs on. A line wider than the pane wraps
pub fn dim_line<'a>(line: String) -> text::Text<'a, Theme> {
    mono(line)
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph)
        .style(theme::text::dim)
}

/// The plan's steps. The output's size stands on the workbench's map
fn footer<'a>(plan: &'a Plan) -> Element<'a, Message> {
    steps(&plan.steps)
}

/// `remux`; a numbered PLAN only when there is more than one step. Nothing
/// for a job without steps, which validate refuses
fn steps<'a>(steps: &'a [StepInfo]) -> Element<'a, Message> {
    match steps {
        [] => column![].into(),
        [step] => dim_line(step.title.clone()).into(),
        many => {
            let lines = many
                .iter()
                .enumerate()
                .map(|(i, step)| dim_line(format!("{}. {}", i + 1, step.title)).into());

            column![heading("PLAN".to_owned()), column(lines).spacing(3)]
                .spacing(SECTION_GAP)
                .into()
        }
    }
}

/// Section headers, like the centre pane's but without a class colour
fn title<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::None)
        .style(theme::text::dim)
}

/// A section's first line: its title, and the section's buttons when it
/// has any
pub fn heading<'a, Message: 'a>(s: String) -> Row<'a, Message, Theme> {
    heading_of(title(s))
}

/// The [`heading`] of a section that can have text buttons. It is as high as
/// they are without them too, so that nothing moves as they come and go
pub fn heading_of_buttons<'a, Message: 'a>(s: String) -> Row<'a, Message, Theme> {
    heading(s).height(widgets::CARD_HEIGHT)
}

/// A heading line around `title`, as high as a small control whether it
/// holds one or not
fn heading_of<'a, Message: 'a>(title: text::Text<'a, Theme>) -> Row<'a, Message, Theme> {
    row![title]
        .height(theme::CONTROL_HEIGHT)
        .spacing(6)
        .align_y(Center)
}

#[cfg(test)]
mod tests {
    use remuxkit_core::spec::{Intents, TrackRef, TrackTransform};
    use remuxkit_core::testing::{hdr10, info, nvenc_encode};

    use super::*;

    #[test]
    fn a_queued_job_names_what_it_decodes_and_encodes_on() {
        let probe = info(vec![hdr10(0)]);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let mut tools = Tools::default();
        assert!(queued_on(&spec, &tools).is_empty(), "nothing is decoded");

        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                encode: Some(nvenc_encode()),
                ..VideoIntents::default()
            }),
        }];
        assert_eq!(
            queued_on(&spec, &tools),
            ["decode on: automatic", "encode on: NVENC"]
        );
        tools.decode_on = DecodeOn::Cpu;
        tools
            .encode_gpus
            .insert(VideoEncoder::Nvenc, "GPU A".to_owned());
        assert_eq!(
            queued_on(&spec, &tools),
            ["decode on: CPU", "encode on: GPU A · NVENC"]
        );
    }

    #[test]
    fn the_extract_fact_counts_what_landed() {
        assert_eq!(extracted_summary(&[]), None);
        let files = [
            Extracted {
                path: "a.srt".into(),
                size: Some(1024),
            },
            Extracted {
                path: "b.srt".into(),
                size: None,
            },
        ];
        assert_eq!(
            extracted_summary(&files),
            Some(format!("1 file · {}", format_size(1024)))
        );
        assert_eq!(extracted_summary(&files[1..]), None, "nothing landed");
    }
}
