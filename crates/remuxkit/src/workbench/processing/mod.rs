use iced::Center;
use iced::widget::text::Wrapping;
use iced::widget::{button, column, row, text};
use remuxkit_core::probe::MediaInfo;
use remuxkit_core::spec::{Intents, Offer, TrackRef, offers};

use super::Message;
use crate::files::Edits;
use crate::theme::{self, Element, Theme};
use crate::widgets::mono;

mod dolby_vision;
mod hdr10plus;

/// The right pane while a track is being edited: `‹ back · #0 VIDEO ·
/// PROCESSING`, then the widget of every transform the probe offers,
/// one under the other
pub fn processing<'a>(
    track: TrackRef,
    sources: &'a [MediaInfo],
    edits: &'a Edits,
) -> Element<'a, Message> {
    let kind = edits
        .spec
        .tracks
        .iter()
        .chain(&edits.parked)
        .find(|t| t.track_ref() == track)
        .map(|t| t.kind);
    let heading = row![
        back(),
        dot(),
        mono(format!("#{track}"))
            .size(theme::text::SMALL)
            .style(theme::text::color(|t| t.accent)),
        label(kind.map_or_else(|| "TRACK".to_owned(), |k| k.to_string().to_uppercase()))
            .style(theme::text::class(kind)),
        dot(),
        label("PROCESSING".to_owned()).style(theme::text::dim),
    ]
    .spacing(6)
    .align_y(Center);

    let intents = edits.spec.transform(track);
    let widgets = sources
        .get(track.source)
        .map(|probe| offers(track, probe))
        .unwrap_or_default()
        .into_iter()
        .map(|offer| widget(track, offer, intents));

    column![heading, column(widgets).spacing(8)]
        .spacing(12)
        .into()
}

/// Each transform draws its own widget, with whatever it needs inside.
fn widget<'a>(track: TrackRef, offer: Offer, intents: Option<&Intents>) -> Element<'a, Message> {
    match offer {
        Offer::DolbyVision {
            from,
            enhancement,
            targets,
            active_area,
            level6,
            cm_v40,
        } => {
            let facts = dolby_vision::Facts {
                from,
                enhancement,
                targets,
                active_area,
                level6,
                cm_v40,
            };
            dolby_vision::view(track, facts, intents)
        }
        Offer::Hdr10Plus => hdr10plus::view(track, intents),
    }
}

/// `‹ back`, to the job the pane shows otherwise
fn back<'a>() -> Element<'a, Message> {
    button(
        row![
            theme::icon::glyph(theme::icon::CHEVRON_LEFT).size(theme::text::SMALL),
            text("back").size(theme::text::SMALL),
        ]
        .spacing(2)
        .align_y(Center),
    )
    .on_press(Message::Processing(None))
    .padding([2, 4])
    .style(theme::button::link)
    .into()
}

/// A heading word, in the right pane's small semibold
fn label<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::None)
}

fn dot<'a>() -> text::Text<'a, Theme> {
    text("·").size(theme::text::SMALL).style(theme::text::dim)
}
