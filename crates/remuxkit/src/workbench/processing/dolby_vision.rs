use iced::Center;
use iced::widget::{Id, column, row};
use remuxkit_core::changes::{TransformChange, area, level6, profile_and_layer};
use remuxkit_core::probe::{DvProfile, Enhancement};
use remuxkit_core::span::Role;
use remuxkit_core::spec::{
    ActiveArea, DvTarget, FelUse, HdrMetadataFiles, Intents, KeptRpus, Level6, PeakSource,
    RpuSource, TrackRef, VideoEncode,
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

    fn hint(&self) -> &'static str {
        match self {
            RpuSourceChoice::Track => "keeps the track's own RPUs",
            RpuSourceChoice::File => {
                "takes RPUs from an RPU file, one per frame · the track's own RPUs and \
                 enhancement layer go"
            }
            RpuSourceChoice::Generated => "generates RPUs from the track's own HDR10+",
            RpuSourceChoice::GeneratedFile => "generates RPUs from an HDR10+ JSON",
            RpuSourceChoice::GeneratedMeasured => {
                "generates RPUs from HDR10+ measured from the decoded picture · decoding takes a \
                 while"
            }
        }
    }
}

/// The hint of the Peak source picker's choice `peak`
fn peak_hint(peak: &PeakSource) -> &'static str {
    match peak {
        PeakSource::Histogram => "the brightest value of the HDR10+ brightness distribution",
        PeakSource::Histogram99 => "the distribution's last value, usually its 99.98th percentile",
        PeakSource::MaxScl => "the brightest of MaxSCL, the scene's red, green and blue peaks",
        PeakSource::MaxSclLuminance => "MaxSCL's red, green and blue peaks as one luminance",
        PeakSource::BrightestBlock => "the brightest small block of the measured picture",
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
    /// What the target does to the track (`target_hint`)
    hint: &'static str,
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
        hint: &'static str,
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

        TargetChoice { target, name, hint }
    }

    fn hint(&self) -> &'static str {
        self.hint
    }
}

/// What `target` does to a track. `into_av1` says whether the output's
/// codec is AV1, where the profiles are named P10. `ipt` says whether the
/// track's picture is IPT, as a P5 track's is
pub(super) fn target_hint(target: DvTarget, into_av1: bool, ipt: bool) -> &'static str {
    match (target, into_av1, ipt) {
        (DvTarget::Keep, ..) => "keeps the RPUs as they are, apart from the edits below",
        (DvTarget::Profile81, false, _) => {
            "plays on most players and falls back to HDR10 · any enhancement layer goes, unless \
             the encode bakes it in"
        }
        (DvTarget::Profile81, true, _) => {
            "falls back to HDR10 · fewer players play Dolby Vision in AV1 · any enhancement \
             layer goes, unless the encode bakes it in"
        }
        (DvTarget::Profile81Mapped, ..) => {
            "keeps the RPUs' luma and chroma mapping, which changes the picture"
        }
        (DvTarget::Mel, ..) => {
            "keeps the enhancement layer, emptied · the picture loses what the FEL adds"
        }
        (DvTarget::Profile84, ..) => "falls back to HLG, for an HLG picture",
        (DvTarget::Removed, _, false) => {
            "removes Dolby Vision · the picture plays as plain HDR10 or HLG"
        }
        (DvTarget::Removed, _, true) => {
            "removes Dolby Vision · this picture then shows in wrong colours"
        }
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

    fn hint(&self) -> &'static str {
        match self {
            CmChoice::V40 => "keeps the v4.0 metadata",
            CmChoice::V29 => "removes the metadata that v4.0 added",
        }
    }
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

    fn hint(&self) -> &'static str {
        match self {
            Area::Keep => {
                "keeps the offsets the RPUs carry · an encode's crop and size move them with the \
                 picture"
            }
            Area::Crop => "sets the offsets to zero, for a picture cropped to fill the frame",
            Area::Offsets => "sets each side in pixels of the output picture",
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
const BAKE_FEL: Id = Id::new("processing.dolby_vision.bake_fel");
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

/// The Bake FEL row. A bake is part of an encode. `encode` is the track's
/// encode. Without one, the switch is dead and the row says what it needs.
/// `default` is the FEL use of an encode whose `fel` is `None`
fn bake_fel_row<'a>(
    track: TrackRef,
    encode: Option<&VideoEncode>,
    default: FelUse,
    focus: &Focus,
) -> Element<'a, Message> {
    let control = match encode {
        Some(encode) => {
            let baked = encode.fel.unwrap_or(default) == FelUse::Composed;

            super::switch(focus, BAKE_FEL, baked, move |bake| {
                Message::VideoEdit(track, VideoEdit::BakeFel(bake))
            })
        }
        None => row![super::dead_switch(), fact("needs encode".to_owned())]
            .spacing(8)
            .align_y(Center)
            .into(),
    };
    let hint = "Encodes the FEL information into the base layer";

    super::labelled("Bake FEL", Some(hint), control)
}

/// The Dolby Vision section beside an encode that keeps the track's
/// metadata from changing. It holds the Bake FEL row alone. A bake lets the
/// metadata change again
pub(super) fn bake_only_view<'a>(
    track: TrackRef,
    facts: &Facts,
    encode: Option<&VideoEncode>,
    default: FelUse,
    focus: &Focus,
) -> Element<'a, Message> {
    let header = super::switchless_header("Dolby Vision", summary(facts));
    let body = column![header, bake_fel_row(track, encode, default, focus)].spacing(8);

    super::section(body, true)
}

/// The Dolby Vision section: the switch, the name, the profile the track
/// has or becomes, and the RPU extraction. `fel_default` is the FEL use of
/// an encode whose `fel` is `None`. A track without both layers has no
/// `fel_default`, and no Bake FEL row. Neither has a MEL
pub(super) fn view<'a>(
    track: TrackRef,
    facts: Facts,
    intents: Option<&Intents>,
    files: &HdrMetadataFiles,
    extract: Option<Element<'a, Message>>,
    fel_default: Option<FelUse>,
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
    .opens_dialog(|source| source.file_purpose().is_some())
    .hint(RpuSourceChoice::hint);
    let hint = Some("an RPU is the Dolby Vision metadata of one frame");
    body = body.push(super::labelled("RPU source", hint, source));
    if let Some(path) = dv.source.file() {
        let (name, failure) = super::picked_file(path, files);
        body = body.push(super::indented(name)).extend(failure);
    }

    if let RpuSource::Hdr10Plus { peak, .. } | RpuSource::MeasuredHdr10Plus { peak } = dv.source {
        let measured = matches!(dv.source, RpuSource::MeasuredHdr10Plus { .. });
        let peaks = PeakSource::ALL
            .into_iter()
            .filter(|peak| measured || !peak.needs_measurement())
            .collect::<Vec<_>>();
        let on_peak = move |peak| edit(VideoEdit::Peak(peak));
        let peak = super::picker(focus, PEAK, peaks, Some(peak), on_peak).hint(peak_hint);
        let hint = Some("what gives each generated shot its peak brightness");
        body = body.push(super::labelled("Peak source", hint, peak));
    }

    let target = super::picker(
        focus,
        TARGET,
        facts.targets,
        Some(facts.target),
        move |choice| edit(VideoEdit::Target(choice.target)),
    )
    .hint(TargetChoice::hint);
    body = body.push(super::labelled("Profile", None, target));
    let encode = video.and_then(|v| v.encode.as_ref());
    body = body.extend(fel_default.map(|default| bake_fel_row(track, encode, default, focus)));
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
        )
        .hint(CmChoice::hint);
        let hint = Some("content mapping: how a display fits the picture to its own brightness");
        body = body.push(super::labelled("CM version", hint, cm));
    }

    let current = facts.active_area;
    let choice = super::picker(
        focus,
        ACTIVE_AREA,
        Area::ALL.to_vec(),
        Some(Area::of(dv.active_area)),
        move |area| edit(VideoEdit::Area(area)),
    )
    .hint(Area::hint);
    let area_hint = Some("L5: where the picture sits in the frame, inside any black bars");
    body = match dv.active_area {
        Some(ActiveArea::Offsets {
            left,
            right,
            top,
            bottom,
        }) => {
            let offset = move |side| move |n| edit(VideoEdit::Offset(side, n));
            body.push(super::labelled("Active area", area_hint, choice))
                .push(
                    row![
                        number(focus, LEFT, "L", "left", left, offset(Side::Left)),
                        number(focus, RIGHT, "R", "right", right, offset(Side::Right)),
                        number(focus, TOP, "T", "top", top, offset(Side::Top)),
                        number(focus, BOTTOM, "B", "bottom", bottom, offset(Side::Bottom)),
                    ]
                    .spacing(8),
                )
        }
        _ => body.push(super::labelled(
            "Active area",
            area_hint,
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
    let l6_hint = Some(
        "L6: the HDR10 brightness values the RPUs carry · the mastering display's peak and \
         floor, MaxCLL and MaxFALL",
    );
    body = match dv.level6 {
        Some(l6) => {
            let value = move |field| move |n| edit(VideoEdit::Luminance(field, n));
            body.push(super::labelled("L6", l6_hint, choice)).push(
                row![
                    number(
                        focus,
                        MAX,
                        "MAX",
                        "mastering peak, in nits",
                        l6.max_display_mastering_luminance,
                        value(Luminance::Max)
                    ),
                    number(
                        focus,
                        MIN,
                        "MIN",
                        "mastering floor, in 0.0001 nits",
                        l6.min_display_mastering_luminance,
                        value(Luminance::Min)
                    ),
                    number(
                        focus,
                        CLL,
                        "CLL",
                        "MaxCLL: the brightest pixel, in nits",
                        l6.max_content_light_level,
                        value(Luminance::Cll)
                    ),
                    number(
                        focus,
                        FALL,
                        "FALL",
                        "MaxFALL: the brightest frame's average, in nits",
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
            body.push(super::labelled("L6", l6_hint, choice))
                .push(super::indented(fact(kept)))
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
