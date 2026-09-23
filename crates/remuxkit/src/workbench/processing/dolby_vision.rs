use iced::widget::{button, column, pick_list, row, space, text, text_input};
use iced::{Center, Fill, Right};
use remuxkit_core::changes::{area, enhancement, level6, profile};
use remuxkit_core::probe::{DvProfile, Enhancement};
use remuxkit_core::spec::{
    ActiveArea, DolbyVision, DvTarget, HdrMetadataFiles, Intents, Level6, PeakSource, RpuSource,
    TrackRef,
};

use super::{HdrFile, Luminance, Side, VideoEdit};

use crate::theme::{self, Element};
use crate::widgets::mono;
use crate::workbench::Message;

/// What the track is, and what the RPUs the pass starts from are
pub(super) struct Facts {
    /// `None` for a track without Dolby Vision
    pub from: Option<DvProfile>,
    pub enhancement: Option<Enhancement>,
    /// The sources the picker offers
    pub sources: Vec<Source>,
    /// The targets of the set's source, `Keep` last
    pub targets: Vec<DvTarget>,
    /// The profile the pass starts from. `None` for a file that could not
    /// be read
    pub start: Option<DvProfile>,
    pub start_layer: Option<Enhancement>,
    pub active_area: Option<[u16; 4]>,
    pub level6: Option<Level6>,
    pub cm_v40: bool,
}

/// Where the RPUs come from, as the source picker offers it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Track,
    File,
    /// Generated from the track's own HDR10+
    Generated,
    /// Generated from a picked HDR10+ JSON
    GeneratedFile,
}

impl Source {
    fn of(source: &RpuSource) -> Source {
        match source {
            RpuSource::Track => Source::Track,
            RpuSource::File(_) => Source::File,
            RpuSource::Hdr10Plus { file: None, .. } => Source::Generated,
            RpuSource::Hdr10Plus { file: Some(_), .. } => Source::GeneratedFile,
        }
    }

    /// The file the choice needs, which the dialog picks
    fn file(self) -> Option<HdrFile> {
        match self {
            Source::Track | Source::Generated => None,
            Source::File => Some(HdrFile::Rpu),
            Source::GeneratedFile => Some(HdrFile::Generate),
        }
    }
}

/// The picker has no label beside it, so each choice names the RPUs. A
/// choice with `…` opens a file dialog
impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Source::Track => "RPU · track",
            Source::File => "RPU · file…",
            Source::Generated => "RPU · from HDR10+",
            Source::GeneratedFile => "RPU · from HDR10+ file…",
        })
    }
}

/// A peak source as its picker shows it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Peak(PeakSource);

impl std::fmt::Display for Peak {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "peak · {}", self.0)
    }
}

/// The active area choice the picker shows
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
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

/// The Dolby Vision section: the switch, the name, the profile the track
/// has or becomes, and the RPU extraction.
pub(super) fn view<'a>(
    track: TrackRef,
    facts: Facts,
    intents: Option<&Intents>,
    files: &HdrMetadataFiles,
    extract: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let video = intents.and_then(Intents::video);
    let on = video.is_some_and(|v| v.dolby_vision.is_some());
    let dv = video
        .and_then(|v| v.dolby_vision.clone())
        .unwrap_or_default();
    let edit = move |edit| Message::VideoEdit(track, edit);

    let mut body = column![super::header(
        "Dolby Vision",
        on,
        move |on| edit(VideoEdit::DolbyVision(on)),
        summary(on, &dv, &facts),
        extract,
    )]
    .spacing(8);
    if !on {
        return super::section(body, on);
    }

    // a track with neither RPUs nor HDR10+ of its own starts with none
    // chosen
    let chosen = Some(Source::of(&dv.source)).filter(|s| facts.sources.contains(s));
    let source = pick_list(facts.sources.clone(), chosen, move |source| {
        match source.file() {
            Some(file) => Message::PickFile(track, file),
            None => edit(VideoEdit::Source(source)),
        }
    })
    .placeholder("RPU · source");
    let mut line = row![super::picker(source)].spacing(8).align_y(Center);
    let mut failure = None;
    if let Some(path) = dv.source.file() {
        let (name, failed) = super::picked(path, files);
        line = line.push(name);
        failure = failed;
    }
    body = body.push(line).extend(failure);
    if let RpuSource::Hdr10Plus { peak, .. } = dv.source {
        let peaks = PeakSource::ALL.map(Peak).to_vec();
        let peak = pick_list(peaks, Some(Peak(peak)), move |Peak(peak)| {
            edit(VideoEdit::Peak(peak))
        });
        body = body.push(super::picker(peak));
    }

    let target = pick_list(facts.targets.clone(), Some(dv.target), move |target| {
        edit(VideoEdit::Target(target))
    });
    let mut line = row![super::picker(target)].spacing(8).align_y(Center);
    // none leaves nothing to edit
    if dv.target == DvTarget::Removed {
        return super::section(body.push(line), on);
    }
    if facts.cm_v40 {
        line = line.push(option(
            "CM v2.9",
            dv.cm_version.is_some(),
            edit(VideoEdit::CmVersion(dv.cm_version.is_none())),
        ));
    }
    body = body.push(line);

    let current = facts.active_area;
    let choice = pick_list(
        Area::ALL.to_vec(),
        Some(Area::of(dv.active_area)),
        move |area| edit(VideoEdit::Area(area)),
    );
    body = match dv.active_area {
        Some(ActiveArea::Offsets {
            left,
            right,
            top,
            bottom,
        }) => {
            let offset = move |side| move |n| edit(VideoEdit::Offset(side, n));
            body.push(super::picker(choice)).push(
                row![
                    number("L", left, offset(Side::Left)),
                    number("R", right, offset(Side::Right)),
                    number("T", top, offset(Side::Top)),
                    number("B", bottom, offset(Side::Bottom)),
                ]
                .spacing(8),
            )
        }
        _ => body.push(
            row![
                super::picker(choice),
                fact(current.map_or_else(|| "none".to_owned(), area))
            ]
            .spacing(8)
            .align_y(Center),
        ),
    };

    let l6_option = option(
        "L6",
        dv.level6.is_some(),
        edit(VideoEdit::Level6(dv.level6.is_none())),
    );
    body = match dv.level6 {
        Some(l6) => {
            let value = move |field| move |n| edit(VideoEdit::Luminance(field, n));
            body.push(l6_option).push(
                row![
                    number(
                        "MAX",
                        l6.max_display_mastering_luminance,
                        value(Luminance::Max)
                    ),
                    number(
                        "MIN",
                        l6.min_display_mastering_luminance,
                        value(Luminance::Min)
                    ),
                    number("CLL", l6.max_content_light_level, value(Luminance::Cll)),
                    number(
                        "FALL",
                        l6.max_frame_average_light_level,
                        value(Luminance::Fall)
                    ),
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

/// The profile the track has, and the one it becomes while the section
/// changes it. A track without Dolby Vision reads `none`
fn summary(on: bool, dv: &DolbyVision, facts: &Facts) -> String {
    let none = || "none".to_owned();
    let was = facts
        .from
        .map_or_else(none, |p| named(p, facts.enhancement));
    let Some(start) = facts.start.filter(|_| on) else {
        return was;
    };
    let to = dv.target.profile(start);
    let to_layer = dv.target.enhancement(facts.start_layer);
    if (to, to_layer) == (facts.from, facts.enhancement) {
        return was;
    }

    let becomes = to.map_or_else(none, |p| named(p, to_layer));
    format!("{was} → {becomes}")
}

/// `P7 FEL`, or the profile alone
fn named(p: DvProfile, layer: Option<Enhancement>) -> String {
    match layer {
        Some(layer) => format!("{} {}", profile(p), enhancement(layer)),
        None => profile(p),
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
            from: Some(DvProfile::P7),
            enhancement: Some(Enhancement::Fel),
            sources: vec![Source::Track, Source::File],
            targets: vec![DvTarget::Profile81, DvTarget::Mel, DvTarget::Keep],
            start: Some(DvProfile::P7),
            start_layer: Some(Enhancement::Fel),
            active_area: Some([0, 0, 280, 280]),
            level6: None,
            cm_v40: true,
        }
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

        // RPUs generated for a track without Dolby Vision
        let hdr10 = Facts {
            from: None,
            enhancement: None,
            start: Some(DvProfile::P8 { compat_id: 1 }),
            start_layer: None,
            ..facts()
        };
        assert_eq!(summary(false, &target(DvTarget::Keep), &hdr10), "none");
        assert_eq!(
            summary(true, &target(DvTarget::Keep), &hdr10),
            "none → P8.1"
        );
        let unread = Facts {
            start: None,
            ..hdr10
        };
        assert_eq!(summary(true, &target(DvTarget::Keep), &unread), "none");
    }

    #[test]
    fn the_picker_reads_the_area_and_a_field_reads_a_number() {
        assert_eq!(
            Area::of(Some(ActiveArea::Offsets {
                left: 0,
                right: 0,
                top: 280,
                bottom: 280,
            })),
            Area::Offsets
        );
        assert_eq!(Area::of(Some(ActiveArea::Crop)), Area::Crop);
        assert_eq!(Area::of(None), Area::Keep);
        assert_eq!(parse("280"), Some(280));
        assert_eq!(parse(""), Some(0));
        assert_eq!(parse("x"), None);
        assert_eq!(parse("70000"), None);
    }
}
