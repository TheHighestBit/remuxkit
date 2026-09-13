use iced::widget::{button, column, pick_list, row, space, text, text_input};
use iced::{Center, Fill, Right};
use remuxkit_core::changes::{area, enhancement, level6, profile};
use remuxkit_core::probe::{DvProfile, Enhancement};
use remuxkit_core::spec::{
    ActiveArea, CmVersion, DolbyVision, DvTarget, Intents, Level6, TrackRef, VideoIntents,
};

use crate::theme::{self, Element};
use crate::widgets::mono;
use crate::workbench::Message;

/// What the offer says of the track
pub(super) struct Facts {
    pub from: DvProfile,
    pub enhancement: Option<Enhancement>,
    /// `Keep` last
    pub targets: Vec<DvTarget>,
    pub active_area: Option<[u16; 4]>,
    pub level6: Option<Level6>,
    pub cm_v40: bool,
}

/// The active area choice the picker shows
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Area {
    Keep,
    Crop,
    Offsets,
}

impl Area {
    const ALL: [Area; 3] = [Area::Keep, Area::Crop, Area::Offsets];

    fn of(active_area: Option<ActiveArea>) -> Area {
        match active_area {
            None => Area::Keep,
            Some(ActiveArea::Crop) => Area::Crop,
            Some(ActiveArea::Offsets { .. }) => Area::Offsets,
        }
    }
}

/// The picker has no label beside it, so each choice names the area
impl std::fmt::Display for Area {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Area::Keep => "area · keep",
            Area::Crop => "area · crop",
            Area::Offsets => "area · offsets",
        })
    }
}

/// The Dolby Vision section: the switch, the name and the profile the
/// track has or becomes. While on, the target and the edits follow
pub(super) fn view<'a>(
    track: TrackRef,
    facts: Facts,
    intents: Option<&Intents>,
) -> Element<'a, Message> {
    let video = match intents {
        Some(Intents::Video(v)) => *v,
        None => VideoIntents::default(),
    };
    let on = video.dolby_vision.is_some();
    let dv = video.dolby_vision.unwrap_or_default();
    let set = move |dolby_vision: Option<DolbyVision>| {
        Message::Intents(
            track,
            Intents::Video(VideoIntents {
                dolby_vision,
                ..video
            }),
        )
    };

    let targets = facts.targets.clone();
    let mut body = column![super::header(
        "Dolby Vision",
        on,
        move |on| set(switched(&targets, on)),
        summary(on, &dv, &facts),
    )]
    .spacing(8);
    if !on {
        return super::section(body, on);
    }

    let target = pick_list(facts.targets.clone(), Some(dv.target), move |target| {
        set(Some(retargeted(dv, target)))
    });
    let mut line = row![picker(target)].spacing(8).align_y(Center);
    // none leaves nothing to edit
    if dv.target == DvTarget::Removed {
        return super::section(body.push(line), on);
    }
    if facts.cm_v40 {
        let cm_version = dv.cm_version.is_none().then_some(CmVersion::V29);
        line = line.push(option(
            "CM v2.9",
            dv.cm_version.is_some(),
            set(Some(DolbyVision { cm_version, ..dv })),
        ));
    }
    body = body.push(line);

    let current = facts.active_area;
    let choice = pick_list(
        Area::ALL.to_vec(),
        Some(Area::of(dv.active_area)),
        move |choice| {
            let active_area = match choice {
                Area::Keep => None,
                Area::Crop => Some(ActiveArea::Crop),
                Area::Offsets => Some(offsets_of(current)),
            };
            set(Some(DolbyVision { active_area, ..dv }))
        },
    );
    body = match dv.active_area {
        Some(ActiveArea::Offsets {
            left,
            right,
            top,
            bottom,
        }) => {
            let offsets = move |left, right, top, bottom| {
                set(Some(DolbyVision {
                    active_area: Some(ActiveArea::Offsets {
                        left,
                        right,
                        top,
                        bottom,
                    }),
                    ..dv
                }))
            };
            body.push(picker(choice)).push(
                row![
                    number("L", left, move |n| offsets(n, right, top, bottom)),
                    number("R", right, move |n| offsets(left, n, top, bottom)),
                    number("T", top, move |n| offsets(left, right, n, bottom)),
                    number("B", bottom, move |n| offsets(left, right, top, n)),
                ]
                .spacing(8),
            )
        }
        _ => body.push(
            row![
                picker(choice),
                fact(current.map_or_else(|| "none".to_owned(), area))
            ]
            .spacing(8)
            .align_y(Center),
        ),
    };

    let fallback = facts.level6.unwrap_or_default();
    let l6_option = option(
        "L6",
        dv.level6.is_some(),
        set(Some(DolbyVision {
            level6: dv.level6.is_none().then_some(fallback),
            ..dv
        })),
    );
    body = match dv.level6 {
        Some(l6) => {
            let with = move |l6: Level6| {
                set(Some(DolbyVision {
                    level6: Some(l6),
                    ..dv
                }))
            };
            body.push(l6_option).push(
                row![
                    number("MAX", l6.max_display_mastering_luminance, move |n| {
                        with(Level6 {
                            max_display_mastering_luminance: n,
                            ..l6
                        })
                    }),
                    number("MIN", l6.min_display_mastering_luminance, move |n| {
                        with(Level6 {
                            min_display_mastering_luminance: n,
                            ..l6
                        })
                    }),
                    number("CLL", l6.max_content_light_level, move |n| {
                        with(Level6 {
                            max_content_light_level: n,
                            ..l6
                        })
                    }),
                    number("FALL", l6.max_frame_average_light_level, move |n| {
                        with(Level6 {
                            max_frame_average_light_level: n,
                            ..l6
                        })
                    }),
                ]
                .spacing(8),
            )
        }
        None => body.push(
            row![
                l6_option,
                space().width(Fill),
                fact(
                    facts
                        .level6
                        .as_ref()
                        .map_or_else(|| "none".to_owned(), level6)
                ),
            ]
            .spacing(8)
            .align_y(Center),
        ),
    };

    super::section(body, on)
}

/// The conversion on at the first target that is not `Removed`, or off.
/// `Keep` is last, so a track with no conversion to offer starts there
fn switched(targets: &[DvTarget], on: bool) -> Option<DolbyVision> {
    on.then(|| DolbyVision {
        target: targets
            .iter()
            .copied()
            .find(|t| *t != DvTarget::Removed)
            .unwrap_or_default(),
        ..DolbyVision::default()
    })
}

/// The set at `target`. `Removed` drops the RPU, so the edits go with it
fn retargeted(dv: DolbyVision, target: DvTarget) -> DolbyVision {
    if target == DvTarget::Removed {
        DolbyVision {
            target,
            ..DolbyVision::default()
        }
    } else {
        DolbyVision { target, ..dv }
    }
}

/// The profile the track has, and the one it becomes while a target is set
fn summary(on: bool, dv: &DolbyVision, facts: &Facts) -> String {
    let was = named(facts.from, facts.enhancement);
    if !on || dv.target == DvTarget::Keep {
        return was;
    }
    let becomes = dv.target.profile(facts.from).map_or_else(
        || "none".to_owned(),
        |p| named(p, dv.target.enhancement(facts.enhancement)),
    );
    format!("{was} → {becomes}")
}

/// `P7 FEL`, or the profile alone
fn named(p: DvProfile, layer: Option<Enhancement>) -> String {
    match layer {
        Some(layer) => format!("{} {}", profile(p), enhancement(layer)),
        None => profile(p),
    }
}

/// The offsets to start editing from: the track's own, else zeros
fn offsets_of(current: Option<[u16; 4]>) -> ActiveArea {
    let [left, right, top, bottom] = current.unwrap_or_default();
    ActiveArea::Offsets {
        left,
        right,
        top,
        bottom,
    }
}

/// A typed number. An empty field is zero
fn parse(s: &str) -> Option<u16> {
    if s.is_empty() {
        Some(0)
    } else {
        s.parse().ok()
    }
}

/// A picker that shares its line with the rest
fn picker<'a, T>(
    list: pick_list::PickList<'a, T, Vec<T>, T, Message, theme::Theme>,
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

/// An edit that is either set or not, like `CM v2.9`
fn option<'a>(label: &'static str, set: bool, toggle: Message) -> Element<'a, Message> {
    button(text(label).size(theme::text::SMALL))
        .on_press(toggle)
        .padding([4, 9])
        .style(theme::button::option(set))
        .into()
}

/// A value the track has now
fn fact<'a>(s: String) -> Element<'a, Message> {
    mono(s)
        .size(theme::text::SMALL)
        .style(theme::text::dim)
        .into()
}

/// A labelled field for one of the offsets or luminances. A value that
/// does not parse leaves the field as it was
fn number<'a>(
    label: &'static str,
    value: u16,
    on: impl Fn(u16) -> Message + 'a,
) -> Element<'a, Message> {
    let field = text_input("", &value.to_string())
        .on_input(move |s| on(parse(&s).unwrap_or(value)))
        .font(theme::font::MONO)
        .size(theme::text::MONO)
        .padding([4, 6])
        .style(theme::text_input::field);
    // one label width for every row, so the fields of two rows line up
    let label = text(label)
        .size(theme::text::MICRO)
        .style(theme::text::dim)
        .width(28)
        .align_x(Right);
    row![label, field]
        .spacing(4)
        .align_y(Center)
        .width(Fill)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            from: DvProfile::P7,
            enhancement: Some(Enhancement::Fel),
            targets: vec![DvTarget::Profile81, DvTarget::Mel, DvTarget::Keep],
            active_area: Some([0, 0, 280, 280]),
            level6: None,
            cm_v40: true,
        }
    }

    #[test]
    fn the_switch_sets_the_first_target_and_clears_the_set() {
        let on = switched(&facts().targets, true).unwrap();
        assert_eq!(on.target, DvTarget::Profile81);
        assert!(!on.has_edit());
        assert_eq!(switched(&facts().targets, false), None);
        assert_eq!(
            switched(&[DvTarget::Removed, DvTarget::Keep], true)
                .unwrap()
                .target,
            DvTarget::Keep,
            "none is never the default"
        );
    }

    #[test]
    fn none_takes_the_edits_with_it() {
        let edited = DolbyVision {
            target: DvTarget::Profile81,
            active_area: Some(ActiveArea::Crop),
            cm_version: Some(CmVersion::V29),
            ..DolbyVision::default()
        };
        assert_eq!(
            retargeted(edited, DvTarget::Mel),
            DolbyVision {
                target: DvTarget::Mel,
                ..edited
            }
        );
        let removed = retargeted(edited, DvTarget::Removed);
        assert_eq!(removed.target, DvTarget::Removed);
        assert!(!removed.has_edit());
    }

    #[test]
    fn the_summary_names_what_the_track_is_and_becomes() {
        let target = |target| DolbyVision {
            target,
            ..DolbyVision::default()
        };
        assert_eq!(summary(false, &DolbyVision::default(), &facts()), "P7 FEL");
        assert_eq!(summary(true, &target(DvTarget::Keep), &facts()), "P7 FEL");
        assert_eq!(
            summary(true, &target(DvTarget::Profile81), &facts()),
            "P7 FEL → P8.1"
        );
        assert_eq!(
            summary(true, &target(DvTarget::Mel), &facts()),
            "P7 FEL → P7 MEL"
        );
        assert_eq!(
            summary(true, &target(DvTarget::Removed), &facts()),
            "P7 FEL → none"
        );
    }

    #[test]
    fn the_offsets_start_from_the_tracks_own_and_a_field_reads_a_number() {
        assert_eq!(
            offsets_of(Some([0, 0, 280, 280])),
            ActiveArea::Offsets {
                left: 0,
                right: 0,
                top: 280,
                bottom: 280,
            }
        );
        assert_eq!(offsets_of(None).offsets(), [0; 4]);
        assert_eq!(Area::of(Some(ActiveArea::Crop)), Area::Crop);
        assert_eq!(Area::of(None), Area::Keep);
        assert_eq!(parse("280"), Some(280));
        assert_eq!(parse(""), Some(0));
        assert_eq!(parse("x"), None);
        assert_eq!(parse("70000"), None);
    }
}
