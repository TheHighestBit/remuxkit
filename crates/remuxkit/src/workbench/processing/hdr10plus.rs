use remuxkit_core::spec::{Intents, TrackRef};

use super::VideoEdit;
use crate::theme::Element;
use crate::workbench::Message;

/// The HDR10+ section: a switch that drops the metadata
pub(super) fn view<'a>(track: TrackRef, intents: Option<&Intents>) -> Element<'a, Message> {
    let on = intents
        .and_then(Intents::video)
        .is_some_and(|video| video.hdr10plus.is_some());
    let header = super::header(
        "HDR10+",
        on,
        move |on| Message::VideoEdit(track, VideoEdit::Hdr10Plus(on)),
        if on { "dropped" } else { "kept" }.to_owned(),
    );

    super::section(header, on)
}
