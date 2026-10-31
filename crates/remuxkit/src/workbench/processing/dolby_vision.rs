use iced::Center;
use iced::widget::{Id, column, row};
use remuxkit_core::changes::{TransformChange, area, level6, profile_and_layer};
use remuxkit_core::probe::{DvProfile, Enhancement};
use remuxkit_core::span::Role;
use remuxkit_core::spec::{
    ActiveArea, DvTarget, HdrMetadataFiles, Intents, KeptRpus, Level6, PeakSource, RpuSource,
    TrackRef,
};

use super::{HdrFilePurpose, Luminance, Side, VideoEdit, fact, number};

use crate::focus::Focus;
use crate::theme::Element;
use crate::workbench::Message;

/// What the section shows and offers: the track's profile now and the one
/// it becomes, the RPU sources and targets it can pick, and the RPU the
/// pass starts from
pub(super) struct Facts {
    /// `None` for a track without Dolby Vision
    pub from: Option<DvProfile>,
    pub enhancement: Option<Enhancement>,
    /// The Dolby Vision line of CHANGES for the track. `None` while the
    /// profile and the layer stay. `None` too while the RPUs the pass starts
    /// from are unknown, such as a file not yet read
    pub change: Option<TransformChange>,
    /// The RPU sources the picker offers
    pub rpu_sources: Vec<RpuSourceChoice>,
    /// The targets of the set's source, `Keep` last
    pub targets: Vec<TargetChoice>,
    /// The set target. It shows while the source does not offer it, such as
    /// one set before a picked file was read
    pub target: TargetChoice,
    pub active_area: Option<[u16; 4]>,
    pub level6: Option<Level6>,
    pub cm_v40: bool,
}

/// Where the RPUs come from, as the source picker offers it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpuSourceChoice {
    Track,
    File,
    /// Generated from the track's own HDR10+
    Generated,
    /// Generated from a picked HDR10+ JSON
    GeneratedFile,
    /// Generated from HDR10+ measured from the picture
    GeneratedMeasured,
}

impl RpuSourceChoice {
    fn of(source: &RpuSource) -> RpuSourceChoice {
        match source {
            RpuSource::Track => RpuSourceChoice::Track,
            RpuSource::File(_) => RpuSourceChoice::File,
            RpuSource::Hdr10Plus { file: None, .. } => RpuSourceChoice::Generated,
            RpuSource::Hdr10Plus { file: Some(_), .. } => RpuSourceChoice::GeneratedFile,
            RpuSource::MeasuredHdr10Plus { .. } => RpuSourceChoice::GeneratedMeasured,
        }
    }

    /// What the choice needs a file for. `None` when it needs no file
    fn file_purpose(self) -> Option<HdrFilePurpose> {
        match self {
            RpuSourceChoice::Track
            | RpuSourceChoice::Generated
            | RpuSourceChoice::GeneratedMeasured => None,
            RpuSourceChoice::File => Some(HdrFilePurpose::Rpu),
            RpuSourceChoice::GeneratedFile => Some(HdrFilePurpose::Generate),
        }
    }
}

/// A choice with `…` opens a file dialog
impl std::fmt::Display for RpuSourceChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RpuSourceChoice::Track => "track",
            RpuSourceChoice::File => "file…",
            RpuSourceChoice::Generated => "HDR10+",
            RpuSourceChoice::GeneratedFile => "HDR10+ file…",
            RpuSourceChoice::GeneratedMeasured => "HDR10+ measured",
        })
    }
}

/// A choice of the profile picker: a target under its name in the output
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TargetChoice {
    target: DvTarget,
    name: String,
}

impl TargetChoice {
    /// `target` as the picker shows it beside `offered`, the targets it
    /// offers. `name` gives a target's name in the output. `Keep` takes the
    /// name of `kept_as`, the RPUs kept when the output's codec changes
    /// their profile. A P8.1 track's `Keep` reads `P10.1` under an AV1
    /// encode. It reads `keep` while another of `offered` has that name,
    /// such as a P8.4 track's conversion to `P10.4`, or a mapped P8.1
    /// track's conversion to `P10.1 mapped`
    pub(super) fn new(
        target: DvTarget,
        offered: &[DvTarget],
        kept_as: Option<KeptRpus>,
        name: impl Fn(DvTarget) -> String,
    ) -> TargetChoice {
        let taken = |kept: &String| {
            (offered.iter()).any(|&other| other != DvTarget::Keep && name(other) == *kept)
        };
        let kept_as = kept_as
            .map(|kept| kept.to_string())
            .filter(|kept| !taken(kept));
        let name = match (target, kept_as) {
            (DvTarget::Keep, Some(kept_as)) => kept_as,
            _ => name(target),
        };

        TargetChoice { target, name }
    }
}

impl std::fmt::Display for TargetChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

/// The CM version choice the picker shows. The picker is drawn only for
/// a CM v4.0 RPU, so `V40` leaves the RPU as it is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmChoice {
    V40,
    V29,
}

impl CmChoice {
    const ALL: [CmChoice; 2] = [CmChoice::V40, CmChoice::V29];
}

impl std::fmt::Display for CmChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CmChoice::V40 => "v4.0",
            CmChoice::V29 => "v2.9",
        })
    }
}

/// The L6 choice the picker shows. `Keep` leaves the values the RPUs
/// carry
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level6Choice {
    Keep,
    Edit,
}

impl Level6Choice {
    const ALL: [Level6Choice; 2] = [Level6Choice::Keep, Level6Choice::Edit];
}

impl std::fmt::Display for Level6Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Level6Choice::Keep => "keep",
            Level6Choice::Edit => "edit",
        })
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

impl std::fmt::Display for Area {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Area::Keep => "keep",
            Area::Crop => "crop",
            Area::Offsets => "offsets",
        })
    }
}

/// The stop of the section's extract pill
pub(super) const EXTRACT: Id = Id::new("processing.dolby_vision.extract");
const SWITCH: Id = Id::new("processing.dolby_vision");
const SOURCE: Id = Id::new("processing.dolby_vision.source");
const PEAK: Id = Id::new("processing.dolby_vision.peak");
const TARGET: Id = Id::new("processing.dolby_vision.target");
const CM_VERSION: Id = Id::new("processing.dolby_vision.cm_version");
const ACTIVE_AREA: Id = Id::new("processing.dolby_vision.active_area");
const LEFT: Id = Id::new("processing.dolby_vision.left");
const RIGHT: Id = Id::new("processing.dolby_vision.right");
const TOP: Id = Id::new("processing.dolby_vision.top");
const BOTTOM: Id = Id::new("processing.dolby_vision.bottom");
const LEVEL6: Id = Id::new("processing.dolby_vision.level6");
const MAX: Id = Id::new("processing.dolby_vision.max");
const MIN: Id = Id::new("processing.dolby_vision.min");
const CLL: Id = Id::new("processing.dolby_vision.cll");
const FALL: Id = Id::new("processing.dolby_vision.fall");

/// The Dolby Vision section: the switch, the name, the profile the track
/// has or becomes, and the RPU extraction
pub(super) fn view<'a>(
    track: TrackRef,
    facts: Facts,
    intents: Option<&Intents>,
    files: &HdrMetadataFiles,
    extract: Option<Element<'a, Message>>,
    focus: &Focus,
) -> Element<'a, Message> {
    let video = intents.and_then(Intents::video);
    let on = video.is_some_and(|v| v.dolby_vision.is_some());
    let edit = move |edit| Message::VideoEdit(track, edit);
    let header = super::header(
        focus,
        SWITCH,
        "Dolby Vision",
        on,
        move |on| edit(VideoEdit::DolbyVision(on)),
        summary(&facts),
        extract,
    );

    let mut body = column![header].spacing(8);
    if !on {
        return super::section(body, on);
    }

    let dv = video
        .and_then(|v| v.dolby_vision.clone())
        .unwrap_or_default();

    // a track with no RPUs, no HDR10+ and a picture that cannot be measured
    // starts with none chosen
    let chosen = Some(RpuSourceChoice::of(&dv.source)).filter(|s| facts.rpu_sources.contains(s));
    let source = super::picker(
        focus,
        SOURCE,
        facts.rpu_sources.clone(),
        chosen,
        move |source| match source.file_purpose() {
            Some(purpose) => Message::PickFile(track, purpose),
            None => edit(VideoEdit::RpuSource(source)),
        },
    )
    .placeholder("none")
    .opens_dialog(|source| source.file_purpose().is_some());
    body = body.push(super::labelled("RPU source", source));
    if let Some(path) = dv.source.file() {
        let (name, failure) = super::picked_file(path, files);
        body = body.push(super::labelled("", name)).extend(failure);
    }

    if let RpuSource::Hdr10Plus { peak, .. } | RpuSource::MeasuredHdr10Plus { peak } = dv.source {
        let measured = matches!(dv.source, RpuSource::MeasuredHdr10Plus { .. });
        let peaks = PeakSource::ALL
            .into_iter()
            .filter(|peak| measured || !peak.needs_measurement())
            .collect::<Vec<_>>();
        let on_peak = move |peak| edit(VideoEdit::Peak(peak));
        let peak = super::picker(focus, PEAK, peaks, Some(peak), on_peak);
        body = body.push(super::labelled("Peak source", peak));
    }

    let target = super::picker(
        focus,
        TARGET,
        facts.targets,
        Some(facts.target),
        move |choice| edit(VideoEdit::Target(choice.target)),
    );
    body = body.push(super::labelled("Profile", target));
    // none leaves nothing to edit
    if dv.target == DvTarget::Removed {
        return super::section(body, on);
    }
    if facts.cm_v40 {
        let chosen = match dv.cm_version {
            Some(_) => CmChoice::V29,
            None => CmChoice::V40,
        };
        let cm = super::picker(
            focus,
            CM_VERSION,
            CmChoice::ALL.to_vec(),
            Some(chosen),
            move |cm| edit(VideoEdit::CmVersion(cm == CmChoice::V29)),
        );
        body = body.push(super::labelled("CM version", cm));
    }

    let current = facts.active_area;
    let choice = super::picker(
        focus,
        ACTIVE_AREA,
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
            body.push(super::labelled("Active area", choice)).push(
                row![
                    number(focus, LEFT, "L", left, offset(Side::Left)),
                    number(focus, RIGHT, "R", right, offset(Side::Right)),
                    number(focus, TOP, "T", top, offset(Side::Top)),
                    number(focus, BOTTOM, "B", bottom, offset(Side::Bottom)),
                ]
                .spacing(8),
            )
        }
        _ => body.push(super::labelled(
            "Active area",
            row![
                choice,
                fact(current.map_or_else(|| "none".to_owned(), area))
            ]
            .spacing(8)
            .align_y(Center),
        )),
    };

    let chosen = match dv.level6 {
        Some(_) => Level6Choice::Edit,
        None => Level6Choice::Keep,
    };
    let choice = super::picker(
        focus,
        LEVEL6,
        Level6Choice::ALL.to_vec(),
        Some(chosen),
        move |l6| edit(VideoEdit::Level6(l6 == Level6Choice::Edit)),
    );
    body = match dv.level6 {
        Some(l6) => {
            let value = move |field| move |n| edit(VideoEdit::Luminance(field, n));
            body.push(super::labelled("L6", choice)).push(
                row![
                    number(
                        focus,
                        MAX,
                        "MAX",
                        l6.max_display_mastering_luminance,
                        value(Luminance::Max)
                    ),
                    number(
                        focus,
                        MIN,
                        "MIN",
                        l6.min_display_mastering_luminance,
                        value(Luminance::Min)
                    ),
                    number(
                        focus,
                        CLL,
                        "CLL",
                        l6.max_content_light_level,
                        value(Luminance::Cll)
                    ),
                    number(
                        focus,
                        FALL,
                        "FALL",
                        l6.max_frame_average_light_level,
                        value(Luminance::Fall)
                    ),
                ]
                .spacing(8),
            )
        }
        None => {
            let kept = facts
                .level6
                .as_ref()
                .map_or_else(|| "none".to_owned(), level6);
            body.push(super::labelled("L6", choice))
                .push(super::labelled("", fact(kept)))
        }
    };

    super::section(body, on)
}

/// The header's line: the profiles of the Dolby Vision line of CHANGES for
/// the track, such as `P8.1 → P10.1`. Without that line, the track reads
/// as it is. A track without Dolby Vision reads `none`
pub(super) fn summary(facts: &Facts) -> String {
    let Some(change) = &facts.change else {
        let none = || "none".to_owned();
        return (facts.from).map_or_else(none, |p| profile_and_layer(p, facts.enhancement));
    };

    (change.spans().into_iter())
        .filter(|span| span.role == Role::DolbyVision)
        .map(|span| span.text)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picker_reads_the_area() {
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
    }
}
