use iced::widget::{column, container, row, space};
use iced::{Center, Fill, Padding, Right};
use remuxkit_core::chapter_file::ChapterFiles;
use remuxkit_core::probe::display::format_chapter_time;
use remuxkit_core::probe::{MediaInfo, chapters_in_editions};
use remuxkit_core::spec::{ListedChapters, RemuxSpec};

use super::rows::{
    GAP, HANDLE, INFO, NAME_CHIP_PADDING, OUT, OptionalColumns, ROW_PAD, name_field, name_glyph,
    name_text,
};
use super::tracks::{group_row, section_heading};
use super::{Message, NameField, State};
use crate::theme::{self, Element};
use crate::widgets::{self, Chip, chip, lead, mono};

/// What a time keeps clear on its right, so that the names stand apart
/// from the times
const TIME_INSET: f32 = 6.0;
/// The most the field of a name takes of its row
const NAME_FIELD: f32 = 420.0;

/// How a chapter's row takes a new name
struct Rename {
    /// The name is being typed
    typing: bool,
    /// The name the row's `↺` puts back, for a chapter with another name
    /// than the input has for it
    own_name: Option<String>,
}

/// The chapters the output holds, under their group row. A list of times
/// and names has a row for each chapter. Chapters that are more than such
/// a list show as a count, with their editions in a hint
pub(super) fn chapters_section<'a>(
    info: &MediaInfo,
    spec: &RemuxSpec,
    files: &ChapterFiles,
    state: &State,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let plan = &spec.chapters;
    let chapters = match plan.listed_in_output(&info.chapters, files) {
        ListedChapters::None => {
            let heading = section_heading("chapters", "none".to_owned(), None);

            return group_row(heading, None, false, None, None, columns, None);
        }
        ListedChapters::Counted { editions, chapters } => {
            let heading = section_heading("chapters", chapters.to_string(), None);
            let in_editions = chapters_in_editions(chapters, editions);
            let hint = format!("more than a list of times and names · {in_editions}");
            let label = Chip::new("unsupported format", |t| t.warning).tip(Some(hint));
            let label = chip(label, NAME_CHIP_PADDING);

            return group_row(heading, Some(label), false, None, None, columns, None);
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
    // the rows a rename goes by lie in the order the output lists them in
    let takes_renames = plan.rows_to_edit(&info.chapters).is_some();
    let changes = plan.row_changes(&info.chapters);
    let rename_of = |place: usize| Rename {
        typing: state.naming == Some(NameField::Chapter(place)),
        own_name: changes.get(place).and_then(|c| c.renamed_from.clone()),
    };
    let rows = (chapters.iter().zip(times).enumerate()).map(|(place, ((_, name), time))| {
        let rename = takes_renames.then(|| rename_of(place));

        chapter_row(place, time, widest, name, rename)
    });

    column([group].into_iter().chain(rows)).into()
}

/// One chapter: its number in the list, where it starts and its name.
/// `place` counts from 0. `time_width` is the width of the list's widest
/// time. A row without a `rename` shows its name and takes no other
fn chapter_row<'a>(
    place: usize,
    time: String,
    time_width: f32,
    name: &str,
    rename: Option<Rename>,
) -> Element<'a, Message> {
    let number = mono((place + 1).to_string())
        .style(theme::text::color(|t| t.accent))
        .width(OUT)
        .center();
    // the times end at one place, so their digits line up down the list
    let time = container(mono(time).style(theme::text::soft))
        .width(time_width + TIME_INSET)
        .padding(Padding::ZERO.right(TIME_INSET))
        .align_x(Right);
    let name: Element<'_, Message> = match rename {
        Some(Rename { typing: true, .. }) => {
            let field = NameField::Chapter(place).id();
            let field = name_field(field, name, move |name| Message::ChapterName(place, name));

            container(field).max_width(NAME_FIELD).into()
        }
        rename => {
            let shown = name_text(Some(name).filter(|name| !name.is_empty()), true);
            let pencil = (rename.as_ref())
                .map(|_| name_glyph(theme::icon::PENCIL, Message::EditChapterName(place)));
            let undo = (rename.and_then(|rename| rename.own_name))
                .map(|own| name_glyph(theme::icon::RESET, Message::ChapterName(place, own)));

            lead(shown).extend(pencil).extend(undo).into()
        }
    };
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
    .align_y(Center)
    // as high as a field, so that a row keeps its height while its name is
    // typed
    .height(theme::CONTROL_HEIGHT);

    let card = container(cells)
        .width(Fill)
        .padding(ROW_PAD)
        .style(theme::container::kept_row);

    column![card, widgets::hairline(|t| t.border_subtle)].into()
}
