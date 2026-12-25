use iced::widget::{Id, column, container, responsive, row, scrollable, text};
use iced::{Center, Fill, Padding, padding};
use remuxkit_core::probe::TrackKind;

use super::goal::{made_dolby_vision, video_heading};
use super::keys::{CURSOR, Heading, Line, lines};
use super::order;
use super::presses::{extract_all, keep_all, process_all};
use super::rows::{TableRow, table_rows};
use super::shown::{Drawn, heading_id};
use super::{Message, State, languages, opened, sections};
use crate::files::{FileEntry, FileId, Probe, Session};
use crate::focus::{Area, Focus, TABLE};
use crate::jobs::plural;
use crate::theme::{self, Element, Section, Theme};
use crate::widgets;
use crate::workbench::table::{
    OptionalColumns, ROW_PAD, STRIP_PADDING, Widest, all_or_none, column_labels, extract_pair,
    gear_of_all, group_row, kept_count, section_heading, track_row,
};
use crate::workbench::{DecodeOnFacts, SIDE, TITLE_PADDING, TrackRow};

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

/// Whether `Reset all` has something to take back in the file. Much of what
/// it takes back changes nothing in the output by itself
fn takes_reset(session: &Session) -> bool {
    let edits = session.edits();

    !session.plan().changes.is_empty()
        || !edits.questions.is_empty()
        || !edits.left_out.is_empty()
        || !edits.asked.is_empty()
        || edits.remux_unchanged
        || edits.in_place_with_others
        || edits.spec.overwrite
}

/// The table of `files`, which were all read
pub fn view<'a>(
    state: &'a State,
    files: &[&'a FileEntry],
    can_undo: bool,
    decode_on: DecodeOnFacts<'a>,
    focus: &'a Focus,
) -> Element<'a, Message> {
    let read: Vec<(&FileEntry, &Session)> = sessions(files).collect();
    let none_left = read.is_empty();
    let edited = read.iter().any(|(_, session)| takes_reset(session));
    let read_sessions: Vec<&Session> = read.iter().map(|(_, session)| *session).collect();
    let waiting = state.waiting.as_ref();
    let (rows, order) = table_rows(&read, waiting.map(|waiting| &waiting.row));
    let lines = lines(&rows, &read_sessions);
    let cursor = state.cursor.line(&lines, &rows);
    let passing = focus.passing();
    let all = files.to_vec();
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
        let close = rows.iter().any(|row| row.remove().is_some());
        let columns = OptionalColumns::new(size.width, close, Some(widest));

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
            let heading = match kind {
                TrackKind::Video => {
                    let gear = class_gear(state, &rows, kind);

                    column![video_heading(&all, gear, focus)]
                        .extend(made_dolby_vision(&all, decode_on, focus))
                }
                TrackKind::Audio | TrackKind::Subtitle => {
                    let filter = state.filter.as_ref().filter(|filter| filter.kind == kind);
                    let several = languages::differ(&read_sessions, kind);
                    let opener = languages::opener(kind, filter.is_some(), several, focus);
                    let filter =
                        filter.map(|filter| languages::view(filter, &read_sessions, focus));

                    let gear = class_gear(state, &rows, kind);
                    let heading = heading(name, kind, &rows, opener, gear, columns, focus);

                    column![heading].extend(filter)
                }
            };
            sections.push(block(line, heading.into()));
            sections.extend(of_kind);
        }

        let focus_at = |heading| focus_at(Line::Heading(heading));
        let of_files = sections::view(&read_sessions, &state.fields, focus_at)
            .map(|(heading, section)| block(Line::Heading(heading), section));
        let list = scrollable(column(sections).extend(of_files).width(Fill))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .height(Fill);

        column![column_labels("FILES", columns), list].into()
    });

    let table = match none_left {
        true => widgets::nothing_here(theme::icon::CHECK, "Nothing left to edit", None),
        false => table.into(),
    };
    let table = focus.region(Area::Workbench, TABLE, none_left, table);
    let head = head(files, can_undo, edited, focus);

    let head = container(head).padding(padding::bottom(14).left(SIDE).right(SIDE));

    column![head, table].into()
}

/// The heading of the tracks of `kind`, with what `rows` hold of them.
/// `opener` opens the choice of the languages that go
fn heading<'a>(
    name: &'static str,
    kind: TrackKind,
    rows: &[TableRow<'_>],
    opener: Element<'a, Message>,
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
    let cursor = Some((heading_id(kind), focus.rings_row()));

    group_row(
        title,
        Some(opener),
        false,
        Some(actions),
        gear,
        columns,
        cursor,
    )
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

/// The heading of a section, with its name in `ink`. It shows the cursor as
/// `focus` says
pub fn file_heading<'a>(
    name: &'static str,
    ink: impl Fn(&Theme) -> text::Style + 'a,
    buttons: impl IntoIterator<Item = Element<'a, Message>>,
    focus: &Focus,
) -> Element<'a, Message> {
    let title = text(name)
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .style(ink);

    let line = row![title.width(Fill)]
        .extend(buttons)
        .spacing(6)
        .align_y(Center);

    container(line)
        .width(Fill)
        .height(HEADING)
        .align_y(Center)
        .padding(padding::left(ROW_PADDING.left).right(ROW_PADDING.right))
        .style(theme::container::group_row(focus.rings_row()))
        .into()
}

/// How tall the heading of a section is
pub const HEADING: f32 = 32.0;

/// Around the line of a section of the files, which starts where the names
/// of the tracks do
pub const ROW_PADDING: Padding = Padding {
    left: STRIP_PADDING.left + widgets::STRIP_RULE,
    ..ROW_PAD
};

/// How many files the edits reach, and which files these are. Those that a
/// job holds or has finished are counted apart. Once these are all, the
/// title counts them
fn head<'a>(
    files: &[&'a FileEntry],
    can_undo: bool,
    edited: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let reached: Vec<&FileEntry> = sessions(files).map(|(file, _)| file).collect();
    let counted = match reached.len() {
        0 => files.len(),
        reached => reached,
    };
    let title = widgets::pane_title(plural(counted, "file"));
    let mut facts: Vec<String> = Vec::new();
    match reached[..] {
        [] => {}
        [only] => facts.push(only.name()),
        [first, .., last] => facts.push(format!("{} … {}", first.name(), last.name())),
    }
    let count = |of: fn(&FileEntry) -> bool| files.iter().filter(|file| of(file)).count();
    let held = count(FileEntry::held_by_job);
    if held > 0 {
        facts.push(format!("{held} in the queue"));
    }
    let finished = count(|file| file.job.is_some() && !file.held_by_job());
    if finished > 0 {
        facts.push(format!("{finished} finished"));
    }

    let facts = text(facts.join(" · "))
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph)
        .style(theme::text::dim);

    let actions = [
        ("Undo", can_undo, Message::Undo),
        ("Reset all", edited, Message::ResetAll),
    ];
    let actions = actions.map(|(words, enabled, message)| {
        let action = widgets::small_button(words)
            .on_press_maybe(enabled.then_some(message))
            .style(theme::button::secondary);
        let id = Id::from(format!("bulk.head.{words}"));

        focus.control_if(enabled, Area::Workbench, id, action)
    });
    let line = row![column![title, facts].spacing(4).width(Fill)]
        .extend(actions)
        .spacing(6);

    container(line).padding(TITLE_PADDING).into()
}

#[cfg(test)]
mod tests {
    use remuxkit_core::plan::PlanContext;
    use remuxkit_core::spec::TrackRef;
    use remuxkit_core::testing::hdr10;
    use remuxkit_core::tools::Tools;

    use super::*;
    use crate::bulk::testing::rail;
    use crate::files::{Edits, JobState, failed_job};

    #[test]
    fn edits_reach_no_file_with_a_job_or_a_report() {
        let mut files = rail(&[vec![hdr10(0)], vec![hdr10(0)], vec![hdr10(0)]]);
        let ids: Vec<FileId> = files.iter().map(|file| file.id).collect();
        files.get_mut(ids[0]).unwrap().job = Some(JobState::Queued(Tools::default()));
        files.get_mut(ids[1]).unwrap().job = Some(failed_job());

        assert_eq!(reached(&files.iter().collect::<Vec<_>>()), [ids[2]]);
    }

    #[test]
    fn what_changes_no_output_by_itself_can_be_reset_too() {
        let mut files = rail(&[vec![hdr10(0)]]);
        let id = files.iter().next().unwrap().id;
        let mut edit = |edit: &dyn Fn(&PlanContext, &mut Edits)| {
            let file = files.get_mut(id).unwrap();
            let session = file.editable().unwrap();
            session.edit(|context, edits| edit(context, edits));

            sessions(&[&*file]).any(|(_, session)| takes_reset(session))
        };
        assert!(!edit(&|_, _| {}));

        let settings: [fn(&mut Edits); 4] = [
            |edits| edits.spec.overwrite = true,
            |edits| edits.remux_unchanged = true,
            |edits| edits.in_place_with_others = true,
            |edits| edits.left_out.push(TrackRef::input(0)),
        ];
        for set in settings {
            assert!(edit(&|_, edits| set(edits)));
            assert!(!edit(&|context, edits| edits.reset(&context.sources[0])));
        }
    }
}
