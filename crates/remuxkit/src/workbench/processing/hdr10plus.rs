use iced::Center;
use iced::widget::{Id, column, row, text};
use remuxkit_core::spec::{Hdr10Plus, HdrMetadataFiles, Intents, TrackRef};

use super::{HdrFilePurpose, VideoEdit};
use crate::focus::Focus;
use crate::jobs::plural;
use crate::theme::{self, Element};
use crate::widgets;
use crate::workbench::Message;

/// What the picker offers. `drop` needs metadata in the frames. `measure`
/// needs a picture that can be measured
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hdr10PlusChoice {
    Drop,
    File,
    Measure,
}

impl Hdr10PlusChoice {
    const ALL: [Hdr10PlusChoice; 3] = [
        Hdr10PlusChoice::Drop,
        Hdr10PlusChoice::File,
        Hdr10PlusChoice::Measure,
    ];

    fn hint(&self) -> &'static str {
        match self {
            Hdr10PlusChoice::Drop => "Removes HDR10+",
            Hdr10PlusChoice::File => "Takes HDR10+ from a JSON file",
            Hdr10PlusChoice::Measure => "Measures HDR10+ from the picture (slow)",
        }
    }
}

/// `file…` opens a file dialog
impl std::fmt::Display for Hdr10PlusChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Hdr10PlusChoice::Drop => "drop",
            Hdr10PlusChoice::File => "file…",
            Hdr10PlusChoice::Measure => "measure",
        })
    }
}

/// What the section shows and offers
#[derive(Debug, Clone, Copy)]
pub(super) struct Facts {
    /// Whether the track's frames carry HDR10+ now
    pub present: bool,
    /// Whether the picture can be measured for HDR10+
    pub measurable: bool,
    /// Whether the output's copy of the track carries HDR10+. An encode
    /// loses the track's own HDR10+ at an application version other than 1
    pub carried: bool,
}

/// The stop of the section's extract pill
pub(super) const EXTRACT: Id = Id::new("processing.hdr10plus.extract");
const SWITCH: Id = Id::new("processing.hdr10plus");
const METADATA: Id = Id::new("processing.hdr10plus.metadata");
const FILE: Id = Id::new("processing.hdr10plus.file");
const DROP: Id = Id::new("processing.hdr10plus.drop");
const MEASURE: Id = Id::new("processing.hdr10plus.measure");

/// The HDR10+ section: the switch, what the output carries, and the
/// extraction. While on, the metadata is dropped, taken from a file or
/// measured. On a track whose frames carry none, the switch sets a
/// measurement. Where the picture cannot be measured, it sets a drop.
/// Validation refuses that drop until a file is picked
pub(super) fn view<'a>(
    track: TrackRef,
    facts: Facts,
    intents: Option<&Intents>,
    files: &HdrMetadataFiles,
    extract: Option<Element<'a, Message>>,
    focus: &Focus,
) -> Element<'a, Message> {
    let Facts {
        present,
        measurable,
        ..
    } = facts;
    let set = intents
        .and_then(Intents::video)
        .and_then(|video| video.hdr10plus.clone());
    let on = set.is_some();
    let pick = Message::PickFile(track, HdrFilePurpose::Hdr10Plus);
    let header = super::header(
        focus,
        SWITCH,
        "HDR10+",
        on,
        move |on| Message::VideoEdit(track, VideoEdit::Hdr10Plus(on)),
        summary(set.as_ref(), facts).to_owned(),
        extract,
    );
    let Some(set) = set else {
        return super::section(header, on);
    };

    let choices: Vec<_> = (Hdr10PlusChoice::ALL.into_iter())
        .filter(|choice| match choice {
            Hdr10PlusChoice::Drop => present,
            Hdr10PlusChoice::File => true,
            Hdr10PlusChoice::Measure => measurable,
        })
        .collect();
    let mut line = row![].spacing(8).align_y(Center);
    if choices == [Hdr10PlusChoice::File] {
        let label = Hdr10PlusChoice::File.to_string();
        line = line.push(super::file_field(focus, FILE, label, pick));
    } else {
        let chosen = match set {
            Hdr10Plus::Drop => Hdr10PlusChoice::Drop,
            Hdr10Plus::File(_) => Hdr10PlusChoice::File,
            Hdr10Plus::Measured => Hdr10PlusChoice::Measure,
        };
        // a drop on a track without HDR10+ shows no choice
        let chosen = Some(chosen).filter(|chosen| choices.contains(chosen));
        let choice = super::picker(
            focus,
            METADATA,
            choices,
            chosen,
            move |choice| match choice {
                Hdr10PlusChoice::Drop => Message::VideoEdit(track, VideoEdit::Hdr10Plus(true)),
                Hdr10PlusChoice::File => Message::PickFile(track, HdrFilePurpose::Hdr10Plus),
                Hdr10PlusChoice::Measure => Message::VideoEdit(track, VideoEdit::MeasureHdr10Plus),
            },
        )
        .placeholder("none")
        .opens_dialog(|choice| *choice == Hdr10PlusChoice::File)
        .hint(Hdr10PlusChoice::hint);
        line = line.push(choice);
    }

    let mut body = column![header, super::labelled("Metadata", None, line)].spacing(8);
    if let Some(path) = set.file() {
        let (name, failure) = super::picked_file(path, files);
        body = body.push(super::indented(name)).extend(failure);
    }

    super::section(body, on)
}

/// The section of many tracks: a switch that drops the HDR10+ of those that
/// have it, and one that measures it for the others. `tracks` holds the set
/// of each track that the section is for. An edit names `track`, and is
/// about them all. `None` where there is nothing to switch
pub(super) fn view_of_many<'a>(
    track: TrackRef,
    tracks: &[(Facts, Option<Hdr10Plus>)],
    extract: Option<Element<'a, Message>>,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    let with = tracks.iter().filter(|(facts, _)| facts.present);
    let dropped: Vec<bool> = with.map(|(_, set)| *set == Some(Hdr10Plus::Drop)).collect();
    let without = tracks.iter();
    let without = without.filter(|(facts, _)| !facts.present && facts.measurable);
    let measured: Vec<bool> = without.map(|(_, set)| set.is_some()).collect();

    let line = |id, words, hint, set: Vec<bool>, edit: fn(bool) -> VideoEdit| {
        (!set.is_empty()).then(|| {
            let on = set.iter().all(|set| *set);
            let press = move |on| Message::VideoEdit(track, edit(on));
            let words = format!("{words} · {}", plural(set.len(), "track"));
            let words = widgets::hinted(text(words).size(theme::text::SMALL), hint);

            row![super::switch(focus, id, on, press), words]
                .spacing(8)
                .align_y(Center)
                .into()
        })
    };
    let lines = [
        line(
            DROP,
            "Drop",
            "Removes HDR10+",
            dropped,
            VideoEdit::DropAllHdr10Plus,
        ),
        line(
            MEASURE,
            "Measure where missing",
            "Measures HDR10+ from the picture (slow). Tracks that have it keep theirs",
            measured,
            VideoEdit::MeasureMissingHdr10Plus,
        ),
    ];
    let lines: Vec<Element<'a, Message>> = lines.into_iter().flatten().collect();
    if lines.is_empty() && extract.is_none() {
        return None;
    }

    let header = super::header_line(None, "HDR10+", true, String::new(), extract);

    Some(super::section(
        column![header].extend(lines).spacing(8),
        true,
    ))
}

/// The header's word for what the output does with the track's HDR10+
/// under `set`, the section's intent
pub(super) fn summary(set: Option<&Hdr10Plus>, facts: Facts) -> &'static str {
    match (set, facts.present) {
        (None | Some(Hdr10Plus::Drop), false) => "none",
        // an encode that cannot carry the track's own HDR10+ loses it
        (None, true) if !facts.carried => "dropped",
        (None, true) => "kept",
        (Some(Hdr10Plus::Drop), true) => "dropped",
        (Some(Hdr10Plus::File(_) | Hdr10Plus::Measured), true) => "replaced",
        (Some(Hdr10Plus::File(_) | Hdr10Plus::Measured), false) => "added",
    }
}
