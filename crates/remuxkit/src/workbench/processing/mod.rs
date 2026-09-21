use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, pick_list, row, space, text, toggler};
use iced::{Center, Fill};
use remuxkit_core::probe::{MediaInfo, TrackKind};
use remuxkit_core::spec::{
    DolbyVision, Hdr10Plus, Intents, Offer, RemuxSpec, TrackRef, TrackSelection, VideoIntents,
    class_offers, offers,
};

use super::Message;
use crate::files::Edits;
use crate::theme::{self, Element, Theme};
use crate::widgets::{hairline, mono};

mod dolby_vision;
mod hdr10plus;
mod sync;

use sync::Drafts;
#[cfg(test)]
pub(super) use sync::Shared;
pub use sync::SyncField;

/// What a video section's messages are built from
#[derive(Clone)]
pub(super) struct Video {
    track: TrackRef,
    intents: VideoIntents,
}

impl Video {
    /// The video intents of `track`
    fn of(track: TrackRef, intents: Option<&Intents>) -> Video {
        Video {
            track,
            intents: intents
                .and_then(Intents::video)
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// The Dolby Vision set, `None` while the section is off
    fn dolby_vision(&self) -> Option<&DolbyVision> {
        self.intents.dolby_vision.as_ref()
    }

    /// The HDR10+ set, `None` while the section is off
    fn hdr10plus(&self) -> Option<&Hdr10Plus> {
        self.intents.hdr10plus.as_ref()
    }

    /// The message that replaces the Dolby Vision set
    fn set_dolby_vision(&self, dolby_vision: Option<DolbyVision>) -> Message {
        self.message(VideoIntents {
            dolby_vision,
            ..self.intents.clone()
        })
    }

    /// The message that applies `edit` to the Dolby Vision set the
    /// section shows
    fn edit_dolby_vision(&self, edit: impl FnOnce(&mut DolbyVision)) -> Message {
        let mut dv = self.intents.dolby_vision.clone().unwrap_or_default();
        edit(&mut dv);
        self.set_dolby_vision(Some(dv))
    }

    /// The message that replaces the HDR10+ set
    fn set_hdr10plus(&self, hdr10plus: Option<Hdr10Plus>) -> Message {
        self.message(VideoIntents {
            hdr10plus,
            ..self.intents.clone()
        })
    }

    fn message(&self, intents: VideoIntents) -> Message {
        Message::Intents(self.track, Intents::Video(intents))
    }
}

/// What an edit in the PROCESSING pane reaches
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// One track, kept or not, from its row's gear
    Track(TrackRef),
    /// Every kept track of the class, from its section's gear
    Class(TrackKind),
}

impl Scope {
    /// The tracks an edit here reaches, in output order
    pub(super) fn tracks(self, spec: &RemuxSpec) -> Vec<TrackRef> {
        match self {
            Scope::Track(track) => vec![track],
            Scope::Class(kind) => kept(spec, kind),
        }
    }
}

impl From<TrackRef> for Scope {
    fn from(track: TrackRef) -> Scope {
        Scope::Track(track)
    }
}

/// The kept tracks of `kind`, in output order
fn kept(spec: &RemuxSpec, kind: TrackKind) -> Vec<TrackRef> {
    spec.tracks
        .iter()
        .filter(|t| t.kind == kind)
        .map(TrackSelection::track_ref)
        .collect()
}

/// Whether the section of `kind` gets a gear of its own: two kept tracks
/// or more, and a transform one edit can set on all of them
pub(super) fn class_wide(spec: &RemuxSpec, sources: &[MediaInfo], kind: TrackKind) -> bool {
    let kept = kept(spec, kind);
    kept.len() >= 2 && !class_offers(&kept, sources).is_empty()
}

/// The open PROCESSING pane: what it edits, and the text typed into its
/// fields, which the spec has no place for
#[derive(Debug)]
pub struct Pane {
    pub(super) scope: Scope,
    pub(super) drafts: Drafts,
}

impl Pane {
    pub(super) fn new(scope: Scope) -> Pane {
        Pane {
            scope,
            drafts: Drafts::default(),
        }
    }
}

/// The right pane while a track or a class is being edited: `‹ back · #0
/// VIDEO · PROCESSING` or `‹ back · all SUBTITLES · PROCESSING`, then
/// every transform it is offered, in one frame
pub fn processing<'a>(
    pane: &Pane,
    sources: &'a [MediaInfo],
    edits: &'a Edits,
) -> Element<'a, Message> {
    let spec = &edits.spec;
    let tracks = pane.scope.tracks(spec);
    let (subject, name, kind, offered) = match pane.scope {
        Scope::Track(track) => {
            let kind = (spec.tracks.iter().chain(&edits.parked))
                .find(|t| t.track_ref() == track)
                .map(|t| t.kind);
            let name = kind.map_or_else(|| "TRACK".to_owned(), |k| k.to_string().to_uppercase());
            let offered = (sources.get(track.source))
                .map(|probe| offers(track, probe))
                .unwrap_or_default();
            (format!("#{track}"), name, kind, offered)
        }
        Scope::Class(kind) => {
            let name = class_name(kind).to_owned();
            (
                "all".to_owned(),
                name,
                Some(kind),
                class_offers(&tracks, sources),
            )
        }
    };
    let heading = row![
        back(),
        dot(),
        mono(subject)
            .size(theme::text::SMALL)
            .style(theme::text::color(|t| t.accent)),
        label(name).style(theme::text::class(kind)),
        dot(),
        label("PROCESSING".to_owned()).style(theme::text::dim),
    ]
    .spacing(6)
    .align_y(Center);

    let mut sections: Vec<Element<'_, Message>> = offered
        .into_iter()
        .filter(drawable)
        .filter_map(|offer| widget(pane, offer, spec, &tracks))
        .flat_map(|widget| [widget, hairline(|t| t.border)])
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

/// Whether the pane draws the offer yet: a section still needs the
/// track's own metadata to work on
// TODO: the source picker and the metadata file pickers draw the rest
pub(in crate::workbench) fn drawable(offer: &Offer) -> bool {
    match offer {
        Offer::DolbyVision { targets, .. } => !targets.is_empty(),
        Offer::Hdr10Plus { present } => *present,
        Offer::AudioEncode { .. } | Offer::TrackSync { .. } => true,
    }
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

/// A class as its section names it
fn class_name(kind: TrackKind) -> &'static str {
    match kind {
        TrackKind::Video => "VIDEO",
        TrackKind::Audio => "AUDIO",
        TrackKind::Subtitle => "SUBTITLES",
    }
}

/// Each transform draws its own widget, with whatever it needs inside.
/// Only a class-wide one is offered to a class; the rest need their track
fn widget<'a>(
    pane: &Pane,
    offer: Offer,
    spec: &RemuxSpec,
    tracks: &[TrackRef],
) -> Option<Element<'a, Message>> {
    let track = match pane.scope {
        Scope::Track(track) => Some(track),
        Scope::Class(_) => None,
    };
    let intents = track.and_then(|track| spec.transform(track));
    Some(match offer {
        Offer::DolbyVision {
            from,
            enhancement,
            targets,
            // TODO: the source picker draws it, with the file dialog
            generate: _,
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
            dolby_vision::view(track?, facts, intents)
        }
        // TODO: the picker and the file follow the offer's `present`
        Offer::Hdr10Plus { .. } => hdr10plus::view(track?, intents),
        // the pane has no encode section yet
        Offer::AudioEncode { .. } => return None,
        Offer::TrackSync { kind } => {
            let syncs: Vec<_> = (tracks.iter())
                .map(|&track| spec.transform(track).and_then(Intents::sync))
                .collect();
            sync::view(pane.scope, kind, &syncs, &pane.drafts)
        }
    })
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
