use iced::widget::{Id, button, column, container, responsive, row, scrollable, space, text};
use iced::{Center, Fill, Padding, Right, padding};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{TrackFlag, TrackRef};

use super::goal::{made_dolby_vision, video_heading};
use super::keys::{CURSOR, Heading, Line, lines};
use super::order;
use super::pane::Pane;
use super::presses::{extract_all, keep_all};
use super::rows::{Common, TableRow, table_rows};
use super::{Message, State, languages, opened, sections};
use crate::files::{FileEntry, FileId, Probe, Session};
use crate::focus::{Area, Focus, TABLE};
use crate::jobs::plural;
use crate::theme::{self, Element, Section, Theme};
use crate::widgets::{self, Chip, chip, cut_text, hinted, lead, mono};
use crate::workbench::{DecodeOnFacts, SIDE, TITLE_PADDING};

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
        || edits.asked.is_some()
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
        let wide = size.width >= WIDE_FROM;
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
        let of_kind = |kind| {
            let of_kind = rows.iter().enumerate();
            let of_kind = of_kind.filter(move |(_, row)| row.kind() == kind);
            of_kind.map(|(at, row)| {
                let question = order.as_ref().filter(|(under, _)| *under == at);
                let strip = question
                    .zip(waiting)
                    .map(|((_, evidence), waiting)| order::strip(waiting, evidence, &read, focus));

                let line = Line::Row(at);
                let focus = focus_at(line);
                let open = row.open_by(&state.open);
                let files = open.map(|_| opened::view(row, &state.fields, wide, focus));

                let in_pane = (state.pane.as_ref()).is_some_and(|pane| pane.edits(row.tracks()));
                let shown = Shown { open, in_pane };

                let row = column![track_row(row, shown, read.len(), wide, focus)];
                block(line, row.extend(strip).extend(files).into())
            })
        };
        let has_rows = |kind| rows.iter().any(|row| row.kind() == kind);
        let video = has_rows(TrackKind::Video).then(|| {
            let in_pane = matches!(state.pane, Some(Pane::Video(_)));
            let line = Line::Heading(Heading::Tracks(TrackKind::Video));
            let focus = focus_at(line);
            let heading = column![video_heading(&all, in_pane, focus)]
                .extend(made_dolby_vision(&all, decode_on, focus));

            column![block(line, heading.into())]
                .extend(of_kind(TrackKind::Video))
                .into()
        });
        let others = [
            (TrackKind::Audio, "AUDIO"),
            (TrackKind::Subtitle, "SUBTITLES"),
        ];
        let others = others.into_iter().filter(|(kind, _)| has_rows(*kind));
        let others = others.map(|(kind, name)| {
            let line = Line::Heading(Heading::Tracks(kind));
            let focus = focus_at(line);
            let buttons = [(true, "Keep all"), (false, "Exclude all")].map(|(keep, words)| {
                widgets::small_button(words)
                    .on_press_maybe(keep_all(&rows, kind, keep))
                    .style(theme::button::secondary)
                    .into()
            });
            let extract = extract_all(&rows, kind).map(|(all, press)| {
                let words = if all { "Extract all" } else { "Extract none" };

                widgets::small_button(words)
                    .on_press(press)
                    .style(theme::button::secondary)
                    .into()
            });
            let buttons = extract.into_iter().chain(buttons);
            let filter = state.filter.as_ref().filter(|filter| filter.kind == kind);
            let several = languages::differ(&read_sessions, kind);
            let opener = languages::opener(kind, filter.is_some(), several, focus);
            let buttons = std::iter::once(opener).chain(buttons);
            let filter = filter.map(|filter| languages::view(filter, &read_sessions, focus));
            let ink = theme::text::section(Section::Tracks(Some(kind)));
            let heading = column![
                section_heading(name, ink, buttons, focus),
                widgets::hairline(|t| t.border_subtle),
            ];

            column![block(line, heading.extend(filter).into())]
                .extend(of_kind(kind))
                .into()
        });
        let focus_at = |heading| focus_at(Line::Heading(heading));
        let of_files = sections::view(&read_sessions, &state.fields, focus_at)
            .map(|(heading, section)| block(Line::Heading(heading), section));

        scrollable(column(video).extend(others).extend(of_files).spacing(18))
            .direction(scrollable::Direction::Vertical(
                theme::scrollable::thin_scrollbar(),
            ))
            .width(Fill)
            .height(Fill)
            .into()
    });

    let table = match none_left {
        true => widgets::nothing_here(theme::icon::CHECK, "Nothing left to edit", None),
        false => table.into(),
    };
    let table = focus.region(Area::Workbench, TABLE, none_left, table);
    let head = head(files, can_undo, edited, focus);

    column![head, widgets::hairline(|t| t.border_subtle), table]
        .spacing(14)
        .padding(padding::bottom(14).left(SIDE).right(SIDE))
        .into()
}

/// From this width of the table on, what becomes of a stream stands beside
/// its row's count. It stands under the name in a narrower one
const WIDE_FROM: f32 = 640.0;
/// The `▸` that opens a row
const UNFOLD: f32 = 14.0;
const MARK: f32 = 18.0;
const LANG: f32 = 90.0;
const FLAGS: f32 = 66.0;
/// Fits `100 of 100`
const COUNT: f32 = 84.0;
const RESULT: f32 = 170.0;
const GEAR: f32 = theme::CONTROL_HEIGHT;
/// The `↺` of a row, or its `×`
const ACTION: f32 = 14.0;
const GAP: f32 = 10.0;

/// The heading of a section, with its name in `ink`. It shows the cursor as
/// `focus` says
pub fn section_heading<'a>(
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

/// What is open of a row
#[derive(Clone, Copy)]
struct Shown {
    /// The track that holds its files open
    open: Option<(FileId, TrackRef)>,
    /// The pane edits it
    in_pane: bool,
}

/// A row of the table, which `files` files show
fn track_row<'a>(
    row: &TableRow<'_>,
    Shown { open, in_pane }: Shown,
    files: usize,
    wide: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let kept = row.kept();
    let off = kept.is_some_and(|kept| kept.is(&false));
    let ink: fn(&Theme) -> text::Style = match off {
        true => theme::text::faint,
        false => theme::text::soft,
    };
    let fact_ink: fn(&Theme) -> text::Style = match off {
        true => theme::text::faint,
        false => theme::text::dim,
    };

    let mark = match kept {
        Some(Common::Same(true)) => Some(theme::icon::CHECK),
        Some(Common::Mixed) => Some(theme::icon::MINUS),
        Some(Common::Same(false)) | None => None,
    };
    let mark = mark.map(|mark| {
        theme::icon::glyph(mark)
            .size(theme::text::SMALL)
            .style(theme::text::color(|t| t.accent))
    });
    let title = cut_text(row.title(), theme::font::UI_MEDIUM, theme::text::BODY, ink);
    let small = |words: String| text(words).size(theme::text::SMALL).style(fact_ink);
    let asked = row.unclear.iter().filter(|unclear| !unclear.left_out);
    let asked = asked.count();
    let left_out = row.members.iter().filter(|member| member.left_out).count();
    let all_out = left_out + row.unclear.len() - asked;
    let unclear = (asked > 0).then(|| Chip::new(format!("{asked} unclear"), |t| t.warning));
    let out = (all_out > 0).then(|| Chip::new(format!("{all_out} left out"), |t| t.text_dim));
    let chips = row.chips().into_iter().chain(row.extracts());
    let chips = chips.chain(unclear).chain(out);
    let told_by = row.told_by().join(" · ");
    let (after, below) = match wide {
        true => (told_by, String::new()),
        false => (String::new(), told_by),
    };
    let name = lead(title)
        .extend((!after.is_empty()).then(|| small(after).into()))
        .spare(chips.map(|of| chip(of, CHIP_PADDING)));

    let names = match row.name() {
        Some(Common::Same(Some(name))) => name.to_owned(),
        Some(Common::Mixed) => "names differ".to_owned(),
        Some(Common::Same(None)) | None => String::new(),
    };
    let result = row.result().map(|result| match result {
        Common::Same(result) => result.to_owned(),
        Common::Mixed => "mixed".to_owned(),
    });
    let (beside, under) = match wide {
        true => (result, String::new()),
        false => (None, result.unwrap_or_default()),
    };
    let second: Vec<String> = [below, names, under]
        .into_iter()
        .filter(|fact| !fact.is_empty())
        .collect();
    let second = (!second.is_empty()).then(|| {
        cut_text(
            second.join(" · "),
            theme::font::UI,
            theme::text::SMALL,
            fact_ink,
        )
    });

    let language = match row.language() {
        Some(Common::Same(language)) => language.to_owned(),
        Some(Common::Mixed) => "mixed".to_owned(),
        None => String::new(),
    };
    // how many files the next edit changes
    let count = format!("{} of {files}", row.members.len() - left_out);
    let chevron = match open {
        Some(_) => theme::icon::CHEVRON,
        None => theme::icon::CHEVRON_RIGHT,
    };
    let unfold = widgets::glyph_button(chevron)
        .padding(0)
        .on_press_maybe(row.unfold(open, open.is_none()));
    let key = row.key.to_string();
    let unfold = focus.control(
        Area::Workbench,
        Id::from(format!("bulk.unfold.{key}")),
        unfold,
    );

    let mut line = row![
        container(unfold).center_x(UNFOLD),
        container(mark).center_x(MARK),
        column![name].extend(second).spacing(2),
        mono(language).style(ink).width(LANG),
        flags(row, off),
        mono(count).style(fact_ink).width(COUNT).align_x(Right),
    ]
    .spacing(GAP)
    .align_y(Center);
    let remove = (row.remove()).map(|message| (theme::icon::CLOSE, message, "Remove"));
    let put_back = row.put_back().map(|message| {
        let hint = "Put the tracks back as the files have them";
        (theme::icon::RESET, message, hint)
    });
    let action = remove.or(put_back).map(|(glyph, message, hint)| {
        let action = widgets::glyph_button(glyph).padding(0).on_press(message);
        let id = Id::from(format!("bulk.back.{key}"));

        hinted(focus.control(Area::Workbench, id, action), hint)
    });

    if wide {
        let (shown, tip) = match beside {
            Some(result) => match widgets::cut_mono(&result, RESULT, theme::text::MONO) {
                Some(cut) => (cut, Some(result)),
                None => (result, None),
            },
            None => (String::new(), None),
        };
        let result = mono(shown).style(ink).width(RESULT);
        line = line.push(widgets::tipped(result.into(), tip));
    }

    // the heading has the gear of the video tracks
    let gear = row.processing().map(|press| {
        let transformed = row.members.iter().all(|member| member.transformed);
        let gear = widgets::glyph_square(theme::icon::SETTINGS)
            .on_press(press)
            .style(theme::button::gear(in_pane, transformed));
        let id = Id::from(format!("bulk.gear.{key}"));

        hinted(focus.control(Area::Workbench, id, gear), "Processing")
    });
    let gear = gear.unwrap_or_else(|| space().into());
    let action = action.unwrap_or_else(|| space().into());
    let line = line
        .push(container(gear).center_x(GEAR))
        .push(container(action).center_x(ACTION));

    let toggle = row.toggle();
    let toggles = toggle.is_some();
    let line = button(line)
        .on_press_maybe(toggle)
        .width(Fill)
        .padding(ROW_PADDING)
        .style(theme::button::track_row(
            !off,
            row.key.added,
            false,
            focus.rings_row(),
        ));
    let line = focus.control_if(
        toggles,
        Area::Workbench,
        Id::from(format!("bulk.row.{key}")),
        line,
    );

    let warnings = row.warnings().into_iter().map(|(line, files)| {
        let line = match files[..] {
            [only] if row.members.len() > 1 => format!("{line} · {}", only.name()),
            _ => format!("{line} · {}", plural(files.len(), "file")),
        };
        let line = widgets::strip_text(line).style(theme::text::warning);

        widgets::strip_with(line.into(), |t| t.warning, STRIP_PADDING)
    });

    column![line]
        .extend(warnings)
        .push(widgets::hairline(|t| t.border_subtle))
        .into()
}

/// Around a row. Its right side keeps the scroller off the row's cells
pub const ROW_PADDING: Padding = Padding {
    top: 7.0,
    right: 14.0,
    bottom: 7.0,
    left: TITLE_PADDING[1],
};
/// Around a warning under a row, whose text starts where the names do
pub const STRIP_PADDING: Padding = Padding {
    top: 6.0,
    right: ROW_PADDING.right,
    bottom: 6.0,
    left: ROW_PADDING.left + UNFOLD + GAP + MARK + GAP - widgets::STRIP_RULE,
};
/// Around a chip in a row's name
const CHIP_PADDING: [u16; 2] = [1, 6];

/// The three flags that a player goes by, each lit where every track has it
/// and dim where only some have it
fn flags<'a>(of: &TableRow<'_>, off: bool) -> Element<'a, Message> {
    let shown = [
        (TrackFlag::Default, "D"),
        (TrackFlag::Forced, "F"),
        (TrackFlag::HearingImpaired, "S"),
    ];
    let states = of.flags();
    let letters = shown.map(|(flag, letter)| {
        let state = states.iter().find(|(of, _)| *of == flag).map(|(_, s)| *s);
        let (letter, ink): (_, fn(&Theme) -> text::Style) = match state {
            Some(Common::Same(true)) if !off => (letter, theme::text::soft),
            Some(Common::Same(true) | Common::Mixed) => (letter, theme::text::faint),
            Some(Common::Same(false)) | None => ("", theme::text::faint),
        };
        mono(letter.to_owned())
            .style(ink)
            .width(FLAGS / 3.0)
            .center()
            .into()
    });

    row(letters).width(FLAGS).into()
}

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
