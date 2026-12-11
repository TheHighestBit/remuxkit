use std::path::Path;
use std::time::Duration;

use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, keyed_column, row, space, text_input};
use iced::{Center, Fill, Right};
use remuxkit_core::chapter_file::{ChapterFiles, start_as_typed};
use remuxkit_core::probe::display::format_chapter_time;
use remuxkit_core::probe::{MediaInfo, SourceChapters, chapters_in_editions};
use remuxkit_core::spec::{
    ChapterPlan, EditedRow, ExtractRef, Extraction, ListedChapters, RemuxSpec,
};
use remuxkit_core::warnings::Warning;

use super::rows::{
    CLOSE, GAP, HANDLE, INFO, NAME_CHIP_PADDING, OUT, OptionalColumns, ROW_PAD, STRIP_PADDING,
    extract_cell, extract_pill, extract_strip, name_field, name_glyph, name_text, row_strip,
};
use super::tracks::{add_button, group_row, header_action, section_heading};
use super::{CursorRow, Message, RowField, State};
use crate::files;
use crate::theme::{self, Element, Section};
use crate::widgets::{self, Chip, chip, lead, mono};

/// Beside the digits of a time, in its button and in its field
const TIME_PAD: f32 = 4.0;
/// What a time's cell keeps free before the digits of the list's widest
/// time. A field scrolls its text unless 5 points are free for the caret.
/// The rest is the room of two more characters, for a typed time that is
/// longer than the widest one shown
const TIME_ROOM: f32 = 20.0;
/// The slot of the `↺` after a time. Every row keeps it, so that the names
/// start at one place
const TIME_RESET: f32 = 18.0;
/// The most the field of a name takes of its row
const NAME_FIELD: f32 = 420.0;

/// Where a chapter starts, as its row shows it
pub(super) fn shown_time(start: Duration) -> String {
    format_chapter_time(u64::try_from(start.as_nanos()).unwrap_or(u64::MAX))
}

/// How many chapters the output holds
pub(super) fn chapters_in_output(info: &MediaInfo, spec: &RemuxSpec, files: &ChapterFiles) -> u64 {
    match spec.chapters.listed_in_output(&info.chapters, files) {
        ListedChapters::None => 0,
        ListedChapters::Counted { chapters, .. } => chapters,
        ListedChapters::Plain(chapters) => chapters.len() as u64,
    }
}

/// The chapters the output holds, under their group row. A list of times
/// and names has a row for each chapter, and takes edits where it is the
/// input's or the plan's own. Chapters that are more than such a list show
/// as a count, with their editions in a hint. A strip under a chapter's row
/// says what `warnings` hold of it
pub(super) fn chapters_section<'a>(
    info: &MediaInfo,
    spec: &RemuxSpec,
    files: &ChapterFiles,
    warnings: &[Warning],
    state: &State,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let plan = &spec.chapters;
    if let Some(rows) = plan.rows_to_edit(&info.chapters) {
        return edited_list(&rows, spec, &info.chapters, warnings, state, columns);
    }

    // chapters that take no edit can still go as a whole
    let remove_all = || vec![remove_all_button(columns)];
    let group =
        |count: u64, label, buttons| section_top(count, label, buttons, spec, state, columns);

    let chapters = match plan.listed_in_output(&info.chapters, files) {
        ListedChapters::None => return group(0, None, Vec::new()),
        ListedChapters::Counted { editions, chapters } => {
            let in_editions = chapters_in_editions(chapters, editions);
            let hint = format!("more than a list of times and names · {in_editions}");
            let label = Chip::new("unsupported format", |t| t.warning).tip(Some(hint));
            let label = chip(label, NAME_CHIP_PADDING);

            return group(chapters, Some(label), remove_all());
        }
        ListedChapters::Plain(chapters) => chapters,
    };

    let group = group(chapters.len() as u64, None, remove_all());
    let times: Vec<String> = (chapters.iter())
        .map(|(nanos, _)| format_chapter_time(*nanos))
        .collect();
    let width = time_width(&times);
    let rows = (chapters.iter().zip(times).enumerate()).map(|(place, ((_, name), time))| {
        let time = time_cell(time_text(time, width), None);
        let name = name_text(Some(name.as_str()).filter(|name| !name.is_empty()), true);
        let strips = warning_strips(warnings, place + 1);

        chapter_row(place + 1, time, name.into(), None, None, strips)
    });

    column([group].into_iter().chain(rows)).into()
}

/// The CHAPTERS row and the strips under it. The row holds the count of
/// the output's chapters, the `+` that takes a chapter file in, `label`
/// after it, the `buttons` that act on all the chapters, and the extract
/// pill. A strip says why a picked chapter file did not read, and one
/// says where the extracted chapters go
fn section_top<'a>(
    count: u64,
    label: Option<Element<'a, Message>>,
    buttons: Vec<Element<'a, Message>>,
    spec: &RemuxSpec,
    state: &State,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let heading = section_heading("chapters", count.to_string(), Section::Chapters);
    let import = add_button(
        Section::Chapters,
        Message::ImportChapters,
        "import a chapter file",
    );
    let after_heading = row![import].extend(label).spacing(8).align_y(Center);

    let extraction = (spec.extracts.iter()).find(|e| e.subject() == ExtractRef::Chapters);
    // extracted chapters keep the pill though the output holds none, so
    // that it can be cleared
    let pill: Element<'_, Message> = match count > 0 || extraction.is_some() {
        true => extract_pill(
            Section::Chapters,
            extraction.is_some(),
            Message::ExtractChapters,
        ),
        false => space().into(),
    };
    let actions = row![row(buttons).spacing(6), extract_cell(pill)]
        .spacing(GAP)
        .align_y(Center);

    let ringed = state.cursor_shown && state.cursor == Some(CursorRow::Chapters);
    let group = group_row(
        heading,
        Some(after_heading.into()),
        false,
        Some(actions.into()),
        None,
        columns,
        Some((CursorRow::Chapters.id(), ringed)),
    );
    let refused =
        (state.refused_chapter_file.as_ref()).map(|(path, reason)| refused_file(path, reason));
    let extracted_to = extraction.map(|extraction| {
        let path = Extraction::path(extraction);
        let strip = extract_strip(path, Some(ExtractRef::Chapters), columns);

        column![strip, widgets::hairline(|t| t.border_subtle)].into()
    });

    column![group].extend(refused).extend(extracted_to).into()
}

/// The strip of a picked chapter file that did not read, with the reason
fn refused_file<'a>(path: &Path, reason: &str) -> Element<'a, Message> {
    let line = widgets::selectable(format!("{} · {reason}", files::short_name(path, 40)))
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph)
        .style(theme::text::danger)
        .width(Fill);
    let dismiss = widgets::close().on_press(Message::DismissChapterFile);
    let strip = widgets::strip_with(
        row![line, dismiss].spacing(8).align_y(Center).into(),
        |t| t.danger,
        STRIP_PADDING,
    );

    column![strip, widgets::hairline(|t| t.border_subtle)].into()
}

/// A button of the section's row. The row of a table without FORMAT and
/// SIZE has no room for `label`. There the button reads `short`, and a
/// hint says `whole`
fn section_button<'a>(
    label: &'static str,
    short: &'static str,
    whole: &'static str,
    message: Option<Message>,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    if columns.compact {
        widgets::hinted(header_action(short, message), whole)
    } else {
        header_action(label, message)
    }
}

fn remove_all_button<'a>(columns: OptionalColumns) -> Element<'a, Message> {
    section_button(
        "remove all",
        "remove",
        "remove all chapters",
        Some(Message::RemoveAllChapters),
        columns,
    )
}

/// The buttons of the list a person edits: a new chapter, and those that
/// act on the whole list, which a list without a chapter has none of. One
/// whose press would change nothing takes none
fn list_buttons<'a>(
    plan: &ChapterPlan,
    input: &SourceChapters,
    empty: bool,
    columns: OptionalColumns,
) -> Vec<Element<'a, Message>> {
    let new = section_button(
        "new chapter",
        "new",
        "a new chapter",
        Some(Message::AddChapter),
        columns,
    );
    if empty {
        return vec![new];
    }
    let changes_names = |edit: fn(&mut ChapterPlan, &SourceChapters)| {
        let mut edited = plan.clone();
        edit(&mut edited, input);

        edited != *plan
    };
    let number = changes_names(ChapterPlan::number_names).then_some(Message::NumberChapterNames);
    let clear = changes_names(ChapterPlan::clear_names).then_some(Message::ClearChapterNames);
    let number = section_button(
        "number names",
        "number",
        "name each chapter by its number",
        number,
        columns,
    );
    let clear = section_button(
        "clear names",
        "clear",
        "leave each chapter without a name",
        clear,
        columns,
    );

    vec![new, number, clear, remove_all_button(columns)]
}

/// The list a person edits: the section's row with the list's buttons,
/// and a row for each chapter in the order the output lists them in. The
/// chapters of `spec` over `input` give `rows`
fn edited_list<'a>(
    rows: &[EditedRow],
    spec: &RemuxSpec,
    input: &SourceChapters,
    warnings: &[Warning],
    state: &State,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let buttons = list_buttons(&spec.chapters, input, rows.is_empty(), columns);
    let group = section_top(rows.len() as u64, None, buttons, spec, state, columns);
    let times: Vec<String> = rows.iter().map(|row| shown_time(row.start)).collect();
    let width = time_width(&times);
    // a row is keyed by its index, so that a press that moves the rows
    // lands on no other row's control
    let rows = (rows.iter().zip(times).enumerate()).map(|(place, (row, time))| {
        let index = row.index;
        let time = edited_time(row, time, width, state);
        let name = edited_name(row, state);
        let remove = Some(Message::RemoveChapter(index));
        let cursor = CursorRow::Chapter(index);
        let ringed = state.cursor_shown && state.cursor.as_ref() == Some(&cursor);
        let cursor = Some((cursor.id(), ringed));
        let strips = warning_strips(warnings, place + 1);
        let row = chapter_row(place + 1, time, name, remove, cursor, strips);

        (index, row)
    });

    column![group, keyed_column(rows)].into()
}

/// A strip for each of `warnings` about the chapter at `number` in the
/// output's list, from 1
fn warning_strips<'a>(warnings: &[Warning], number: usize) -> Vec<Element<'a, Message>> {
    (warnings.iter())
        .filter(|warning| warning.chapter() == Some(number))
        .map(|warning| row_strip(warning.detail(), |t| t.warning))
        .collect()
}

/// How wide the times of a list of `times` are shown: the widest of them,
/// the room its field keeps, and what stands beside the digits
fn time_width(times: &[String]) -> f32 {
    let widths = times.iter().map(|time| widgets::mono_width(time));

    widths.fold(0.0, f32::max) + TIME_ROOM + 2.0 * TIME_PAD
}

/// A time that takes no press, `width` wide. The times end at one place,
/// so their digits line up down the list
fn time_text<'a>(time: String, width: f32) -> Element<'a, Message> {
    container(mono(time).style(theme::text::soft))
        .width(width)
        .padding([0.0, TIME_PAD])
        .align_x(Right)
        .into()
}

/// A time and the slot of its `↺`
fn time_cell<'a>(
    time: Element<'a, Message>,
    undo: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let undo = container(undo.unwrap_or_else(|| space().into()))
        .width(TIME_RESET)
        .align_x(Center);

    row![time, undo].align_y(Center).into()
}

/// The time of a row that takes edits: a press makes it a field, and a
/// moved chapter has the `↺` that puts it back. `width` is how wide the
/// list's times are shown
fn edited_time<'a>(
    row: &EditedRow,
    time: String,
    width: f32,
    state: &State,
) -> Element<'a, Message> {
    let index = row.index;
    let field = RowField::ChapterTime(index);
    if state.typing_in == Some(field) {
        let reads = start_as_typed(&state.time_draft).is_some();
        let typed = text_input("", &state.time_draft)
            .id(field.id())
            .on_input(Message::ChapterTimeTyped)
            .on_submit(Message::TypingDone)
            .font(theme::font::MONO)
            .size(theme::text::MONO)
            .align_x(Right)
            .padding([2.0, TIME_PAD])
            .width(width)
            .style(theme::text_input::entered(reads));

        return time_cell(typed.into(), None);
    }

    let shown = button(mono(time).width(Fill).align_x(Right))
        .on_press(Message::EditChapterTime(index))
        .width(width)
        .padding([2.0, TIME_PAD])
        .style(theme::button::value);
    let undo = (row.moved_from)
        .map(|own| name_glyph(theme::icon::RESET, Message::ChapterStart(index, own)));

    time_cell(shown.into(), undo)
}

/// The name of a row that takes edits: its `✎` makes it a field, and a
/// renamed chapter has the `↺` that puts its own name back
fn edited_name<'a>(row: &EditedRow, state: &State) -> Element<'a, Message> {
    let index = row.index;
    let field = RowField::ChapterName(index);
    if state.typing_in == Some(field) {
        let typed = name_field(field.id(), &row.name, move |name| {
            Message::ChapterName(index, name)
        });

        return container(typed).max_width(NAME_FIELD).into();
    }

    let shown = name_text(
        Some(row.name.as_str()).filter(|name| !name.is_empty()),
        true,
    );
    let pencil = name_glyph(theme::icon::PENCIL, Message::EditChapterName(index));
    let undo = (row.renamed_from.clone())
        .map(|own| name_glyph(theme::icon::RESET, Message::ChapterName(index, own)));

    lead(shown).push(pencil).extend(undo).into()
}

/// One chapter: its number in the list, its time and its name. `remove`
/// is the message of the `×` of a row that can be taken away. `cursor`
/// holds the id of a row the table's cursor can be on, and whether the
/// cursor is on it. `strips` stand under the row
fn chapter_row<'a>(
    number: usize,
    time: Element<'a, Message>,
    name: Element<'a, Message>,
    remove: Option<Message>,
    cursor: Option<(Id, bool)>,
    strips: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    let number = mono(number.to_string())
        .style(theme::text::color(|t| t.accent))
        .width(OUT)
        .center();
    // a name longer than the row ends before the row's `×`
    let name = container(name).width(Fill).clip(true);
    let remove: Element<'_, Message> = match remove {
        Some(message) => widgets::close().width(CLOSE).on_press(message).into(),
        None => space().width(CLOSE).into(),
    };
    let cells = row![
        space().width(HANDLE),
        space().width(INFO),
        number,
        time,
        name,
        remove
    ]
    .spacing(GAP)
    .align_y(Center)
    // as high as a field, so that a row keeps its height while it is typed
    // in
    .height(theme::CONTROL_HEIGHT);

    let (id, ringed) = cursor.map_or((None, false), |(id, ringed)| (Some(id), ringed));
    let card = container(cells)
        .width(Fill)
        .padding(ROW_PAD)
        .style(theme::container::kept_row(ringed));
    let card: Element<'_, Message> = match id {
        Some(id) => card.id(id).into(),
        None => card.into(),
    };

    column(
        [card]
            .into_iter()
            .chain(strips)
            .flat_map(|e| [e, widgets::hairline(|t| t.border_subtle)]),
    )
    .into()
}
