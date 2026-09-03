use iced::widget::{button, column, container, row, space, text};
use iced::{Center, Fill, padding};
use remuxkit_core::probe::display::format_size;
use remuxkit_core::probe::{Attachment, MediaInfo};
use remuxkit_core::remux::{RemuxSpec, Warning};

use super::rows::warning_strip;
use super::tracks::{all_or_none, kept_count, section_heading};
use super::{HANDLE, Message, TEXT_INSET};
use crate::theme::{self, Element};
use crate::widgets::mono;

/// The input's attachments under their heading, a row per item; there is
/// no section until the file has any
pub(super) fn attachments_section<'a>(
    info: &'a MediaInfo,
    spec: &'a RemuxSpec,
    warnings: &'a [Warning],
) -> Option<Element<'a, Message>> {
    if info.attachments.is_empty() {
        return None;
    }
    let is_kept = |a: &Attachment| spec.kept_attachments().any(|id| id == a.id);
    let total = info.attachments.len();
    let kept = info.attachments.iter().filter(|a| is_kept(a)).count();

    let header = row![
        section_heading("attachments", kept_count(kept, total, total), None),
        space().width(Fill),
        all_or_none(
            (kept < total).then_some(Message::KeepAllAttachments),
            (kept > 0).then_some(Message::ExcludeAllAttachments),
        ),
    ]
    .spacing(8)
    .align_y(Center)
    .padding(padding::left(HANDLE));
    let rows = info
        .attachments
        .iter()
        .map(|a| attachment_row(a, is_kept(a), warnings));
    let body = container(column(rows).spacing(3)).padding(padding::left(HANDLE));

    Some(column![header, body].spacing(6).into())
}

/// One input attachment
fn attachment_row<'a>(
    a: &'a Attachment,
    kept: bool,
    warnings: &'a [Warning],
) -> Element<'a, Message> {
    let out = mono(format!("#{}", a.id))
        .style(if kept {
            theme::text::color(|t| t.accent)
        } else {
            theme::text::color(|t| t.text_faint)
        })
        .width(40)
        .center();

    let name = a.filename.as_deref().unwrap_or("unnamed");
    let name = if kept {
        text(name).font(theme::font::UI_MEDIUM)
    } else {
        text(name).style(theme::text::dim)
    };
    let mut details = column![container(name).padding([3.0, TEXT_INSET])]
        .spacing(2)
        .width(Fill);

    let mut facts = Vec::new();
    facts.extend(a.mimetype.clone());
    facts.extend(a.size.map(format_size));
    facts.extend(a.description.clone());
    if !facts.is_empty() {
        let facts = mono(facts.join(" · ")).style(if kept {
            theme::text::dim
        } else {
            theme::text::faint
        });
        details = details.push(container(facts).padding(padding::left(TEXT_INSET)));
    }

    let card = button(row![out, details].spacing(10).align_y(Center))
        .on_press(Message::ToggleAttachment(a.id))
        .width(Fill)
        .padding(9)
        .style(theme::button::track_row(kept, false));
    let strips = warnings
        .iter()
        .filter(|w| w.attachment() == Some(a.id))
        .map(|w| warning_strip(w.detail()));

    column([card.into()].into_iter().chain(strips))
        .spacing(3)
        .into()
}
