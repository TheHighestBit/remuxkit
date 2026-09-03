use std::path::Path;
use std::time::Duration;

use iced::widget::{button, column, container, image, row, space, text, tooltip};
use iced::{Center, ContentFit, Fill, padding};
use remuxkit_core::probe::display::format_size;
use remuxkit_core::probe::{Attachment, MediaInfo};
use remuxkit_core::remux::{RemuxSpec, Warning, attachment_name};

use super::rows::warning_strip;
use super::tracks::{add_button, all_or_none, kept_count, section_heading};
use super::{HANDLE, Message, TEXT_INSET};
use crate::covers::{self, Cover, Covers};
use crate::files;
use crate::theme::{self, Element};
use crate::widgets::{self, Chip, chip, mono};

/// The attachments under their heading: the input's, a row per item, then
/// the files attached to the output
pub(super) fn attachments_section<'a>(
    info: &'a MediaInfo,
    spec: &'a RemuxSpec,
    warnings: &'a [Warning],
    covers: &'a Covers,
) -> Element<'a, Message> {
    let is_kept = |a: &Attachment| spec.kept_attachments().any(|id| id == a.id);
    let input = info.attachments.len();
    let kept = info.attachments.iter().filter(|a| is_kept(a)).count();
    // an added file is always in the output; it leaves through its ×
    let added = spec.attached_files().count();

    let mut header = row![
        section_heading(
            "attachments",
            kept_count(kept + added, input + added, input + added),
            None,
        ),
        add_button(None, Message::AddAttachment, "attach cover art or fonts"),
    ]
    .spacing(8)
    .align_y(Center)
    .padding(padding::left(HANDLE));

    // keep-all and exclude-all act on the input's rows
    if input > 0 {
        header = header.push(space().width(Fill)).push(all_or_none(
            (kept < input).then_some(Message::KeepAllAttachments),
            (kept > 0).then_some(Message::ExcludeAllAttachments),
        ));
    }
    let rows = info
        .attachments
        .iter()
        .map(|a| {
            let cover =
                covers::key_for(info, a).map(|key| cover_slot(covers.get(&key), is_kept(a)));
            attachment_row(a, is_kept(a), warnings, cover)
        })
        .chain(
            spec.attached_files()
                .map(|(path, name)| attached_row(path, name, covers)),
        );
    let body = container(column(rows).spacing(3)).padding(padding::left(HANDLE));

    column![header, body].spacing(6).into()
}

/// A file attached to the output, under the name it will carry; its `×`
/// takes it away again
fn attached_row<'a>(
    path: &'a Path,
    name: Option<&'a str>,
    covers: &'a Covers,
) -> Element<'a, Message> {
    let title = text(attachment_name(path, name)).font(theme::font::UI_MEDIUM);
    let source = Chip::new(files::short_name(path, 40), |t| t.accent_alt)
        .tip(Some(path.display().to_string()));
    let details = column![
        container(title).padding([3.0, TEXT_INSET]),
        container(chip(source, [1, 6])).padding(padding::left(TEXT_INSET)),
    ]
    .spacing(2)
    .width(Fill);

    let remove = widgets::close().on_press_with(|| Message::RemoveAttachment(path.to_owned()));
    let mut cells = row![space().width(40), details].spacing(10).align_y(Center);
    if let Some(key) = covers::attached_key(path, name) {
        cells = cells.push(cover_slot(covers.get(&key), true));
    }

    button(cells.push(remove))
        .width(Fill)
        .padding(9)
        .style(theme::button::track_row(true, true))
        .into()
}

/// One input attachment
fn attachment_row<'a>(
    a: &'a Attachment,
    kept: bool,
    warnings: &'a [Warning],
    cover: Option<Element<'a, Message>>,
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

    let mut cells = row![out, details].spacing(10).align_y(Center);
    if let Some(cover) = cover {
        cells = cells.push(cover);
    }

    let card = button(cells)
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

/// Preview of the cover image.
fn cover_slot<'a>(cover: Option<&'a Cover>, kept: bool) -> Element<'a, Message> {
    let Some(cover) = cover else {
        return container(space())
            .width(covers::THUMB)
            .height(covers::THUMB)
            .style(theme::container::tag)
            .into();
    };

    // as tall as the slot, as wide as the picture (a banner is cut short)
    let (width, height) = cover.preview_size;
    let thumb_width = (covers::THUMB * width / height).min(covers::THUMB * 2.0);
    let opacity: f32 = if kept { 1.0 } else { 0.4 };
    let thumb = image(&cover.thumb)
        .width(thumb_width)
        .height(covers::THUMB)
        .content_fit(ContentFit::Contain)
        .border_radius(3)
        .opacity(opacity);
    let preview = image(&cover.preview)
        .width(width)
        .height(height)
        .content_fit(ContentFit::Contain)
        .border_radius(3);

    tooltip(thumb, preview, tooltip::Position::Right)
        .gap(6)
        .padding(6)
        .delay(Duration::from_millis(200))
        .style(theme::container::tooltip)
        .into()
}
