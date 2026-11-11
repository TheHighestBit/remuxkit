use std::path::Path;

use iced::widget::scrollable::{AbsoluteOffset, RelativeOffset};
use iced::widget::text::Wrapping;
use iced::widget::{Column, Id, column, container, operation, responsive, row, scrollable, text};
use iced::{Center, Fill, Length, Task, padding};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::probe::details::{
    ComparedRow, Field, FieldValue, Section, SectionBody, TrackDetails,
};
use remuxkit_core::probe::display::file_name;
use remuxkit_core::spec::TrackRef;

use crate::focus::{Area, DETAILS_TEXT, Focus, TextKey};
use crate::theme::{self, Element};
use crate::widgets::{self, selectable, selectable_mono};
use crate::workbench::{SIDE, TITLE_PADDING};

/// The stop of the page's ×
const CLOSE: Id = Id::new("details.close");
/// The stop of the page's copy button
const COPY: Id = Id::new("details.copy");
/// The page's scrollable
const SCROLL: &str = "details.scroll";

/// What an arrow key scrolls
const KEY_STEP: f32 = 60.0;
/// What PageUp and PageDown scroll
const PAGE_STEP: f32 = 400.0;
/// How far a group's fields stand in from the group's name
const GROUP_INDENT: f32 = 16.0;
/// The widest a section's names get. A longer name wraps
const NAME_MOST: f32 = 320.0;
/// The most of a line the names take in a narrow page
const NAME_SHARE: f32 = 0.45;
/// Between a name and its value, and between compared values
const GAP: f32 = 16.0;
/// Between the lines of a section
const LINE_GAP: f32 = 4.0;
/// Between sections
const SECTION_GAP: f32 = 22.0;

/// What the probe knows of one track, shown in the workbench's place
#[derive(Debug)]
pub struct Page {
    /// The track's id and kind, such as `#A0 audio`
    title: String,
    /// The name of the file the track is in
    file: String,
    details: TrackDetails,
    /// How wide the names of every section are, so the values of the
    /// sections line up. Measured once, as the widths below are, since
    /// shaping text takes time
    name_width: f32,
    /// How wide the columns of each section are, in the sections' order
    widths: Vec<SectionWidths>,
    /// The details went to the clipboard
    copied: bool,
}

/// How wide one section's columns are
#[derive(Debug, Default)]
struct SectionWidths {
    /// The section's own names, which a narrow page gives its compared
    /// values more room with
    names: f32,
    /// The column of each source of a compared section. Empty for another
    /// section
    sources: Vec<f32>,
}

#[derive(Debug, Clone)]
pub enum Message {
    /// Puts the page's text on the clipboard
    Copy,
    Close,
}

impl Page {
    /// The page of `track`, a track of `kind` in the file at `path`
    pub fn new(track: TrackRef, kind: TrackKind, path: &Path, details: TrackDetails) -> Page {
        let widths: Vec<SectionWidths> = (details.sections.iter())
            .map(|section| match &section.body {
                SectionBody::Fields(fields) => SectionWidths {
                    names: names_width(fields.iter().map(|f| (f.name.as_str(), f.depth))),
                    sources: Vec::new(),
                },
                SectionBody::Compared { sources, rows } => SectionWidths {
                    names: names_width(rows.iter().map(|r| (r.name, 0))),
                    sources: value_widths(sources, rows),
                },
                SectionBody::Notes(_) => SectionWidths::default(),
            })
            .collect();
        let name_width = (widths.iter()).map(|w| w.names).fold(0.0, f32::max);

        Page {
            title: format!("#{track} {kind}"),
            file: file_name(path),
            details,
            name_width,
            widths,
            copied: false,
        }
    }

    /// The text the copy button puts on the clipboard: the file, the
    /// track, then the details as the CLI prints them
    fn text(&self) -> String {
        format!("{}\n{}\n\n{}", self.file, self.title, self.details)
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Copy => {
                self.copied = true;
                iced::clipboard::write(self.text())
            }
            // the app closes the page
            Message::Close => Task::none(),
        }
    }
}

/// Scrolls the page for `key`. iced keeps the scroll within the page
pub fn scroll<T: Send + 'static>(key: TextKey) -> Task<T> {
    let by = |y| operation::scroll_by(SCROLL, AbsoluteOffset { x: 0.0, y });
    match key {
        TextKey::Up => by(-KEY_STEP),
        TextKey::Down => by(KEY_STEP),
        TextKey::PageUp => by(-PAGE_STEP),
        TextKey::PageDown => by(PAGE_STEP),
        TextKey::Top => operation::snap_to(SCROLL, RelativeOffset::START),
        TextKey::Bottom => operation::snap_to(SCROLL, RelativeOffset::END),
        TextKey::Left | TextKey::Right => Task::none(),
    }
}

pub fn view<'a>(page: &'a Page, focus: &Focus) -> Element<'a, Message> {
    let copy = widgets::small_button(if page.copied { "copied" } else { "copy" })
        .on_press(Message::Copy)
        .style(theme::button::secondary);
    let close = widgets::close().on_press(Message::Close).padding([1, 3]);
    let heading = column![
        widgets::pane_title(page.title.clone()),
        selectable(page.file.as_str())
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::dim),
    ]
    .spacing(2);
    let title = row![
        container(heading).padding(TITLE_PADDING).width(Fill),
        widgets::hinted(focus.control(Area::Workbench, COPY, copy), "copy as text"),
        focus.control(Area::Workbench, CLOSE, close),
    ]
    .spacing(8)
    .align_y(Center);

    let body = responsive(move |size| {
        // the scrollbar floats over the padding
        let room = size.width - 2.0 * TITLE_PADDING[1];
        let sections = (page.details.sections.iter())
            .zip(&page.widths)
            .map(|(s, widths)| section(s, widths, page.name_width, room));
        let sections = Column::with_children(sections)
            .spacing(SECTION_GAP)
            .padding(
                padding::bottom(14)
                    .left(TITLE_PADDING[1])
                    .right(TITLE_PADDING[1]),
            );

        scrollable(sections)
            .id(SCROLL)
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .width(Fill)
            .height(Fill)
            .into()
    });

    column![
        title,
        widgets::hairline(|t| t.border_subtle),
        focus.region(Area::Workbench, DETAILS_TEXT, true, body),
    ]
    .spacing(14)
    .padding(padding::bottom(14).left(SIDE).right(SIDE))
    .into()
}

/// A section's title over its values, in lines `room` wide. The names take
/// `page_names`, so the values of every section line up. In a narrow page,
/// they take at most a share of the line. A compared section that does not
/// fit takes its own names' width, then shares the rest among its sources
fn section<'a>(
    section: &'a Section,
    widths: &SectionWidths,
    page_names: f32,
    room: f32,
) -> Element<'a, Message> {
    let width = page_names.min(room * NAME_SHARE);
    let heading = |title: &'a str| {
        text(title)
            .size(theme::text::SMALL)
            .font(theme::font::UI_SEMIBOLD)
            .style(theme::text::dim)
    };

    let body: Element<'a, Message> = match &section.body {
        SectionBody::Fields(fields) => {
            let lines = fields.iter().map(|f| field_line(f, width));
            column![
                heading(section.title),
                Column::with_children(lines).spacing(LINE_GAP)
            ]
            .spacing(10)
            .into()
        }
        SectionBody::Compared { sources, rows } => {
            let needed = |names: f32| {
                let values: f32 = widths.sources.iter().sum();
                names + values + GAP * widths.sources.len() as f32
            };
            let width = match needed(width) <= room {
                true => width,
                false => widths.names.min(width),
            };
            let columns: Vec<Length> = match needed(width) <= room {
                true => widths.sources.iter().map(|w| Length::Fixed(*w)).collect(),
                false => vec![Length::FillPortion(1); widths.sources.len()],
            };
            let sources = sources.iter().zip(&columns).map(|(source, width)| {
                text(*source)
                    .size(theme::text::MICRO)
                    .wrapping(Wrapping::WordOrGlyph)
                    .style(theme::text::dim)
                    .width(*width)
                    .into()
            });
            let head = row![container(heading(section.title)).width(width)]
                .extend(sources)
                .spacing(GAP)
                .align_y(Center);
            let lines = rows.iter().map(|r| compared_line(r, width, &columns));
            column![head, Column::with_children(lines).spacing(LINE_GAP)]
                .spacing(10)
                .into()
        }
        SectionBody::Notes(notes) => {
            let lines = notes.iter().map(|note| {
                selectable(note.as_str())
                    .size(theme::text::SMALL)
                    .wrapping(Wrapping::WordOrGlyph)
                    .style(theme::text::warning)
                    .into()
            });
            column![
                heading(section.title),
                Column::with_children(lines).spacing(LINE_GAP)
            ]
            .spacing(10)
            .into()
        }
    };

    body
}

/// A field's name, stood in by its depth, then its value. A group's name
/// stands alone
fn field_line<'a>(field: &'a Field, width: f32) -> Element<'a, Message> {
    let indent = field.depth as f32 * GROUP_INDENT;
    let name = text(field.name.as_str())
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph)
        .style(theme::text::detail_name(&field.value));
    let name = container(name).padding(padding::left(indent));
    let value = match &field.value {
        FieldValue::Text(value) => value.as_str(),
        FieldValue::Unknown => "—",
        FieldValue::Group => return name.into(),
    };

    row![
        name.width(width),
        selectable_mono(value)
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::detail_value(&field.value))
            .width(Fill),
    ]
    .spacing(GAP)
    .into()
}

/// A compared row's name, then each source's value in its column
fn compared_line<'a>(
    row_: &'a ComparedRow,
    width: f32,
    columns: &[Length],
) -> Element<'a, Message> {
    let name = text(row_.name)
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph)
        .style(theme::text::dim)
        .width(width);
    let values = row_.values.iter().zip(columns).map(|(value, width)| {
        selectable_mono(value.as_deref().unwrap_or("—"))
            .wrapping(Wrapping::WordOrGlyph)
            .style(theme::text::compared_value(value.is_some(), row_.differs))
            .width(*width)
            .into()
    });

    row![name].extend(values).spacing(GAP).into()
}

/// How wide `names` are, each stood in by its depth. A group's name counts
/// too, since it starts the lines under it
fn names_width<'a>(names: impl Iterator<Item = (&'a str, usize)>) -> f32 {
    let widest = names
        .map(|(name, depth)| {
            let width = widgets::text_width(name, theme::font::UI, theme::text::SMALL);
            width.ceil() + depth as f32 * GROUP_INDENT
        })
        .fold(0.0, f32::max);

    widest.min(NAME_MOST)
}

/// How wide each source's column is: its widest value, or its name
fn value_widths(sources: &[&str], rows: &[ComparedRow]) -> Vec<f32> {
    (sources.iter().enumerate())
        .map(|(at, source)| {
            let name = widgets::text_width(source, theme::font::UI, theme::text::MICRO);
            let values = (rows.iter())
                .filter_map(|row| row.values[at].as_deref())
                .map(|value| widgets::mono_width(value).ceil() + 1.0);
            values.fold(name.ceil(), f32::max)
        })
        .collect()
}
