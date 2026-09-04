use std::path::PathBuf;
use std::time::{Duration, Instant};

use iced::widget::scrollable::AbsoluteOffset;
use iced::widget::text::Wrapping;
use iced::widget::{
    button, column, container, operation, progress_bar, row, scrollable, space, text,
};
use iced::{Center, Fill, Task, padding};
use remuxkit_core::error::Error;
use remuxkit_core::probe::MediaInfo;
use remuxkit_core::probe::display::{format_duration, format_size};
use remuxkit_core::remux::{
    Change, Estimate, JobReport, Plan, RemuxSpec, SpecError, StepInfo, TrackKind, TrackRef,
    Verification, in_place_possible, quoted,
};

use crate::files::{Edits, FileEntry, FileId, JobState, Probe, Run, describe, short_name};
use crate::theme::{self, Element, Theme};
use crate::widgets::sortable::sortable;
use crate::widgets::{self, Chip, chip};

/// The grip zone in front of a queued row; the running row is inset to line up
const HANDLE: f32 = 18.0;
const QUEUE: &str = "jobs.queue";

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

pub fn view<'a>(file: Option<&'a FileEntry>, palette: &Theme) -> Element<'a, Message> {
    let Some(file) = file else {
        return empty("No file chosen".to_owned());
    };

    let session = match &file.probe {
        Probe::Pending => return empty("probing…".to_owned()),
        Probe::Failed(_) => return empty("nothing to run: the probe failed".to_owned()),
        Probe::Ready(session) => session,
    };
    let (sources, edits, plan) = (session.sources(), session.edits(), session.plan());

    match &file.job {
        Some(JobState::Running {
            run,
            progress,
            started,
            canceller,
            cancelling,
        }) => running(
            &run.spec,
            *progress,
            *started,
            &run.warnings,
            canceller.is_some() && !cancelling,
            *cancelling,
        ),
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
            in_place_possible(&edits.spec, sources),
            file.picks.iter().any(|p| p.failure.is_none()),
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
    let mut rows = column(running.iter().map(|file| {
        container(queue_row(file, active == Some(file.id), palette))
            .padding(padding::left(HANDLE))
            .into()
    }))
    .spacing(3);

    if !queued.is_empty() {
        rows = rows.push(
            sortable(
                queued
                    .iter()
                    .map(|file| (file.id, queue_row(file, active == Some(file.id), palette))),
                Message::Move,
            )
            .on_scroll(Message::Scroll)
            .spacing(3)
            .handle(HANDLE),
        );
    }

    column![
        row![
            mono(summary).style(theme::text::faint),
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
    .spacing(8)
    .into()
}

fn queue_row<'a>(file: &'a FileEntry, active: bool, palette: &Theme) -> Element<'a, Message> {
    let dot = file.job.as_ref().map(|job| {
        container(space())
            .width(7)
            .height(7)
            .style(theme::container::dot(palette.job_color(job)))
    });
    let progress = match &file.job {
        Some(JobState::Running {
            cancelling: true, ..
        }) => Some("cancelling…".to_owned()),
        Some(JobState::Running {
            progress: Some(p), ..
        }) => Some(format!("{:.0}%", p * 100.0)),
        _ => None,
    };

    let line = row![]
        .extend(dot.map(Element::from))
        .push(
            text(file.name())
                .size(theme::text::SMALL)
                .wrapping(Wrapping::WordOrGlyph)
                .width(Fill),
        )
        .extend(progress.map(|p| mono(p).style(theme::text::dim).into()))
        .spacing(6)
        .align_y(Center);

    button(line)
        .on_press(Message::Select(file.id))
        .width(Fill)
        .padding([6, 8])
        .style(theme::button::file_row(active))
        .into()
}

fn empty<'a>(status: String) -> Element<'a, Message> {
    container(
        text(status)
            .size(theme::text::SMALL)
            .style(theme::text::faint)
            .wrapping(Wrapping::WordOrGlyph),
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
        changes_section(&plan.changes, spec, true).height(Fill),
        footer(plan),
    ]
    .spacing(18);

    if !plan.errors.is_empty() {
        pane = pane.push(blockers(&plan.errors));
    }

    let ready = plan.errors.is_empty() && !probing;
    let label = if spec.in_place() { "Apply" } else { "Remux" };
    let remux = widgets::action(label)
        .on_press_maybe(ready.then_some(Message::Remux))
        .style(theme::button::primary);

    pane.push(remux).into()
}

/// The job as it waits its turn: the preview, read-only, and Remove
fn queued<'a>(spec: &'a RemuxSpec, plan: &'a Plan) -> Element<'a, Message> {
    column![
        output_section(spec, false, false),
        changes_section(&plan.changes, spec, false).height(Fill),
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
        Err(_) => ("Failed", palette.danger),
    };

    let headline = row![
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

    let mut notes = Vec::new();
    if let Ok(report) = result {
        match &report.verification {
            Verification::Clean => {}
            Verification::Diverged(d) => notes.push(plural(d.len(), "divergence")),
            Verification::Failed(_) => notes.push("verification failed".to_owned()),
        }
    }
    if !run.warnings.is_empty() {
        notes.push(plural(run.warnings.len(), "warning"));
    }

    let mut facts: Vec<(&str, String)> = Vec::new();
    if let Ok(report) = result {
        let output = report.output.as_ref().and_then(|o| o.container.size_bytes);
        if in_place {
            if let Some(size) = output {
                facts.push(("size", format_size(size)));
            }
        } else {
            let input = info.container.size_bytes;
            if let Some(input) = input {
                facts.push(("in", format_size(input)));
            }
            if let Some(output) = output {
                facts.push(("out", format_size(output)));
            }
            if let (Some(input), Some(output)) = (input, output)
                && input > output
            {
                facts.push(("saved", format_size(input - output)));
            }
        }
    }

    // a run that never got going has no useful time
    if took.as_secs() > 0 {
        facts.push(("took", format_duration(took.as_secs_f64())));
    }
    let facts = column(facts.into_iter().map(|(label, value)| {
        row![
            mono(label.to_owned()).style(theme::text::faint).width(52),
            mono(value)
        ]
        .spacing(8)
        .into()
    }))
    .spacing(3);

    let mut result_section = column![title("RESULT".to_owned()), headline].spacing(8);
    if !notes.is_empty() {
        result_section = result_section.push(mono(notes.join(" · ")).style(theme::text::dim));
    }
    result_section = result_section.push(facts);

    let mut details: Vec<Element<'a, Message>> = Vec::new();
    match result {
        Err(e) => {
            details.push(title("ERROR".to_owned()).into());
            details.push(strip(describe(e), theme::container::danger));
        }
        Ok(report) => match &report.verification {
            Verification::Diverged(divergences) => {
                details.push(title(format!("DIVERGENCES · {}", divergences.len())).into());
                details.extend(
                    divergences
                        .iter()
                        .map(|d| strip(d.to_string(), theme::container::warning)),
                );
            }
            Verification::Failed(e) => {
                details.push(title("VERIFICATION".to_owned()).into());
                details.push(strip(describe(e), theme::container::danger));
            }
            Verification::Clean => {}
        },
    }
    if !run.warnings.is_empty() {
        details.push(title(format!("WARNINGS · {}", run.warnings.len())).into());
        details.extend(
            run.warnings
                .iter()
                .map(|w| strip(w.clone(), theme::container::warning)),
        );
    }
    let middle: Element<'a, Message> = if details.is_empty() {
        space().height(Fill).into()
    } else {
        scrollable(column(details).spacing(6))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .height(Fill)
            .into()
    };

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
        middle
    ]
    .spacing(18);
    if retry && !plan.errors.is_empty() {
        pane = pane.push(blockers(&plan.errors));
    }

    pane.push(actions).into()
}

/// `1 warning`, `3 warnings`
fn plural(n: usize, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        n => format!("{n} {noun}s"),
    }
}

fn strip<'a>(
    line: String,
    style: fn(&Theme) -> iced::widget::container::Style,
) -> Element<'a, Message> {
    container(
        text(line)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph),
    )
    .width(Fill)
    .padding([7, 10])
    .style(style)
    .into()
}

/// The job while it runs: the bar, progress facts, warnings, Cancel
fn running<'a>(
    spec: &'a RemuxSpec,
    progress: Option<f32>,
    started: Instant,
    warnings: &'a [String],
    can_cancel: bool,
    cancelling: bool,
) -> Element<'a, Message> {
    let bar = progress_bar(0.0..=1.0, progress.unwrap_or(0.0)).girth(6);

    let status = match progress {
        // mkvpropedit reports no progress since it is instant
        None if spec.in_place() => "applying…".to_owned(),
        None => "starting…".to_owned(),
        Some(p) => {
            let elapsed = started.elapsed().as_secs_f64();
            let mut s = format!("{:.0}% · {} elapsed", p * 100.0, format_duration(elapsed));
            if p > 0.01 {
                let left = elapsed * (1.0 - f64::from(p)) / f64::from(p);
                s.push_str(&format!(" · about {} left", format_duration(left)));
            }
            s
        }
    };

    // the empty middle belongs to the screen saver until a warning needs it
    let middle: Element<'a, Message> = if warnings.is_empty() {
        widgets::bouncer()
    } else {
        scrollable(
            column(
                warnings
                    .iter()
                    .map(|w| strip(w.clone(), theme::container::warning)),
            )
            .spacing(3),
        )
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .height(Fill)
        .into()
    };

    let bottom: Element<'a, Message> = if spec.in_place() {
        text("edits the source directly and cannot be cancelled")
            .size(theme::text::SMALL)
            .style(theme::text::faint)
            .width(Fill)
            .center()
            .into()
    } else {
        let cancel = widgets::action(if cancelling {
            "cancelling…"
        } else {
            "Cancel"
        })
        .on_press_maybe(can_cancel.then_some(Message::Cancel))
        .style(theme::button::secondary);

        column![
            cancel,
            text("stops the job and removes the partial output")
                .size(theme::text::SMALL)
                .style(theme::text::faint)
                .width(Fill)
                .center(),
        ]
        .spacing(6)
        .into()
    };

    let heading = if spec.in_place() {
        "EDITING IN PLACE"
    } else {
        "REMUXING"
    };

    column![
        output_section(spec, false, false),
        column![
            title(heading.to_owned()),
            bar,
            mono(status).style(theme::text::dim)
        ]
        .spacing(8),
        middle,
        bottom,
    ]
    .spacing(18)
    .into()
}

/// Output specific options
fn output_section<'a>(
    spec: &'a RemuxSpec,
    controls: bool,
    can_in_place: bool,
) -> Element<'a, Message> {
    let mut header = row![title("OUTPUT".to_owned()), space().width(Fill)]
        .spacing(6)
        .align_y(Center);
    if controls && (can_in_place || spec.in_place()) {
        header = header.push(
            button(text("in place").size(theme::text::SMALL))
                .on_press(Message::InPlace(!spec.in_place()))
                .padding([2, 7])
                .style(theme::button::pill(spec.in_place())),
        );
    }
    if controls && !spec.in_place() {
        header = header
            .push(
                button(text("overwrite").size(theme::text::SMALL))
                    .on_press(Message::Overwrite(!spec.overwrite))
                    .padding([2, 7])
                    .style(theme::button::pill(spec.overwrite)),
            )
            .push(
                button(text("Choose…").size(theme::text::SMALL))
                    .on_press(Message::ChooseOutput)
                    .padding([2, 9])
                    .style(theme::button::secondary),
            );
    }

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

    let mut section = column![
        header,
        text(name)
            .font(theme::font::UI_MEDIUM)
            .wrapping(Wrapping::WordOrGlyph),
        mono(directory)
            .style(theme::text::faint)
            .wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(4);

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

/// The verb column, behind a nested line's `↳`
const VERB_COLUMN: f32 = 82.0;

fn changes_section<'a>(
    changes: &'a [Change],
    spec: &'a RemuxSpec,
    editable: bool,
) -> iced::widget::Column<'a, Message, Theme> {
    let mut header = row![title(match changes.len() {
        0 => "CHANGES".to_owned(),
        n => format!("CHANGES · {n}"),
    })]
    .align_y(Center);
    if editable && !changes.is_empty() {
        header = header.push(space().width(Fill)).push(
            button(text("reset all").size(theme::text::SMALL))
                .on_press(Message::ResetAll)
                .padding([2, 9])
                .style(theme::button::secondary),
        );
    }

    let body: Element<'a, Message> = if changes.is_empty() {
        text("none — the output matches the source")
            .size(theme::text::SMALL)
            .style(theme::text::faint)
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    } else {
        // consecutive changes on one track share its subject
        let mut previous = None;
        let lines = changes.iter().map(move |c| {
            let track = c.track();
            let nested = track.is_some() && track == previous;
            previous = track;
            change_line(c, spec, nested, editable)
        });

        scrollable(column(lines).spacing(6))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .into()
    };

    column![header, body].spacing(8)
}

/// One change as verb · subject · detail, and its `↺`, which undoes the
/// edit behind it. A nested line leaves the subject to the line above it.
fn change_line<'a>(
    c: &'a Change,
    spec: &RemuxSpec,
    nested: bool,
    editable: bool,
) -> Element<'a, Message> {
    let (verb, subject, detail) = parts(c, spec, nested);
    let verb = mono(verb.to_owned()).style(theme::text::dim);
    // a change on the same track as the line above hangs off it
    let verb: Element<'_, Message> = if nested {
        let corner = theme::icon::glyph(theme::icon::CORNER)
            .size(theme::text::SMALL)
            .style(theme::text::faint);
        row![corner, verb].spacing(4).align_y(Center).into()
    } else {
        verb.into()
    };
    let verb = container(verb).width(VERB_COLUMN);
    let content = row(subject.into_iter().chain(detail))
        .spacing(6)
        .align_y(Center)
        .wrap();

    let mut line = row![verb, container(content).width(Fill)]
        .spacing(6)
        .align_y(Center);
    if editable {
        line = line.push(
            button(theme::icon::glyph(theme::icon::RESET).size(theme::text::SMALL))
                .on_press_with(|| Message::Reset(c.clone()))
                .padding([2, 7])
                .style(theme::button::secondary),
        );
    }

    line.into()
}

type Parts<'a> = (
    &'static str,
    Vec<Element<'a, Message>>,
    Vec<Element<'a, Message>>,
);

/// A change as its verb, the track it is about in its class colour (left
/// out when nested) and the rest
fn parts<'a>(c: &'a Change, spec: &RemuxSpec, nested: bool) -> Parts<'a> {
    let class = |kind: TrackKind| -> Element<'a, Message> {
        text(kind.to_string())
            .style(theme::text::class(Some(kind)))
            .into()
    };
    let subject = |kind: TrackKind, track: TrackRef| -> Vec<Element<'a, Message>> {
        if nested {
            return Vec::new();
        }

        let mut out = vec![class(kind)];
        out.extend(source_chip(spec, track));
        out.push(text(format!("#{track}")).into());
        out
    };
    let plain = |s: String| -> Element<'a, Message> { text(s).into() };
    let faint = |s: String| -> Element<'a, Message> { text(s).style(theme::text::faint).into() };

    match c {
        Change::Drop { track, kind, saves } => (
            "drop",
            subject(*kind, *track),
            saves
                .map(|b| faint(format!("saves {}", format_size(b))))
                .into_iter()
                .collect(),
        ),
        Change::Add { track, kind, size } => (
            "add",
            subject(*kind, *track),
            size.map(|b| faint(format_size(b))).into_iter().collect(),
        ),
        Change::Default { kind, from, to } => {
            let mut detail = refs(spec, from);
            detail.push(plain("→".to_owned()));
            detail.extend(refs(spec, to));
            ("default", vec![class(*kind)], detail)
        }
        Change::Flag {
            track,
            kind,
            flag,
            set,
        } => (
            if *set { "set" } else { "clear" },
            subject(*kind, *track),
            vec![plain(flag.to_string())],
        ),
        Change::Language {
            track,
            kind,
            from,
            to,
        } => (
            "language",
            subject(*kind, *track),
            vec![plain(format!(
                "{} → {to}",
                from.as_deref().unwrap_or("none")
            ))],
        ),
        Change::Name {
            track,
            kind,
            from,
            to,
        } => (
            "name",
            subject(*kind, *track),
            vec![plain(format!("{} → {}", quoted(from), quoted(to)))],
        ),
        Change::Extract {
            track,
            kind,
            path,
            size,
        } => {
            let name = path.file_name().unwrap_or(path.as_os_str());
            let mut detail = vec![plain(name.to_string_lossy().into_owned())];
            detail.extend(size.map(|b| faint(format_size(b))));
            ("extract", subject(*kind, *track), detail)
        }
        Change::Title { from, to } => (
            "title",
            Vec::new(),
            vec![plain(format!("{} → {}", quoted(from), quoted(to)))],
        ),
        Change::Reorder => ("reorder", Vec::new(), vec![plain("tracks".to_owned())]),
        Change::DropChapters => ("drop", Vec::new(), vec![plain("chapters".to_owned())]),
        Change::DropAttachment { id, filename, size } => {
            let subject = vec![
                text("attachment").style(theme::text::class(None)).into(),
                plain(format!("#{id}")),
            ];
            let mut detail: Vec<Element<'a, Message>> =
                filename.iter().map(|name| plain(name.clone())).collect();
            detail.extend(size.map(|b| faint(format_size(b))));

            ("drop", subject, detail)
        }
        Change::Attach { name, size, .. } => {
            let mut detail = vec![plain(name.clone())];
            detail.extend(size.map(|b| faint(format_size(b))));
            ("attach", Vec::new(), detail)
        }
    }
}

/// The change row's source chip
fn source_chip<'a>(spec: &RemuxSpec, track: TrackRef) -> Option<Element<'a, Message>> {
    let path = spec
        .source_path(track.source)
        .filter(|_| track.source != 0)?;
    let chip =
        Chip::new(short_name(path, 16), |t| t.accent_alt).tip(Some(path.display().to_string()));
    Some(chip_element(chip))
}

fn chip_element<'a>(c: Chip) -> Element<'a, Message> {
    chip(c, [1, 6])
}

/// `#1, ▮other.mkv #A1`: tracks with their chips, or `none`
fn refs<'a>(spec: &RemuxSpec, tracks: &[TrackRef]) -> Vec<Element<'a, Message>> {
    if tracks.is_empty() {
        return vec![text("none").into()];
    }

    let mut out = Vec::new();
    for (i, track) in tracks.iter().enumerate() {
        out.extend(source_chip(spec, *track));
        let comma = if i + 1 < tracks.len() { "," } else { "" };
        out.push(text(format!("#{track}{comma}")).into());
    }
    out
}

/// Why the job cannot run yet
fn blockers<'a>(errors: &'a [SpecError]) -> Element<'a, Message> {
    column(errors.iter().map(|e| {
        container(
            text(e.to_string())
                .size(theme::text::SMALL)
                .wrapping(Wrapping::WordOrGlyph),
        )
        .width(Fill)
        .padding([7, 10])
        .style(theme::container::danger)
        .into()
    }))
    .spacing(3)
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
    match steps {
        [step] => mono(format!("{} · {}", step.title, step.engine))
            .style(theme::text::faint)
            .into(),
        many => column(std::iter::once(title("PLAN".to_owned()).into()).chain(
            many.iter().enumerate().map(|(i, step)| {
                mono(format!("{}. {} · {}", i + 1, step.title, step.engine))
                    .style(theme::text::dim)
                    .into()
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

    let mut parts =
        row![mono(format!("{} → {output}", format_size(input))).style(theme::text::dim)].spacing(8);
    if let Some(saves) = estimate.saves().filter(|s| *s > 0) {
        parts = parts.push(
            mono(format!("saves {}", format_size(saves))).style(theme::text::color(|t| t.success)),
        );
    }

    Some(parts.wrap().into())
}

/// Section headers, like the centre pane's but without a class colour
fn title<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .style(theme::text::dim)
}

fn mono<'a>(s: String) -> text::Text<'a, Theme> {
    text(s).size(theme::text::SMALL).font(theme::font::MONO)
}
