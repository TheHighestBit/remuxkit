use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, pick_list, row, space, text, toggler};
use iced::{Center, Fill};
use remuxkit_core::probe::MediaInfo;
use remuxkit_core::spec::{Intents, Offer, TrackRef, offers};

use super::Message;
use crate::files::Edits;
use crate::theme::{self, Element, Theme};
use crate::widgets::{hairline, mono};

mod dolby_vision;
mod hdr10plus;
mod sync;

use sync::Drafts;
pub use sync::SyncField;

/// The open PROCESSING pane: its track, and the text typed into its
/// fields, which the spec has no place for
#[derive(Debug)]
pub struct Pane {
    pub(super) track: TrackRef,
    pub(super) drafts: Drafts,
}

impl Pane {
    pub(super) fn new(track: TrackRef) -> Pane {
        Pane {
            track,
            drafts: Drafts::default(),
        }
    }
}

/// The right pane while a track is being edited: `‹ back · #0 VIDEO ·
/// PROCESSING`, then every transform the probe offers in one frame
pub fn processing<'a>(
    pane: &Pane,
    sources: &'a [MediaInfo],
    edits: &'a Edits,
) -> Element<'a, Message> {
    let track = pane.track;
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
    let mut sections: Vec<Element<'_, Message>> = sources
        .get(track.source)
        .map(|probe| offers(track, probe))
        .unwrap_or_default()
        .into_iter()
        .flat_map(|offer| {
            [
                widget(track, offer, intents, &pane.drafts),
                hairline(|t| t.border),
            ]
        })
        .collect();
    sections.pop();

    column![
        heading,
        container(column(sections))
            .padding(1)
            .style(theme::container::panel),
    ]
    .spacing(12)
    .into()
}

/// A transform's first line: its switch, its name and its summary
fn header<'a>(
    name: &'static str,
    on: bool,
    toggle: impl Fn(bool) -> Message + 'a,
    summary: String,
) -> Element<'a, Message> {
    row![
        toggler(on)
            .on_toggle(toggle)
            .size(14)
            .style(theme::toggler::switch),
        text(name)
            .font(theme::font::UI_SEMIBOLD)
            .style(theme::text::name(on)),
        space().width(Fill),
        mono(summary)
            .size(theme::text::SMALL)
            .style(theme::text::lit(on)),
    ]
    .spacing(8)
    .align_y(Center)
    .into()
}

fn section<'a>(body: impl Into<Element<'a, Message>>, on: bool) -> Element<'a, Message> {
    container(body)
        .width(Fill)
        .padding([10, 12])
        .style(theme::container::transform(on))
        .into()
}

/// A picker that shares its line with the rest
fn picker<'a, T>(
    list: pick_list::PickList<'a, T, Vec<T>, T, Message, Theme>,
) -> Element<'a, Message>
where
    T: ToString + PartialEq + Clone + 'a,
{
    list.width(Fill)
        .font(theme::font::MONO)
        .text_size(theme::text::MONO)
        .padding([4, 8])
        .handle(pick_list::Handle::Static(pick_list::Icon {
            font: theme::font::ICON,
            code_point: theme::icon::CHEVRON,
            size: Some(9.into()),
            line_height: text::LineHeight::default(),
            shaping: text::Shaping::Basic,
        }))
        .style(theme::pick_list::field)
        .into()
}

/// Each transform draws its own widget, with whatever it needs inside.
fn widget<'a>(
    track: TrackRef,
    offer: Offer,
    intents: Option<&Intents>,
    drafts: &Drafts,
) -> Element<'a, Message> {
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
        Offer::TrackSync { kind } => sync::view(track, kind, intents, drafts),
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
