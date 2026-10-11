use std::path::PathBuf;
use std::time::{Duration, Instant};

use iced::widget::scrollable::AbsoluteOffset;
use iced::widget::text::Wrapping;
use iced::widget::{
    button, column, container, operation, progress_bar, row, scrollable, space, text,
};
use iced::{Center, Color, Fill, Task};
use remuxkit_core::changes::Change;
use remuxkit_core::error::Error;
use remuxkit_core::estimate::Estimate;
use remuxkit_core::job::{Extracted, JobReport, Verification};
use remuxkit_core::plan::{JobSteps, Plan, StepInfo, StepKind, StepState};
use remuxkit_core::probe::MediaInfo;
use remuxkit_core::probe::display::{format_duration, format_size};
use remuxkit_core::span::{Part, Role};
use remuxkit_core::spec::{RemuxSpec, SpecError};

use crate::files::{Edits, FileEntry, FileId, JobState, Probe, Run, describe};
use crate::theme::{self, Element, Theme};
use crate::widgets::sortable::sortable;
use crate::widgets::{self, hairline, mono, strip, tipped};

/// The grip zone in front of a queued row
const HANDLE: f32 = 18.0;
const QUEUE: &str = "jobs.queue";
/// A change's glyph, behind a nested line's `↳`
const VERB_COLUMN: f32 = 30.0;
/// A fact grid's labels
const LABEL_COLUMN: f32 = 52.0;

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
    /// Back to editing, with the spec as it is
    EditAsNew,
    /// A QUEUE row: show that file
    Select(FileId),
    /// Pause the job queue, running job continues
    Pause(bool),
    /// A queued row dragged to this place in the queue
    Move(FileId, usize),
    /// A drag near the QUEUE list's edge asks it to scroll by this much
    Scroll(f32),
}

pub fn scroll(dy: f32) -> Task<Message> {
    operation::scroll_by(QUEUE, AbsoluteOffset { x: 0.0, y: dy })
}

/// The right most pane
pub fn view<'a>(file: Option<&'a FileEntry>, palette: &Theme) -> Element<'a, Message> {
    let Some(file) = file else {
        return empty("No file chosen".to_owned());
    };

    let session = match &file.probe {
        Probe::Waiting => return probing(false),
        Probe::Pending => return probing(true),
        Probe::Failed(_) => return empty("nothing to run: the probe failed".to_owned()),
        Probe::Ready(session) => session,
    };
    let (sources, edits, plan) = (&session.context().sources, session.edits(), session.plan());

    match &file.job {
        Some(JobState::Running {
            run,
            started,
            canceller,
            cancelling,
        }) => {
            let mut details = Vec::new();
            if !run.warnings.is_empty() {
                details.push(title(format!("WARNINGS · {}", run.warnings.len())).into());
                details.extend(run.warnings.iter().map(|w| strip(w.clone(), |t| t.warning)));
            }

            column![
                output_section(&run.spec, false, false),
                progress_section(run, *started),
                middle(details),
                cancel_section(
                    run.steps.running().is_none_or(|(_, s)| s.interruptible),
                    canceller.is_some() && !cancelling,
                    *cancelling
                ),
            ]
            .spacing(18)
            .into()
        }
        Some(JobState::Queued) => queued(&edits.spec, plan),
        Some(JobState::Done { run, report, took }) => finished(
            &sources[0],
            edits,
            run,
            Ok(report.as_ref()),
            *took,
            plan,
            palette,
        ),
        Some(JobState::Failed { run, error, took }) => finished(
            &sources[0],
            edits,
            run,
            Err(error.as_ref()),
            *took,
            plan,
            palette,
        ),
        None => preview(
            &edits.spec,
            plan,
            edits.spec.in_place_possible(session.context()),
            file.picks.iter().any(|p| p.failure.is_none()) || file.detecting_crop(),
        ),
    }
}

/// The QUEUE pane: `queue` is the running job, then the queued ones in
/// start order; a row selects its file
pub fn queue<'a>(
    queue: &[&'a FileEntry],
    active: Option<FileId>,
    paused: bool,
    palette: &Theme,
) -> Element<'a, Message> {
    let (running, queued): (Vec<&'a FileEntry>, Vec<&'a FileEntry>) = queue
        .iter()
        .copied()
        .partition(|f| matches!(f.job, Some(JobState::Running { .. })));
    let summary = match (running.len(), queued.len()) {
        (r, 0) => format!("{r} running"),
        (0, q) => format!("{q} queued"),
        (r, q) => format!("{r} running · {q} queued"),
    };

    // the running job keeps its place; the queued ones can be dragged
    let mut rows = column(
        running
            .iter()
            .map(|file| queue_row(file, active == Some(file.id), palette)),
    );
    if !queued.is_empty() {
        rows = rows.push(
            sortable(
                queued
                    .iter()
                    .map(|file| (file.id, queue_row(file, active == Some(file.id), palette))),
                Message::Move,
            )
            .on_scroll(Message::Scroll)
            .handle(HANDLE),
        );
    }

    column![
        row![
            mono(summary)
                .size(theme::text::SMALL)
                .style(theme::text::dim),
            space::horizontal(),
            button(text("paused").size(theme::text::SMALL))
                .on_press(Message::Pause(!paused))
                .padding([2, 7])
                .style(theme::button::pill(paused)),
        ]
        .spacing(6)
        .align_y(Center),
        scrollable(rows)
            .id(QUEUE)
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .height(Fill),
    ]
    .spacing(6)
    .into()
}

/// A status dot, the file name, the percentage while it runs
fn queue_row<'a>(file: &'a FileEntry, active: bool, palette: &Theme) -> Element<'a, Message> {
    let dot = file.job.as_ref().map(|job| {
        container(space())
            .width(6)
            .height(6)
            .style(theme::container::dot(palette.job_color(job)))
    });
    let progress = match &file.job {
        Some(JobState::Running {
            cancelling: true, ..
        }) => Some("cancelling…".to_owned()),
        Some(JobState::Running { run, .. }) => {
            run.steps.progress().map(|p| match step_count(&run.steps) {
                Some(count) => format!("{count} · {:.0}%", p * 100.0),
                None => format!("{:.0}%", p * 100.0),
            })
        }
        _ => None,
    };

    let line = row![space().width(HANDLE)]
        .extend(dot.map(Element::from))
        .push(
            container(
                text(file.name())
                    .size(theme::text::SMALL)
                    .wrapping(Wrapping::None)
                    .style(theme::text::color(if active {
                        |t| t.text
                    } else {
                        |t| t.text_soft
                    })),
            )
            .width(Fill)
            .clip(true),
        )
        .extend(progress.map(|p| {
            mono(p)
                .size(theme::text::SMALL)
                .style(theme::text::color(|t| t.running))
                .into()
        }))
        .spacing(8)
        .align_y(Center);

    column![
        button(line)
            .on_press(Message::Select(file.id))
            .width(Fill)
            .padding([5, 0])
            .style(theme::button::rail_row(active)),
        hairline(|t| t.border_subtle),
    ]
    .into()
}

fn empty<'a>(status: String) -> Element<'a, Message> {
    container(
        text(status)
            .size(theme::text::SMALL)
            .style(theme::text::dim)
            .wrapping(Wrapping::WordOrGlyph),
    )
    .center(Fill)
    .into()
}

/// The pane until the probe is done
fn probing<'a>(busy: bool) -> Element<'a, Message> {
    let line = if busy { "probing…" } else { "waiting…" };
    container(
        column![
            widgets::spinner(18.0, busy),
            text(line).size(theme::text::SMALL).style(theme::text::dim),
        ]
        .spacing(10)
        .align_x(Center),
    )
    .center(Fill)
    .into()
}

fn preview<'a>(
    spec: &'a RemuxSpec,
    plan: &'a Plan,
    can_in_place: bool,
    probing: bool,
) -> Element<'a, Message> {
    let mut pane = column![
        output_section(spec, true, can_in_place),
        changes_section(&plan.changes, true).height(Fill),
        footer(plan),
    ]
    .spacing(18);

    if !plan.errors.is_empty() {
        pane = pane.push(blockers(&plan.errors));
    }

    let ready = plan.errors.is_empty() && !probing;
    let remux = widgets::action("Apply")
        .on_press_maybe(ready.then_some(Message::Remux))
        .style(theme::button::primary);

    pane.push(remux).into()
}

/// The job as it waits its turn: the preview, read-only, and Remove
fn queued<'a>(spec: &'a RemuxSpec, plan: &'a Plan) -> Element<'a, Message> {
    column![
        output_section(spec, false, false),
        changes_section(&plan.changes, false).height(Fill),
        footer(plan),
        widgets::action("Remove from queue")
            .on_press(Message::Dequeue)
            .style(theme::button::secondary),
    ]
    .spacing(18)
    .into()
}

/// The last run's report
fn finished<'a>(
    info: &'a MediaInfo,
    edits: &'a Edits,
    run: &'a Run,
    result: Result<&'a JobReport, &'a Error>,
    took: Duration,
    plan: &'a Plan,
    palette: &Theme,
) -> Element<'a, Message> {
    let in_place = run.spec.in_place();
    let (word, color) = match result {
        Ok(_) => ("Success", palette.success),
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
                facts.push(("size", format_size(size), |t| t.text_soft));
            }
        } else {
            let input = info.container.size_bytes;
            if let Some(input) = input {
                facts.push(("in", format_size(input), |t| t.text_soft));
            }
            if let Some(output) = output {
                facts.push(("out", format_size(output), |t| t.text_soft));
            }
            if let (Some(input), Some(output)) = (input, output)
                && input > output
            {
                facts.push(("saved", format_size(input - output), |t| t.success));
            }
        }
        if let Some(summary) = extracted_summary(&report.extracted) {
            facts.push(("extract", summary, |t| t.text_soft));
        }
    }

    let result_section = column![
        title("RESULT".to_owned()),
        headline,
        facts_grid(facts),
        column![title("STEPS".to_owned()), finished_steps(run, result)].spacing(6),
    ]
    .spacing(8);

    let mut details: Vec<Element<'a, Message>> = Vec::new();
    match result {
        Err(e) => {
            details.push(title("ERROR".to_owned()).into());
            details.push(strip(describe(e), |t| t.danger));
        }
        Ok(report) => match &report.verification {
            Verification::Diverged(divergences) => {
                details.push(title(format!("DIVERGENCES · {}", divergences.len())).into());
                details.extend(
                    divergences
                        .iter()
                        .map(|d| strip(d.to_string(), |t| t.warning)),
                );
            }
            Verification::Failed(e) => {
                details.push(title("VERIFICATION".to_owned()).into());
                details.push(strip(describe(e), |t| t.danger));
            }
            Verification::Clean => {}
        },
    }
    if !run.warnings.is_empty() {
        details.push(title(format!("WARNINGS · {}", run.warnings.len())).into());
        details.extend(run.warnings.iter().map(|w| strip(w.clone(), |t| t.warning)));
    }

    let retry = result.is_err() && edits.spec == run.spec;
    let mut secondary = row![
        widgets::action("Open folder")
            .on_press(Message::OpenFolder)
            .style(theme::button::secondary)
    ]
    .spacing(6);
    if retry {
        secondary = secondary.push(
            widgets::action("Retry")
                .on_press_maybe(plan.errors.is_empty().then_some(Message::Remux))
                .style(theme::button::secondary),
        );
    }
    let actions = column![
        secondary,
        widgets::action("Edit as new job")
            .on_press(Message::EditAsNew)
            .style(theme::button::primary),
    ]
    .spacing(6);

    let mut pane = column![
        output_section(&run.spec, false, false),
        result_section,
        middle(details)
    ]
    .spacing(18);
    if retry && !plan.errors.is_empty() {
        pane = pane.push(blockers(&plan.errors));
    }

    pane.push(actions).into()
}

/// `1 warning`, `3 warnings`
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

fn plural(n: usize, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        n => format!("{n} {noun}s"),
    }
}

/// Right most pane middle area
fn middle<'a>(details: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    if details.is_empty() {
        return space().height(Fill).into();
    }

    scrollable(column(details).spacing(6))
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
    let heading = match running {
        _ if steps.verifying() => "VERIFYING".to_owned(),
        Some(step) => step.verb.to_uppercase(),
        // the driver probes and validates the sources first
        None => "STARTING".to_owned(),
    };
    let heading = title(heading).style(theme::text::color(|t| t.running));
    let bar = progress_bar(0.0..=1.0, bar_share(steps)).girth(6);

    let elapsed = format_duration(now.duration_since(started).as_secs_f64());
    let status = match steps.progress() {
        _ if steps.verifying() => format!("{elapsed} elapsed"),
        // mkvpropedit reports no progress since it is instant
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
        heading,
        bar,
        mono(status)
            .size(theme::text::SMALL)
            .style(theme::text::soft),
        step_list(steps, "verify".to_owned(), now),
    ]
    .spacing(8)
    .into()
}

/// Every step of the plan in order, then the verify. A finished step shows how
/// long it took. The one that runs shows how long it has run at `now`.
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
        let decoder = steps.decoder(i).map(|decoder| format!(" · {decoder}"));
        let decoder = decoder.unwrap_or_default();
        let label = format!("{}  {} · {}{decoder}", i + 1, s.title, s.engine);
        step_row(label, state, time(state, steps.took(i)))
    });
    let state = steps.verify_state();
    let verify = step_row(verify, state, time(state, steps.verify_took()));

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

/// One step of a job, with its glyph, title, engine, and how long it has run or took
fn step_row<'a>(label: String, state: StepState, time: Option<String>) -> Element<'a, Message> {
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
    let mut line = row![
        container(marker).width(12).center_x(12),
        mono(label).size(theme::text::SMALL).style(ink),
    ]
    .spacing(8)
    .align_y(Center);

    if let Some(time) = time {
        let time = mono(time).size(theme::text::SMALL).style(ink);
        line = line.push(space().width(Fill)).push(time);
    }
    match state {
        StepState::Running => widgets::strip_with(line.into(), |t| t.running, [4, 8]),
        StepState::Failed => widgets::strip_with(line.into(), |t| t.danger, [4, 8]),
        // the strip's rule is 2px wide, so the rows line up
        StepState::Done | StepState::Pending => container(line).padding([4, 10]).into(),
    }
}

/// Cancel and its one-line caption; a step that cannot be killed shows
/// why instead
fn cancel_section<'a>(
    interruptible: bool,
    can_cancel: bool,
    cancelling: bool,
) -> Element<'a, Message> {
    let caption = |s: &'static str| {
        text(s)
            .size(theme::text::SMALL)
            .style(theme::text::dim)
            .width(Fill)
            .center()
    };
    if !interruptible {
        return caption("edits the source directly and cannot be cancelled").into();
    }

    let cancel = widgets::action(if cancelling {
        "cancelling…"
    } else {
        "Cancel"
    })
    .on_press_maybe(can_cancel.then_some(Message::Cancel))
    .style(theme::button::secondary);

    column![
        cancel,
        caption("stops the job and removes the partial output")
    ]
    .spacing(6)
    .into()
}

/// A label, its value, and the value's colour
type Fact = (&'static str, String, fn(&Theme) -> Color);

/// `in  4.6 GiB` / `out  4.2 GiB`, labels in one column
fn facts_grid<'a>(facts: Vec<Fact>) -> Element<'a, Message> {
    column(facts.into_iter().map(|(label, value, color)| {
        row![
            mono(label.to_owned())
                .size(theme::text::SMALL)
                .style(theme::text::dim)
                .width(LABEL_COLUMN),
            mono(value)
                .size(theme::text::SMALL)
                .style(theme::text::color(color))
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
) -> Element<'a, Message> {
    let writes_container = spec.destination.writes_container();
    let mut header = row![title("OUTPUT".to_owned()), space().width(Fill)]
        .spacing(6)
        .align_y(Center);
    if controls && writes_container && (can_in_place || spec.in_place()) {
        header = header.push(tipped(
            button(text("in place").size(theme::text::SMALL))
                .on_press(Message::InPlace(!spec.in_place()))
                .padding([2, 7])
                .style(theme::button::in_place(spec.in_place()))
                .into(),
            Some("edit the source file instead of writing a copy".to_owned()),
        ));
    }

    // Show the appropriate buttons depending on what the spec does
    if controls && (!spec.in_place() || !spec.extracts.is_empty()) {
        header = header.push(
            button(text("overwrite").size(theme::text::SMALL))
                .on_press(Message::Overwrite(!spec.overwrite))
                .padding([2, 7])
                .style(theme::button::pill(spec.overwrite)),
        );
    }
    if controls && writes_container && !spec.in_place() {
        header = header.push(
            button(text("Choose…").size(theme::text::SMALL))
                .on_press(Message::ChooseOutput)
                .padding([2, 9])
                .style(theme::button::secondary),
        );
    }

    let mut section = column![header].spacing(4);
    if writes_container {
        // in place, the source is the target
        let target = spec.target();
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| target.display().to_string());
        let directory = target
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        section = section
            .push(
                text(name)
                    .font(theme::font::UI_MEDIUM)
                    .wrapping(Wrapping::WordOrGlyph),
            )
            .push(
                mono(directory)
                    .style(theme::text::dim)
                    .wrapping(Wrapping::WordOrGlyph),
            );
    } else {
        section = section.push(
            text("none — extractions only")
                .size(theme::text::SMALL)
                .style(theme::text::dim)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }
    if spec.in_place() {
        section = section.push(
            text("edits the source file directly — no copy is written")
                .size(theme::text::SMALL)
                .style(theme::text::warning)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }

    section.into()
}

fn changes_section<'a>(
    changes: &'a [Change],
    editable: bool,
) -> iced::widget::Column<'a, Message, Theme> {
    let mut header = row![title(match changes.len() {
        0 => "CHANGES".to_owned(),
        n => format!("CHANGES · {n}"),
    })]
    .align_y(Center);
    if editable && !changes.is_empty() {
        header = header.push(space().width(Fill)).push(
            button(
                text("reset all")
                    .size(theme::text::SMALL)
                    .wrapping(Wrapping::None),
            )
            .on_press(Message::ResetAll)
            .padding([2, 9])
            .style(theme::button::secondary),
        );
    }

    let body: Element<'a, Message> = if changes.is_empty() {
        text("none — the output matches the source")
            .size(theme::text::SMALL)
            .style(theme::text::dim)
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    } else {
        // consecutive changes on one track share its subject
        let mut previous = None;
        let mut lines: Vec<Element<'a, Message>> = changes
            .iter()
            .flat_map(|c| {
                let track = c.track();
                let nested = track.is_some() && track == previous;
                previous = track;
                [
                    change_line(c, nested, editable),
                    hairline(|t| t.border_subtle),
                ]
            })
            .collect();
        lines.pop();

        scrollable(column(lines))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .into()
    };

    column![header, body].spacing(8)
}

/// One change as glyph · subject · detail, and its `↺`, which undoes the
/// edit behind it. A nested line leaves the subject to the line above it.
fn change_line<'a>(c: &'a Change, nested: bool, editable: bool) -> Element<'a, Message> {
    let (word, subject, detail) = parts(c, nested);
    let verb = tipped(
        theme::icon::glyph(theme::icon::verb(c))
            .size(theme::text::SMALL)
            .style(theme::text::dim)
            .into(),
        Some(word),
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
    if editable {
        line = line.push(
            button(theme::icon::glyph(theme::icon::RESET).size(theme::text::SMALL))
                .on_press_with(|| Message::Reset(c.clone()))
                .padding([2, 4])
                .style(theme::button::ghost),
        );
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

/// Why the job cannot run yet
fn blockers<'a>(errors: &'a [SpecError]) -> Element<'a, Message> {
    column(errors.iter().map(|e| strip(e.to_string(), |t| t.danger)))
        .spacing(4)
        .into()
}

fn footer<'a>(plan: &'a Plan) -> Element<'a, Message> {
    let mut footer = column![steps(&plan.steps)].spacing(4);
    if let Some(estimate) = estimate(&plan.estimate) {
        footer = footer.push(estimate);
    }

    footer.into()
}

/// `remux · mkvmerge`; a numbered PLAN only when there is more than one step
fn steps<'a>(steps: &'a [StepInfo]) -> Element<'a, Message> {
    let line = |s: String| mono(s).size(theme::text::SMALL).style(theme::text::dim);
    match steps {
        [step] => line(format!("{} · {}", step.title, step.engine)).into(),
        many => column(std::iter::once(title("PLAN".to_owned()).into()).chain(
            many.iter().enumerate().map(|(i, step)| {
                line(format!("{}. {} · {}", i + 1, step.title, step.engine)).into()
            }),
        ))
        .spacing(3)
        .into(),
    }
}

/// `31.9 GiB → 31.1 GiB · saves 774.9 MiB`, with whatever is known
fn estimate<'a>(estimate: &Estimate) -> Option<Element<'a, Message>> {
    let input = estimate.input_bytes?;
    let output = match estimate.output_bytes {
        Some(bytes) => format_size(bytes),
        None => "?".to_owned(),
    };

    let mut parts = row![
        mono(format!("{} → {output}", format_size(input)))
            .size(theme::text::SMALL)
            .style(theme::text::soft)
    ]
    .spacing(8);
    if let Some(saves) = estimate.saves().filter(|s| *s > 0) {
        parts = parts.push(
            mono(format!("saves {}", format_size(saves)))
                .size(theme::text::SMALL)
                .style(theme::text::color(|t| t.success)),
        );
    }

    Some(parts.wrap().into())
}

/// Section headers, like the centre pane's but without a class colour
fn title<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::None)
        .style(theme::text::dim)
}

#[cfg(test)]
mod tests {
    use super::*;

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
