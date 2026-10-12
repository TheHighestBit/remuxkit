use std::path::Path;
use std::time::Duration;

use iced::widget::{Row, column, container, image, row, space, tooltip};
use iced::{Center, ContentFit};
use remuxkit_core::probe::{Attachment, MediaInfo};
use remuxkit_core::spec::{ExtractRef, Extraction, RemuxSpec, attachment_name};
use remuxkit_core::warnings::Warning;

use super::Message;
use super::rows::{
    CLOSE, FLAGS, GAP, HANDLE, LANG, OUT, OptionalColumns, SIZE, extract_cell, extract_pill,
    extract_strip, format_cell, name_text, op_cell, row_strip, size_cell, table_row,
};
use super::tracks::{
    add_button, all_or_none, extract_pair, group_row, kept_count, section_heading,
};
use crate::covers::{self, Cover, Covers};
use crate::files;
use crate::theme::{self, Element, Theme};
use crate::widgets::{self, Chip, chip, lead, mono};

/// The attachments under their group row: the input's, a row per item,
/// then the files attached to the output
pub(super) fn attachments_section<'a>(
    info: &'a MediaInfo,
    spec: &'a RemuxSpec,
    warnings: &'a [Warning],
    covers: &'a Covers,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let is_kept = |a: &Attachment| spec.kept_attachments().any(|id| id == a.id);
    let input = info.attachments.len();
    let kept = info.attachments.iter().filter(|a| is_kept(a)).count();
    // an added file is always in the output; it leaves through its ×
    let added = spec.attached_files().count();
    // mkvextract reads only Matroska
    let extractable = info.container.is_matroska();
    let extract = |a: &Attachment| {
        spec.extracts
            .iter()
            .find(|e| e.subject() == ExtractRef::Attachment(a.id))
            .map(Extraction::path)
    };
    let clear = info.attachments.iter().any(|a| extract(a).is_none());
    let set = info.attachments.iter().any(|a| extract(a).is_some());

    let heading = section_heading(
        "attachments",
        kept_count(kept + added, input + added, input + added),
        None,
    );
    let group = group_row(
        heading,
        Some(add_button(
            None,
            Message::AddAttachment,
            "attach cover art or fonts",
        )),
        false,
        // keep-all and exclude-all act on the input's rows
        (input > 0).then(|| {
            let actions = all_or_none(
                (kept < input).then_some(Message::KeepAllAttachments),
                (kept > 0).then_some(Message::ExcludeAllAttachments),
            );
            extract_pair(
                actions,
                extractable,
                clear.then_some(Message::ExtractAllAttachments),
                set.then_some(Message::ExtractNoneAttachments),
            )
        }),
        None,
        columns,
    );

    let rows = info
        .attachments
        .iter()
        .map(|a| {
            let cover =
                covers::key_for(info, a).map(|key| cover_slot(covers.get(&key), is_kept(a)));
            attachment_row(
                a,
                is_kept(a),
                warnings,
                cover,
                columns,
                extractable,
                extract(a),
            )
        })
        .chain(
            spec.attached_files()
                .map(|(path, name)| attached_row(path, name, covers, columns)),
        );

    column([group].into_iter().chain(rows)).into()
}

/// One input attachment
fn attachment_row<'a>(
    a: &'a Attachment,
    kept: bool,
    warnings: &'a [Warning],
    cover: Option<Element<'a, Message>>,
    columns: OptionalColumns,
    extractable: bool,
    extract: Option<&'a Path>,
) -> Element<'a, Message> {
    let out: fn(&Theme) -> iced::Color = if kept { |t| t.accent } else { |t| t.text_faint };
    let ink: fn(&Theme) -> iced::widget::text::Style = if kept {
        theme::text::soft
    } else {
        theme::text::faint
    };
    let derived: fn(&Theme) -> iced::widget::text::Style = if kept {
        theme::text::dim
    } else {
        theme::text::faint
    };
    let name = lead(name_text(a.filename.as_deref(), kept)).extend(cover);

    let mut facts = Vec::new();
    facts.extend(a.mimetype.clone());
    facts.extend(a.description.clone());
    let pill: Element<'_, Message> = if extractable {
        extract_pill(None, extract.is_some(), Message::ExtractAttachment(a.id))
    } else {
        space().into()
    };
    let cells = cells(
        mono(format!("#{}", a.id)).style(theme::text::color(out)),
        name.into(),
        (!columns.compact).then(|| (facts.join(" · "), size_cell(a.size, ink))),
        derived,
        pill,
    );
    let cells = if columns.close {
        cells.push(space().width(CLOSE))
    } else {
        cells
    };
    let strips = extract
        .map(|path| extract_strip(path, Some(ExtractRef::Attachment(a.id)), columns))
        .into_iter()
        .chain(
            warnings
                .iter()
                .filter(|w| w.attachment() == Some(a.id))
                .map(|w| row_strip(w.detail(), |t| t.warning)),
        )
        .collect();

    table_row(
        cells.into(),
        Some(Message::ToggleAttachment(a.id)),
        kept,
        false,
        strips,
    )
}

/// A file attached to the output, under the name it will carry
fn attached_row<'a>(
    path: &'a Path,
    name: Option<&'a str>,
    covers: &'a Covers,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let source = Chip::new(files::short_name(path, 40), |t| t.accent_alt)
        .tip(Some(path.display().to_string()));
    let remove = widgets::close()
        .width(CLOSE)
        .on_press_with(|| Message::RemoveAttachment(path.to_owned()));
    let cover = covers::attached_key(path, name).map(|key| cover_slot(covers.get(&key), true));
    let name = lead(name_text(Some(&attachment_name(path, name)), true))
        .push(chip(source, [1, 6]))
        .extend(cover);

    let cells = cells(
        mono(String::new()),
        name.into(),
        (!columns.compact).then(|| (String::new(), space().width(SIZE).into())),
        theme::text::dim,
        space().into(),
    )
    .push(remove);

    table_row(cells.into(), None, true, true, Vec::new())
}

/// The cells on the table's columns; LANG and FLAGS stay empty, and so
/// does OP
fn cells<'a>(
    out: iced::widget::Text<'a, Theme>,
    name: Element<'a, Message>,
    facts: Option<(String, Element<'a, Message>)>,
    derived: fn(&Theme) -> iced::widget::text::Style,
    pill: Element<'a, Message>,
) -> Row<'a, Message, Theme> {
    let mut line = row![space().width(HANDLE), out.width(OUT).center(), name]
        .spacing(GAP)
        .align_y(Center);
    if let Some((format, size)) = facts {
        line = line.push(format_cell(format, derived)).push(size);
    }

    line.push(space().width(LANG + GAP + FLAGS))
        .push(extract_cell(pill))
        .push(op_cell(None))
}

/// Preview of the cover image, the full picture on hover
fn cover_slot<'a>(cover: Option<&'a Cover>, kept: bool) -> Element<'a, Message> {
    let Some(cover) = cover else {
        return container(space())
            .width(covers::THUMB)
            .height(covers::THUMB)
            .style(theme::container::slot)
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
