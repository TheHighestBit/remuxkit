use iced::Center;
use iced::widget::{Id, column, row};
use remuxkit_core::changes::{TransformChange, area, level6, profile_and_layer};
use remuxkit_core::probe::{DvProfile, Enhancement};
use remuxkit_core::span::Role;
use remuxkit_core::spec::{
    ActiveArea, DolbyVision, DvTarget, FelUse, HdrMetadataFiles, Intents, KeptRpus, Level6,
    PeakSource, RpuSource, TrackRef, VideoEncode,
};

use super::{HdrFilePurpose, Luminance, MIXED, Side, VideoEdit, alike, fact, number};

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
    pub rpus: ShownRpus,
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
            RpuSourceChoice::Track => "Keeps the track's own RPUs",
            RpuSourceChoice::File => {
                "Takes RPUs from a file, drops the track's own RPUs and enhancement layer"
            }
            RpuSourceChoice::Generated => "Generates RPUs from the track's HDR10+",
            RpuSourceChoice::GeneratedFile => "Generates RPUs from an HDR10+ JSON file",
            RpuSourceChoice::GeneratedMeasured => {
                "Generates RPUs from HDR10+ measured from the picture (slow)"
            }
        }
    }
}

/// The hint of the Peak source picker's choice `peak`
pub fn peak_hint(peak: &PeakSource) -> &'static str {
    match peak {
        PeakSource::Histogram => "Brightest value of the HDR10+ histogram",
        PeakSource::Histogram99 => {
            "Last value of the HDR10+ histogram, usually the 99.98th percentile"
        }
        PeakSource::MaxScl => "Brightest of the scene's red, green and blue peaks (MaxSCL)",
        PeakSource::MaxSclLuminance => {
            "Luminance of the scene's red, green and blue peaks (MaxSCL)"
        }
        PeakSource::BrightestBlock => "Brightest small block of the measured picture",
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
pub fn target_hint(target: DvTarget, into_av1: bool, ipt: bool) -> &'static str {
    match (target, into_av1, ipt) {
        (DvTarget::Keep, ..) => "No conversion",
        (DvTarget::Profile81, false, _) => "Most common Dolby Vision profile",
        (DvTarget::Profile81, true, _) => "P8.1 for AV1",
        (DvTarget::Profile81Mapped, ..) => "Keeps the RPUs' luma and chroma mapping",
        (DvTarget::Mel, ..) => "Empties the enhancement layer, loses what the FEL adds",
        (DvTarget::Profile84, ..) => "For HLG video",
        (DvTarget::Removed, _, false) => "Removes Dolby Vision",
        (DvTarget::Removed, _, true) => "Removes Dolby Vision, colours will be wrong",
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
            CmChoice::V40 => "Keeps the v4.0 metadata",
            CmChoice::V29 => "Removes the v4.0 metadata",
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
            Area::Keep => "Keeps the RPUs' offsets, adjusted for any crop and resize",
            Area::Crop => "Sets the offsets to zero (no black bars)",
            Area::Offsets => "Sets the offsets in output pixels",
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
pub(super) const SWITCH: Id = Id::new("processing.dolby_vision");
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

/// Whether `encode` bakes the FEL in. `default` is the FEL use of an encode
/// whose `fel` is `None`
pub(super) fn bakes_fel(encode: &VideoEncode, default: FelUse) -> bool {
    encode.fel.unwrap_or(default) == FelUse::Composed
}

/// The Bake FEL row. A bake is part of an encode. `baked` is `None` for a
/// track without one. The switch is then dead, and the row says what it
/// needs
pub(super) fn bake_fel_row<'a>(
    track: TrackRef,
    baked: Option<bool>,
    focus: &Focus,
) -> Element<'a, Message> {
    let control = match baked {
        Some(baked) => super::switch(focus, BAKE_FEL, baked, move |bake| {
            Message::VideoEdit(track, VideoEdit::BakeFel(bake))
        }),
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
    let baked = encode.map(|encode| bakes_fel(encode, default));
    let body = column![header, bake_fel_row(track, baked, focus)].spacing(8);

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
    let hint = Some("Dolby Vision metadata, one RPU per frame");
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
        let hint = Some("Sets the peak brightness of each generated shot");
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
    body = body.extend(fel_default.map(|default| {
        let baked = encode.map(|encode| bakes_fel(encode, default));
        bake_fel_row(track, baked, focus)
    }));
    // none leaves nothing to edit
    if dv.target == DvTarget::Removed {
        return super::section(body, on);
    }
    body = body.extend(rpu_rows(track, &[facts.rpus], focus));

    super::section(body, on)
}

/// The Dolby Vision set of a track, and the values its RPUs have before the
/// edits of the set
#[derive(Debug, Clone)]
pub(super) struct ShownRpus {
    pub set: DolbyVision,
    pub active_area: Option<[u16; 4]>,
    pub level6: Option<Level6>,
    /// Whether the RPUs are CM v4.0, which can become v2.9
    pub cm_v40: bool,
}

/// The rows that edit the RPUs of `tracks`: the CM version, the active area
/// and the level 6. A value that the tracks do not share is mixed. An edit
/// names `track`, and is about them all
pub(super) fn rpu_rows<'a>(
    track: TrackRef,
    tracks: &[ShownRpus],
    focus: &Focus,
) -> Vec<Element<'a, Message>> {
    let edit = move |edit| Message::VideoEdit(track, edit);
    let mut rows: Vec<Element<'a, Message>> = Vec::new();

    let v40: Vec<&ShownRpus> = tracks.iter().filter(|of| of.cm_v40).collect();
    if !v40.is_empty() {
        let chosen = alike(v40.iter().map(|of| match of.set.cm_version {
            Some(_) => CmChoice::V29,
            None => CmChoice::V40,
        }));
        let cm = super::picker(
            focus,
            CM_VERSION,
            CmChoice::ALL.to_vec(),
            chosen,
            move |cm| edit(VideoEdit::CmVersion(cm == CmChoice::V29)),
        )
        .placeholder(MIXED)
        .hint(CmChoice::hint);
        let hint = Some("Content mapping metadata version");
        rows.push(super::labelled("CM version", hint, cm));
    }

    let area_of = |of: &ShownRpus| Area::of(of.set.active_area);
    let chosen = alike(tracks.iter().map(area_of));
    let choice = super::picker(
        focus,
        ACTIVE_AREA,
        Area::ALL.to_vec(),
        chosen,
        move |area| edit(VideoEdit::Area(area)),
    )
    .placeholder(MIXED)
    .hint(Area::hint);
    let area_hint = Some("Position of the picture inside any black bars (L5)");
    if chosen == Some(Area::Offsets) {
        let offset = |at: Side| {
            let of_track = |of: &ShownRpus| Some(of.set.active_area?.offsets()[at as usize]);
            alike(tracks.iter().map(of_track)).flatten()
        };
        let set = move |side| move |n| edit(VideoEdit::Offset(side, n));
        let fields = [
            (LEFT, "L", "Left", Side::Left),
            (RIGHT, "R", "Right", Side::Right),
            (TOP, "T", "Top", Side::Top),
            (BOTTOM, "B", "Bottom", Side::Bottom),
        ]
        .map(|(id, label, hint, side)| number(focus, id, label, hint, offset(side), set(side)));
        rows.push(super::labelled("Active area", area_hint, choice));
        rows.push(row(fields).spacing(8).into());
    } else {
        let current = alike(tracks.iter().map(|of| of.active_area));
        let current = current.map_or_else(|| MIXED.to_owned(), |of| or_none(of.map(area)));
        let line = row![choice, fact(current)].spacing(8).align_y(Center);
        rows.push(super::labelled("Active area", area_hint, line));
    }

    let edited = |of: &ShownRpus| match of.set.level6 {
        Some(_) => Level6Choice::Edit,
        None => Level6Choice::Keep,
    };
    let chosen = alike(tracks.iter().map(edited));
    let choice = super::picker(
        focus,
        LEVEL6,
        Level6Choice::ALL.to_vec(),
        chosen,
        move |l6| edit(VideoEdit::Level6(l6 == Level6Choice::Edit)),
    )
    .placeholder(MIXED);
    let l6_hint =
        Some("HDR10 fallback values (mastering display peak and floor, MaxCLL and MaxFALL)");
    rows.push(super::labelled("L6", l6_hint, choice));
    if chosen == Some(Level6Choice::Edit) {
        let value = |of: fn(&Level6) -> u16| {
            let of_track = |shown: &ShownRpus| shown.set.level6.as_ref().map(of);
            alike(tracks.iter().map(of_track)).flatten()
        };
        let set = move |field| move |n| edit(VideoEdit::Luminance(field, n));
        let fields = [
            number(
                focus,
                MAX,
                "MAX",
                "Mastering display peak (nits)",
                value(|l6| l6.max_display_mastering_luminance),
                set(Luminance::Max),
            ),
            number(
                focus,
                MIN,
                "MIN",
                "Mastering display floor (0.0001 nits)",
                value(|l6| l6.min_display_mastering_luminance),
                set(Luminance::Min),
            ),
            number(
                focus,
                CLL,
                "CLL",
                "MaxCLL, brightest pixel (nits)",
                value(|l6| l6.max_content_light_level),
                set(Luminance::Cll),
            ),
            number(
                focus,
                FALL,
                "FALL",
                "MaxFALL, brightest frame average (nits)",
                value(|l6| l6.max_frame_average_light_level),
                set(Luminance::Fall),
            ),
        ];
        rows.push(row(fields).spacing(8).into());
    } else {
        let kept = alike(tracks.iter().map(|of| of.level6));
        let kept = kept.map_or_else(
            || MIXED.to_owned(),
            |kept| or_none(kept.as_ref().map(level6)),
        );
        rows.push(super::indented(fact(kept)));
    }

    rows
}

fn or_none(value: Option<String>) -> String {
    value.unwrap_or_else(|| "none".to_owned())
}

/// The header's line: the profiles of the Dolby Vision line of CHANGES for
/// the track, such as `P8.1 → P10.1`. Without that line, the track reads
/// as it is. A track without Dolby Vision reads `none`
pub(super) fn summary(facts: &Facts) -> String {
    summary_of(facts.from, facts.enhancement, facts.change.as_ref())
}

/// The same, of a track that came with the profile `from` and the layer
/// `enhancement`
pub(super) fn summary_of(
    from: Option<DvProfile>,
    enhancement: Option<Enhancement>,
    change: Option<&TransformChange>,
) -> String {
    let Some(change) = change else {
        let none = || "none".to_owned();
        return from.map_or_else(none, |profile| profile_and_layer(profile, enhancement));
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
