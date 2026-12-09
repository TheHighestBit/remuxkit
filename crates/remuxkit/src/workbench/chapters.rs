use iced::widget::text::Wrapping;
use iced::widget::{column, container, row, space, text};
use iced::{Center, Fill, Padding, Right};
use remuxkit_core::chapter_file::ChapterFiles;
use remuxkit_core::probe::display::format_chapter_time;
use remuxkit_core::probe::{MediaInfo, chapters_in_editions};
use remuxkit_core::spec::{ListedChapters, RemuxSpec};

use super::Message;
use super::rows::{GAP, HANDLE, INFO, OUT, OptionalColumns, ROW_PAD, name_text};
use super::tracks::{group_row, section_heading};
use crate::theme::{self, Element};
use crate::widgets::{self, hinted, mono};

/// What a time keeps clear on its right, so that the names stand apart
/// from the times
const TIME_INSET: f32 = 6.0;

/// The chapters the output holds, under their group row. A list of times
/// and names has a row for each chapter. Chapters that are more than such
/// a list show as a count, with their editions in a hint
pub(super) fn chapters_section<'a>(
    info: &MediaInfo,
    spec: &RemuxSpec,
    files: &ChapterFiles,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let chapters = match (spec.chapters).listed_in_output(&info.chapters, files) {
        ListedChapters::None => {
            let heading = section_heading("chapters", "none".to_owned(), None);

            return group_row(heading, None, false, None, None, columns, None);
        }
        ListedChapters::Counted { editions, chapters } => {
            let heading = section_heading("chapters", chapters.to_string(), None);
            let note = text("unsupported format")
                .size(theme::text::SMALL)
                .wrapping(Wrapping::None)
                .style(theme::text::dim);
            let in_editions = chapters_in_editions(chapters, editions);
            let hint = format!("more than a list of times and names · {in_editions}");
            let note = hinted(note, hint);

            return group_row(heading, Some(note), false, None, None, columns, None);
        }
        ListedChapters::Plain(chapters) => chapters,
    };

    let heading = section_heading("chapters", chapters.len().to_string(), None);
    let group = group_row(heading, None, false, None, None, columns, None);
    let times: Vec<String> = (chapters.iter())
        .map(|(nanos, _)| format_chapter_time(*nanos))
        .collect();
    let widest = times
        .iter()
        .map(|time| widgets::mono_width(time))
        .fold(0.0, f32::max);
    let rows = (chapters.iter().zip(times).enumerate())
        .map(|(place, ((_, name), time))| chapter_row(place + 1, time, widest, name));

    column([group].into_iter().chain(rows)).into()
}

/// One chapter: its number in the list, where it starts and its name.
/// `time_width` is the width of the list's widest time
fn chapter_row<'a>(
    number: usize,
    time: String,
    time_width: f32,
    name: &str,
) -> Element<'a, Message> {
    let number = mono(number.to_string())
        .style(theme::text::color(|t| t.accent))
        .width(OUT)
        .center();
    // the times end at one place, so their digits line up down the list
    let time = container(mono(time).style(theme::text::soft))
        .width(time_width + TIME_INSET)
        .padding(Padding::ZERO.right(TIME_INSET))
        .align_x(Right);
    let name = name_text(Some(name).filter(|name| !name.is_empty()), true);
    // a name longer than the row ends at the row's edge
    let name = container(name).width(Fill).clip(true);
    let cells = row![
        space().width(HANDLE),
        space().width(INFO),
        number,
        time,
        name
    ]
    .spacing(GAP)
    .align_y(Center);

    let card = container(cells)
        .width(Fill)
        .padding(ROW_PAD)
        .style(theme::container::kept_row);

    column![card, widgets::hairline(|t| t.border_subtle)].into()
}
