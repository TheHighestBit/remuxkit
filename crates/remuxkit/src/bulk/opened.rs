//! What stands under a row of the table that is open: each file that the
//! edits of the row reach, and those they do not

use iced::widget::{Id, button, column, container, row, space, text, text_input};
use iced::{Center, Fill, FillPortion, Right};
use remuxkit_core::probe::display::format_size;
use remuxkit_core::spec::TrackRef;

use super::Message;
use super::edits::RowEdit;
use super::fields::{Fields, name_field};
use super::rows::{Common, Member, TableRow};
use super::table::STRIP_PADDING;
use crate::files::{FileEntry, FileId};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Section};
use crate::widgets::{self, cut_text, hinted, mono};
use crate::workbench::languages::Entry;
use crate::workbench::{flag_pill, language_box};

/// What stands under `of` while it is open
pub fn view<'a>(
    of: &TableRow<'_>,
    fields: &'a Fields,
    wide: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let facts = Differing::of(of);
    let members = of.members.iter().map(|member| FileLine {
        file: member.file,
        tracks: vec![member.track],
        facts: facts.of_member(member).join(" · "),
        ink: theme::text::dim,
        edited: member.edited,
        left_out: member.left_out,
    });
    let unclear = of.unclear.iter().map(|unclear| {
        let numbers = unclear.tracks.iter().map(|track| format!("#{track}"));
        let numbers: Vec<String> = numbers.collect();

        FileLine {
            file: unclear.file,
            tracks: unclear.tracks.clone(),
            facts: format!("cannot tell which one: {}", numbers.join(", ")),
            ink: theme::text::warning,
            edited: unclear.edited,
            left_out: unclear.left_out,
        }
    });
    let lines = members.chain(unclear);
    let lines = lines.map(|line| line.view(wide, focus));
    let lines = column![controls(of, fields, focus), column(lines).spacing(6)].spacing(12);

    widgets::strip_with(lines.into(), |t| t.border, STRIP_PADDING)
}

/// What an open row sets on its tracks: their name, their language and
/// their flags
fn controls<'a>(of: &TableRow<'_>, fields: &'a Fields, focus: &Focus) -> Element<'a, Message> {
    let key = &of.key;
    let (own, hint) = match of.name() {
        Some(Common::Same(name)) => (name.unwrap_or_default(), "unnamed"),
        Some(Common::Mixed) | None => ("", "names differ"),
    };
    let typed = key.clone();
    let name = text_input(hint, fields.name_of(key).unwrap_or(own))
        .on_input(move |name| Message::NameTyped(typed.clone(), name))
        .on_submit(Message::NameDone)
        .font(theme::font::UI)
        .size(theme::text::BODY)
        .padding([2, 8]);
    let name = focus.field(Area::Workbench, name_field(key), name);

    let language = of.language().map(|language| {
        let shown = match language {
            Common::Same(language) => language,
            Common::Mixed => "mixed",
        };
        let key = key.clone();
        let set = move |entry: Entry| Message::Edit(key.clone(), RowEdit::Language(entry.tag));
        let picker = language_box(&fields.languages, shown, set)
            .on_input(Message::LanguageTyped)
            .on_close(Message::LanguageClosed);

        labelled("Language", picker.into())
    });

    let flags = of.flags().into_iter().map(|(flag, state)| {
        // a press where only some have the flag gives it to the others
        let set = !state.is(&true);
        let pill = flag_pill(flag).on_press(Message::Edit(key.clone(), RowEdit::Flag(flag, set)));
        let pill = match state {
            Common::Same(set) => pill.style(theme::button::pill(set)),
            Common::Mixed => pill.style(theme::button::pill_of_some),
        };
        let id = Id::from(format!("bulk.flag.{flag}.{key}"));

        focus.control(Area::Workbench, id, pill)
    });
    let flags = labelled("Flags", row(flags).spacing(4).wrap().into());

    let extract = of.extracted().map(|state| {
        let press = Message::Edit(key.clone(), RowEdit::Extract(!state.is(&true)));
        let pill = widgets::small_button("Extract").on_press(press);
        let section = Section::Tracks(Some(of.kind()));
        let pill = match state {
            Common::Same(set) => pill.style(theme::button::extract(section, set)),
            Common::Mixed => pill.style(theme::button::pill_of_some),
        };
        let id = Id::from(format!("bulk.extract.{key}"));
        let pill = focus.control(Area::Workbench, id, pill);
        let hint = "Also writes each track to a file of its own, beside its input";

        labelled("File", container(hinted(pill, hint)).into())
    });

    column![labelled("Name", name)]
        .extend(language)
        .push(flags)
        .extend(extract)
        .spacing(6)
        .into()
}

/// How wide the words before the controls are
const LABEL: f32 = 64.0;

fn labelled<'a>(label: &'static str, control: Element<'a, Message>) -> Element<'a, Message> {
    let label = text(label)
        .size(theme::text::SMALL)
        .style(theme::text::dim)
        .width(LABEL);

    row![label, container(control).width(Fill)]
        .spacing(8)
        .align_y(Center)
        .into()
}

/// A file under its row
struct FileLine<'a> {
    file: &'a FileEntry,
    /// Several where nothing tells which one the row is about
    tracks: Vec<TrackRef>,
    facts: String,
    ink: fn(&theme::Theme) -> text::Style,
    edited: bool,
    left_out: bool,
}

impl FileLine<'_> {
    /// A press on the name opens the file alone. The facts stand beside the
    /// name in a wide table, and under it in a narrow one
    fn view<'a>(self, wide: bool, focus: &Focus) -> Element<'a, Message> {
        let file = self.file.id;
        let tracks: Vec<(FileId, TrackRef)> =
            (self.tracks.iter().map(|track| (file, *track))).collect();
        // a file stands under every row that is open
        let stop = |of: &str| Id::from(format!("bulk.{of}.{file:?}.{}", self.tracks[0]));

        let name = cut_text(
            self.file.name(),
            theme::font::UI,
            theme::text::SMALL,
            theme::text::soft,
        );
        let open = button(name)
            .on_press(Message::Open(file))
            .padding(0)
            .style(theme::button::ghost);
        let open = focus.control(Area::Workbench, stop("file"), open);
        let facts = match self.left_out {
            true => format!("left out · {}", self.facts),
            false => self.facts,
        };
        let facts = mono(facts)
            .size(theme::text::SMALL)
            .wrapping(text::Wrapping::WordOrGlyph)
            .style(self.ink);
        let facts: Element<'_, Message> = match wide {
            true => row![container(open).width(Fill), facts.width(FillPortion(2))]
                .spacing(10)
                .align_y(Center)
                .into(),
            false => column![open, facts].spacing(2).width(Fill).into(),
        };

        let put_back = self.edited.then(|| {
            let put_back = widgets::glyph_button(theme::icon::RESET)
                .padding(0)
                .on_press(Message::PutBack(tracks.clone()));
            let put_back = focus.control(Area::Workbench, stop("put_back"), put_back);

            hinted(put_back, "Put the track back as the file has it")
        });
        let words = if self.left_out {
            "Take back in"
        } else {
            "Leave out"
        };
        let leave = button(text(words).size(theme::text::SMALL))
            .on_press(Message::LeaveOut(tracks, !self.left_out))
            .padding(0)
            .style(theme::button::ghost);
        let leave = focus.control(Area::Workbench, stop("leave"), leave);

        row![
            container(facts).width(Fill),
            container(put_back.unwrap_or_else(|| space().into())).width(PUT_BACK),
            container(leave).width(LEAVE).align_x(Right)
        ]
        .spacing(8)
        .align_y(Center)
        .into()
    }
}

/// How wide the `↺` of a file is
const PUT_BACK: f32 = 14.0;
/// Fits `Take back in`
const LEAVE: f32 = 76.0;

/// Which facts of the tracks of a row are not the same in every file. The
/// row itself shows those that are
struct Differing {
    kept: bool,
    name: bool,
    language: bool,
    flags: bool,
    extracted: bool,
}

impl Differing {
    fn of(row: &TableRow<'_>) -> Differing {
        let flags = row.flags();

        Differing {
            kept: row.kept() == Some(Common::Mixed),
            name: row.name() == Some(Common::Mixed),
            language: row.language() == Some(Common::Mixed),
            flags: flags.iter().any(|(_, state)| *state == Common::Mixed),
            extracted: row.extracted() == Some(Common::Mixed),
        }
    }

    /// The number of the track in its file, what differs, its format and
    /// its size
    fn of_member(&self, member: &Member<'_>) -> Vec<String> {
        let shown = &member.shown;
        let mut facts = vec![format!("#{}", member.track)];
        if self.kept {
            facts.push(if shown.kept { "kept" } else { "excluded" }.to_owned());
        }
        if self.name {
            facts.push(shown.title.as_deref().unwrap_or("unnamed").to_owned());
        }
        if self.language {
            facts.extend(shown.language.map(str::to_owned));
        }
        if self.flags {
            let set = shown.flags.iter().filter(|(_, set)| *set);
            facts.extend(set.map(|(flag, _)| flag.to_string()));
        }
        facts.push(shown.format.clone());
        facts.extend(shown.size.map(format_size));
        if self.extracted {
            let is = member.extracted == Some(true);
            facts.push(if is { "extracted" } else { "not extracted" }.to_owned());
        }

        facts
    }
}
