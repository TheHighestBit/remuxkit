//! The pane of the tracks that many files have

use iced::Center;
use iced::widget::{column, row};
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::{AudioTrack, TrackKind, VideoTrack};
use remuxkit_core::spec::{Intents, Offer, TrackRef, offers};

use super::{
    LineField, PickFacts, ShownLine, alike, back, class_name, decode_on_picker, dot, encode,
    encode_on_picker, label, panel, picked_device, section, video_encode,
};
use crate::files::{Edits, LineStanding, LineTrial};
use crate::focus::{Area as FocusArea, Focus};
use crate::theme::{self, Element};
use crate::workbench::Message;

/// The track of one of the files
#[derive(Clone, Copy)]
pub struct ManyTrack<'a> {
    pub track: TrackRef,
    pub context: &'a PlanContext,
    pub edits: &'a Edits,
    /// The trial of the file's lines of parameters
    pub line_trial: Option<&'a LineTrial>,
}

impl<'a> ManyTrack<'a> {
    fn intents(&self) -> Option<&'a Intents> {
        self.edits.spec.transform(self.track)
    }

    fn audio(&self) -> Option<&'a AudioTrack> {
        let source = self.context.sources.get(self.track.source)?;

        source.audio(self.track.id)
    }

    fn video(&self) -> Option<&'a VideoTrack> {
        let source = self.context.sources.get(self.track.source)?;

        source.video(self.track.id)
    }
}

/// Whether `track` is offered a video encode
pub fn takes_encode(track: TrackRef, context: &PlanContext) -> bool {
    let source = context.sources.get(track.source);
    let offered = source.map_or_else(Vec::new, |source| offers(track, source));

    offered
        .iter()
        .any(|offer| matches!(offer, Offer::VideoEncode { .. }))
}

/// `‹ Back · AUDIO · PROCESSING`, `about` under it, and the transforms that
/// each of `tracks`, tracks of `kind`, is offered. A message names the first
/// of the tracks, and is about them all. `line` is the field of the line of
/// parameters that the encodes of video tracks share. The pane of video
/// tracks ends with what every job decodes on and encodes on
pub fn processing_of_many<'a>(
    kind: TrackKind,
    about: Element<'a, Message>,
    tracks: &[ManyTrack<'_>],
    line: Option<&'a LineField>,
    picks: PickFacts<'_>,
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
        .extend(video_sections(tracks, line, picks, focus))
        .spacing(12)
        .into()
}

/// The encode of `tracks`, and what every job decodes on and encodes on.
/// Empty unless they are video tracks
fn video_sections<'a>(
    tracks: &[ManyTrack<'_>],
    line: Option<&'a LineField>,
    picks: PickFacts<'_>,
    focus: &Focus,
) -> Vec<Element<'a, Message>> {
    let PickFacts {
        decode_on,
        encode_on,
        saved_sets,
    } = picks;
    let encoded: Option<Vec<video_encode::Encoded<'_>>> = (tracks.iter())
        .map(|of| Some((of.video()?, of.intents().and_then(Intents::video_encode))))
        .collect();
    let Some((encoded, first)) = encoded.zip(tracks.first()) else {
        return Vec::new();
    };

    let encodes: Vec<_> = encoded.iter().map(|(_, encode)| encode.as_ref()).collect();
    let encoder = alike(encodes.iter().map(|encode| Some(encode.as_ref()?.encoder)));
    let device = encoder
        .flatten()
        .and_then(|encoder| picked_device(encode_on, encoder));
    let expert = line.map(|field| video_encode::ExpertFacts {
        line: ShownLine {
            field,
            standing: standing_of_all(field, tracks),
        },
        saved_sets,
        has_page: false,
    });
    let encode = video_encode::view(first.track, &encoded, device, Vec::new(), expert, focus);
    let pickers = column![
        decode_on_picker(focus, FocusArea::Right, decode_on),
        encode_on_picker(focus, first.track, &encodes, encode_on),
    ]
    .spacing(8);

    vec![panel(encode), panel(section(pickers, true))]
}

/// How the line in `field` stands with the files that have it: as in the
/// one that it stands worst with
fn standing_of_all(field: &LineField, tracks: &[ManyTrack<'_>]) -> LineStanding {
    let standings = (tracks.iter()).map(|of| field.standing(of.track, of.line_trial));
    let worst = |standing: &LineStanding| match standing {
        LineStanding::Quiet => 0,
        LineStanding::Noted(_) => 1,
        LineStanding::Trying => 2,
        LineStanding::Refused(_) | LineStanding::RefusedByEncoder(_) => 3,
    };

    standings.max_by_key(worst).unwrap_or(LineStanding::Quiet)
}
