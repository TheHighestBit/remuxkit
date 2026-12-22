//! The pane of a track that each of many files has

use iced::Center;
use iced::widget::{column, row};
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::{AudioTrack, TrackKind};
use remuxkit_core::spec::{Intents, TrackRef};

use super::{back, class_name, dot, encode, label, panel};
use crate::files::Edits;
use crate::focus::Focus;
use crate::theme::{self, Element};
use crate::workbench::Message;

/// The track of one of the files
#[derive(Clone, Copy)]
pub struct ManyTrack<'a> {
    pub track: TrackRef,
    pub context: &'a PlanContext,
    pub edits: &'a Edits,
}

impl<'a> ManyTrack<'a> {
    fn intents(&self) -> Option<&'a Intents> {
        self.edits.spec.transform(self.track)
    }

    fn audio(&self) -> Option<&'a AudioTrack> {
        let source = self.context.sources.get(self.track.source)?;

        source.audio(self.track.id)
    }
}

/// `‹ Back · AUDIO · PROCESSING`, `about` under it, and the transforms that
/// each of `tracks`, tracks of `kind`, is offered. A message names the first
/// of the tracks, and is about them all
pub fn processing_of_many<'a>(
    kind: TrackKind,
    about: Element<'a, Message>,
    tracks: &[ManyTrack<'_>],
    focus: &Focus,
) -> Element<'a, Message> {
    let heading = row![
        back(focus),
        dot(),
        label(class_name(kind).to_owned()).style(theme::text::class(Some(kind))),
        dot(),
        label("PROCESSING".to_owned()).style(theme::text::dim),
    ]
    .spacing(6)
    .align_y(Center);

    let audio: Option<Vec<encode::Encoded<'_>>> = (tracks.iter())
        .map(|of| Some((of.audio()?, of.intents().and_then(Intents::audio_encode))))
        .collect();
    let encode = audio
        .zip(tracks.first())
        .map(|(audio, first)| encode::view(first.track, &audio, focus));

    column![heading, about]
        .extend(encode.map(panel))
        .spacing(12)
        .into()
}
