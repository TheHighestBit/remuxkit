//! A row of the table as one track, which the table of one file can draw

use iced::widget::Id;
use remuxkit_core::spec::{TrackFlag, TrackRef};

use super::Message;
use super::edits::RowEdit;
use super::fields::{Fields, Typed, language_field, name_field};
use super::keys::Heading;
use super::rows::{Common, TableRow};
use crate::files::FileId;
use crate::focus::Focus;
use crate::jobs::plural;
use crate::theme::Theme;
use crate::widgets::Chip;
use crate::workbench::TrackRow;
use crate::workbench::table::{FieldStops, InMany, RowPress, RowState};

/// What `row` is while the table is drawn
#[derive(Clone, Copy)]
pub struct Drawn<'f> {
    /// How many files the table compares
    pub files: usize,
    /// The track that holds the files of the row open
    pub open: Option<(FileId, TrackRef)>,
    /// The pointer is over it, or over its block of the map
    pub lit: bool,
    /// The open pane edits it
    pub in_pane: bool,
    pub focus: &'f Focus,
}

impl<'a> TableRow<'a> {
    /// What the tracks have in common, as a row of the table of one file
    /// shows it
    pub fn shown(&self, drawn: Drawn<'_>, fields: &Fields) -> TrackRow<'a> {
        let first = self.members.first().map(|member| &member.shown);
        let name = self.name();
        let typed = fields.typed(&Typed::Name(self.key.clone()));
        let own = match name {
            Some(Common::Same(name)) => name,
            Some(Common::Mixed) | None => None,
        };
        let states = self.flags();
        let is_mixed = |state: &Common<bool>| *state == Common::Mixed;
        let left_out = self.members.iter().filter(|member| member.left_out);
        let many = InMany {
            // how many files the next edit changes
            count: format!("{}/{}", self.members.len() - left_out.count(), drawn.files),
            called: self.title(),
            open: drawn.open.is_some(),
            names_differ: name == Some(Common::Mixed),
            some_flags: (states.iter())
                .filter(|(_, state)| is_mixed(state))
                .map(|(flag, _)| *flag)
                .collect(),
            extracted: match self.extracted() {
                Some(Common::Mixed) => None,
                Some(Common::Same(extracted)) => Some(extracted),
                None => Some(false),
            },
        };

        TrackRow {
            id: first.and_then(|shown| shown.id),
            kind: Some(self.kind()),
            kept: self.is_kept(),
            title: typed.or(own).map(str::to_owned),
            // the row knows what to put back
            reset: self.put_back().map(|_| String::new()),
            facts: self.facts(),
            size: (self.members.iter()).map(|member| member.shown.size).sum(),
            chips: self.all_chips(),
            derived_from: first.and_then(|shown| shown.derived_from),
            extractable: self.extracted().is_some(),
            transformable: self.processing().is_some(),
            transformed: self.members.iter().all(|member| member.transformed),
            language: self.language().map(|language| match language {
                Common::Same(language) => language,
                Common::Mixed => "mixed",
            }),
            flags: (states.iter())
                .map(|(flag, state)| (*flag, state.is(&true)))
                .collect(),
            warnings: self.warning_lines(),
            cursor: drawn.focus.rings_row(),
            many: Some(many),
            ..TrackRow::default()
        }
    }

    /// What is open of the row
    pub fn state(&self, drawn: Drawn<'_>, fields: &'a Fields) -> RowState<'a> {
        let name = name_field(&self.key);

        RowState {
            languages: &fields.languages,
            // its stop opens it
            language_open: false,
            name_field: Some(name).filter(|name| fields.types_in(name)),
            flags_open: fields.flags_open.as_ref() == Some(&self.key),
            lit: drawn.lit,
            in_pane: drawn.in_pane,
            // the keys of the table press the controls of its rows, so Tab
            // passes them by
            stops: Some(FieldStops {
                focus: drawn.focus.passing(),
                language: language_field(&self.key),
            }),
        }
    }

    /// The facts of the format that all the tracks have
    fn facts(&self) -> Vec<String> {
        let mut members = self.members.iter().map(|member| &member.shown.facts);
        let first = members.next().cloned().unwrap_or_default();

        members.fold(first, |mut common, facts| {
            common.retain(|fact| facts.contains(fact));
            common
        })
    }

    /// The chips after the name: what needs a look, what the tracks are, and
    /// what tells the row from others
    fn all_chips(&self) -> Vec<Chip> {
        let of_all = self.members.len();
        let asked = self.unclear.iter().filter(|unclear| !unclear.left_out);
        let asked = asked.count();
        let left_out = self.members.iter().filter(|member| member.left_out);
        let left_out = left_out.count() + self.unclear.len() - asked;
        let kept = self.members.iter().filter(|member| member.shown.kept);
        let some_kept = self.kept() == Some(Common::Mixed);
        let some_kept = some_kept.then(|| format!("kept in {} of {of_all}", kept.count()));

        let dim: fn(&Theme) -> iced::Color = |t| t.text_dim;
        let unclear = (asked > 0).then(|| Chip::new(format!("{asked} unclear"), |t| t.warning));
        let some_kept = some_kept.map(|words| Chip::new(words, |t| t.accent));
        let left_out = (left_out > 0).then(|| Chip::new(format!("{left_out} left out"), dim));

        (unclear.into_iter())
            .chain(some_kept)
            .chain(left_out)
            .chain(self.chips())
            .chain(self.extracts())
            .chain(self.told_by())
            .collect()
    }

    /// The warnings of the tracks, each with the files it is of
    fn warning_lines(&self) -> Vec<String> {
        let lines = self
            .warnings()
            .into_iter()
            .map(|(line, files)| match files[..] {
                [only] if self.members.len() > 1 => format!("{line} · {}", only.name()),
                _ => format!("{line} · {}", plural(files.len(), "file")),
            });

        lines.collect()
    }

    /// What a press in the row sends. `open` is the track that holds its
    /// files open
    pub fn on_press(
        &self,
        open: Option<(FileId, TrackRef)>,
    ) -> impl Fn(RowPress) -> Message + 'static {
        let key = self.key.clone();
        let toggle = self.toggle();
        let unfold = self.unfold(open, open.is_none());
        let flags = TrackFlag::ALL.map(|flag| (flag, self.toggle_flag(flag)));
        let extract = self.toggle_extract();
        let processing = self.processing();
        let remove = self.remove();
        let put_back = self.put_back();

        move |press| {
            let message = match press {
                RowPress::Toggle => toggle.clone(),
                RowPress::Details => unfold.clone(),
                RowPress::EditName => Some(Message::EditName(key.clone())),
                RowPress::Name(name) => Some(Message::NameTyped(key.clone(), name)),
                RowPress::NameDone => Some(Message::NameDone(Typed::Name(key.clone()))),
                RowPress::Reset(_) => put_back.clone(),
                RowPress::Language(entry) => {
                    Some(Message::Edit(key.clone(), RowEdit::Language(entry.tag)))
                }
                RowPress::LanguageTyped(typed) => Some(Message::LanguageTyped(typed)),
                RowPress::LanguageClosed => Some(Message::LanguageClosed),
                RowPress::Flag(flag) => {
                    let mut flags = flags.iter();
                    flags
                        .find(|(of, _)| *of == flag)
                        .and_then(|(_, press)| press.clone())
                }
                RowPress::Flags => Some(Message::Flags(key.clone())),
                RowPress::Extract => extract.clone(),
                RowPress::Processing => processing.clone(),
                RowPress::Remove => remove.clone(),
                RowPress::Hover(over) => Some(Message::Hover(key.clone(), over)),
                // no row of many files has these
                RowPress::LanguageOpened | RowPress::ChooseExtract(_) => None,
            };

            message.unwrap_or(Message::NotTaken)
        }
    }
}

/// `heading` as the cursor scrolls to it
pub fn heading_id(heading: Heading) -> Id {
    Id::from(format!("bulk.heading.{heading:?}"))
}
