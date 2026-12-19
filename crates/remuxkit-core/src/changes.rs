use std::borrow::Cow;

use crate::estimate::encoded_size;
use crate::languages;
use crate::ops::mux::left_out_of_the_output;
use crate::plan::PlanContext;
use crate::probe::display::{file_name, format_size};
use crate::probe::{
    ContainerInfo, DvProfile, Enhancement, Level6, MediaInfo, TrackCommon, TrackKind, VideoTrack,
};
use crate::span::{Line, Part, Role, Span};
use crate::spec::{
    self, AudioEncode, AudioIntents, ChapterChange, Destination, Edit, ExtractRef, Extraction,
    Hdr10Plus, HdrMetadataFiles, Intents, Preset, RemuxSpec, RpuSource, TrackFlag, TrackRef,
    TrackSelection, VideoEncode, VideoIntents, WrittenInto, attachment_name, bakes_fel,
    derived_baseline, gains_record, has_hdr10plus, implied_dolby_vision, kbps_label, kept_values,
    output_codec, quality_label, rpu_of_source, rpus_without_record, starting_rpu,
};

/// How the output differs from the source
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Change {
    Title {
        from: Option<String>,
        to: Option<String>,
    },
    Drop {
        track: TrackRef,
        kind: TrackKind,
        /// The track's size, when the probe knows it
        saves: Option<u64>,
    },
    /// A track the input does not have. It is borrowed from an extra, or
    /// it is a derived track
    Add {
        track: TrackRef,
        kind: TrackKind,
        /// The track's size, when it is known. It is what the probe says
        /// of a borrowed track, and the encode's estimated size for a
        /// derived one
        size: Option<u64>,
    },
    /// Kept tracks leave source order
    Reorder,
    /// The class's default tracks change; both sides list kept tracks in
    /// output order, since files often flag several.
    Default {
        kind: TrackKind,
        from: Vec<TrackRef>,
        to: Vec<TrackRef>,
    },
    /// Every flag but default
    Flag {
        track: TrackRef,
        kind: TrackKind,
        flag: TrackFlag,
        set: bool,
    },
    Language {
        track: TrackRef,
        kind: TrackKind,
        from: Option<String>,
        to: String,
    },
    Name {
        track: TrackRef,
        kind: TrackKind,
        from: Option<String>,
        to: Option<String>,
    },
    /// A track's content changed on its way out
    Transform {
        track: TrackRef,
        kind: TrackKind,
        /// Whether the output container carries the transformed track:
        /// only a container written anew does, in place it keeps its own
        kept: bool,
        /// Whether an extraction carries it
        extracted: bool,
        change: TransformChange,
    },
    /// A track written to a file of its own
    Extract {
        track: TrackRef,
        kind: TrackKind,
        path: std::path::PathBuf,
        /// The file's size, when it is known. It is the track's size, or
        /// the estimated size of its encode
        size: Option<u64>,
    },
    /// What the job makes of the input's chapters
    Chapters(ChapterChange),
    /// The chapters written to a chapter file
    ExtractChapters { path: std::path::PathBuf },
    /// An input attachment left out of the output's set
    DropAttachment {
        id: u64,
        filename: Option<String>,
        /// The attachment's size, when the probe knows it
        size: Option<u64>,
    },
    /// A file attached to the output
    Attach {
        path: std::path::PathBuf,
        /// The name stored in the output
        name: String,
        /// The file's size on disk, when it exists
        size: Option<u64>,
    },
    /// An input attachment written to a file of its own
    ExtractAttachment {
        id: u64,
        path: std::path::PathBuf,
        /// The attachment's size, when the probe knows it
        size: Option<u64>,
    },
    /// A video track's RPUs written to a file of their own
    ExtractRpu {
        track: TrackRef,
        path: std::path::PathBuf,
    },
    /// A video track's HDR10+ metadata written to a file of its own
    ExtractHdr10Plus {
        track: TrackRef,
        path: std::path::PathBuf,
    },
}

/// One thing a transform does to the track
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum TransformChange {
    /// The profile, and the enhancement layer when the profile stays
    DolbyVision {
        /// `None` for a track without Dolby Vision
        from: Option<DvProfile>,
        from_layer: Option<Enhancement>,
        /// `None` once the Dolby Vision is removed
        to: Option<DvProfile>,
        to_layer: Option<Enhancement>,
    },
    /// Where the RPUs come from, when not the track
    RpuSource(spec::RpuSource),
    /// The L5 offsets: left, right, top, bottom
    ActiveArea {
        from: Option<[u16; 4]>,
        to: [u16; 4],
    },
    Level6 {
        from: Option<Level6>,
        to: Level6,
    },
    /// The DM version: 1 is CM v2.9, 2 is CM v4.0
    CmVersion {
        from: u8,
        to: u8,
    },
    /// The ST 2094-40 SEI messages dropped, or taken from a file
    Hdr10Plus(spec::Hdr10Plus),
    /// The timestamps stretched, then shifted, by the muxer
    TrackSync(spec::TrackSync),
    /// The track encoded anew; `from` is its codec as ffprobe names it
    AudioEncode {
        from: String,
        to: AudioEncode,
    },
    /// The track encoded anew; `from` is its codec as ffprobe names it
    VideoEncode {
        from: String,
        to: VideoEncode,
        /// The width and height of the cropped picture, when the encode
        /// crops it
        cropped: Option<(u32, u32)>,
        /// The width and height of the scaled picture, when the encode
        /// scales it down
        scaled: Option<(u32, u32)>,
        /// Whether the encode bakes the track's two layers into one
        baked: bool,
    },
}

impl TransformChange {
    /// The metadata extraction of `track` the change shows in: its RPUs for
    /// a Dolby Vision change, its HDR10+ metadata for an HDR10+ one. `None`
    /// for a change only the stream shows
    fn shown_in(&self, track: TrackRef) -> Option<ExtractRef> {
        match self {
            TransformChange::DolbyVision { .. }
            | TransformChange::RpuSource(_)
            | TransformChange::ActiveArea { .. }
            | TransformChange::Level6 { .. }
            | TransformChange::CmVersion { .. } => Some(ExtractRef::Rpu(track)),
            TransformChange::Hdr10Plus(_) => Some(ExtractRef::Hdr10Plus(track)),
            TransformChange::TrackSync(_)
            | TransformChange::AudioEncode { .. }
            | TransformChange::VideoEncode { .. } => None,
        }
    }
}

impl Change {
    /// Whether realizing this change takes a full remux, or
    /// whether an edit in place can apply it to the file
    pub fn needs_remux(&self) -> bool {
        match self {
            Change::Drop { .. } | Change::Add { .. } | Change::Reorder => true,
            // a transform nothing carries does not need to be realized
            Change::Transform {
                kept, extracted, ..
            } => *kept || !extracted,
            Change::Title { .. }
            | Change::Default { .. }
            | Change::Flag { .. }
            | Change::Language { .. }
            | Change::Name { .. }
            | Change::Chapters(_)
            | Change::ExtractChapters { .. }
            | Change::Extract { .. }
            | Change::DropAttachment { .. }
            | Change::Attach { .. }
            | Change::ExtractAttachment { .. }
            | Change::ExtractRpu { .. }
            | Change::ExtractHdr10Plus { .. } => false,
        }
    }

    /// The FlagDefault values a `Default` change writes: off on each track
    /// that loses the flag, on on each that gains it. Empty for any other
    /// change
    pub fn default_flag_edits(&self) -> Vec<(TrackRef, bool)> {
        let Change::Default { from, to, .. } = self else {
            return Vec::new();
        };
        let lost = from.iter().filter(|t| !to.contains(t)).map(|t| (*t, false));
        let gained = to.iter().filter(|t| !from.contains(t)).map(|t| (*t, true));

        lost.chain(gained).collect()
    }

    /// Whether the change is to the container at all: an extraction leaves
    /// it as it is, and so does a transform it does not carry
    pub fn touches_container(&self) -> bool {
        match self {
            Change::Extract { .. }
            | Change::ExtractChapters { .. }
            | Change::ExtractAttachment { .. }
            | Change::ExtractRpu { .. }
            | Change::ExtractHdr10Plus { .. } => false,
            Change::Transform { kept, .. } => *kept,
            _ => true,
        }
    }

    /// The track the change is about
    pub fn track(&self) -> Option<TrackRef> {
        match self {
            Change::Drop { track, .. }
            | Change::Add { track, .. }
            | Change::Flag { track, .. }
            | Change::Language { track, .. }
            | Change::Name { track, .. }
            | Change::Transform { track, .. }
            | Change::Extract { track, .. }
            | Change::ExtractRpu { track, .. }
            | Change::ExtractHdr10Plus { track, .. } => Some(*track),
            Change::Title { .. }
            | Change::Reorder
            | Change::Default { .. }
            | Change::Chapters(_)
            | Change::ExtractChapters { .. }
            | Change::DropAttachment { .. }
            | Change::Attach { .. }
            | Change::ExtractAttachment { .. } => None,
        }
    }
}

impl Change {
    /// The line as spans: the wording every frontend shares, with the
    /// parts marked for one that lays them out in columns
    pub fn spans(&self) -> Vec<Span> {
        let line = Line::new();
        match self {
            Change::Title { from, to } => {
                line.verb("title")
                    .joiner(": ")
                    .text(format!("{} → {}", quoted(from), quoted(to)))
            }
            Change::Drop { track, kind, saves } => line
                .verb("drop")
                .joiner(" ")
                .subject(*kind, *track)
                .maybe(*saves, |line, bytes| {
                    line.joiner(" (")
                        .quiet(format!("saves {}", format_size(bytes)))
                        .joiner(")")
                }),
            Change::Add { track, kind, size } => line
                .verb("add")
                .joiner(" ")
                .subject(*kind, *track)
                .maybe(*size, |line, bytes| {
                    line.joiner(" (").quiet(format_size(bytes)).joiner(")")
                }),
            Change::Reorder => line.verb("reorder").joiner(" ").text("tracks"),
            Change::Default { kind, from, to } => line
                .verb("default")
                .joiner(" ")
                .class(Some(*kind))
                .joiner(": ")
                .refs(from)
                .joiner(" ")
                .text("→")
                .joiner(" ")
                .refs(to),
            Change::Flag {
                track,
                kind,
                flag,
                set,
            } => line
                .subject(*kind, *track)
                .joiner(": ")
                .verb(if *set { "set" } else { "clear" })
                .joiner(" ")
                .text(flag.to_string()),
            Change::Language {
                track,
                kind,
                from,
                to,
            } => line
                .subject(*kind, *track)
                .joiner(" ")
                .verb("language")
                .joiner(": ")
                .text(format!("{} → {to}", from.as_deref().unwrap_or("none"))),
            Change::Name {
                track,
                kind,
                from,
                to,
            } => line
                .subject(*kind, *track)
                .joiner(" ")
                .verb("name")
                .joiner(": ")
                .text(format!("{} → {}", quoted(from), quoted(to))),
            Change::Transform {
                track,
                kind,
                change,
                ..
            } => {
                let line = line.subject(*kind, *track).joiner(" ");
                change.spans().into_iter().fold(line, Line::push)
            }
            Change::Extract {
                track,
                kind,
                path,
                size,
            } => line
                .verb("extract")
                .joiner(" ")
                .subject(*kind, *track)
                .joiner(" · ")
                .text(file_name(path))
                .maybe(*size, |line, bytes| {
                    line.joiner(" · ").quiet(format_size(bytes))
                }),
            Change::Chapters(ChapterChange::Dropped) => {
                line.verb("drop").joiner(" ").text("chapters")
            }
            Change::Chapters(ChapterChange::Edited {
                renamed,
                moved,
                added,
                removed,
            }) => {
                let counts = [
                    (renamed, "renamed"),
                    (moved, "moved"),
                    (added, "added"),
                    (removed, "removed"),
                ];
                let counted = counts.iter().filter(|(count, _)| **count > 0);
                let counted: Vec<String> = counted
                    .map(|(count, what)| format!("{count} {what}"))
                    .collect();
                // a list that changes no chapter still puts them in the
                // order of their times
                let what = match counted.is_empty() {
                    true => "in time order".to_owned(),
                    false => counted.join(", "),
                };
                line.verb("chapters").joiner(": ").text(what)
            }
            Change::Chapters(ChapterChange::OfFile { path, chapters }) => line
                .verb("chapters")
                .joiner(": ")
                .maybe(*chapters, |line, count| {
                    line.text(count.to_string()).joiner(" · ")
                })
                .text(file_name(path)),
            Change::ExtractChapters { path } => line
                .verb("extract")
                .joiner(" ")
                .text("chapters")
                .joiner(" · ")
                .text(file_name(path)),
            Change::DropAttachment { id, filename, size } => line
                .verb("drop")
                .joiner(" ")
                .class(None)
                .joiner(" ")
                .push(Span::text(format!("#{id}")).in_part(Part::Subject))
                .maybe(filename.as_deref(), |line, name| {
                    line.joiner(" · ").text(name)
                })
                .maybe(*size, |line, bytes| {
                    line.joiner(" · ").quiet(format_size(bytes))
                }),
            Change::ExtractAttachment { id, path, size } => line
                .verb("extract")
                .joiner(" ")
                .class(None)
                .joiner(" ")
                .push(Span::text(format!("#{id}")).in_part(Part::Subject))
                .joiner(" · ")
                .text(file_name(path))
                .maybe(*size, |line, bytes| {
                    line.joiner(" · ").quiet(format_size(bytes))
                }),
            Change::ExtractRpu { track, path } => line
                .verb("extract")
                .joiner(" ")
                .subject(TrackKind::Video, *track)
                .joiner(" ")
                .span(Role::DolbyVision, "RPU")
                .joiner(" · ")
                .text(file_name(path)),
            Change::ExtractHdr10Plus { track, path } => line
                .verb("extract")
                .joiner(" ")
                .subject(TrackKind::Video, *track)
                .joiner(" ")
                .span(Role::Hdr, "HDR10+")
                .joiner(" · ")
                .text(file_name(path)),
            Change::Attach { name, size, .. } => line
                .verb("attach")
                .joiner(" ")
                .text(name)
                .maybe(*size, |line, bytes| {
                    line.joiner(" · ").quiet(format_size(bytes))
                }),
        }
        .finish()
    }
}

impl TransformChange {
    /// The change's part of its track's line, after the track: the verb and
    /// what changes
    pub fn spans(&self) -> Vec<Span> {
        let line = Line::new();
        let none = || "none".to_owned();
        match self {
            TransformChange::DolbyVision {
                from,
                from_layer,
                to,
                to_layer,
            } => {
                // the layers are named when they are what changes
                let layered = to == from;
                let was = from.map_or_else(none, |p| {
                    profile_and_layer(p, from_layer.filter(|_| layered))
                });
                let becomes =
                    to.map_or_else(none, |p| profile_and_layer(p, to_layer.filter(|_| layered)));
                line.verb("Dolby Vision")
                    .joiner(": ")
                    .span(Role::DolbyVision, format!("{was} → {becomes}"))
            }
            TransformChange::RpuSource(source) => {
                let line = line.verb("RPU").joiner(": ");
                match source {
                    RpuSource::Track => line.text("the track's own"),
                    RpuSource::File(path) => line.text(format!("from {}", file_name(path))),
                    RpuSource::Hdr10Plus { peak, file } => {
                        let from = file
                            .as_deref()
                            .map_or_else(|| "HDR10+".to_owned(), file_name);
                        line.text(format!("from {from}"))
                            .joiner(" · ")
                            .quiet(peak.to_string())
                    }
                    RpuSource::MeasuredHdr10Plus { peak } => line
                        .text("from measured HDR10+")
                        .joiner(" · ")
                        .quiet(peak.to_string()),
                }
            }
            TransformChange::ActiveArea { from, to } => line
                .verb("active area")
                .joiner(": ")
                .text(format!("{} → {}", from.map_or_else(none, area), area(*to))),
            TransformChange::Level6 { from, to } => line.verb("L6").joiner(": ").text(format!(
                "{} → {}",
                from.as_ref().map_or_else(none, level6),
                level6(to)
            )),
            TransformChange::CmVersion { from, to } => {
                line.verb("CM")
                    .joiner(": ")
                    .text(format!("{} → {}", cm(*from), cm(*to)))
            }
            TransformChange::Hdr10Plus(Hdr10Plus::Drop) => {
                line.verb("HDR10+").joiner(": ").span(Role::Hdr, "dropped")
            }
            TransformChange::Hdr10Plus(Hdr10Plus::File(path)) => line
                .verb("HDR10+")
                .joiner(": ")
                .text(format!("from {}", file_name(path))),
            TransformChange::Hdr10Plus(Hdr10Plus::Measured) => {
                line.verb("HDR10+").joiner(": ").span(Role::Hdr, "measured")
            }
            TransformChange::TrackSync(sync) => {
                line.verb("sync").joiner(": ").text(sync.to_string())
            }
            // both codecs in ffprobe's names, as `probe` prints them
            TransformChange::AudioEncode { from, to } => line
                .verb("encode")
                .joiner(": ")
                .span(Role::Strong, from.as_str())
                .joiner(" ")
                .text("→")
                .joiner(" ")
                .span(Role::Strong, to.codec.probe_name())
                .maybe(to.bitrate_kbps, |line, kbps| {
                    line.joiner(" · ").quiet(kbps_label(kbps))
                })
                .maybe(to.downmix, |line, downmix| {
                    line.joiner(" · ").quiet(downmix.to_string())
                }),
            TransformChange::VideoEncode {
                from,
                to,
                cropped,
                scaled,
                baked,
            } => line
                .verb("encode")
                .joiner(": ")
                .span(Role::Strong, from.as_str())
                .joiner(" ")
                .text("→")
                .joiner(" ")
                .span(Role::Strong, to.codec.probe_name())
                .maybe(
                    to.encoder.on_gpu().then_some(to.encoder.label()),
                    |line, encoder| line.joiner(" · ").quiet(encoder),
                )
                .joiner(" · ")
                .quiet(settings_label(to))
                .maybe(to.settings.preset(), |line, preset| {
                    line.joiner(" · ").quiet(preset_label(preset))
                })
                .maybe(to.settings.parallelism(), |line, level| {
                    line.joiner(" · ").quiet(format!("parallelism {level}"))
                })
                .maybe(*cropped, |line, (width, height)| {
                    line.joiner(" · ").quiet(format!("crop {width}×{height}"))
                })
                .maybe(*scaled, |line, (width, height)| {
                    line.joiner(" · ").quiet(format!("{width}×{height}"))
                })
                .maybe(baked.then_some(()), |line, ()| {
                    line.joiner(" · ").quiet("FEL baked")
                }),
        }
        .finish()
    }
}

/// The pieces a change line is made of
impl Line {
    /// The class word of the subject
    fn class(self, kind: Option<TrackKind>) -> Line {
        let name = kind.map_or_else(|| "attachment".to_owned(), |k| k.to_string());
        self.push(Span::new(Role::Kind(kind), name).in_part(Part::Subject))
    }

    /// `audio #3`: the track the change is about
    fn subject(self, kind: TrackKind, track: TrackRef) -> Line {
        self.class(Some(kind))
            .joiner(" ")
            .push(Span::new(Role::Track(track), format!("#{track}")).in_part(Part::Subject))
    }

    /// `#1, #B0`, or `none`
    fn refs(self, tracks: &[TrackRef]) -> Line {
        if tracks.is_empty() {
            return self.text("none");
        }

        let last = tracks.len() - 1;
        tracks.iter().enumerate().fold(self, |line, (i, track)| {
            let comma = if i < last { "," } else { "" };
            let line = if i > 0 { line.joiner(" ") } else { line };
            line.push(Span::new(Role::Track(*track), format!("#{track}{comma}")))
        })
    }
}

/// The dry-run wording
impl std::fmt::Display for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::span::plain(&self.spans()))
    }
}

/// `"The Title"`, or `none` when absent
fn quoted(s: &Option<String>) -> String {
    match s {
        Some(s) => format!("\"{s}\""),
        None => "none".to_owned(),
    }
}

/// `P8.1`, without the compatibility words the probe's display adds
pub fn profile(profile: DvProfile) -> String {
    match profile {
        DvProfile::P8 { compat_id } => format!("P8.{compat_id}"),
        DvProfile::P10 { compat_id } => format!("P10.{compat_id}"),
        other => other.to_string(),
    }
}

/// `P7 FEL`, or the profile alone without a layer
pub fn profile_and_layer(p: DvProfile, layer: Option<Enhancement>) -> String {
    match layer {
        Some(layer) => format!("{} {}", profile(p), enhancement(layer)),
        None => profile(p),
    }
}

pub fn enhancement(layer: Enhancement) -> &'static str {
    match layer {
        Enhancement::Mel => "MEL",
        Enhancement::Fel => "FEL",
    }
}

/// `0/0/280/280`: left, right, top, bottom
pub fn area(offsets: [u16; 4]) -> String {
    offsets
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("/")
}

/// `4000/50/5183/1180`: the mastering display's maximum and minimum,
/// MaxCLL and MaxFALL
pub fn level6(l6: &Level6) -> String {
    format!(
        "{}/{}/{}/{}",
        l6.max_display_mastering_luminance,
        l6.min_display_mastering_luminance,
        l6.max_content_light_level,
        l6.max_frame_average_light_level
    )
}

/// `v2.9` or `v4.0`, from the DM version
pub fn cm(dm_version: u8) -> String {
    match dm_version {
        2 => "v4.0",
        _ => "v2.9",
    }
    .to_owned()
}

/// An encode's settings as its change line names them: the quality of a
/// simple setting, such as `crf 18`, and the line of an expert one. The
/// name of a saved set stands in quotes in the place of its line
fn settings_label(encode: &VideoEncode) -> String {
    if let Some(name) = encode.settings.saved_set() {
        return format!("\"{name}\"");
    }

    match encode.expert_line() {
        Some(line) if line.is_empty() => "no parameters".to_owned(),
        Some(line) => line,
        None => quality_label(encode),
    }
}

/// A preset as a change line names it: `slow`, `preset 6`, `p7`
fn preset_label(preset: Preset) -> String {
    match preset {
        Preset::X265(_) | Preset::Nvenc(_) => preset.to_string(),
        Preset::SvtAv1(_) => format!("preset {preset}"),
    }
}

/// The transform's lines, one per thing it does, when the probe knows
/// what the track is now. Otherwise there is nothing true to print, and
/// `validate` reports why
fn transform_changes(
    track: TrackRef,
    kind: TrackKind,
    kept: bool,
    spec: &RemuxSpec,
    intents: &Intents,
    probe: &MediaInfo,
    files: &HdrMetadataFiles,
) -> Vec<Change> {
    // an intent on a track of another kind is validate's to report
    if kind != intents.kind() {
        return Vec::new();
    }

    let mut changes: Vec<TransformChange> = Vec::new();
    if let Intents::Audio(AudioIntents {
        encode: Some(to), ..
    }) = intents
        && let Some(audio) = probe.audio(track.id)
    {
        changes.push(TransformChange::AudioEncode {
            from: audio.common.codec.clone(),
            to: *to,
        });
    }
    if let Some(sync) = intents.sync().filter(|s| !s.asks_nothing()) {
        changes.push(TransformChange::TrackSync(sync));
    }
    if let Some(set) = intents.video()
        && let Some(video) = probe.video(track.id)
    {
        let written_into = spec.written_into(track);
        changes.extend(video_changes(
            set,
            video,
            &probe.container,
            files,
            written_into,
        ));
    }

    changes
        .into_iter()
        .map(|change| Change::Transform {
            track,
            kind,
            kept,
            extracted: spec.extraction_carries(track, change.shown_in(track)),
            change,
        })
        .collect()
}

/// What the set intents do to `video`, the track as the probe saw it.
/// `container` is the file the track is in. `files` holds what a picked
/// RPU and/or HDR10+ file was read to hold. `written_into` is the file
/// that holds the output's copy of the track. An encode without a Dolby
/// Vision intent gets the line of the pass it implies
/// (`implied_dolby_vision`), such as P8.1 → P10.1 into AV1. A bare stream's
/// track whose RPUs have no record gets the line of the record a Matroska
/// file gives it (`recorded_by_the_mux`), such as P10 → P10.1
fn video_changes(
    set: &VideoIntents,
    video: &VideoTrack,
    container: &ContainerInfo,
    files: &HdrMetadataFiles,
    written_into: WrittenInto,
) -> Vec<TransformChange> {
    let mut changes = Vec::new();

    if let Some(to) = &set.encode {
        let (width, height) = video.shown_size();
        let cropped = to.crop.map(|crop| crop.cropped_size(width, height));
        let unscaled = cropped.unwrap_or((width, height));
        let encoded = to.picture_size(width, height);
        changes.push(TransformChange::VideoEncode {
            from: video.common.codec.clone(),
            to: to.clone(),
            cropped,
            scaled: (encoded != unscaled).then_some(encoded),
            baked: bakes_fel(to, video, container),
        });
    }
    let into_webm = written_into == WrittenInto::Webm;
    let implied = implied_dolby_vision(video, set, container, into_webm);
    let gained = recorded_by_the_mux(video, set, container, written_into);
    let dolby_vision = (set.dolby_vision.as_ref())
        .or(implied.as_ref())
        .or(gained.as_ref());
    if let Some(dv) = dolby_vision {
        // a track without a record names no compatibility id. An output
        // that gives it none names it after its RPUs
        let from = match rpus_without_record(video) && !gains_record(video, written_into) {
            true => rpu_of_source(&RpuSource::Track, video, files).1,
            false => video.hdr.dolby_vision_profile(),
        };

        // there is nothing true to print of a file that was not read, and
        // `validate` reports why
        let (rpu, profile) = starting_rpu(dv, video, files);

        if let Some(profile) = profile {
            let from_layer = video.rpu.and_then(|r| r.enhancement);
            let codec = output_codec(video, set.encode.as_ref());
            let to = dv.target.output_profile(profile, codec, video);
            let to_layer = dv.target.enhancement(rpu.and_then(|r| r.enhancement));
            if (from, from_layer) != (to, to_layer) {
                changes.push(TransformChange::DolbyVision {
                    from,
                    from_layer,
                    to,
                    to_layer,
                });
            }
        }
        if dv.source != RpuSource::Track {
            changes.push(TransformChange::RpuSource(dv.source.clone()));
        }
        if profile.is_some() {
            if let Some(area) = dv.active_area {
                changes.push(TransformChange::ActiveArea {
                    from: rpu.and_then(|r| r.active_area),
                    to: area.offsets(),
                });
            }
            if let Some(l6) = dv.level6 {
                changes.push(TransformChange::Level6 {
                    from: rpu.and_then(|r| r.level6),
                    to: l6,
                });
            }
            if dv.cm_version.is_some() {
                // a generated RPU is CM v4.0
                changes.push(TransformChange::CmVersion {
                    from: rpu.map_or(2, |r| r.dm_version),
                    to: 1,
                });
            }
        }
    }
    match &set.hdr10plus {
        // a drop from frames that carry none changes nothing
        Some(Hdr10Plus::Drop) if !has_hdr10plus(video) => {}
        Some(hdr10plus) => changes.push(TransformChange::Hdr10Plus(hdr10plus.clone())),
        None => {}
    }

    changes
}

/// The Dolby Vision pass a bare stream's track takes in a Matroska file
/// without a Dolby Vision intent of `set`, when its RPUs have no record.
/// Its RPUs are kept, and the file gains their record: the mux writes one
/// over a bare HEVC stream, and an IVF file's track gets the one a pass
/// writes, from the pass or from remuxkit's muxer. `container` is the file
/// the track is in. `written_into` is the file that holds the output's copy
/// of the track
fn recorded_by_the_mux(
    video: &VideoTrack,
    set: &VideoIntents,
    container: &ContainerInfo,
    written_into: WrittenInto,
) -> Option<spec::DolbyVision> {
    let recorded = set.dolby_vision.is_none()
        && set.encode.is_none()
        && container.is_bare_stream()
        && gains_record(video, written_into);

    recorded.then(spec::DolbyVision::default)
}

/// The Dolby Vision line of what the set intents do to `video`, as CHANGES
/// prints it. `None` when the profile and the layer stay. `None` too while
/// the RPUs the pass starts from are unknown, such as a file not yet read.
/// `container` is the file the track is in. `files` holds what a picked
/// RPU and/or HDR10+ file was read to hold. `written_into` is the file
/// that holds the output's copy of the track (`RemuxSpec::written_into`)
pub fn dolby_vision_change(
    set: &VideoIntents,
    video: &VideoTrack,
    container: &ContainerInfo,
    files: &HdrMetadataFiles,
    written_into: WrittenInto,
) -> Option<TransformChange> {
    video_changes(set, video, container, files, written_into)
        .into_iter()
        .find(|change| matches!(change, TransformChange::DolbyVision { .. }))
}

/// Calculates the differences between the sources and the resulting
/// file
pub fn changes(spec: &RemuxSpec, context: &PlanContext) -> Vec<Change> {
    let context = &*crate::ops::as_the_mux_feeds(spec, context);
    let probes = &context.sources;
    let mut out = Vec::new();
    let input = &probes[0];

    let source_title = present(input.container.title.as_deref());
    match &spec.title {
        Edit::Keep => {}
        Edit::Set(title) if source_title == Some(title.as_str()) => {}
        Edit::Set(title) => out.push(Change::Title {
            from: source_title.map(str::to_owned),
            to: Some(title.clone()),
        }),
        Edit::Clear => {
            if let Some(from) = source_title {
                out.push(Change::Title {
                    from: Some(from.to_owned()),
                    to: None,
                });
            }
        }
    }

    // every selectable track of every source, in source order, with its size
    let source: Vec<(TrackRef, TrackKind, &TrackCommon, Option<u64>)> = probes
        .iter()
        .enumerate()
        .flat_map(|(source, probe)| {
            probe.selectable().map(move |(kind, common)| {
                let id = u64::from(common.index);
                (
                    TrackRef::new(source, id),
                    kind,
                    common,
                    probe.track_size(common),
                )
            })
        })
        .collect();

    let derived_tracks = spec.derived_tracks();
    for &(track, kind, common, size) in &source {
        // an encoded track has the encode's estimated size, not the
        // track's
        let probe = &probes[track.source];
        let encode_size = |track: TrackRef| {
            let encode = spec.transform(track).and_then(Intents::encode);
            encode.map(|encode| encoded_size(&encode, common, probe))
        };
        let file_size = encode_size(track).unwrap_or(size);

        let selected = spec.tracks.iter().find(|t| t.track_ref() == track);
        match (selected, track.source) {
            (None, 0) => out.push(Change::Drop {
                track,
                kind,
                saves: size,
            }),
            (None, _) => {}
            (Some(selected), 0) => track_changes(&mut out, selected, kind, common),
            (Some(selected), _) => {
                out.push(Change::Add {
                    track,
                    kind,
                    size: file_size,
                });
                track_changes(&mut out, selected, kind, common);
            }
        }

        out.extend(transform_and_extraction_changes(
            spec, context, track, kind, file_size,
        ));

        // the lines of a derived track come right after its source track's
        for &derived in derived_tracks.iter().filter(|d| d.base() == track) {
            let derived_size = encode_size(derived).flatten();
            if let Some(selected) = spec.tracks.iter().find(|t| t.track_ref() == derived) {
                out.push(Change::Add {
                    track: derived,
                    kind,
                    size: derived_size,
                });
                track_changes(&mut out, selected, kind, &derived_baseline(common));
            }

            out.extend(transform_and_extraction_changes(
                spec,
                context,
                derived,
                kind,
                derived_size,
            ));
        }
    }

    for kind in [TrackKind::Video, TrackKind::Audio, TrackKind::Subtitle] {
        // kept tracks of the class in output order, each with the values
        // its `Keep` edits keep
        let kept: Vec<(&TrackSelection, Cow<'_, TrackCommon>)> = spec
            .tracks
            .iter()
            .filter(|t| t.kind == kind)
            .filter_map(|t| {
                let track = t.track_ref();
                let (_, _, common, _) =
                    (source.iter()).find(|(probed, ..)| *probed == track.base())?;
                Some((t, kept_values(track, common)))
            })
            .collect();

        // the input's own set, and the set the spec produces
        let from: Vec<TrackRef> = kept
            .iter()
            .filter(|(t, c)| t.source == 0 && c.default)
            .map(|(t, _)| t.track_ref())
            .collect();
        let to: Vec<TrackRef> = kept
            .iter()
            .filter(|(t, c)| t.default.unwrap_or(c.default))
            .map(|(t, _)| t.track_ref())
            .collect();

        // a class the input keeps no track of has no set to diverge from:
        // a borrowed track's own flag rides along with its `add`, unless
        // the user chose a default outright
        let baseline = kept
            .iter()
            .any(|(t, _)| t.source == 0 || t.default == Some(true));

        if from != to && baseline {
            out.push(Change::Default { kind, from, to });
        }
    }

    // refs order by (source, id): source order, with the extras appended
    let kept: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
    if !kept.is_sorted() {
        out.push(Change::Reorder);
    }

    if let Some(change) = (spec.chapters).change(&input.chapters, &context.chapter_files) {
        out.push(Change::Chapters(change));
    }

    for extraction in &spec.extracts {
        if let Extraction::Chapters { path } = extraction {
            out.push(Change::ExtractChapters { path: path.clone() });
        }
    }

    for a in &input.attachments {
        if !spec.kept_attachments().any(|id| id == a.id) {
            out.push(Change::DropAttachment {
                id: a.id,
                filename: a.filename.clone(),
                size: a.size,
            });
        }
        let extracted = spec.extracts.iter().find_map(|e| match e {
            Extraction::Attachment { id, path } if *id == a.id => Some(path),
            _ => None,
        });
        if let Some(path) = extracted {
            out.push(Change::ExtractAttachment {
                id: a.id,
                path: path.clone(),
                size: a.size,
            });
        }
    }

    for (path, name) in spec.attached_files() {
        out.push(Change::Attach {
            path: path.to_owned(),
            name: attachment_name(path, name),
            size: std::fs::metadata(path).ok().map(|m| m.len()),
        });
    }

    // a track the output leaves out has no change in it but its
    // extractions
    out.retain(|change| {
        let extraction = matches!(
            change,
            Change::Extract { .. } | Change::ExtractRpu { .. } | Change::ExtractHdr10Plus { .. }
        );
        let left_out = change.track().is_some_and(|track| {
            let probe = probes.get(track.source);
            probe.is_some_and(|probe| left_out_of_the_output(spec, probe, track).is_some())
        });

        extraction || !left_out
    });

    out
}

/// The lines of the transform of `track`, then of its extractions.
/// `file_size` is the size of the track's extracted file
fn transform_and_extraction_changes(
    spec: &RemuxSpec,
    context: &PlanContext,
    track: TrackRef,
    kind: TrackKind,
    file_size: Option<u64>,
) -> Vec<Change> {
    let mut out = Vec::new();
    // a video track without a transform may still gain a record
    let unset = Intents::Video(VideoIntents::default());
    let video = (kind == TrackKind::Video).then_some(&unset);
    if let Some(intents) = spec.transform(track).or(video) {
        let selected = spec.tracks.iter().any(|t| t.track_ref() == track);
        let kept = selected && matches!(spec.destination, Destination::NewFile { .. });
        let probe = &context.sources[track.source];
        out.extend(transform_changes(
            track,
            kind,
            kept,
            spec,
            intents,
            probe,
            &context.files,
        ));
    }

    // extractions should be kept last here so they are reported after the
    // track's own changes in the GUI job preview
    for e in &spec.extracts {
        match e {
            Extraction::Track { track: t, path } if *t == track => {
                out.push(Change::Extract {
                    track,
                    kind,
                    path: path.clone(),
                    size: file_size,
                });
            }
            Extraction::Rpu { track: t, path } if *t == track => {
                out.push(Change::ExtractRpu {
                    track,
                    path: path.clone(),
                });
            }
            Extraction::Hdr10Plus { track: t, path } if *t == track => {
                out.push(Change::ExtractHdr10Plus {
                    track,
                    path: path.clone(),
                });
            }
            _ => {}
        }
    }

    out
}

/// The kept track's edits that take effect, in flag, language, name order
fn track_changes(
    out: &mut Vec<Change>,
    selected: &TrackSelection,
    kind: TrackKind,
    common: &TrackCommon,
) {
    let track = selected.track_ref();

    for flag in TrackFlag::ALL {
        if flag == TrackFlag::Default {
            continue; // reported per class, not per track
        }

        if let Some(set) = selected.flag(flag)
            && flag.of(common) != set
        {
            out.push(Change::Flag {
                track,
                kind,
                flag,
                set,
            });
        }
    }

    if let Some(to) = &selected.language {
        // the BCP-47 form is what mkvmerge writes back; older files only
        // have the 639-2 code
        let from = common
            .language_ietf
            .as_deref()
            .or(common.language.as_deref());

        if !from.is_some_and(|from| languages::is_same(from, to)) {
            out.push(Change::Language {
                track,
                kind,
                from: from.map(str::to_owned),
                to: to.clone(),
            });
        }
    }

    let source_name = present(common.title.as_deref());
    match &selected.name {
        Edit::Keep => {}
        Edit::Set(name) if source_name == Some(name.as_str()) => {}
        Edit::Set(name) => out.push(Change::Name {
            track,
            kind,
            from: source_name.map(str::to_owned),
            to: Some(name.clone()),
        }),
        Edit::Clear => {
            if let Some(from) = source_name {
                out.push(Change::Name {
                    track,
                    kind,
                    from: Some(from.to_owned()),
                    to: None,
                });
            }
        }
    }
}

/// An empty string is as good as no value
fn present(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{HdrFormat, HdrMetadataFile, RpuInfo, Track};
    use crate::spec::{
        ActiveArea, AttachmentSelection, ChapterPlan, ChapterRow, CmVersion, DolbyVision, DvTarget,
        EncoderSettings, Hdr10Plus, PeakSource, RpuSource, SubtitleIntents, TrackSync,
        TrackTransform, VideoEncoder, VideoIntents,
    };
    use crate::testing::{
        as_av1_track, attachment, audio, hdr10, info, matroska_info, numbered_chapters,
        plan_context, subtitle, svt_av1_encode, video, wide_pq_dolby_vision, x265_encode,
    };
    use std::path::PathBuf;
    use std::slice::from_ref;

    fn spec(probe: &MediaInfo) -> RemuxSpec {
        RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv")
    }

    /// Video 0, audio 1 (default, `eng`/`en-US`, "Surround"), audio 2
    /// (`ger`, 1.5 MB), subtitle 3
    fn sample() -> MediaInfo {
        let mut a1 = audio(1);
        let mut a2 = audio(2);
        {
            let c1 = a1.common_mut().unwrap();
            c1.default = true;
            c1.language = Some("eng".to_owned());
            c1.language_ietf = Some("en-US".to_owned());
            c1.title = Some("Surround".to_owned());
            let c2 = a2.common_mut().unwrap();
            c2.language = Some("ger".to_owned());
            c2.size_bytes = Some(1_500_000);
        }
        let mut probe = info(vec![video(0), a1, a2, subtitle(3)]);
        probe.container.title = Some("Film".to_owned());
        probe
    }

    #[test]
    fn identity_changes_nothing() {
        let probe = sample();
        assert_eq!(changes(&spec(&probe), &plan_context(&probe)), Vec::new());
    }

    #[test]
    fn edits_that_match_the_source_are_invisible() {
        let probe = sample();
        let mut s = spec(&probe);
        s.title = Edit::Set("Film".to_owned());
        s.tracks[1].default = Some(true); // already the default
        s.tracks[1].name = Edit::Set("Surround".to_owned());
        s.tracks[1].forced = Some(false); // was not forced
        s.tracks[2].language = Some("de".to_owned()); // `ger` already
        s.tracks[2].name = Edit::Clear; // had no name
        assert_eq!(changes(&s, &plan_context(&probe)), Vec::new());
    }

    #[test]
    fn title_name_language_and_flags() {
        let probe = sample();
        let mut s = spec(&probe);
        s.title = Edit::Clear;
        s.tracks[1].language = Some("en".to_owned()); // en-US → en is a change
        s.tracks[1].name = Edit::Clear;
        s.tracks[2].forced = Some(true);
        s.tracks[2].name = Edit::Set("German".to_owned());
        assert_eq!(
            changes(&s, &plan_context(&probe)),
            vec![
                Change::Title {
                    from: Some("Film".to_owned()),
                    to: None
                },
                Change::Language {
                    track: TrackRef::input(1),
                    kind: TrackKind::Audio,
                    from: Some("en-US".to_owned()),
                    to: "en".to_owned()
                },
                Change::Name {
                    track: TrackRef::input(1),
                    kind: TrackKind::Audio,
                    from: Some("Surround".to_owned()),
                    to: None
                },
                Change::Flag {
                    track: TrackRef::input(2),
                    kind: TrackKind::Audio,
                    flag: TrackFlag::Forced,
                    set: true
                },
                Change::Name {
                    track: TrackRef::input(2),
                    kind: TrackKind::Audio,
                    from: None,
                    to: Some("German".to_owned())
                },
            ]
        );
    }

    #[test]
    fn default_is_one_change_per_class() {
        let probe = sample();
        let mut s = spec(&probe);
        s.make_default(TrackRef::input(2)).unwrap(); // promotes 2, demotes 1
        assert_eq!(
            changes(&s, &plan_context(&probe)),
            vec![Change::Default {
                kind: TrackKind::Audio,
                from: vec![TrackRef::input(1)],
                to: vec![TrackRef::input(2)]
            }]
        );

        // a file flagging every audio track, trimmed to one
        let mut both = sample();
        both.tracks[2].common_mut().unwrap().default = true;
        let mut s = spec(&both);
        s.tracks[1].default = Some(false);
        assert_eq!(
            changes(&s, &plan_context(&both)),
            vec![Change::Default {
                kind: TrackKind::Audio,
                from: vec![TrackRef::input(1), TrackRef::input(2)],
                to: vec![TrackRef::input(2)]
            }]
        );

        // dropping the default track is a drop, not a cleared default
        let mut s = spec(&probe);
        s.select_tracks(&[0, 2, 3].map(TrackRef::input)).unwrap();
        assert_eq!(
            changes(&s, &plan_context(&probe)),
            vec![Change::Drop {
                track: TrackRef::input(1),
                kind: TrackKind::Audio,
                saves: None
            }]
        );
    }

    #[test]
    fn a_list_of_chapters_is_a_change_that_counts_what_it_edits() {
        let mut probe = sample();
        probe.chapters = numbered_chapters(3);
        let row = |uid: Option<u64>, secs: u64, name: &str| ChapterRow {
            uid,
            start: std::time::Duration::from_secs(secs),
            name: name.to_owned(),
        };
        let mut s = spec(&probe);
        s.chapters = ChapterPlan::List(vec![
            row(Some(1), 0, "Opening"),
            row(Some(2), 61, "Chapter 02"),
            row(None, 200, "New"),
        ]);

        let found = changes(&s, &plan_context(&probe));
        let edited = ChapterChange::Edited {
            renamed: 1,
            moved: 1,
            added: 1,
            removed: 1,
        };
        assert_eq!(found, [Change::Chapters(edited)]);
        assert_eq!(
            found[0].to_string(),
            "chapters: 1 renamed, 1 moved, 1 added, 1 removed"
        );

        // the line names only what the list changes
        s.chapters = ChapterPlan::List(vec![
            row(Some(1), 0, "Chapter 01"),
            row(Some(3), 120, "Chapter 03"),
        ]);
        let found = changes(&s, &plan_context(&probe));
        assert_eq!(found[0].to_string(), "chapters: 1 removed");

        // a list of the input's own chapters is no change
        s.chapters = ChapterPlan::List(vec![
            row(Some(1), 0, "Chapter 01"),
            row(Some(2), 60, "Chapter 02"),
            row(Some(3), 120, "Chapter 03"),
        ]);
        assert_eq!(changes(&s, &plan_context(&probe)), []);
    }

    /// An extraction leaves the container as it is, so a job in place
    /// takes it
    #[test]
    fn the_extraction_of_the_chapters_is_a_change_that_names_its_file() {
        let mut probe = sample();
        probe.chapters = numbered_chapters(3);
        let mut s = spec(&probe);
        s.extracts
            .push(Extraction::chapters("lists/film.chapters.xml"));

        let found = changes(&s, &plan_context(&probe));

        let change = Change::ExtractChapters {
            path: "lists/film.chapters.xml".into(),
        };
        assert_eq!(found, [change]);
        assert_eq!(
            found[0].to_string(),
            "extract chapters \u{b7} film.chapters.xml"
        );
        assert!(!found[0].needs_remux() && !found[0].touches_container());
    }

    /// The line names the file without its folder. A file that was not
    /// read has no count
    #[test]
    fn a_chapter_file_is_a_change_that_names_the_file_and_counts_its_chapters() {
        let mut probe = sample();
        probe.chapters = numbered_chapters(3);
        let mut s = spec(&probe);
        s.chapters = ChapterPlan::File("lists/film.txt".into());
        let mut context = plan_context(&probe);

        let found = changes(&s, &context);
        assert_eq!(found[0].to_string(), "chapters: film.txt");

        let of_file = crate::testing::chapter_file(&[(0, "Start"), (90, "End")]);
        let read = ("lists/film.txt".into(), Ok(of_file));
        context.chapter_files.extend([read]);
        let found = changes(&s, &context);
        let change = ChapterChange::OfFile {
            path: "lists/film.txt".into(),
            chapters: Some(2),
        };
        assert_eq!(found, [Change::Chapters(change)]);
        assert_eq!(found[0].to_string(), "chapters: 2 \u{b7} film.txt");
    }

    #[test]
    fn drops_reorders_chapters_attachments_in_order() {
        let mut probe = sample();
        probe.chapters = numbered_chapters(3);
        let mut att = attachment(1);
        att.filename = Some("cover.jpg".to_owned());
        att.size = Some(86_513);
        probe.attachments.push(att);
        let mut s = spec(&probe);
        s.select_tracks(&[0, 3, 1].map(TrackRef::input)).unwrap(); // drops 2, subtitle before audio
        s.chapters = ChapterPlan::Drop;
        s.attachments.clear();
        assert_eq!(
            changes(&s, &plan_context(&probe)),
            vec![
                Change::Drop {
                    track: TrackRef::input(2),
                    kind: TrackKind::Audio,
                    saves: Some(1_500_000)
                },
                Change::Reorder,
                Change::Chapters(ChapterChange::Dropped),
                Change::DropAttachment {
                    id: 1,
                    filename: Some("cover.jpg".to_owned()),
                    size: Some(86_513)
                },
            ]
        );

        // no attachments to drop: only chapters
        let mut probe = sample();
        probe.chapters = numbered_chapters(3);
        let mut s = spec(&probe);
        s.chapters = ChapterPlan::Drop;
        s.attachments.clear();
        assert_eq!(
            changes(&s, &plan_context(&probe)),
            vec![Change::Chapters(ChapterChange::Dropped)]
        );

        // a file without chapters has none to drop
        let probe = sample();
        let mut s = spec(&probe);
        s.chapters = ChapterPlan::Drop;
        assert_eq!(changes(&s, &plan_context(&probe)), Vec::new());
    }

    #[test]
    fn attaches_carry_their_stored_name() {
        let probe = sample();
        let mut s = spec(&probe);
        s.attachments.extend([
            AttachmentSelection::Attach {
                path: "art/front.png".into(),
                name: None,
            },
            AttachmentSelection::Attach {
                path: "art/x.png".into(),
                name: Some("cover.png".to_owned()),
            },
        ]);

        // no files behind these paths: the sizes stay unknown
        assert_eq!(
            changes(&s, &plan_context(&probe)),
            vec![
                Change::Attach {
                    path: "art/front.png".into(),
                    name: "front.png".to_owned(),
                    size: None
                },
                Change::Attach {
                    path: "art/x.png".into(),
                    name: "cover.png".to_owned(),
                    size: None
                },
            ]
        );
    }

    #[test]
    fn structural_changes_need_a_remux() {
        let need: &[Change] = &[
            Change::Drop {
                track: TrackRef::input(1),
                kind: TrackKind::Audio,
                saves: None,
            },
            Change::Add {
                track: TrackRef::new(1, 0),
                kind: TrackKind::Audio,
                size: None,
            },
            Change::Reorder,
        ];
        let metadata: &[Change] = &[
            Change::Title {
                from: None,
                to: Some("New".to_owned()),
            },
            Change::Default {
                kind: TrackKind::Audio,
                from: vec![TrackRef::input(1)],
                to: vec![TrackRef::input(2)],
            },
            Change::Flag {
                track: TrackRef::input(1),
                kind: TrackKind::Audio,
                flag: TrackFlag::Forced,
                set: true,
            },
            Change::Language {
                track: TrackRef::input(1),
                kind: TrackKind::Audio,
                from: None,
                to: "en".to_owned(),
            },
            Change::Name {
                track: TrackRef::input(1),
                kind: TrackKind::Audio,
                from: None,
                to: None,
            },
            Change::DropAttachment {
                id: 1,
                filename: None,
                size: None,
            },
            Change::Attach {
                path: "cover.png".into(),
                name: "cover.png".to_owned(),
                size: None,
            },
            Change::Chapters(ChapterChange::Dropped),
        ];

        for c in need {
            assert!(c.needs_remux(), "{c}");
        }
        for c in metadata {
            assert!(!c.needs_remux(), "{c}");
        }
    }

    /// `sample()` with `extra.mkv`: audio 0 (default, 2 MB, "Commentary")
    /// and subtitle 1, its audio borrowed
    fn with_extra() -> (PlanContext, RemuxSpec) {
        let mut a0 = audio(0);
        {
            let c = a0.common_mut().unwrap();
            c.default = true;
            c.size_bytes = Some(2_000_000);
            c.title = Some("Commentary".to_owned());
        }
        let probes = vec![sample(), info(vec![a0, subtitle(1)])];
        let mut s = spec(&probes[0]);
        s.extras.push("extra.mkv".into());
        s.tracks
            .push(TrackSelection::keeping_from(1, &probes[1].tracks[0]).unwrap());
        let context = PlanContext {
            sources: probes,
            ..PlanContext::default()
        };
        (context, s)
    }

    #[test]
    fn a_borrowed_track_is_an_add() {
        let (mut context, s) = with_extra();
        let borrowed = TrackRef::new(1, 0);
        // the extra's subtitle stays home unmentioned; appended is source
        // order, not a reorder; its file's default flag comes along, so the
        // output would carry two unless it is demoted
        assert_eq!(
            changes(&s, &context),
            vec![
                Change::Add {
                    track: borrowed,
                    kind: TrackKind::Audio,
                    size: Some(2_000_000)
                },
                Change::Default {
                    kind: TrackKind::Audio,
                    from: vec![TrackRef::input(1)],
                    to: vec![TrackRef::input(1), borrowed]
                },
            ]
        );

        context.sources[0].container.format = Some("matroska,webm".to_owned());
        assert!(!s.in_place_possible(&context));

        // its edits diff against its own file; the class default reaches it
        let (context, mut s) = with_extra();
        let extra = s.track_mut(borrowed).unwrap();
        extra.name = Edit::Set("Commentary".to_owned());
        extra.forced = Some(true);
        s.make_default(borrowed).unwrap();
        assert_eq!(
            changes(&s, &context),
            vec![
                Change::Add {
                    track: borrowed,
                    kind: TrackKind::Audio,
                    size: Some(2_000_000)
                },
                Change::Flag {
                    track: borrowed,
                    kind: TrackKind::Audio,
                    flag: TrackFlag::Forced,
                    set: true
                },
                Change::Default {
                    kind: TrackKind::Audio,
                    from: vec![TrackRef::input(1)],
                    to: vec![borrowed]
                },
            ]
        );

        // demoted on the way in: the output's default is
        // still the input's, so there is nothing to report
        let (context, mut s) = with_extra();
        s.track_mut(borrowed).unwrap().default = Some(false);
        assert!(
            !changes(&s, &context)
                .iter()
                .any(|c| matches!(c, Change::Default { .. })),
            "a borrowed track's own flag is not a before"
        );

        // ahead of an input track, it leaves source order
        s.tracks.swap(3, 4);
        assert!(changes(&s, &context).contains(&Change::Reorder));
    }

    #[test]
    fn a_lone_borrowed_class_flag_rides_with_its_add() {
        // the input has no subtitles: the borrowed one's own default flag
        // is the add's consequence, not a change of the input's set
        let input = info(vec![video(0), audio(1)]);
        let mut flagged = subtitle(0);
        flagged.common_mut().unwrap().default = true;
        let extra = info(vec![flagged]);

        let mut s = spec(&input);
        s.extras.push("subs.mkv".into());
        s.tracks.extend(
            extra
                .tracks
                .iter()
                .filter_map(|t| TrackSelection::keeping_from(1, t)),
        );
        let context = PlanContext {
            sources: vec![input, extra],
            ..PlanContext::default()
        };
        assert!(
            !changes(&s, &context)
                .iter()
                .any(|c| matches!(c, Change::Default { .. })),
            "got: {:?}",
            changes(&s, &context)
        );

        // chosen outright, the line is back
        let borrowed = TrackRef::new(1, 0);
        s.track_mut(borrowed).unwrap().default = Some(true);
        assert!(changes(&s, &context).iter().any(|c| matches!(
            c,
            Change::Default {
                kind: TrackKind::Subtitle,
                ..
            }
        )));
    }

    #[test]
    fn an_extraction_follows_its_tracks_lines() {
        let probe = sample();
        let mut s = spec(&probe);
        s.select_tracks(&[0, 1, 3].map(TrackRef::input)).unwrap(); // drops 2
        s.tracks[1].forced = Some(true);
        // listed out of order: the lines follow the tracks, not the list
        s.extracts = vec![
            Extraction::track(TrackRef::input(3), "in.srt"),
            Extraction::track(TrackRef::input(2), "in.ger.ac3"),
            Extraction::track(TrackRef::input(1), "in.eng.ac3"),
        ];

        let out = changes(&s, &plan_context(&probe));
        assert_eq!(
            out,
            vec![
                Change::Flag {
                    track: TrackRef::input(1),
                    kind: TrackKind::Audio,
                    flag: TrackFlag::Forced,
                    set: true,
                },
                Change::Extract {
                    track: TrackRef::input(1),
                    kind: TrackKind::Audio,
                    path: "in.eng.ac3".into(),
                    size: None,
                },
                Change::Drop {
                    track: TrackRef::input(2),
                    kind: TrackKind::Audio,
                    saves: Some(1_500_000),
                },
                Change::Extract {
                    track: TrackRef::input(2),
                    kind: TrackKind::Audio,
                    path: "in.ger.ac3".into(),
                    size: Some(1_500_000),
                },
                Change::Extract {
                    track: TrackRef::input(3),
                    kind: TrackKind::Subtitle,
                    path: "in.srt".into(),
                    size: None,
                },
            ]
        );
        assert!(out.iter().all(|c| c.track().is_some()));
        assert!(!out[1].needs_remux() && !out[1].touches_container());
    }

    #[test]
    fn an_attachment_extraction_follows_its_drop() {
        let mut probe = sample();
        let mut att = attachment(1);
        att.filename = Some("cover.jpg".to_owned());
        att.size = Some(86_513);
        probe.attachments.push(att);
        let mut s = spec(&probe);
        s.attachments.clear();
        s.extracts = vec![Extraction::attachment(1, "out/cover.jpg")];

        let out = changes(&s, &plan_context(&probe));
        assert_eq!(
            out,
            vec![
                Change::DropAttachment {
                    id: 1,
                    filename: Some("cover.jpg".to_owned()),
                    size: Some(86_513),
                },
                Change::ExtractAttachment {
                    id: 1,
                    path: "out/cover.jpg".into(),
                    size: Some(86_513),
                },
            ]
        );
        assert!(!out[1].needs_remux() && !out[1].touches_container());
        assert_eq!(out[1].track(), None);
        assert_eq!(
            out[1].to_string(),
            "extract attachment #1 · cover.jpg · 84.5 KiB"
        );
    }

    #[test]
    fn display_wording() {
        let cases: Vec<(Change, &str)> = vec![
            (
                Change::Title {
                    from: None,
                    to: Some("New".to_owned()),
                },
                "title: none → \"New\"",
            ),
            (
                Change::Drop {
                    track: TrackRef::input(3),
                    kind: TrackKind::Audio,
                    saves: Some(271_573_248),
                },
                "drop audio #3 (saves 259.0 MiB)",
            ),
            (
                Change::Add {
                    track: TrackRef::new(1, 0),
                    kind: TrackKind::Subtitle,
                    size: Some(215_444),
                },
                "add subtitle #A0 (210.4 KiB)",
            ),
            (
                Change::Default {
                    kind: TrackKind::Subtitle,
                    from: Vec::new(),
                    to: vec![TrackRef::input(4)],
                },
                "default subtitle: none → #4",
            ),
            (
                Change::Flag {
                    track: TrackRef::input(4),
                    kind: TrackKind::Subtitle,
                    flag: TrackFlag::Forced,
                    set: true,
                },
                "subtitle #4: set forced",
            ),
            (
                Change::Language {
                    track: TrackRef::input(2),
                    kind: TrackKind::Audio,
                    from: Some("eng".to_owned()),
                    to: "ja".to_owned(),
                },
                "audio #2 language: eng → ja",
            ),
            (
                Change::Name {
                    track: TrackRef::input(2),
                    kind: TrackKind::Audio,
                    from: Some("Surround".to_owned()),
                    to: None,
                },
                "audio #2 name: \"Surround\" → none",
            ),
            (
                Change::Extract {
                    track: TrackRef::input(4),
                    kind: TrackKind::Subtitle,
                    path: "out/clip.eng.srt".into(),
                    size: Some(12_595),
                },
                "extract subtitle #4 · clip.eng.srt · 12.3 KiB",
            ),
            (
                Change::Extract {
                    track: TrackRef::input(1),
                    kind: TrackKind::Audio,
                    path: "clip.ac3".into(),
                    size: None,
                },
                "extract audio #1 · clip.ac3",
            ),
            (Change::Reorder, "reorder tracks"),
            (
                Change::Transform {
                    track: TrackRef::input(0),
                    kind: TrackKind::Video,
                    kept: true,
                    extracted: false,
                    change: TransformChange::DolbyVision {
                        from: Some(DvProfile::P7),
                        from_layer: Some(Enhancement::Fel),
                        to: Some(DvProfile::P8 { compat_id: 1 }),
                        to_layer: None,
                    },
                },
                "video #0 Dolby Vision: P7 → P8.1",
            ),
        ];

        for (change, expected) in cases {
            assert_eq!(change.to_string(), expected);
        }

        let transform = |change| Change::Transform {
            track: TrackRef::input(0),
            kind: TrackKind::Video,
            kept: true,
            extracted: false,
            change,
        };
        let lines = [
            (
                TransformChange::DolbyVision {
                    from: Some(DvProfile::P7),
                    from_layer: Some(Enhancement::Fel),
                    to: Some(DvProfile::P7),
                    to_layer: Some(Enhancement::Mel),
                },
                "video #0 Dolby Vision: P7 FEL → P7 MEL",
            ),
            (
                TransformChange::DolbyVision {
                    from: Some(DvProfile::P7),
                    from_layer: Some(Enhancement::Fel),
                    to: None,
                    to_layer: None,
                },
                "video #0 Dolby Vision: P7 → none",
            ),
            (
                TransformChange::ActiveArea {
                    from: Some([0, 0, 276, 276]),
                    to: [0; 4],
                },
                "video #0 active area: 0/0/276/276 → 0/0/0/0",
            ),
            (
                TransformChange::Level6 {
                    from: None,
                    to: Level6 {
                        max_display_mastering_luminance: 4000,
                        min_display_mastering_luminance: 50,
                        max_content_light_level: 1000,
                        max_frame_average_light_level: 400,
                    },
                },
                "video #0 L6: none → 4000/50/1000/400",
            ),
            (
                TransformChange::CmVersion { from: 2, to: 1 },
                "video #0 CM: v4.0 → v2.9",
            ),
            (
                TransformChange::Hdr10Plus(Hdr10Plus::Drop),
                "video #0 HDR10+: dropped",
            ),
        ];
        for (change, expected) in lines {
            assert_eq!(transform(change).to_string(), expected);
        }
    }

    /// `sample()` with its video as Dolby Vision profile 7
    fn dolby_vision() -> MediaInfo {
        let mut probe = sample();
        if let Track::Video(video) = &mut probe.tracks[0] {
            video.hdr = HdrFormat::DolbyVision(DvProfile::P7);
        }
        probe
    }

    fn to_dv81(track: TrackRef) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        }
    }

    #[test]
    fn each_field_of_the_set_is_a_line_of_its_own() {
        let mut probe = dolby_vision();
        let video = TrackRef::input(0);
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!()
        };
        v.rpu = crate::testing::dolby_vision_7(0).common().and(None);
        let Track::Video(fel) = crate::testing::dolby_vision_7(0) else {
            unreachable!()
        };
        v.rpu = fel.rpu;
        v.bitstream.get_or_insert_with(Default::default).hdr10plus = true;
        let mut s = spec(&probe);
        s.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::Track,
                    target: DvTarget::Mel,
                    active_area: Some(ActiveArea::Crop),
                    level6: None,
                    cm_version: Some(CmVersion::V29),
                }),
                hdr10plus: Some(Hdr10Plus::Drop),
                encode: None,
            }),
        });

        let lines: Vec<String> = changes(&s, &plan_context(&probe))
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            lines,
            [
                "video #0 Dolby Vision: P7 FEL → P7 MEL",
                "video #0 active area: 0/0/280/280 → 0/0/0/0",
                "video #0 CM: v4.0 → v2.9",
                "video #0 HDR10+: dropped",
            ]
        );

        // frames without HDR10+ have none to drop
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!()
        };
        v.bitstream.get_or_insert_with(Default::default).hdr10plus = false;
        let lines: Vec<String> = changes(&s, &plan_context(&probe))
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(
            !lines.iter().any(|l| l.contains("HDR10+")),
            "got: {lines:?}"
        );

        // Keep is no line: the edits alone change the track
        s.transforms[0].intents = Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                active_area: Some(ActiveArea::Crop),
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            encode: None,
        });
        assert_eq!(
            changes(&s, &plan_context(&probe))
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["video #0 active area: 0/0/280/280 → 0/0/0/0"]
        );
    }

    #[test]
    fn a_transform_follows_the_tracks_lines_and_precedes_its_extraction() {
        let probe = dolby_vision();
        let video = TrackRef::input(0);
        let mut s = spec(&probe);
        s.tracks[0].name = Edit::Set("Main".to_owned());
        s.extracts.push(Extraction::track(video, "in.hevc"));
        s.transforms.push(to_dv81(video));

        let out = changes(&s, &plan_context(&probe));
        let converted = Change::Transform {
            track: video,
            kind: TrackKind::Video,
            kept: true,
            extracted: true,
            change: TransformChange::DolbyVision {
                from: Some(DvProfile::P7),
                from_layer: None,
                to: Some(DvProfile::P8 { compat_id: 1 }),
                to_layer: None,
            },
        };
        assert_eq!(
            out,
            vec![
                Change::Name {
                    track: video,
                    kind: TrackKind::Video,
                    from: None,
                    to: Some("Main".to_owned()),
                },
                converted.clone(),
                Change::Extract {
                    track: video,
                    kind: TrackKind::Video,
                    path: "in.hevc".into(),
                    size: None,
                },
            ]
        );
        assert!(converted.needs_remux() && converted.touches_container());
        assert_eq!(converted.track(), Some(video));
    }

    #[test]
    fn a_transform_is_kept_only_by_a_container_written_anew() {
        let probe = dolby_vision();
        let video = TrackRef::input(0);

        // extracted beside a container that leaves the track out
        let mut s = spec(&probe);
        s.select_tracks(&[1, 2, 3].map(TrackRef::input)).unwrap();
        s.extracts.push(Extraction::track(video, "in.hevc"));
        s.transforms.push(to_dv81(video));
        let out = changes(&s, &plan_context(&probe));
        let transform = out
            .iter()
            .find(|c| matches!(c, Change::Transform { .. }))
            .unwrap();
        assert!(matches!(
            transform,
            Change::Transform {
                kept: false,
                extracted: true,
                ..
            }
        ));
        assert!(!transform.needs_remux() && !transform.touches_container());

        // an HDR10+ file does not show a Dolby Vision change, so the change
        // still asks for the stream
        s.extracts = vec![Extraction::hdr10plus(video, "in.hdr10plus.json")];
        let out = changes(&s, &plan_context(&probe));
        let transform = out
            .iter()
            .find(|c| matches!(c, Change::Transform { .. }))
            .unwrap();
        assert!(matches!(
            transform,
            Change::Transform {
                extracted: false,
                ..
            }
        ));
        assert!(transform.needs_remux());

        // in place the container keeps its own track, so a transform
        // nothing else carries asks for the remux
        let mut s = spec(&probe);
        s.destination = Destination::InPlace;
        s.transforms.push(to_dv81(video));
        let out = changes(&s, &plan_context(&probe));
        assert!(matches!(
            out[..],
            [Change::Transform {
                kept: false,
                extracted: false,
                ..
            }]
        ));
        assert!(out[0].needs_remux() && !out[0].touches_container());
        s.extracts.push(Extraction::track(video, "in.hevc"));
        let out = changes(&s, &plan_context(&probe));
        let transform = out
            .iter()
            .find(|c| matches!(c, Change::Transform { .. }))
            .unwrap();
        assert!(!transform.needs_remux(), "its extraction carries it");

        // a track the probe cannot place is validate's to report
        let plain = sample();
        let mut s = spec(&plain);
        s.transforms.push(to_dv81(video));
        assert_eq!(changes(&s, &plan_context(&plain)), Vec::new());
    }

    fn synced(track: TrackRef, shift_ms: i64, stretch: Option<&str>) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Subtitle(SubtitleIntents {
                sync: Some(TrackSync {
                    shift_ms,
                    stretch: stretch.map(|r| r.parse().unwrap()),
                }),
            }),
        }
    }

    #[test]
    fn a_sync_line_names_its_track_and_the_value() {
        let sync = TrackSync {
            shift_ms: -1500,
            stretch: Some("25/23.976".parse().unwrap()),
        };
        let line = Change::Transform {
            track: TrackRef::input(3),
            kind: TrackKind::Subtitle,
            kept: true,
            extracted: false,
            change: TransformChange::TrackSync(sync),
        };
        assert_eq!(line.to_string(), "subtitle #3 sync: -1500 ms × 25000/23976");
    }

    #[test]
    fn a_sync_is_a_line_of_its_own_kept_track() {
        let probe = sample();
        let subtitle = TrackRef::input(3);

        let mut s = spec(&probe);
        s.transforms.push(synced(subtitle, 250, None));
        let synced_line = Change::Transform {
            track: subtitle,
            kind: TrackKind::Subtitle,
            kept: true,
            extracted: false,
            change: TransformChange::TrackSync(TrackSync {
                shift_ms: 250,
                stretch: None,
            }),
        };
        assert_eq!(
            changes(&s, &plan_context(&probe)),
            vec![synced_line.clone()]
        );
        assert!(synced_line.needs_remux() && synced_line.touches_container());
        assert_eq!(synced_line.track(), Some(subtitle));

        // a sync that moves nothing has nothing true to print
        s.transforms = vec![synced(subtitle, 0, None)];
        assert_eq!(changes(&s, &plan_context(&probe)), Vec::new());

        // nor has one on a track of another kind
        s.transforms = vec![synced(TrackRef::input(1), 250, None)];
        assert_eq!(changes(&s, &plan_context(&probe)), Vec::new());

        // an audio track's own sync reads the same
        let audio = TrackRef::input(1);
        let shift = TrackSync {
            shift_ms: -80,
            stretch: None,
        };
        s.transforms = vec![TrackTransform {
            track: audio,
            intents: Intents::of(TrackKind::Audio).with_sync(Some(shift)),
        }];
        let lines: Vec<String> = changes(&s, &plan_context(&probe))
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(lines, ["audio #1 sync: -80 ms"]);
    }

    #[test]
    fn a_derived_track_reads_as_an_added_track_after_its_source_track() {
        let mut main = audio(1);
        {
            let c = main.common_mut().unwrap();
            c.codec = "truehd".to_owned();
            c.default = true;
            c.language = Some("eng".to_owned());
            c.title = Some("Main".to_owned());
            c.duration_secs = Some(6000.0);
        }
        let probe = info(vec![video(0), main, subtitle(2)]);
        let derived = TrackRef::input(1).nth_derived(1);
        let mut s = spec(&probe);
        s.keep_derived(derived, from_ref(&probe)).unwrap();
        s.transforms.push(TrackTransform {
            track: derived,
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec: spec::AudioCodec::Ac3,
                    bitrate_kbps: Some(640),
                    downmix: None,
                }),
                sync: None,
            }),
        });
        let lines = |s: &RemuxSpec| -> Vec<String> {
            let found = changes(s, &plan_context(&probe));
            found.iter().map(ToString::to_string).collect()
        };

        // 640 kbps over 6000 s
        let add = "add audio #1.1 (457.8 MiB)";
        let encode = "audio #1.1 encode: truehd → ac3 · 640 kbps";
        assert_eq!(lines(&s), [add, encode]);

        // its edits are compared with its baseline: no name, the default
        // flag off, the language of its source track
        let selection = s.track_mut(derived).unwrap();
        selection.name = Edit::Set("Main".to_owned());
        selection.language = Some("en".to_owned());
        selection.default = Some(true);
        assert_eq!(
            lines(&s),
            [
                add,
                "audio #1.1 name: none → \"Main\"",
                encode,
                "default audio: #1 → #1, #1.1",
            ]
        );

        // extracted alone, it adds no track and leaves the container alone
        s.tracks.retain(|t| t.track_ref() != derived);
        s.extracts.push(Extraction::track(derived, "in.en.ac3"));
        assert_eq!(
            lines(&s),
            [encode, "extract audio #1.1 · in.en.ac3 · 457.8 MiB"]
        );
        let found = changes(&s, &plan_context(&probe));
        assert!(!found.iter().any(Change::touches_container));
    }

    #[test]
    fn a_video_encode_line_names_its_encoder_quality_preset_and_the_sizes_it_makes() {
        use crate::spec::{NvencPreset, PictureCrop, ScaleToFit, VideoCodec, X265Preset};
        use crate::testing::expert_encode;
        let mut probe = info(vec![hdr10(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!()
        };
        (video.width, video.height) = (3840, 2160);
        let lines = |set: VideoIntents| -> Vec<Change> {
            let mut s = spec(&probe);
            s.transforms = vec![TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(set),
            }];
            changes(&s, &plan_context(&probe))
        };
        let encoded = |encode: &VideoEncode| VideoIntents {
            encode: Some(encode.clone()),
            ..VideoIntents::default()
        };
        let x265 = VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::simple(18, Some(Preset::X265(X265Preset::Slow))),
            crop: None,
            scale: None,
            fel: None,
        };

        let plain = lines(encoded(&x265));
        assert_eq!(
            plain[0].to_string(),
            "video #0 encode: hevc → hevc · crf 18 · slow"
        );
        assert!(plain[0].needs_remux() && plain[0].touches_container());
        let strong: Vec<String> = (plain[0].spans().into_iter())
            .filter(|s| s.role == Role::Strong)
            .map(|s| s.text)
            .collect();
        assert_eq!(strong, ["hevc", "hevc"], "the codecs stand out");

        // SVT-AV1's presets are numbers
        let svt_av1 = VideoEncode {
            codec: VideoCodec::Av1,
            settings: EncoderSettings::simple(28, Some(Preset::SvtAv1(6))),
            ..x265
        };
        assert_eq!(
            lines(encoded(&svt_av1))[0].to_string(),
            "video #0 encode: hevc → av1 · crf 28 · preset 6"
        );
        // a level of parallelism follows the preset
        let parallel = VideoEncode {
            settings: EncoderSettings::Simple {
                quality: 28,
                preset: Some(Preset::SvtAv1(6)),
                parallelism: Some(3),
            },
            ..svt_av1
        };
        assert_eq!(
            lines(encoded(&parallel))[0].to_string(),
            "video #0 encode: hevc → av1 · crf 28 · preset 6 · parallelism 3"
        );

        // a GPU encoder is named, with its own quality word
        let nvenc = VideoEncode {
            encoder: VideoEncoder::Nvenc,
            settings: EncoderSettings::simple(22, Some(Preset::Nvenc(NvencPreset::P7))),
            ..x265
        };
        assert_eq!(
            lines(encoded(&nvenc))[0].to_string(),
            "video #0 encode: hevc → hevc · NVENC · cq 22 · p7"
        );
        let vulkan = VideoEncode {
            encoder: VideoEncoder::Vulkan,
            settings: EncoderSettings::simple(16, None),
            ..x265
        };
        assert_eq!(
            lines(encoded(&vulkan))[0].to_string(),
            "video #0 encode: hevc → hevc · Vulkan · qp 16"
        );

        // the cropped size, then the scaled one
        let letterbox = PictureCrop {
            left: 0,
            right: 0,
            top: 276,
            bottom: 276,
        };
        let full_hd = ScaleToFit {
            width: 1920,
            height: 1080,
        };
        let cropped = VideoEncode {
            crop: Some(letterbox),
            ..x265.clone()
        };
        assert_eq!(
            lines(encoded(&cropped))[0].to_string(),
            "video #0 encode: hevc → hevc · crf 18 · slow · crop 3840×1608"
        );
        let scaled = VideoEncode {
            scale: Some(full_hd),
            ..x265.clone()
        };
        assert_eq!(
            lines(encoded(&scaled))[0].to_string(),
            "video #0 encode: hevc → hevc · crf 18 · slow · 1920×1080"
        );
        let both = VideoEncode {
            scale: Some(full_hd),
            ..cropped
        };
        assert_eq!(
            lines(encoded(&both))[0].to_string(),
            "video #0 encode: hevc → hevc · crf 18 · slow · crop 3840×1608 · 1920×804"
        );

        // an expert setting's line stands for the quality and the preset
        let line = [("preset", "slower"), ("crf", "17"), ("sao", "0")];
        let expert = expert_encode(&x265, &line);
        assert_eq!(
            lines(encoded(&expert))[0].to_string(),
            "video #0 encode: hevc → hevc · --preset slower --crf 17 --no-sao"
        );
        let at_the_defaults = expert_encode(&x265, &[]);
        assert_eq!(
            lines(encoded(&at_the_defaults))[0].to_string(),
            "video #0 encode: hevc → hevc · no parameters"
        );
        // the name of a saved set stands for its line
        let mut of_a_set = expert.clone();
        let name = Some("grain, level 5.1".to_owned());
        of_a_set.settings.set_saved_set(name);
        assert_eq!(
            lines(encoded(&of_a_set))[0].to_string(),
            "video #0 encode: hevc → hevc · \"grain, level 5.1\""
        );

        // an HDR10+ intent keeps its own line, after the encode's
        let from_json = VideoIntents {
            hdr10plus: Some(Hdr10Plus::File("other.json".into())),
            ..encoded(&x265)
        };
        let printed: Vec<String> = lines(from_json).iter().map(ToString::to_string).collect();
        assert_eq!(
            printed,
            [
                "video #0 encode: hevc → hevc · crf 18 · slow",
                "video #0 HDR10+: from other.json"
            ]
        );
    }

    #[test]
    fn an_encode_line_names_both_codecs_as_probe_does_and_leads_the_sync() {
        use crate::spec::AudioCodec;
        let mut probe = sample();
        probe.tracks[1].common_mut().unwrap().codec = "truehd".to_owned();
        let audio = TrackRef::input(1);
        let encoded = |codec, bitrate_kbps, sync| TrackTransform {
            track: audio,
            intents: Intents::Audio(AudioIntents {
                sync,
                encode: Some(AudioEncode {
                    codec,
                    bitrate_kbps,
                    downmix: None,
                }),
            }),
        };
        let mut s = spec(&probe);
        let shift = TrackSync {
            shift_ms: -80,
            stretch: None,
        };
        s.transforms = vec![encoded(AudioCodec::Opus, Some(256), Some(shift))];
        let lines: Vec<String> = changes(&s, &plan_context(&probe))
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            lines,
            [
                "audio #1 encode: truehd → opus · 256 kbps",
                "audio #1 sync: -80 ms"
            ]
        );

        // a downmix that was asked for closes the line
        let mut downmixed = encoded(AudioCodec::Opus, Some(256), None);
        if let Intents::Audio(audio) = &mut downmixed.intents {
            audio.encode.as_mut().unwrap().downmix = Some(spec::Downmix::Stereo);
        }
        s.transforms = vec![downmixed];
        assert_eq!(
            changes(&s, &plan_context(&probe))[0].to_string(),
            "audio #1 encode: truehd → opus · 256 kbps · 2.0"
        );

        s.transforms = vec![encoded(AudioCodec::Flac, None, None)];
        let out = changes(&s, &plan_context(&probe));
        assert_eq!(out[0].to_string(), "audio #1 encode: truehd → flac");
        assert!(out[0].needs_remux() && out[0].touches_container());
        let strong: Vec<String> = (out[0].spans().into_iter())
            .filter(|s| s.role == Role::Strong)
            .map(|s| s.text)
            .collect();
        assert_eq!(strong, ["truehd", "flac"], "the codecs stand out");
    }

    #[test]
    fn spans_split_a_line_into_its_parts() {
        let flag = Change::Flag {
            track: TrackRef::input(4),
            kind: TrackKind::Subtitle,
            flag: TrackFlag::Forced,
            set: true,
        };
        let part = |p: Part| -> Vec<String> {
            flag.spans()
                .into_iter()
                .filter(|s| s.part == p)
                .map(|s| s.text)
                .collect()
        };
        assert_eq!(part(Part::Verb), ["set"]);
        assert_eq!(part(Part::Subject), ["subtitle", "#4"]);
        assert_eq!(part(Part::Detail), ["forced"]);
        assert_eq!(crate::span::plain(&flag.spans()), flag.to_string());

        // the parentheses are the sentence's, not the detail's
        let drop = Change::Drop {
            track: TrackRef::input(3),
            kind: TrackKind::Audio,
            saves: Some(2048),
        };
        let detail: Vec<Span> = drop
            .spans()
            .into_iter()
            .filter(|s| s.part == Part::Detail)
            .collect();
        assert_eq!(
            detail,
            [Span::new(
                Role::Quiet,
                format!("saves {}", format_size(2048))
            )]
        );
        let subject: Vec<Role> = drop
            .spans()
            .into_iter()
            .filter(|s| s.part == Part::Subject)
            .map(|s| s.role)
            .collect();
        assert_eq!(
            subject,
            [
                Role::Kind(Some(TrackKind::Audio)),
                Role::Track(TrackRef::input(3))
            ]
        );
    }

    /// The PQ HEVC track of `hdr10`, alone
    fn pq() -> MediaInfo {
        info(vec![hdr10(0)])
    }

    /// The lines of `video` on track 0 of `probe`
    fn video_lines(
        probe: &MediaInfo,
        video: VideoIntents,
        files: &HdrMetadataFiles,
    ) -> Vec<String> {
        let mut s = spec(probe);
        s.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(video),
        });
        let context = PlanContext {
            sources: vec![probe.clone()],
            files: files.clone(),
            ..PlanContext::default()
        };
        changes(&s, &context)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn a_file_or_a_generated_rpu_says_where_it_comes_from() {
        let path = PathBuf::from("other.rpu.bin");
        let holding = |profile, mapped| {
            HdrMetadataFiles::from([(
                path.clone(),
                Ok(HdrMetadataFile::Rpu {
                    count: 10,
                    first: RpuInfo {
                        profile,
                        enhancement: None,
                        dm_version: 2,
                        active_area: Some([0, 0, 280, 280]),
                        level6: None,
                        mapped,
                        el_units: false,
                        rpus_in_access_unit: 1,
                    },
                }),
            )])
        };
        let from_file = |target| DolbyVision {
            source: RpuSource::File(path.clone()),
            target,
            ..DolbyVision::default()
        };
        let dv = |dolby_vision| VideoIntents {
            dolby_vision: Some(dolby_vision),
            hdr10plus: None,
            encode: None,
        };

        // the file's first RPU is what the edits start from
        let edited = DolbyVision {
            active_area: Some(ActiveArea::Crop),
            cm_version: Some(CmVersion::V29),
            ..from_file(DvTarget::Profile81)
        };
        assert_eq!(
            video_lines(&pq(), dv(edited.clone()), &holding(7, true)),
            [
                "video #0 Dolby Vision: none → P8.1",
                "video #0 RPU: from other.rpu.bin",
                "video #0 active area: 0/0/280/280 → 0/0/0/0",
                "video #0 CM: v4.0 → v2.9",
            ]
        );
        // a file that was not read leaves only the line naming it
        assert_eq!(
            video_lines(&pq(), dv(edited), &HdrMetadataFiles::new()),
            ["video #0 RPU: from other.rpu.bin"]
        );

        // a profile 8 file with its mapping is 8.4 on HLG and 8.1 elsewhere;
        // kept on the 8.1 track it replaces, only the RPUs change
        let mut hlg = pq();
        let Track::Video(v) = &mut hlg.tracks[0] else {
            unreachable!()
        };
        v.color.transfer = Some("arib-std-b67".to_owned());
        assert_eq!(
            video_lines(&hlg, dv(from_file(DvTarget::Keep)), &holding(8, true)),
            [
                "video #0 Dolby Vision: none → P8.4",
                "video #0 RPU: from other.rpu.bin",
            ]
        );
        let mut p81 = pq();
        let Track::Video(v) = &mut p81.tracks[0] else {
            unreachable!()
        };
        v.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
        v.rpu = Some(RpuInfo {
            profile: 8,
            enhancement: None,
            dm_version: 2,
            active_area: None,
            level6: None,
            mapped: false,
            el_units: false,
            rpus_in_access_unit: 1,
        });
        assert_eq!(
            video_lines(&p81, dv(from_file(DvTarget::Keep)), &holding(8, false)),
            ["video #0 RPU: from other.rpu.bin"]
        );

        // a generated RPU is 8.1 and CM v4.0, from the frames or a JSON
        let generated = |file: Option<&str>| DolbyVision {
            source: RpuSource::Hdr10Plus {
                peak: PeakSource::MaxScl,
                file: file.map(PathBuf::from),
            },
            cm_version: Some(CmVersion::V29),
            ..DolbyVision::default()
        };
        assert_eq!(
            video_lines(&pq(), dv(generated(None)), &HdrMetadataFiles::new()),
            [
                "video #0 Dolby Vision: none → P8.1",
                "video #0 RPU: from HDR10+ · max-scl",
                "video #0 CM: v4.0 → v2.9",
            ]
        );
        let from_json = video_lines(
            &pq(),
            dv(generated(Some("scenes.json"))),
            &HdrMetadataFiles::new(),
        );
        assert_eq!(from_json[1], "video #0 RPU: from scenes.json · max-scl");
    }

    #[test]
    fn a_measured_hdr10plus_and_the_rpus_generated_from_it_have_lines() {
        let measured = VideoIntents {
            dolby_vision: Some(DolbyVision {
                source: RpuSource::MeasuredHdr10Plus {
                    peak: PeakSource::MaxScl,
                },
                ..DolbyVision::default()
            }),
            hdr10plus: Some(Hdr10Plus::Measured),
            encode: None,
        };

        assert_eq!(
            video_lines(&pq(), measured, &HdrMetadataFiles::new()),
            [
                "video #0 Dolby Vision: none → P8.1",
                "video #0 RPU: from measured HDR10+ · max-scl",
                "video #0 HDR10+: measured",
            ]
        );
    }

    #[test]
    fn hdr10plus_from_a_file_and_the_metadata_extractions_have_lines() {
        let probe = pq();
        let video = TrackRef::input(0);
        let mut s = spec(&probe);
        s.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: None,
                hdr10plus: Some(Hdr10Plus::File("other.hdr10plus.json".into())),
                encode: None,
            }),
        });
        s.extracts.push(Extraction::rpu(video, "out/Movie.rpu.bin"));
        s.extracts
            .push(Extraction::hdr10plus(video, "out/Movie.hdr10plus.json"));

        let out = changes(&s, &plan_context(&probe));
        assert_eq!(
            out,
            [
                Change::Transform {
                    track: video,
                    kind: TrackKind::Video,
                    kept: true,
                    extracted: true,
                    change: TransformChange::Hdr10Plus(Hdr10Plus::File(
                        "other.hdr10plus.json".into()
                    )),
                },
                Change::ExtractRpu {
                    track: video,
                    path: "out/Movie.rpu.bin".into(),
                },
                Change::ExtractHdr10Plus {
                    track: video,
                    path: "out/Movie.hdr10plus.json".into(),
                },
            ]
        );
        assert_eq!(
            out.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "video #0 HDR10+: from other.hdr10plus.json",
                "extract video #0 RPU · Movie.rpu.bin",
                "extract video #0 HDR10+ · Movie.hdr10plus.json",
            ]
        );

        // a metadata extraction leaves the container alone and carries
        // the transform on its own
        assert!(!out[1].needs_remux() && !out[1].touches_container());
        assert_eq!(out[1].track(), Some(video));
        s.destination = Destination::Untouched;
        let alone = changes(&s, &plan_context(&probe));
        assert!(matches!(
            alone[0],
            Change::Transform {
                kept: false,
                extracted: true,
                ..
            }
        ));
        assert!(!alone[0].needs_remux());
    }

    #[test]
    fn the_dolby_vision_line_names_the_profile_of_the_outputs_codec() {
        let encoded_to = |encode: &VideoEncode, target: Option<DvTarget>| VideoIntents {
            dolby_vision: target.map(|target| DolbyVision {
                target,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            encode: Some(encode.clone()),
        };
        // the profiles of each Dolby Vision line of `s`
        let profiles = |s: &RemuxSpec, probe: &MediaInfo| -> Vec<_> {
            let lines = changes(s, &plan_context(probe)).into_iter();
            lines
                .filter_map(|change| match change {
                    Change::Transform {
                        change: TransformChange::DolbyVision { from, to, .. },
                        ..
                    } => Some((from, to)),
                    _ => None,
                })
                .collect()
        };
        let into = |output: &str, probe: &MediaInfo, video: VideoIntents| {
            let mut s = RemuxSpec::keeping_all(probe, "in.mkv", output);
            s.transforms.push(TrackTransform {
                track: TrackRef::input(0),
                intents: Intents::Video(video),
            });
            profiles(&s, probe)
        };
        let (hevc, av1) = (x265_encode(), svt_av1_encode());
        let p81 = DvProfile::P8 { compat_id: 1 };
        let p10 = |compat_id| Some(DvProfile::P10 { compat_id });
        let wide = |profile, rpu_profile, layer| {
            matroska_info(vec![wide_pq_dolby_vision(0, profile, rpu_profile, layer)])
        };
        let single_layer = wide(p81, 8, None);
        let p5 = wide(DvProfile::P5, 5, None);
        let fel = wide(DvProfile::P7, 7, Some(Enhancement::Fel));

        // an AV1 encode with no Dolby Vision intent changes the profile the
        // record names. An HEVC encode changes nothing
        let plain = |probe, encode| into("out.mkv", probe, encoded_to(encode, None));
        assert_eq!(plain(&single_layer, &av1), [(Some(p81), p10(1))]);
        assert_eq!(plain(&p5, &av1), [(Some(DvProfile::P5), p10(0))]);
        assert_eq!(plain(&single_layer, &hevc), []);

        // a conversion names the profile of the output's codec
        let to_81 = |encode| {
            into(
                "out.mkv",
                &fel,
                encoded_to(encode, Some(DvTarget::Profile81)),
            )
        };
        assert_eq!(to_81(&av1), [(Some(DvProfile::P7), p10(1))]);
        assert_eq!(to_81(&hevc), [(Some(DvProfile::P7), Some(p81))]);

        // profile 7 RPUs stay P7 in AV1, which holds no enhancement layer,
        // so the lines are HEVC's. Validation refuses them
        for target in [None, Some(DvTarget::Mel)] {
            let lines = |encode| into("out.mkv", &fel, encoded_to(encode, target));
            assert_eq!(lines(&av1), lines(&hevc), "{target:?}");
        }

        // an AV1 encode into WebM leaves the track's own RPUs out, as a
        // removal does
        let webm = into("out.webm", &single_layer, encoded_to(&av1, None));
        assert_eq!(webm, [(Some(p81), None)]);
    }

    #[test]
    fn a_track_without_a_record_is_named_after_its_rpus_where_none_is_written() {
        // P10.1 RPUs in an IVF file, and P8.1 RPUs in a bare HEVC stream.
        // Neither holds a record
        let mut ivf = info(vec![wide_pq_dolby_vision(0, DvProfile::Other(10), 8, None)]);
        ivf.container.format = Some("ivf".to_owned());
        let Track::Video(video) = &mut ivf.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        as_av1_track(video);
        let mut hevc = info(vec![wide_pq_dolby_vision(0, DvProfile::Other(8), 8, None)]);
        hevc.container.format = Some("hevc".to_owned());
        let track = TrackRef::input(0);
        let lines = |probe: &MediaInfo, destination: Destination, target| {
            let extracted = destination == Destination::Untouched;
            let mut s = RemuxSpec::keeping_all_to(probe, "in.video", destination);
            let dolby_vision = DolbyVision {
                target,
                active_area: (target == DvTarget::Keep).then_some(ActiveArea::Crop),
                ..DolbyVision::default()
            };
            s.transforms.push(TrackTransform {
                track,
                intents: Intents::Video(VideoIntents {
                    dolby_vision: Some(dolby_vision),
                    ..VideoIntents::default()
                }),
            });
            if extracted {
                s.extracts.push(Extraction::track(track, "out.video"));
            }
            let changes = changes(&s, &plan_context(probe)).into_iter();
            let profiles = changes.filter_map(|change| match change {
                Change::Transform {
                    change: TransformChange::DolbyVision { from, to, .. },
                    ..
                } => Some((from, to)),
                _ => None,
            });

            profiles.collect::<Vec<_>>()
        };

        for (probe, unrecorded, recorded) in [
            (&ivf, DvProfile::Other(10), DvProfile::P10 { compat_id: 1 }),
            (&hevc, DvProfile::Other(8), DvProfile::P8 { compat_id: 1 }),
        ] {
            // muxed into Matroska, the track gains the record of its RPUs
            let muxed = Destination::new_file("out.mkv");
            let gained = (Some(unrecorded), Some(recorded));
            assert_eq!(lines(probe, muxed, DvTarget::Keep), [gained]);
            // written into a file of its own, it gains none, and its profile
            // stays
            let alone = Destination::Untouched;
            assert_eq!(lines(probe, alone.clone(), DvTarget::Keep), []);
            let removed = (Some(recorded), None);
            assert_eq!(lines(probe, alone, DvTarget::Removed), [removed]);
        }
    }

    #[test]
    fn a_bare_stream_without_a_record_kept_in_matroska_names_the_record_it_gains() {
        let unrecorded = |format: &str, profile, av1| {
            let mut probe = info(vec![wide_pq_dolby_vision(0, profile, 8, None)]);
            probe.container.format = Some(format.to_owned());
            let Track::Video(video) = &mut probe.tracks[0] else {
                unreachable!("track 0 is the video");
            };
            if av1 {
                as_av1_track(video);
            }
            probe
        };
        let lines = |probe: &MediaInfo, output: &str| {
            let spec = RemuxSpec::keeping_all(probe, "in.video", output);
            let changes = changes(&spec, &plan_context(probe)).into_iter();
            let profiles = changes.filter_map(|change| match change {
                Change::Transform {
                    change: TransformChange::DolbyVision { from, to, .. },
                    ..
                } => Some((from, to)),
                _ => None,
            });

            profiles.collect::<Vec<_>>()
        };
        let ivf = unrecorded("ivf", DvProfile::Other(10), true);
        let hevc = unrecorded("hevc", DvProfile::Other(8), false);

        // the IVF file's track gets the record of its RPUs a pass writes,
        // and the mux writes one over the HEVC stream's
        let p10_1 = (
            Some(DvProfile::Other(10)),
            Some(DvProfile::P10 { compat_id: 1 }),
        );
        assert_eq!(lines(&ivf, "out.mkv"), [p10_1]);
        let p8_1 = (
            Some(DvProfile::Other(8)),
            Some(DvProfile::P8 { compat_id: 1 }),
        );
        assert_eq!(lines(&hevc, "out.mkv"), [p8_1]);
        // a WebM file holds no record
        assert_eq!(lines(&ivf, "out.webm"), []);
        // a Matroska file's track kept as it is gets no pass, and no record
        let matroska = unrecorded("matroska,webm", DvProfile::Other(8), false);
        assert_eq!(lines(&matroska, "out.mkv"), []);
    }
}
