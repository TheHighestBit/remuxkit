use std::path::{Path, PathBuf};

use iced::widget::text::{Span, Wrapping};
use iced::widget::{button, column, container, rich_text, row, scrollable, space, span, text};
use iced::{Center, Fill};
use remuxkit_core::probe::display::format_size;
use remuxkit_core::remux::{
    Change, Estimate, Plan, RemuxSpec, SpecError, StepInfo, TrackKind, id_list, quoted,
};

use crate::files::{FileEntry, FileId, Probe};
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
}

pub fn view<'a>(file: Option<&'a FileEntry>, palette: &Theme) -> Element<'a, Message> {
    let Some(file) = file else {
        return empty("No file chosen".to_owned());
    };

    match &file.probe {
        Probe::Pending => empty("probing…".to_owned()),
        Probe::Failed(_) => empty("nothing to run: the probe failed".to_owned()),
        Probe::Ready { edits, plan, .. } => preview(&edits.spec, plan, palette),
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

fn preview<'a>(spec: &'a RemuxSpec, plan: &'a Plan, palette: &Theme) -> Element<'a, Message> {
    let mut pane = column![
        output_section(&spec.output, spec.overwrite),
        changes_section(&plan.changes, palette).height(Fill),
    ]
    .spacing(18);

    if !plan.errors.is_empty() {
        pane = pane.push(blockers(&plan.errors));
    }

    pane.push(footer(plan)).into()
}

fn output_section<'a>(output: &'a Path, overwrite: bool) -> Element<'a, Message> {
    let header = row![
        title("OUTPUT".to_owned()),
        space().width(Fill),
        button(text("overwrite").size(theme::text::SMALL))
            .on_press(Message::Overwrite(!overwrite))
            .padding([2, 7])
            .style(theme::button::pill(overwrite)),
        button(text("Choose…").size(theme::text::SMALL))
            .on_press(Message::ChooseOutput)
            .padding([2, 9])
            .style(theme::button::secondary),
    ]
    .spacing(6)
    .align_y(Center);

    let name = output
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| output.display().to_string());
    let directory = output
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    column![
        header,
        text(name)
            .font(theme::font::UI_MEDIUM)
            .wrapping(Wrapping::WordOrGlyph),
        mono(directory)
            .style(theme::text::faint)
            .wrapping(Wrapping::WordOrGlyph),
    ]
    .spacing(4)
    .into()
}

fn changes_section<'a>(
    changes: &'a [Change],
    palette: &Theme,
) -> iced::widget::Column<'a, Message, Theme> {
    let mut header = row![title(match changes.len() {
        0 => "CHANGES".to_owned(),
        n => format!("CHANGES · {n}"),
    })]
    .align_y(Center);
    if !changes.is_empty() {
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
        scrollable(column(changes.iter().map(|c| change_line(c, palette))).spacing(6))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .into()
    };

    column![header, body].spacing(8)
}

/// One change and its `↺`, which undoes the edit behind it
fn change_line<'a>(c: &'a Change, palette: &Theme) -> Element<'a, Message> {
    let reset = button(text("\u{21ba}").size(theme::text::SMALL))
        .on_press_with(|| Message::Reset(c.clone()))
        .padding([2, 7])
        .style(theme::button::secondary);

    row![
        rich_text(spans(c, palette))
            .wrapping(Wrapping::WordOrGlyph)
            .width(Fill),
        reset,
    ]
    .spacing(8)
    .into()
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
