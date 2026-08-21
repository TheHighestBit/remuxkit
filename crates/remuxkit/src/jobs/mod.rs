use std::path::PathBuf;
use std::time::Instant;

use iced::widget::text::{Span, Wrapping};
use iced::widget::{
    button, column, container, progress_bar, rich_text, row, scrollable, space, span, text,
};
use iced::{Center, Fill};
use remuxkit_core::job::JobOutcome;
use remuxkit_core::probe::display::{format_duration, format_size};
use remuxkit_core::remux::{
    Change, Estimate, Plan, RemuxSpec, SpecError, StepInfo, TrackKind, Verification, id_list,
    in_place_possible, quoted,
};

use crate::files::{FileEntry, FileId, JobState, Probe, describe};
use crate::theme::{self, Element, Theme};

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
}

/// `ahead`: queued jobs before this file's, when its job is queued
pub fn view<'a>(
    file: Option<&'a FileEntry>,
    ahead: Option<usize>,
    palette: &Theme,
) -> Element<'a, Message> {
    let Some(file) = file else {
        return empty("No file chosen".to_owned());
    };

    match (&file.probe, &file.job) {
        (Probe::Pending, _) => empty("probing…".to_owned()),
        (Probe::Failed(_), _) => empty("nothing to run: the probe failed".to_owned()),
        (
            Probe::Ready { edits, .. },
            Some(JobState::Running {
                progress,
                started,
                warnings,
                canceller,
                cancelling,
            }),
        ) => running(
            &edits.spec,
            *progress,
            *started,
            warnings,
            canceller.is_some() && !cancelling,
            *cancelling,
        ),
        (Probe::Ready { edits, plan, .. }, Some(JobState::Queued)) => {
            queued(&edits.spec, plan, ahead.unwrap_or(0), palette)
        }
        (Probe::Ready { info, edits, plan }, job) => preview(
            &edits.spec,
            plan,
            job.as_ref(),
            in_place_possible(&edits.spec, info),
            palette,
        ),
    }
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
    job: Option<&'a JobState>,
    can_in_place: bool,
    palette: &Theme,
) -> Element<'a, Message> {
    let mut pane = column![
        output_section(spec, true, can_in_place),
        changes_section(&plan.changes, true, palette).height(Fill),
        footer(plan, !spec.in_place),
    ]
    .spacing(18);

    if let Some(outcome) = job.and_then(outcome) {
        pane = pane.push(outcome);
    }

    if !plan.errors.is_empty() {
        pane = pane.push(blockers(&plan.errors));
    }

    let action = if spec.in_place { "Apply" } else { "Remux" };
    let remux = button(text(action).width(Fill).center())
        .on_press_maybe(plan.errors.is_empty().then_some(Message::Remux))
        .width(Fill)
        .padding([9, 12])
        .style(theme::button::primary);

    pane.push(remux).into()
}

/// The job as it waits its turn: the preview, read-only, and Remove
fn queued<'a>(
    spec: &'a RemuxSpec,
    plan: &'a Plan,
    ahead: usize,
    palette: &Theme,
) -> Element<'a, Message> {
    let place = match ahead {
        0 => "queued · next".to_owned(),
        1 => "queued · 1 job ahead".to_owned(),
        n => format!("queued · {n} jobs ahead"),
    };

    column![
        output_section(spec, false, false),
        changes_section(&plan.changes, false, palette).height(Fill),
        footer(plan, !spec.in_place),
        column![
            mono(place).style(theme::text::dim),
            button(text("Remove from queue").width(Fill).center())
                .on_press(Message::Dequeue)
                .width(Fill)
                .padding([9, 12])
                .style(theme::button::secondary),
        ]
        .spacing(6),
    ]
    .spacing(18)
    .into()
}

/// The last run's one-line result
fn outcome<'a>(job: &'a JobState) -> Option<Element<'a, Message>> {
    let (line, style): (String, fn(&Theme) -> iced::widget::container::Style) = match job {
        JobState::Queued | JobState::Running { .. } => return None,
        JobState::Failed(e) => (describe(e.as_ref()), theme::container::danger),
        JobState::Done(report) => {
            let mut line = match report.outcome {
                JobOutcome::Success => "done".to_owned(),
                JobOutcome::SuccessWithWarnings => "done · with warnings".to_owned(),
            };
            let style = match &report.verification {
                Verification::Clean => {
                    line.push_str(" · verified");
                    theme::container::success
                }
                Verification::Diverged(d) => {
                    line.push_str(&format!(" · {} divergences", d.len()));
                    theme::container::warning
                }
                Verification::Failed(_) => {
                    line.push_str(" · verification failed");
                    theme::container::warning
                }
            };
            if let Some(size) = report.output.as_ref().and_then(|o| o.container.size_bytes) {
                line.push_str(&format!(" · {}", format_size(size)));
            }
            (line, style)
        }
    };

    Some(strip(line, style))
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
        None if spec.in_place => "applying…".to_owned(),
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
        crate::bouncer::bouncer()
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

    let bottom: Element<'a, Message> = if spec.in_place {
        text("edits the source directly and cannot be cancelled")
            .size(theme::text::SMALL)
            .style(theme::text::faint)
            .width(Fill)
            .center()
            .into()
    } else {
        let cancel = button(
            text(if cancelling {
                "cancelling…"
            } else {
                "Cancel"
            })
            .width(Fill)
            .center(),
        )
        .on_press_maybe(can_cancel.then_some(Message::Cancel))
        .width(Fill)
        .padding([9, 12])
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

    let heading = if spec.in_place {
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
    if controls && (can_in_place || spec.in_place) {
        header = header.push(
            button(text("in place").size(theme::text::SMALL))
                .on_press(Message::InPlace(!spec.in_place))
                .padding([2, 7])
                .style(theme::button::pill(spec.in_place)),
        );
    }
    if controls && !spec.in_place {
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
    let target = if spec.in_place {
        &spec.input
    } else {
        &spec.output
    };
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

    if spec.in_place {
        section = section.push(
            text("edits the source file directly — no copy is written")
                .size(theme::text::SMALL)
                .style(theme::text::warning)
                .wrapping(Wrapping::WordOrGlyph),
        );
    }

    section.into()
}

/// `editable` allows resetting changes; a queued job's list is display only
fn changes_section<'a>(
    changes: &'a [Change],
    editable: bool,
    palette: &Theme,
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
        scrollable(column(changes.iter().map(|c| change_line(c, editable, palette))).spacing(6))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .into()
    };

    column![header, body].spacing(8)
}

/// One change and its `↺`, which undoes the edit behind it
fn change_line<'a>(c: &'a Change, editable: bool, palette: &Theme) -> Element<'a, Message> {
    let line = rich_text(spans(c, palette))
        .wrapping(Wrapping::WordOrGlyph)
        .width(Fill);

    if !editable {
        return line.into();
    }

    let reset = button(text("\u{21ba}").size(theme::text::SMALL))
        .on_press_with(|| Message::Reset(c.clone()))
        .padding([2, 7])
        .style(theme::button::secondary);

    row![line, reset].spacing(8).into()
}

/// Adds additional styling to the `Change`'s `Display` implementation
fn spans(c: &Change, palette: &Theme) -> Vec<Span<'static>> {
    let dim = |s: String| span(s).color(palette.text_dim);
    let track = |kind: &TrackKind, id: &u64| {
        span(format!("{kind} #{id}")).color(palette.class_color(*kind))
    };

    match c {
        Change::Drop { id, kind, saves } => {
            let mut out = vec![dim("drop ".to_owned()), track(kind, id)];
            if let Some(bytes) = saves {
                out.push(
                    span(format!(" · saves {}", format_size(*bytes))).color(palette.text_faint),
                );
            }
            out
        }
        Change::Default { kind, from, to } => vec![
            dim("default ".to_owned()),
            span(kind.to_string()).color(palette.class_color(*kind)),
            dim(" · ".to_owned()),
            span(format!("{} → {}", id_list(from), id_list(to))),
        ],
        Change::Flag {
            id,
            kind,
            flag,
            set,
        } => vec![
            track(kind, id),
            dim(format!(" · {} ", if *set { "set" } else { "clear" })),
            span(flag.to_string()),
        ],
        Change::Language { id, kind, from, to } => vec![
            track(kind, id),
            dim(" · language ".to_owned()),
            span(format!("{} → {to}", from.as_deref().unwrap_or("none"))),
        ],
        Change::Name { id, kind, from, to } => vec![
            track(kind, id),
            dim(" · name ".to_owned()),
            span(format!("{} → {}", quoted(from), quoted(to))),
        ],
        Change::Title { .. } | Change::Reorder | Change::DropChapters | Change::DropAttachments => {
            vec![span(c.to_string())]
        }
    }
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

/// `show_estimate` is off for in-place jobs: no new file, no size to guess
fn footer<'a>(plan: &'a Plan, show_estimate: bool) -> Element<'a, Message> {
    let mut footer = column![steps(&plan.steps)].spacing(4);
    if show_estimate && let Some(estimate) = estimate(&plan.estimate) {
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
