use iced::widget::{button, column, pick_list, row, space, text};
use iced::{Center, Fill};
use remuxkit_core::spec::{Hdr10Plus, HdrMetadataFiles, Intents, TrackRef};

use super::{HdrFilePurpose, VideoEdit};
use crate::theme::{self, Element};
use crate::workbench::Message;

/// What the picker offers on a track whose frames carry the metadata
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hdr10PlusChoice {
    Drop,
    File,
}

impl Hdr10PlusChoice {
    const ALL: [Hdr10PlusChoice; 2] = [Hdr10PlusChoice::Drop, Hdr10PlusChoice::File];
}

/// The picker has no label beside it, so each choice names the metadata.
/// `file…` opens a file dialog
impl std::fmt::Display for Hdr10PlusChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Hdr10PlusChoice::Drop => "HDR10+ · drop",
            Hdr10PlusChoice::File => "HDR10+ · file…",
        })
    }
}

/// The HDR10+ section: the switch, what the output carries, and the
/// extraction. While on, the metadata is dropped or taken from a file. A
/// track whose frames carry none can only take a file, so its switch
/// opens the dialog
pub(super) fn view<'a>(
    track: TrackRef,
    present: bool,
    intents: Option<&Intents>,
    files: &HdrMetadataFiles,
    extract: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let set = intents
        .and_then(Intents::video)
        .and_then(|video| video.hdr10plus.clone());
    let on = set.is_some();
    let pick = Message::PickFile(track, HdrFilePurpose::Hdr10Plus);
    let summary = match (&set, present) {
        (None, true) => "kept",
        (None, false) => "none",
        (Some(Hdr10Plus::Drop), _) => "dropped",
        (Some(Hdr10Plus::File(_)), true) => "replaced",
        (Some(Hdr10Plus::File(_)), false) => "added",
    };
    let header = super::header(
        "HDR10+",
        on,
        {
            let pick = pick.clone();
            move |on| {
                if on && !present {
                    pick.clone()
                } else {
                    Message::VideoEdit(track, VideoEdit::Hdr10Plus(on))
                }
            }
        },
        summary.to_owned(),
        extract,
    );
    let Some(set) = set else {
        return super::section(header, on);
    };

    let mut line = row![].spacing(8).align_y(Center);
    if present {
        let chosen = match set {
            Hdr10Plus::Drop => Hdr10PlusChoice::Drop,
            Hdr10Plus::File(_) => Hdr10PlusChoice::File,
        };
        let choice =
            pick_list(
                Hdr10PlusChoice::ALL.to_vec(),
                Some(chosen),
                move |choice| match choice {
                    Hdr10PlusChoice::Drop => Message::VideoEdit(track, VideoEdit::Hdr10Plus(true)),
                    Hdr10PlusChoice::File => Message::PickFile(track, HdrFilePurpose::Hdr10Plus),
                },
            );
        line = line.push(super::picker(choice));
    }
    let mut failure = None;
    if let Some(path) = set.file() {
        let (name, failed) = super::picked_file(path, files);
        line = line.push(name);
        failure = failed;
    }
    // without a picker, `Choose…` picks another file
    if !present {
        let choose = button(text("Choose…").size(theme::text::SMALL))
            .on_press(pick)
            .padding([2, 7])
            .style(theme::button::secondary);
        line = line.push(space().width(Fill)).push(choose);
    }

    super::section(column![header, line].extend(failure).spacing(8), on)
}
