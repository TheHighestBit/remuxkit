use iced::Center;
use iced::widget::{Id, column, row, text};
use remuxkit_core::spec::{Hdr10Plus, HdrMetadataFiles, Intents, TrackRef};

use super::{HdrFilePurpose, MIXED, VideoEdit, alike};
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
        // a drop on a track without HDR10+ shows no choice
        let chosen = Some(choice_of(&set)).filter(|chosen| choices.contains(chosen));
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

/// What the switch of the section sets on `tracks`: a drop where they all
/// have HDR10+, and a measurement where none has. `None` where only some
/// have it. The section then has a switch for each
pub(super) fn first_edit(tracks: &[Facts]) -> Option<VideoEdit> {
    match alike(tracks.iter().map(|facts| facts.present))? {
        true => Some(VideoEdit::DropAllHdr10Plus(true)),
        false => Some(VideoEdit::MeasureMissingHdr10Plus(true)),
    }
}

/// The section of many tracks, as that of a single one. A file is picked for
/// each track by itself, so that is not offered. `tracks` holds the set of
/// each track that has HDR10+ or can be measured. Where only some have it, a
/// switch drops theirs and another measures it for the others. An edit names
/// `track`, and is about them all. `on` says that the switch was turned on,
/// which no track tells while nothing is set
pub(super) fn view_of_many<'a>(
    track: TrackRef,
    tracks: &[(Facts, Option<Hdr10Plus>)],
    on: bool,
    extract: Option<Element<'a, Message>>,
    focus: &Focus,
) -> Option<Element<'a, Message>> {
    if tracks.is_empty() && extract.is_none() {
        return None;
    }
    let edit = move |edit| Message::VideoEdit(track, edit);
    let on = on || tracks.iter().any(|(_, set)| set.is_some());
    let summaries = tracks
        .iter()
        .map(|(facts, set)| summary(set.as_ref(), *facts));
    let summary = match tracks {
        [] => "",
        _ => alike(summaries).unwrap_or(MIXED),
    };
    let header = super::header(
        focus,
        SWITCH,
        "HDR10+",
        on,
        move |on| edit(VideoEdit::Hdr10Plus(on)),
        summary.to_owned(),
        extract,
    );
    if !on {
        return Some(super::section(header, false));
    }

    let body = column![header].spacing(8);
    let facts: Vec<Facts> = tracks.iter().map(|(facts, _)| *facts).collect();
    if first_edit(&facts).is_none() {
        return Some(super::section(
            body.extend(switches_of_some(track, tracks, focus)),
            true,
        ));
    }

    let all = |has: fn(&Facts) -> bool| facts.iter().all(has);
    let choices = [
        (Hdr10PlusChoice::Drop, all(|facts| facts.present)),
        (Hdr10PlusChoice::Measure, all(|facts| facts.measurable)),
    ];
    let choices = choices.into_iter().filter(|(_, offered)| *offered);
    let chosen = tracks.iter().map(|(_, set)| set.as_ref().map(choice_of));
    let choice = super::picker(
        focus,
        METADATA,
        choices.map(|(choice, _)| choice).collect(),
        alike(chosen).flatten(),
        move |choice| match choice {
            Hdr10PlusChoice::Drop => edit(VideoEdit::DropAllHdr10Plus(true)),
            Hdr10PlusChoice::File | Hdr10PlusChoice::Measure => edit(VideoEdit::MeasureHdr10Plus),
        },
    )
    .placeholder(MIXED)
    .hint(Hdr10PlusChoice::hint);

    Some(super::section(
        body.push(super::labelled("Metadata", None, choice)),
        true,
    ))
}

/// A switch that drops the HDR10+ of those of `tracks` that have it, and one
/// that measures it for the others
fn switches_of_some<'a>(
    track: TrackRef,
    tracks: &[(Facts, Option<Hdr10Plus>)],
    focus: &Focus,
) -> impl Iterator<Item = Element<'a, Message>> {
    let line = |id, words, hint, present: bool, edit: fn(bool) -> VideoEdit| {
        let of = tracks.iter().filter(|(facts, _)| facts.present == present);
        let set: Vec<bool> = of.map(|(_, set)| set.is_some()).collect();
        let on = set.iter().all(|set| *set);
        let press = move |on| Message::VideoEdit(track, edit(on));
        let words = format!("{words} · {}", plural(set.len(), "track"));
        let words = widgets::hinted(text(words).size(theme::text::SMALL), hint);

        row![super::switch(focus, id, on, press), words]
            .spacing(8)
            .align_y(Center)
            .into()
    };

    [
        line(
            DROP,
            "Drop",
            "Removes HDR10+",
            true,
            VideoEdit::DropAllHdr10Plus,
        ),
        line(
            MEASURE,
            "Measure where missing",
            "Measures HDR10+ from the picture (slow). Tracks that have it keep theirs",
            false,
            VideoEdit::MeasureMissingHdr10Plus,
        ),
    ]
    .into_iter()
}

/// The choice of the picker that `set` is
fn choice_of(set: &Hdr10Plus) -> Hdr10PlusChoice {
    match set {
        Hdr10Plus::Drop => Hdr10PlusChoice::Drop,
        Hdr10Plus::File(_) => Hdr10PlusChoice::File,
        Hdr10Plus::Measured => Hdr10PlusChoice::Measure,
    }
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
