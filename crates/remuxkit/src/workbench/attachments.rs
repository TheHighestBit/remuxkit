use std::iter;
use std::path::Path;
use std::time::Duration;

use iced::widget::{Id, Row, column, container, image, row, space, tooltip};
use iced::{Center, ContentFit};
use remuxkit_core::probe::{Attachment, MediaInfo};
use remuxkit_core::spec::{ExtractRef, Extraction, RemuxSpec, attachment_name};
use remuxkit_core::warnings::Warning;

use super::keys::CursorRow;
use super::rows::{
    CLOSE, FLAGS, GAP, HANDLE, INFO, NAME_CHIP_PADDING, OUT, OptionalColumns, SIZE, UNNAMED,
    extract_cell, extract_pill, extract_strip, format_cell, name_text, op_cell, row_strip,
    size_cell, table_row,
};
use super::tracks::{
    add_button, all_or_none, extract_pair, group_row, kept_count, section_heading,
};
use super::{Message, State};
use crate::covers::{self, Cover, Covers};
use crate::files;
use crate::theme::{self, Element, Section, Theme};
use crate::widgets::{self, Chip, chip, lead, mono};

/// What the attachments hold, for their group row's buttons and keys
#[derive(Debug, Clone, Copy)]
pub(super) struct AttachmentCounts {
    /// The input's attachments
    pub(super) input: usize,
    /// The input's attachments that are kept
    pub(super) kept: usize,
    /// The files attached to the output. Each is always in the output
    pub(super) added: usize,
    /// The attachments can be extracted: the input's of Matroska, and an
    /// MP4 input's covers
    pub(super) extractable: bool,
    /// An input attachment is not extracted
    pub(super) clear: bool,
    /// An input attachment is extracted
    pub(super) set: bool,
}

/// Counts the attachments of `info` that `spec` keeps, adds and extracts
pub(super) fn attachment_counts(info: &MediaInfo, spec: &RemuxSpec) -> AttachmentCounts {
    let is_kept = |a: &Attachment| spec.kept_attachments().any(|id| id == a.id);
    let extracted = |a: &Attachment| {
        (spec.extracts.iter()).any(|e| e.subject() == ExtractRef::Attachment(a.id))
    };

    AttachmentCounts {
        input: info.attachments.len(),
        kept: info.attachments.iter().filter(|a| is_kept(a)).count(),
        added: spec.attached_files().count(),
        extractable: info.container.extraction_reads_attachments(),
        clear: info.attachments.iter().any(|a| !extracted(a)),
        set: info.attachments.iter().any(extracted),
    }
}

/// The attachments under their group row: the input's, a row per item,
/// then the files attached to the output
pub(super) fn attachments_section<'a>(
    info: &'a MediaInfo,
    spec: &'a RemuxSpec,
    warnings: &'a [Warning],
    covers: &'a Covers,
    state: &State,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let is_kept = |a: &Attachment| spec.kept_attachments().any(|id| id == a.id);
    let AttachmentCounts {
        input,
        kept,
        added,
        extractable,
        clear,
        set,
    } = attachment_counts(info, spec);
    let extract = |a: &Attachment| {
        spec.extracts
            .iter()
            .find(|e| e.subject() == ExtractRef::Attachment(a.id))
            .map(Extraction::path)
    };
    let ringed = |row: &CursorRow| state.cursor_shown && state.cursor.as_ref() == Some(row);

    let heading = section_heading(
        "attachments",
        kept_count(kept + added, input + added, input + added, columns),
        Section::Attachments,
    );
    let group = group_row(
        heading,
        Some(add_button(
            Section::Attachments,
            Message::AddAttachment,
            "Attach cover art or fonts",
        )),
        false,
        // keep-all and exclude-all act on the input's rows
        (input > 0).then(|| {
            let actions = all_or_none(
                (kept < input).then_some(Message::KeepAllAttachments),
                (kept > 0).then_some(Message::ExcludeAllAttachments),
                columns,
            );
            extract_pair(
                actions,
                extractable,
                clear.then_some(Message::ExtractAllAttachments),
                set.then_some(Message::ExtractNoneAttachments),
                columns,
            )
        }),
        None,
        columns,
        Some((CursorRow::Attachments.id(), ringed(&CursorRow::Attachments))),
    );

    let rows = info
        .attachments
        .iter()
        .map(|a| {
            let cover = covers::key_for(info, &spec.input, a)
                .map(|key| cover_slot(covers.get(&key), is_kept(a)));
            let row = CursorRow::Attachment(a.id);
            let cursor = (row.id(), ringed(&row));
            let place = Place {
                kept: is_kept(a),
                cursor,
                columns,
                extractable,
            };
            attachment_row(a, place, warnings, cover, extract(a))
        })
        .chain(spec.attached_files().map(|(path, name)| {
            let row = CursorRow::Attached(path.to_owned());
            let cursor = (row.id(), ringed(&row));
            let cover = covers::attached_key(path, name);
            let cover = cover.map(|key| cover_slot(covers.get(&key), true));
            let remove = widgets::close()
                .width(CLOSE)
                .on_press_with(|| Message::RemoveAttachment(path.to_owned()));

            attached_row(
                None,
                path,
                name,
                cover,
                remove.into(),
                columns,
                Some(cursor),
            )
        }));

    column([group].into_iter().chain(rows)).into()
}

/// Where an input attachment's row stands in the table
struct Place {
    kept: bool,
    /// The row's id, and whether the table's cursor is on it
    cursor: (Id, bool),
    columns: OptionalColumns,
    /// The input is Matroska, so its attachments can be extracted
    extractable: bool,
}

/// One input attachment
fn attachment_row<'a>(
    a: &'a Attachment,
    place: Place,
    warnings: &'a [Warning],
    cover: Option<Element<'a, Message>>,
    extract: Option<&'a Path>,
) -> Element<'a, Message> {
    let Place {
        kept,
        cursor,
        columns,
        extractable,
    } = place;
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
    let name = lead(name_text(a.filename.as_deref(), UNNAMED, kept)).extend(cover);

    let mut facts = Vec::new();
    facts.extend(a.mimetype.clone());
    facts.extend(a.description.clone());
    let pill: Element<'_, Message> = if extractable {
        extract_pill(
            Section::Attachments,
            extract.is_some(),
            Message::ExtractAttachment(a.id),
        )
    } else {
        space().into()
    };
    let cells = cells(
        space().into(),
        mono(format!("#{}", a.id)).style(theme::text::color(out)),
        name.into(),
        (!columns.compact).then(|| {
            let format = format_cell(facts.join(" · "), derived, columns.format);
            (format, size_cell(a.size, ink))
        }),
        pill,
        columns,
    );
    let cells = if columns.close {
        cells.push(space().width(CLOSE))
    } else {
        cells
    };
    let strips = extract
        .map(|path| {
            let choose = Message::ChooseExtract(ExtractRef::Attachment(a.id));
            extract_strip(path, Some(choose), columns)
        })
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
        false,
        Some(cursor),
        strips,
    )
}

/// A file attached to the output, under the name it will carry. `out` stands
/// where another row has its number, and `remove` at the end
pub fn attached_row<'a, M: Clone + 'a>(
    out: Option<String>,
    path: &Path,
    name: Option<&str>,
    cover: Option<Element<'a, M>>,
    remove: Element<'a, M>,
    columns: OptionalColumns,
    cursor: Option<(Id, bool)>,
) -> Element<'a, M> {
    let source = Chip::new(files::short_name(path, 40), |t| t.accent_alt)
        .tip(Some(path.display().to_string()));
    let name = lead(name_text(Some(&attachment_name(path, name)), UNNAMED, true))
        .spare(iter::once(chip(source, NAME_CHIP_PADDING)).chain(cover));

    let cells = cells(
        space().into(),
        mono(out.unwrap_or_default()).style(theme::text::color(|t| t.accent)),
        name.into(),
        (!columns.compact).then(|| {
            let format = space().width(columns.format).into();
            (format, space().width(SIZE).into())
        }),
        space().into(),
        columns,
    )
    .push(remove);

    table_row(cells.into(), None, true, true, false, cursor, Vec::new())
}

/// What many files that hold the same attachment show of it
pub struct AttachmentOfMany<'a, M> {
    /// The control before the number, which shows the files
    pub info: Element<'a, M>,
    /// A press on the row does what that control does
    pub on_press: M,
    /// How many of the files hold it: `2/170`
    pub count: String,
    pub name: Option<String>,
    pub mimetype: String,
    pub size: Option<u64>,
    /// An output keeps it
    pub kept: bool,
    pub chips: Vec<Chip>,
}

impl<'a, M: Clone + 'a> AttachmentOfMany<'a, M> {
    pub fn view(self, columns: OptionalColumns) -> Element<'a, M> {
        let ink: fn(&Theme) -> iced::widget::text::Style = match self.kept {
            true => theme::text::dim,
            false => theme::text::faint,
        };
        let out: fn(&Theme) -> iced::Color = match self.kept {
            true => |t| t.accent,
            false => |t| t.text_faint,
        };
        let chips = self.chips.into_iter();
        let name = lead(name_text(self.name.as_deref(), UNNAMED, self.kept))
            .spare(chips.map(|of| chip(of, NAME_CHIP_PADDING)));

        let cells = cells(
            self.info,
            mono(self.count).style(theme::text::color(out)),
            name.into(),
            (!columns.compact).then(|| {
                let format = format_cell(self.mimetype, ink, columns.format);
                (format, size_cell(self.size, ink))
            }),
            space().into(),
            columns,
        );
        let close = columns.close.then(|| space().width(CLOSE).into());

        table_row(
            cells.extend(close).into(),
            Some(self.on_press),
            self.kept,
            false,
            false,
            None,
            Vec::new(),
        )
    }
}

/// The cells on the table's columns; LANG and FLAGS stay empty, and so
/// does OP. `facts` is the FORMAT and SIZE cells, unless the table is
/// compact
fn cells<'a, M: 'a>(
    info: Element<'a, M>,
    out: iced::widget::Text<'a, Theme>,
    name: Element<'a, M>,
    facts: Option<(Element<'a, M>, Element<'a, M>)>,
    pill: Element<'a, M>,
    columns: OptionalColumns,
) -> Row<'a, M, Theme> {
    let mut line = row![
        space().width(HANDLE),
        container(info).center_x(INFO),
        out.width(OUT).center(),
        name
    ]
    .spacing(GAP)
    .align_y(Center);
    if let Some((format, size)) = facts {
        line = line.push(format).push(size);
    }

    line.push(space().width(columns.lang + GAP + FLAGS))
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
