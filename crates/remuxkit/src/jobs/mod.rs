use std::path::{Path, PathBuf};

use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, scrollable, space, text};
use iced::{Center, Fill};
use remuxkit_core::probe::display::format_size;
use remuxkit_core::remux::{Change, Estimate, Plan, StepInfo};

use crate::files::{FileEntry, FileId, Probe};
use crate::theme::{self, Element, Theme};

/// The job pane: what the active file's spec will do, before it runs
#[derive(Debug, Clone)]
pub enum Message {
    /// Open the save dialog for the output path
    ChooseOutput,
    /// The dialog closed; `None` when cancelled
    OutputChosen(FileId, Option<PathBuf>),
}

pub fn view<'a>(file: Option<&'a FileEntry>) -> Element<'a, Message> {
    let Some(file) = file else {
        return empty("No file chosen".to_owned());
    };

    match &file.probe {
        Probe::Pending => empty("probing…".to_owned()),
        Probe::Failed(_) => empty("nothing to run: the probe failed".to_owned()),
        Probe::Ready { edits, plan, .. } => preview(&edits.spec.output, plan),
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

fn preview<'a>(output: &'a Path, plan: &'a Plan) -> Element<'a, Message> {
    column![
        output_section(output),
        changes_section(&plan.changes).height(Fill),
        footer(plan),
    ]
    .spacing(18)
    .into()
}

fn output_section<'a>(output: &'a Path) -> Element<'a, Message> {
    let header = row![
        title("OUTPUT".to_owned()),
        space().width(Fill),
        button(text("Choose…").size(theme::text::SMALL))
            .on_press(Message::ChooseOutput)
            .padding([2, 9])
            .style(theme::button::secondary),
    ]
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

fn changes_section<'a>(changes: &'a [Change]) -> iced::widget::Column<'a, Message, Theme> {
    let header = title(match changes.len() {
        0 => "CHANGES".to_owned(),
        n => format!("CHANGES · {n}"),
    });

    let body: Element<'a, Message> = if changes.is_empty() {
        text("none — the output matches the source")
            .size(theme::text::SMALL)
            .style(theme::text::faint)
            .wrapping(Wrapping::WordOrGlyph)
            .into()
    } else {
        scrollable(
            column(changes.iter().map(|c| {
                text(format_change(c))
                    .wrapping(Wrapping::WordOrGlyph)
                    .into()
            }))
            .spacing(6),
        )
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .into()
    };

    column![header, body].spacing(8)
}

/// One line per change
fn format_change(c: &Change) -> String {
    match c {
        Change::Title { from, to } => format!("title: {} → {}", quoted(from), quoted(to)),
        Change::Drop {
            id,
            kind,
            saves: Some(bytes),
        } => format!("drop {kind} #{id} (saves {})", format_size(*bytes)),
        Change::Drop {
            id,
            kind,
            saves: None,
        } => format!("drop {kind} #{id}"),
        Change::Reorder => "reorder tracks".to_owned(),
        Change::Default { kind, from, to } => {
            format!("default {kind}: {} → {}", ids(from), ids(to))
        }
        Change::Flag { id, flag, set } => {
            format!("#{id}: {} {flag}", if *set { "set" } else { "clear" })
        }
        Change::Language { id, from, to } => format!(
            "#{id} language: {} → {to}",
            from.as_deref().unwrap_or("none")
        ),
        Change::Name { id, from, to } => format!("#{id} name: {} → {}", quoted(from), quoted(to)),
        Change::DropChapters => "drop chapters".to_owned(),
        Change::DropAttachments => "drop attachments".to_owned(),
    }
}

/// `"The Title"`, or `none` when absent
fn quoted(s: &Option<String>) -> String {
    match s {
        Some(s) => format!("\"{s}\""),
        None => "none".to_owned(),
    }
}

/// `#1, #2`, or `none` when the class has no default
fn ids(ids: &[u64]) -> String {
    if ids.is_empty() {
        return "none".to_owned();
    }

    let ids: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    ids.join(", ")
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
