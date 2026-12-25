//! What stands under a row of the table that is open: each file that the
//! edits of the row reach, and those they do not

use iced::widget::{Id, button, column, container, row, space, text};
use iced::{Center, Fill, Padding, Right};
use remuxkit_core::spec::{TrackFlag, TrackRef};

use super::Message;
use super::rows::{Common, Member, TableRow};
use crate::files::{FileEntry, FileId};
use crate::focus::{Area, Focus};
use crate::theme::{self, Element, Theme};
use crate::widgets::{self, Chip, chip, cut_text, hinted, lead, mono};
use crate::workbench::table::{
    CLOSE, EXTRACT, FLAGS, GAP, HANDLE, INFO, OP, OUT, OptionalColumns, ROW_PAD, format_cell,
    size_cell,
};

/// The lines under `of` while it is open, in the columns of the table
pub fn view<'a>(
    of: &TableRow<'_>,
    columns: OptionalColumns,
    focus: &Focus,
) -> Element<'a, Message> {
    let differing = Differing::of(of);
    let members = of.members.iter().map(|member| FileLine {
        file: member.file,
        tracks: vec![member.track],
        format: member.shown.format(),
        size: member.shown.size,
        language: (member.shown.language)
            .filter(|_| differing.language)
            .unwrap_or_default()
            .to_owned(),
        flags: differing.flags_of(member),
        chips: differing.chips_of(member),
        kept: member.shown.kept,
        edited: member.edited,
        ignored: member.ignored,
    });
    let unclear = of.unclear.iter().map(|unclear| FileLine {
        file: unclear.file,
        tracks: unclear.tracks.clone(),
        format: String::new(),
        size: None,
        language: String::new(),
        flags: Vec::new(),
        chips: vec![Chip::new("cannot tell which one", |t| t.warning)],
        kept: true,
        edited: unclear.edited,
        ignored: unclear.ignored,
    });

    under_a_row(members.chain(unclear).map(|line| line.view(columns, focus)))
}

/// `lines`, one for each file, under the row that is open
pub fn under_a_row<'a>(
    lines: impl IntoIterator<Item = Element<'a, Message>>,
) -> Element<'a, Message> {
    let lines = widgets::strip_with(
        column(lines).spacing(6).into(),
        |t| t.border,
        Padding {
            top: 8.0,
            bottom: 8.0,
            left: ROW_PAD.left - widgets::STRIP_RULE,
            ..ROW_PAD
        },
    );

    column![lines, widgets::hairline(|t| t.border_subtle)].into()
}

/// The stop of `file` under the row of `track`. A file stands under every
/// row that is open
pub fn file_stop(file: FileId, track: TrackRef) -> Id {
    Id::from(format!("bulk.file.{file:?}.{track}"))
}

/// The name of `file`, as the button that opens it alone. `id` is its stop
pub fn open_alone<'a>(
    file: &FileEntry,
    id: Id,
    ink: fn(&Theme) -> text::Style,
    focus: &Focus,
) -> Element<'a, Message> {
    let name = cut_text(file.name(), theme::font::UI, theme::text::SMALL, ink);
    let open = button(name)
        .on_press(Message::Open(file.id))
        .padding(0)
        .style(theme::button::ghost);

    hinted(
        focus.control(Area::Workbench, id, open),
        "Open the file alone",
    )
}

/// A file under its row
struct FileLine<'a> {
    file: &'a FileEntry,
    /// Several where nothing tells which one the row is about
    tracks: Vec<TrackRef>,
    format: String,
    size: Option<u64>,
    language: String,
    /// The flags that are set
    flags: Vec<TrackFlag>,
    chips: Vec<Chip>,
    kept: bool,
    edited: bool,
    ignored: bool,
}

impl FileLine<'_> {
    /// A press on the name opens the file alone
    fn view<'a>(self, columns: OptionalColumns, focus: &Focus) -> Element<'a, Message> {
        let file = self.file.id;
        let tracks: Vec<(FileId, TrackRef)> =
            (self.tracks.iter().map(|track| (file, *track))).collect();
        let stop = |of: &str| Id::from(format!("bulk.{of}.{file:?}.{}", self.tracks[0]));
        let ink: fn(&Theme) -> text::Style = match self.kept && !self.ignored {
            true => theme::text::dim,
            false => theme::text::faint,
        };

        let numbers = self.tracks.iter().map(|track| format!("#{track}"));
        let numbers: Vec<String> = numbers.collect();
        let numbers = mono(numbers.join(" ")).size(theme::text::SMALL).style(ink);

        let of_name = match self.ignored {
            true => theme::text::faint,
            false => theme::text::soft,
        };
        let open = open_alone(self.file, file_stop(file, self.tracks[0]), of_name, focus);
        let put_back = self.edited.then(|| {
            let put_back = widgets::glyph_button(theme::icon::RESET)
                .padding(0)
                .on_press(Message::PutBack(tracks.clone()));
            let put_back = focus.control(Area::Workbench, stop("put_back"), put_back);

            hinted(put_back, "Put the track back as the file has it")
        });
        let ignored = (self.ignored).then(|| Chip::new("ignored", |t| t.text_dim));
        let chips = ignored.into_iter().chain(self.chips);
        let name = lead(open)
            .extend(put_back)
            .spare(chips.map(|of| chip(of, CHIP_PADDING)));

        let mut line = row![
            space().width(HANDLE),
            space().width(INFO),
            container(numbers).center_x(OUT),
            name
        ]
        .spacing(GAP)
        .align_y(Center);
        if !columns.compact {
            line = line
                .push(format_cell(self.format, ink, columns.format))
                .push(size_cell(self.size, ink));
        }

        let (words, hint) = match self.ignored {
            true => ("Unignore", "Edits of the row reach this file again"),
            false => ("Ignore", "Edits of the row pass this file by"),
        };
        let ignore = button(text(words).size(theme::text::SMALL))
            .on_press(Message::Ignore(tracks, !self.ignored))
            .padding(0)
            .style(theme::button::ghost);
        let ignore = focus.control(Area::Workbench, stop("ignore"), ignore);
        let ignore = hinted(ignore, hint);
        line = line
            .push(
                container(mono(self.language).style(ink))
                    .width(columns.lang)
                    .padding([0, 8]),
            )
            .push(letters(&self.flags, ink))
            .push(container(ignore).width(EXTRACT + GAP + OP).align_x(Right));
        if columns.close {
            line = line.push(space().width(CLOSE));
        }

        container(line).width(Fill).into()
    }
}

/// Around a chip after the name of a file
pub const CHIP_PADDING: [u16; 2] = [0, 6];

/// The letters of those of `flags` that have one, each under its button in
/// the row
fn letters<'a>(flags: &[TrackFlag], ink: fn(&Theme) -> text::Style) -> Element<'a, Message> {
    let slots = [
        (TrackFlag::Default, "D"),
        (TrackFlag::Forced, "F"),
        (TrackFlag::HearingImpaired, "S"),
    ];
    let slots = slots.map(|(flag, letter)| {
        let letter = if flags.contains(&flag) { letter } else { "" };

        mono(letter.to_owned())
            .style(ink)
            .width(theme::CONTROL_HEIGHT)
            .center()
            .into()
    });

    container(row(slots).spacing(3)).width(FLAGS).into()
}

/// Which facts of the tracks of a row are not the same in every file. The
/// row itself shows those that are
struct Differing {
    kept: bool,
    name: bool,
    language: bool,
    flags: Vec<TrackFlag>,
    extracted: bool,
}

impl Differing {
    fn of(row: &TableRow<'_>) -> Differing {
        let flags = row.flags().into_iter();
        let flags = flags.filter(|(_, state)| *state == Common::Mixed);

        Differing {
            kept: row.kept() == Some(Common::Mixed),
            name: row.name() == Some(Common::Mixed),
            language: row.language() == Some(Common::Mixed),
            flags: flags.map(|(flag, _)| flag).collect(),
            extracted: row.extracted() == Some(Common::Mixed),
        }
    }

    /// The flags of `member` that not every track of the row has
    fn flags_of(&self, member: &Member<'_>) -> Vec<TrackFlag> {
        let flags = member.shown.flags.iter();
        let set = flags.filter(|(flag, set)| *set && self.flags.contains(flag));

        set.map(|(flag, _)| *flag).collect()
    }

    /// What becomes of the stream of `member`, and what of it is not the
    /// same in every file and has no column
    fn chips_of(&self, member: &Member<'_>) -> Vec<Chip> {
        let shown = &member.shown;
        let dim = |words: String| Chip::new(words, |t| t.text_dim);
        let result = member
            .result
            .clone()
            .map(|result| Chip::new(result, |t| t.accent));
        let excluded = (self.kept && !shown.kept).then(|| dim("excluded".to_owned()));
        let name = shown.title.as_deref().unwrap_or("unnamed");
        let name = self.name.then(|| dim(name.to_owned()));
        let extracted = self.extracted && member.extracted == Some(true);
        let extracted = extracted.then(|| Chip::new("extracted", |t| t.accent));
        let rarer = self.flags_of(member).into_iter().filter(|flag| {
            !matches!(
                flag,
                TrackFlag::Default | TrackFlag::Forced | TrackFlag::HearingImpaired
            )
        });

        (excluded.into_iter())
            .chain(name)
            .chain(result)
            .chain(extracted)
            .chain(rarer.map(|flag| dim(flag.to_string())))
            .collect()
    }
}
