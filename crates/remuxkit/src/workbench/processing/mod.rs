use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, pick_list, row, space, text, toggler};
use iced::{Center, Fill};
use remuxkit_core::probe::RpuInfo;
use remuxkit_core::probe::{MediaInfo, TrackKind};
use remuxkit_core::spec::{
    ActiveArea, CmVersion, DolbyVision, DvTarget, Hdr10Plus, Intents, Offer, RemuxSpec, TrackRef,
    TrackSelection, VideoIntents, class_offers, offers,
};

use super::Message;
use crate::files::Edits;
use crate::theme::{self, Element, Theme};
use crate::widgets::{hairline, mono};

mod dolby_vision;
mod hdr10plus;
mod sync;

pub use dolby_vision::Area;
use sync::Drafts;
#[cfg(test)]
pub(super) use sync::Shared;
pub use sync::SyncField;

/// One control of a video section
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEdit {
    /// The Dolby Vision switch
    DolbyVision(bool),
    Target(DvTarget),
    /// The active area picker
    Area(Area),
    /// One field of the active area
    Offset(Side, u16),
    /// The L6 button
    Level6(bool),
    /// One field of L6
    Luminance(Luminance, u16),
    /// The CM v2.9 button
    CmVersion(bool),
    /// The HDR10+ switch
    Hdr10Plus(bool),
}

/// The side of the frame an offset holds back
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

/// One of L6's four values
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Luminance {
    /// The mastering display's peak
    Max,
    /// Its floor
    Min,
    /// MaxCLL
    Cll,
    /// MaxFALL
    Fall,
}

/// The track's intents with `edit` applied to `current`
pub(super) fn edited(
    current: Option<&Intents>,
    track: TrackRef,
    probe: &MediaInfo,
    edit: VideoEdit,
) -> Intents {
    let mut video = current
        .and_then(Intents::video)
        .cloned()
        .unwrap_or_default();
    let rpu = probe.video(track.id).and_then(|v| v.rpu);

    match edit {
        // the switch starts the conversion at the first target that is
        // not `Removed`. `Keep` is last, so a track with no conversion
        // to offer starts there
        VideoEdit::DolbyVision(on) => {
            video.dolby_vision = on.then(|| DolbyVision {
                target: first_target(track, probe),
                ..DolbyVision::default()
            });
        }
        VideoEdit::Hdr10Plus(on) => video.hdr10plus = on.then_some(Hdr10Plus::Drop),
        // `Removed` drops the RPU, so the edits go with it
        VideoEdit::Target(target) => with_dolby_vision(&mut video, |dv| {
            dv.target = target;
            if target == DvTarget::Removed {
                (dv.active_area, dv.level6, dv.cm_version) = (None, None, None);
            }
        }),
        VideoEdit::Area(area) => with_dolby_vision(&mut video, |dv| {
            dv.active_area = match area {
                Area::Keep => None,
                Area::Crop => Some(ActiveArea::Crop),
                // the offsets start at the track's own
                Area::Offsets => Some(offsets(area_of(dv, rpu))),
            };
        }),
        VideoEdit::Offset(side, value) => with_dolby_vision(&mut video, |dv| {
            let mut all = area_of(dv, rpu);
            all[side as usize] = value;
            dv.active_area = Some(offsets(all));
        }),
        // the L6 button starts at the track's own values
        VideoEdit::Level6(on) => with_dolby_vision(&mut video, |dv| {
            dv.level6 = on.then(|| rpu.and_then(|rpu| rpu.level6).unwrap_or_default());
        }),
        VideoEdit::Luminance(field, value) => with_dolby_vision(&mut video, |dv| {
            let mut l6 = dv.level6.unwrap_or_default();
            *match field {
                Luminance::Max => &mut l6.max_display_mastering_luminance,
                Luminance::Min => &mut l6.min_display_mastering_luminance,
                Luminance::Cll => &mut l6.max_content_light_level,
                Luminance::Fall => &mut l6.max_frame_average_light_level,
            } = value;
            dv.level6 = Some(l6);
        }),
        VideoEdit::CmVersion(on) => {
            with_dolby_vision(&mut video, |dv| {
                dv.cm_version = on.then_some(CmVersion::V29)
            });
        }
    }

    Intents::Video(video)
}

/// Apply `edit` to the Dolby Vision set. A section that is off has none,
/// and its controls are not drawn
fn with_dolby_vision(video: &mut VideoIntents, edit: impl FnOnce(&mut DolbyVision)) {
    if let Some(dv) = video.dolby_vision.as_mut() {
        edit(dv);
    }
}

/// The first target the track offers that is not `Removed`
fn first_target(track: TrackRef, probe: &MediaInfo) -> DvTarget {
    offers(track, probe)
        .into_iter()
        .find_map(|offer| match offer {
            Offer::DolbyVision { targets, .. } => targets
                .into_iter()
                .find(|target| *target != DvTarget::Removed),
            _ => None,
        })
        .unwrap_or_default()
}

/// The offsets an edit starts from: the set's own, else the RPU's, else
/// zeros
fn area_of(dv: &DolbyVision, rpu: Option<RpuInfo>) -> [u16; 4] {
    match dv.active_area {
        Some(area) => area.offsets(),
        None => rpu.and_then(|rpu| rpu.active_area).unwrap_or_default(),
    }
}

fn offsets([left, right, top, bottom]: [u16; 4]) -> ActiveArea {
    ActiveArea::Offsets {
        left,
        right,
        top,
        bottom,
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

#[cfg(test)]
mod tests {
    use super::*;
    use remuxkit_core::probe::{Level6, Track};
    use remuxkit_core::spec::{DolbyVision, VideoIntents};
    use remuxkit_core::testing::{dolby_vision_7, info};

    /// A Matroska file holding the profile 7 FEL track
    fn probe() -> MediaInfo {
        let mut probe = info(vec![dolby_vision_7(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        probe
    }

    fn track() -> TrackRef {
        TrackRef::input(0)
    }

    /// The video set `edit` leaves behind, starting from `current`
    fn apply(current: Option<VideoIntents>, edit: VideoEdit) -> VideoIntents {
        let current = current.map(Intents::Video);
        match edited(current.as_ref(), track(), &probe(), edit) {
            Intents::Video(video) => video,
            other => panic!("a video track keeps its kind: {other:?}"),
        }
    }

    /// The Dolby Vision set `edits` leave behind, from the switch on
    fn dolby_vision(edits: &[VideoEdit]) -> DolbyVision {
        let mut video = apply(None, VideoEdit::DolbyVision(true));
        for edit in edits {
            video = apply(Some(video), *edit);
        }
        video.dolby_vision.expect("the section is on")
    }

    #[test]
    fn the_switch_starts_at_the_first_target_the_track_offers() {
        let on = dolby_vision(&[]);
        assert_eq!(on.target, DvTarget::Profile81);
        assert!(!on.has_edit(), "the edits start empty");

        let off = apply(
            Some(apply(None, VideoEdit::DolbyVision(true))),
            VideoEdit::DolbyVision(false),
        );
        assert_eq!(off.dolby_vision, None);
        assert!(
            Intents::Video(off).is_empty(),
            "an empty set takes the entry out"
        );
    }

    #[test]
    fn a_track_with_no_conversion_to_offer_starts_at_keep() {
        let mut probe = probe();
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        let rpu = video.rpu.as_mut().unwrap();
        (rpu.profile, rpu.enhancement, rpu.mapped) = (8, None, false);

        let Intents::Video(set) = edited(None, track(), &probe, VideoEdit::DolbyVision(true))
        else {
            unreachable!()
        };
        assert_eq!(set.dolby_vision.unwrap().target, DvTarget::Keep);
    }

    #[test]
    fn none_takes_the_edits_with_it() {
        let edits = [
            VideoEdit::Area(Area::Crop),
            VideoEdit::CmVersion(true),
            VideoEdit::Level6(true),
        ];
        let kept = dolby_vision(&[&edits[..], &[VideoEdit::Target(DvTarget::Mel)]].concat());
        assert_eq!(kept.target, DvTarget::Mel);
        assert!(kept.has_edit(), "another target keeps them");

        let removed = dolby_vision(&[&edits[..], &[VideoEdit::Target(DvTarget::Removed)]].concat());
        assert_eq!(removed.target, DvTarget::Removed);
        assert!(!removed.has_edit());
    }

    #[test]
    fn an_edit_starts_from_the_values_the_track_has() {
        // the fixture's RPU: the offsets of its L5, the values of its L6
        let area = dolby_vision(&[VideoEdit::Area(Area::Offsets)]);
        assert_eq!(area.active_area.unwrap().offsets(), [0, 0, 280, 280]);
        let moved = dolby_vision(&[
            VideoEdit::Area(Area::Offsets),
            VideoEdit::Offset(Side::Top, 40),
        ]);
        assert_eq!(moved.active_area.unwrap().offsets(), [0, 0, 40, 280]);
        // a field typed before the picker was touched still starts there
        let typed = dolby_vision(&[VideoEdit::Offset(Side::Left, 8)]);
        assert_eq!(typed.active_area.unwrap().offsets(), [8, 0, 280, 280]);
        assert_eq!(
            dolby_vision(&[VideoEdit::Area(Area::Crop)]).active_area,
            Some(ActiveArea::Crop)
        );

        let l6 = dolby_vision(&[VideoEdit::Level6(true)]).level6.unwrap();
        assert_eq!(
            l6,
            Level6 {
                max_display_mastering_luminance: 4000,
                min_display_mastering_luminance: 50,
                max_content_light_level: 5183,
                max_frame_average_light_level: 1180,
            }
        );
        let cll = dolby_vision(&[
            VideoEdit::Level6(true),
            VideoEdit::Luminance(Luminance::Cll, 900),
        ]);
        assert_eq!(cll.level6.unwrap().max_content_light_level, 900);
        assert_eq!(dolby_vision(&[VideoEdit::Level6(false)]).level6, None);
    }

    #[test]
    fn each_switch_leaves_the_other_sections_field_alone() {
        let dv = apply(None, VideoEdit::DolbyVision(true));
        let both = apply(Some(dv.clone()), VideoEdit::Hdr10Plus(true));
        assert_eq!(both.dolby_vision, dv.dolby_vision);
        assert_eq!(both.hdr10plus, Some(Hdr10Plus::Drop));

        let plus = apply(Some(both), VideoEdit::DolbyVision(false));
        assert_eq!(
            (plus.dolby_vision, plus.hdr10plus),
            (None, Some(Hdr10Plus::Drop))
        );
    }

    #[test]
    fn a_section_that_is_off_takes_no_edit() {
        let off = apply(None, VideoEdit::Target(DvTarget::Mel));
        assert_eq!(off, VideoIntents::default(), "no set to edit");
    }
}
