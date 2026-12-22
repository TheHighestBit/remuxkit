//! What stands under a row of the table that is open: each file that the
//! edits of the row reach, and those they do not

use iced::widget::{Id, button, column, container, row, text, text_input};
use iced::{Center, Fill, FillPortion};
use remuxkit_core::probe::display::format_size;

use super::Message;
use super::edits::RowEdit;
use super::fields::{Fields, name_field};
use super::rows::{Common, Member, TableRow};
use super::table::STRIP_PADDING;
use crate::files::FileEntry;
use crate::focus::{Area, Focus};
use crate::theme::{self, Element};
use crate::widgets::{self, cut_text, mono};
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
    let members = of.members.iter().map(|member| {
        let facts = facts.of_member(member).join(" · ");

        file_line(member.file, facts, theme::text::dim, wide, focus)
    });
    let unclear = of.unclear.iter().map(|(file, tracks)| {
        let tracks = tracks.iter().map(|track| format!("#{track}"));
        let tracks: Vec<String> = tracks.collect();
        let facts = format!("cannot tell which one: {}", tracks.join(", "));

        file_line(file, facts, theme::text::warning, wide, focus)
    });
    let lines = column(members.chain(unclear)).spacing(6);
    let lines = column![controls(of, fields, focus), lines].spacing(12);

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

    column![labelled("Name", name)]
        .extend(language)
        .push(flags)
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

/// A file under its row. A press on its name opens it alone. The facts stand
/// beside the name in a wide table, and under it in a narrow one
fn file_line<'a>(
    file: &FileEntry,
    facts: String,
    ink: fn(&theme::Theme) -> text::Style,
    wide: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let name = cut_text(
        file.name(),
        theme::font::UI,
        theme::text::SMALL,
        theme::text::soft,
    );
    let open = button(name)
        .on_press(Message::Open(file.id))
        .padding(0)
        .style(theme::button::ghost);
    let open = focus.control(
        Area::Workbench,
        Id::from(format!("bulk.file.{:?}", file.id)),
        open,
    );
    let facts = mono(facts)
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph)
        .style(ink);

    match wide {
        true => row![container(open).width(Fill), facts.width(FillPortion(2))]
            .spacing(10)
            .align_y(Center)
            .into(),
        false => column![open, facts].spacing(2).width(Fill).into(),
    }
}

/// Which facts of the tracks of a row are not the same in every file. The
/// row itself shows those that are
struct Differing {
    kept: bool,
    name: bool,
    language: bool,
    flags: bool,
}

impl Differing {
    fn of(row: &TableRow<'_>) -> Differing {
        let flags = row.flags();

        Differing {
            kept: row.kept() == Some(Common::Mixed),
            name: row.name() == Some(Common::Mixed),
            language: row.language() == Some(Common::Mixed),
            flags: flags.iter().any(|(_, state)| *state == Common::Mixed),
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

        facts
    }
}
