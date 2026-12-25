use iced::Fill;
use iced::widget::{column, container, mouse_area, responsive, scrollable};
use remuxkit_core::probe::TrackKind;

use super::file_edits::FileEdit;
use super::keys::{CURSOR, Heading, Line, lines};
use super::order;
use super::presses::{edit_files, extract_all, keep_all, process_all};
use super::rows::{Common, TableRow, table_rows};
use super::shown::{Drawn, heading_id};
use super::{Message, State, attachments, header, opened, sections};
use crate::files::{FileEntry, FileId, JobState, Probe, Session};
use crate::focus::{Area, Focus, TABLE};
use crate::jobs::plural;
use crate::theme::{self, Element, Section};
use crate::widgets;
use crate::workbench::TrackRow;
use crate::workbench::output_map::{FileMap, RowOfMany, map_of_many};
use crate::workbench::table::{
    OptionalColumns, Widest, all_or_none, column_labels, extract_pair, gear_of_all, group_row,
    kept_count, section_heading, track_row,
};

/// The files that an edit of the selection reaches: those that were read
/// and that no job holds. A finished one is reached again once its report
/// is taken away
pub fn reached(files: &[&FileEntry]) -> Vec<FileId> {
    sessions(files).map(|(file, _)| file.id).collect()
}

pub fn sessions<'a>(files: &[&'a FileEntry]) -> impl Iterator<Item = (&'a FileEntry, &'a Session)> {
    files.iter().filter_map(|&file| match &file.probe {
        Probe::Ready(session) if file.job.is_none() => Some((file, &**session)),
        _ => None,
    })
}

/// The table of `files`, which were all read
pub fn view<'a>(
    state: &'a State,
    files: &[&'a FileEntry],
    can_undo: bool,
    focus: &'a Focus,
) -> Element<'a, Message> {
    let read: Vec<(&FileEntry, &Session)> = sessions(files).collect();
    let none_left = read.is_empty();
    let read_sessions: Vec<&Session> = read.iter().map(|(_, session)| *session).collect();
    let waiting = state.waiting.as_ref();
    let (rows, order) = table_rows(&read, waiting.map(|waiting| &waiting.row));
    let lines = lines(&rows, &read_sessions);
    let cursor = state.cursor.line(&lines, &rows);
    let passing = focus.passing();
    let map = (!none_left).then(|| map(state, &rows, &read, cursor, focus));
    let table = responsive(move |size| {
        // Tab goes to the controls of the line under the cursor, and to a
        // question, wherever that stands
        let focus_at = |line: Line| match cursor == Some(line) {
            true => focus,
            false => &passing,
        };
        let block = |line: Line, content: Element<'a, Message>| match cursor == Some(line) {
            true => container(content).id(CURSOR).into(),
            false => content,
        };
        let drawn: Vec<Drawn<'_>> = (rows.iter().enumerate())
            .map(|(at, row)| Drawn {
                files: read.len(),
                open: row.open_by(&state.open),
                lit: state.hovered.as_ref() == Some(&row.key),
                in_pane: (state.pane.as_ref()).is_some_and(|pane| pane.edits(row.tracks())),
                focus: focus_at(Line::Row(at)),
            })
            .collect();
        let shown: Vec<TrackRow<'_>> = (rows.iter().zip(&drawn))
            .map(|(row, drawn)| row.shown(*drawn, &state.fields))
            .collect();
        let widest = (shown.iter()).fold(Widest::default(), |widest, row| Widest {
            name: widest.name.max(row.name_width()),
            format: widest.format.max(row.format_width()),
        });
        let close = rows.iter().any(|row| row.remove().is_some())
            || attachments::have_a_close(&read_sessions);
        let columns = OptionalColumns::new(size.width, close, Some(widest)).of_many();

        let mut of_kinds: Vec<(TrackKind, Element<'a, Message>)> = Vec::new();
        for (at, shown) in shown.into_iter().enumerate() {
            let (row, drawn) = (&rows[at], drawn[at]);
            let question = order.as_ref().filter(|(under, _)| *under == at);
            let strip = question
                .zip(waiting)
                .map(|((_, evidence), waiting)| order::strip(waiting, evidence, &read, focus));
            let files = (drawn.open).map(|_| opened::view(row, columns, drawn.focus));
            let track = track_row(shown, row.state(drawn, &state.fields), columns)
                .map(row.on_press(drawn.open));
            let row_of_files = column![track].extend(strip).extend(files);
            of_kinds.push((row.kind(), block(Line::Row(at), row_of_files.into())));
        }

        let mut sections: Vec<Element<'a, Message>> = Vec::new();
        for (kind, name) in [
            (TrackKind::Video, "video"),
            (TrackKind::Audio, "audio"),
            (TrackKind::Subtitle, "subtitles"),
        ] {
            let of_kind = of_kinds.extract_if(.., |(of, _)| *of == kind);
            let of_kind: Vec<_> = of_kind.map(|(_, row)| row).collect();
            if of_kind.is_empty() {
                continue;
            }

            let line = Line::Heading(Heading::Tracks(kind));
            let focus = focus_at(line);
            let gear = class_gear(state, &rows, kind);
            let heading = heading(name, kind, &rows, gear, columns, focus);
            sections.push(block(line, heading));
            sections.extend(of_kind);
        }

        let focus_at = |heading| focus_at(Line::Heading(heading));
        let of_files = sections::view(&read, &state.open_attachments, columns, focus_at)
            .map(|(heading, section)| block(Line::Heading(heading), section));
        let list = scrollable(column(sections).extend(of_files).width(Fill))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .height(Fill);

        column![column_labels("FILES", columns), list].into()
    });

    let table = match none_left {
        true => nothing_to_edit(files),
        false => table.into(),
    };
    let table = focus.region(Area::Workbench, TABLE, none_left, table);
    let head = header::view(files, map, can_undo, focus);

    column![head, table].into()
}

/// What stands in the place of the table once no file of `files` takes edits:
/// how their jobs stand
fn nothing_to_edit<'a>(files: &[&FileEntry]) -> Element<'a, Message> {
    let held = files.iter().filter(|file| file.held_by_job()).count();
    let failed = (files.iter()).filter(|file| matches!(file.job, Some(JobState::Failed { .. })));
    let failed = failed.count();
    let (glyph, words) = match (held, failed) {
        (0, 0) => (theme::icon::CHECK, "All files are done".to_owned()),
        (0, failed) if failed == files.len() => {
            (theme::icon::REFUSED, "All files failed".to_owned())
        }
        (0, failed) => (
            theme::icon::REFUSED,
            format!("{} failed", plural(failed, "file")),
        ),
        (1, _) => (theme::icon::PLAY, "1 file is in the queue".to_owned()),
        (held, _) => (theme::icon::PLAY, format!("{held} files are in the queue")),
    };

    widgets::nothing_here(glyph, words, None)
}

/// The outputs of the files of `read` drawn to scale, with a block for each
/// of `rows`. A press on it is one on the row
fn map<'a>(
    state: &State,
    rows: &[TableRow<'_>],
    read: &[(&FileEntry, &Session)],
    cursor: Option<Line>,
    focus: &Focus,
) -> Element<'a, Message> {
    let sessions: Vec<&Session> = read.iter().map(|(_, session)| *session).collect();
    let place = |file: &FileEntry| read.iter().position(|(of, _)| of.id == file.id);
    let rows = rows.iter().enumerate().map(|(at, row)| {
        let clear = (row.members.iter()).map(|member| (member.file, member.track));
        let unclear = (row.unclear.iter())
            .flat_map(|unclear| unclear.tracks.iter().map(|track| (unclear.file, *track)));
        let name = match row.name() {
            Some(Common::Same(name)) => name.map(str::to_owned),
            Some(Common::Mixed) | None => None,
        };

        RowOfMany {
            tracks: (clear.chain(unclear))
                .filter_map(|(file, track)| Some((place(file)?, track)))
                .collect(),
            name,
            codec: row.title(),
            lit: state.hovered.as_ref() == Some(&row.key),
            ringed: cursor == Some(Line::Row(at)) && focus.rings_row(),
            on_hover: [true, false].map(|over| Message::Hover(row.key.clone(), over)),
            on_press: row.toggle(),
        }
    });
    let rows: Vec<RowOfMany<Message>> = rows.collect();
    let maps = sessions.iter().map(|session| {
        let sources = &session.context().sources;

        FileMap::of(sources, session.edits(), &session.plan().estimate, true)
    });
    let maps: Vec<FileMap> = maps.collect();

    let map = map_of_many(
        &maps,
        &rows,
        edit_files(FileEdit::KeepAttachments, &sessions),
        edit_files(FileEdit::ExcludeAttachments, &sessions),
    );

    mouse_area(map).on_exit(Message::PointerLeftMap).into()
}

/// The heading of the tracks of `kind`, with what `rows` hold of them
fn heading<'a>(
    name: &'static str,
    kind: TrackKind,
    rows: &[TableRow<'_>],
    gear: Option<Element<'a, Message>>,
    columns: OptionalColumns,
    focus: &Focus,
) -> Element<'a, Message> {
    let of_kind = || rows.iter().filter(|row| row.kind() == kind);
    let count = of_kind().count();
    let kept = of_kind().filter(|row| row.is_kept()).count();
    let title = section_heading(
        name,
        kept_count(kept, count, count, columns),
        Section::Tracks(Some(kind)),
    );
    let actions = all_or_none(
        keep_all(rows, kind, true),
        keep_all(rows, kind, false),
        columns,
    );
    let actions = extract_pair(
        actions,
        of_kind().any(|row| row.extracted().is_some()),
        extract_all(rows, kind, true),
        extract_all(rows, kind, false),
        columns,
    );
    let cursor = Some((heading_id(Heading::Tracks(kind)), focus.rings_row()));

    group_row(title, None, false, Some(actions), gear, columns, cursor)
}

/// The gear of every kept track of `kind`. `None` where the gears of the rows
/// do the same
fn class_gear<'a>(
    state: &State,
    rows: &[TableRow<'_>],
    kind: TrackKind,
) -> Option<Element<'a, Message>> {
    let open = (state.pane.as_ref()).is_some_and(|pane| pane.edits_every(kind));
    let mut kept = (rows.iter()).filter(|row| row.kind() == kind && row.is_kept());
    let transformed = kept.all(|row| row.members.iter().all(|member| member.transformed));

    process_all(rows, kind).map(|press| gear_of_all(kind, press, open, transformed))
}
