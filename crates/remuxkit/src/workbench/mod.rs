use std::path::PathBuf;
use std::time::Duration;

use iced::widget::scrollable::AbsoluteOffset;
use iced::widget::text::Wrapping;
use iced::widget::{
    button, column, combo_box, container, operation, responsive, row, scrollable, space, stack,
    text, text_input, tooltip,
};
use iced::{Center, Fill, Right, Task, padding};
use remuxkit_core::languages::tag_for;
use remuxkit_core::probe::display::{
    format_bitrate, format_duration, format_fps, format_khz, format_size,
};
use remuxkit_core::probe::{
    Attachment, AudioTrack, DvProfile, HdrFormat, MediaInfo, SpatialAudio, SubtitleKind,
    SubtitleTrack, Track, TrackCommon, VideoTrack,
};
use remuxkit_core::remux::{
    AttachmentSelection, Change, Edit, RemuxSpec, TrackFlag, TrackKind, TrackRef, TrackSelection,
    Warning, same_path,
};

use crate::files::{self, Edits, FileEntry, FileId, Probe};
use crate::sortable::sortable;
use crate::theme::{self, Element, Theme};
use crate::widgets::{self, Chip, chip, mono};
use crate::workbench::languages::Entry;

mod languages;

/// Widget state kept between views
#[derive(Debug)]
pub struct State {
    file: Option<FileId>,
    /// The tags the open file uses; the picker offers them beside the list
    file_tags: Vec<String>,
    /// One search state serves every row's language picker: only one can be
    /// open at a time, and it is rebuilt fresh whenever one closes
    language_picker: combo_box::State<Entry>,
    /// The track whose flag strip is open, if any
    flags_open: Option<TrackRef>,
}

impl Default for State {
    fn default() -> State {
        State {
            file: None,
            file_tags: Vec::new(),
            language_picker: combo_box::State::new(languages::entries(&[])),
            flags_open: None,
        }
    }
}

impl State {
    pub fn set_file(&mut self, file: Option<FileId>, tags: Vec<String>) {
        if file != self.file {
            self.file = file;
            self.flags_open = None;
        }

        if tags != self.file_tags {
            self.file_tags = tags;
            self.reset_picker();
        }
    }

    fn reset_picker(&mut self) {
        self.language_picker = combo_box::State::new(languages::entries(&self.file_tags));
    }
}

/// The language tags the selectable tracks of every source carry, for
/// [`State::set_file`]
pub fn file_tags(sources: &[MediaInfo]) -> Vec<String> {
    let mut tags: Vec<String> = sources
        .iter()
        .flat_map(|s| &s.tracks)
        .filter(|t| TrackSelection::keeping(t).is_some())
        .filter_map(Track::common)
        .filter_map(|c| {
            c.language_ietf
                .as_deref()
                .or(c.language.as_deref().map(tag_for))
        })
        .map(str::to_owned)
        .collect();
    tags.sort();
    tags.dedup();
    tags
}

/// Edits to the active file's spec
#[derive(Debug, Clone)]
pub enum Message {
    /// Keep the track if excluded, exclude it if kept
    Toggle(TrackRef),
    KeepAll(TrackKind),
    ExcludeAll(TrackKind),
    /// Switch an attachment between kept and excluded
    ToggleAttachment(u64),
    KeepAllAttachments,
    ExcludeAllAttachments,
    /// Borrow this class's tracks from another file; the app runs the dialog
    Add(TrackKind),
    /// Take a borrowed track's row away, with its edits
    Remove(TrackRef),
    /// Take a failed pick's strip away
    Dismiss(TrackKind, PathBuf),
    /// A row dragged to a new position among the rows of its class
    Move(TrackRef, usize),
    /// A drag near the edge of the track list wants it scrolled by this much
    Scroll(f32),
    /// Flip a flag; setting default demotes the rest of the class
    Flag(TrackRef, TrackFlag),
    /// Open the track's strip of rarer flags, or close it
    Flags(TrackRef),
    /// The container title as typed; empty clears it
    Title(String),
    /// A track's name as typed; empty clears it
    Name(TrackRef, String),
    Language(TrackRef, Entry),
    /// A language picker lost focus without a pick
    LanguagePickerClosed,
}

/// The picker's list is exactly as wide as its box, so the box is as wide
/// as the longest entry (`es-419 · Spanish (LatAm)`) plus the chevron
const LANGUAGE_WIDTH: f32 = 180.0;
/// So we don't clobber more important information
const LANGUAGE_WIDTH_COMPACT: f32 = 120.0;

/// The inline flag pills wrap within this
const PILLS_MAX_WIDTH: f32 = 300.0;

/// Below this pane width the flag pills fold away behind the row's `…`
const COMPACT_BELOW: f32 = 700.0;

const TEXT_INSET: f32 = 6.0;

/// The gutter the drag grips sit in
const HANDLE: f32 = 18.0;

/// The track list's scrollable, so a drag can scroll it
const TRACKS: &str = "workbench.tracks";

/// Outside `update` because a locked pane's scroll events still need
/// to be passed through.
pub fn scroll(dy: f32) -> Task<Message> {
    operation::scroll_by(TRACKS, AbsoluteOffset { x: 0.0, y: dy })
}

pub fn update(
    state: &mut State,
    edits: &mut Edits,
    sources: &[MediaInfo],
    message: Message,
) -> Task<Message> {
    let Edits {
        spec,
        parked,
        order,
        ..
    } = edits;
    match message {
        Message::Toggle(track) => {
            if let Some(at) = spec.tracks.iter().position(|t| t.track_ref() == track) {
                parked.push(spec.tracks.remove(at));
                if state.flags_open == Some(track) {
                    state.flags_open = None;
                }
            } else if let Some(at) = parked.iter().position(|t| t.track_ref() == track) {
                include(spec, order, parked.remove(at), sources);
            }
        }
        Message::KeepAll(kind) => {
            let (back, stay) = std::mem::take(parked)
                .into_iter()
                .partition(|t| t.kind == kind);
            *parked = stay;
            for selection in back {
                include(spec, order, selection, sources);
            }
        }
        Message::Move(track, to) => {
            let kind_of = |track: TrackRef| {
                spec.tracks
                    .iter()
                    .chain(parked.iter())
                    .find(|t| t.track_ref() == track)
                    .map(|t| t.kind)
            };
            let Some(kind) = kind_of(track) else {
                return Task::none();
            };

            let mut refs: Vec<TrackRef> = order
                .iter()
                .copied()
                .filter(|r| kind_of(*r) == Some(kind))
                .collect();
            let Some(from) = refs.iter().position(|r| *r == track) else {
                return Task::none();
            };

            let moved = refs.remove(from);
            refs.insert(to.min(refs.len()), moved);
            let mut refs = refs.into_iter();
            for slot in order.iter_mut() {
                if kind_of(*slot) == Some(kind) {
                    *slot = refs.next().expect("as many slots as refs");
                }
            }

            follow(spec, order);
        }
        Message::Scroll(dy) => return scroll(dy),
        Message::ExcludeAll(kind) => {
            let (out, keep) = std::mem::take(&mut spec.tracks)
                .into_iter()
                .partition(|t| t.kind == kind);
            spec.tracks = keep;
            parked.extend(out);
            if state
                .flags_open
                .is_some_and(|r| !spec.tracks.iter().any(|t| t.track_ref() == r))
            {
                state.flags_open = None;
            }
        }
        Message::ToggleAttachment(id) => {
            let keep = AttachmentSelection::Keep(id);
            match spec.attachments.iter().position(|a| *a == keep) {
                Some(at) => {
                    spec.attachments.remove(at);
                }
                None => keep_attachment(spec, id),
            }
        }
        Message::KeepAllAttachments => {
            for a in &sources[0].attachments {
                keep_attachment(spec, a.id);
            }
        }
        Message::ExcludeAllAttachments => spec
            .attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(_))),
        Message::Add(_) | Message::Dismiss(..) => {}
        Message::Remove(track) => {
            remove(spec, parked, order, track);
            if state.flags_open == Some(track) {
                state.flags_open = None;
            }
        }
        Message::Flag(track, flag) => {
            let Some(source) = source_track(sources, track) else {
                return Task::none();
            };
            let Some(set) = spec
                .track_mut(track)
                .map(|t| t.flag(flag).unwrap_or(flag.of(source)))
            else {
                return Task::none();
            };
            if flag == TrackFlag::Default && !set {
                // NotSelected can't happen: excluded rows have no toggles
                let _ = spec.make_default(track);
            } else if let Some(t) = spec.track_mut(track) {
                *t.flag_mut(flag) = Some(!set);
            }
        }
        Message::Flags(track) => {
            state.flags_open = (state.flags_open != Some(track)).then_some(track);
        }
        Message::Title(title) => spec.title = edit(title, sources[0].container.title.as_deref()),
        Message::Name(track, name) => {
            let Some(source) = source_track(sources, track) else {
                return Task::none();
            };
            if let Some(t) = spec.track_mut(track) {
                t.name = edit(name, source.title.as_deref());
            }
        }
        Message::Language(track, language) => {
            let Some(source) = source_track(sources, track) else {
                return Task::none();
            };

            if let Some(t) = spec.track_mut(track) {
                let current = source
                    .language_ietf
                    .as_deref()
                    .or(source.language.as_deref().map(tag_for));
                t.language = (current != Some(language.tag.as_str())).then_some(language.tag);
            }
        }
        // drop whatever was typed so the next picker opens clean
        Message::LanguagePickerClosed => state.reset_picker(),
    }
    Task::none()
}

/// Undo the edit behind one planned change, the jobs pane's `↺`
pub fn reset(edits: &mut Edits, sources: &[MediaInfo], change: &Change) {
    let Edits {
        spec,
        parked,
        order,
        ..
    } = edits;

    match change {
        Change::Title { .. } => spec.title = Edit::Keep,
        Change::Drop { track, .. } => {
            if let Some(at) = parked.iter().position(|t| t.track_ref() == *track) {
                include(spec, order, parked.remove(at), sources);
            }
        }
        Change::Add { track, .. } => remove(spec, parked, order, *track),
        Change::Reorder => {
            // every row back to source order
            order.sort_unstable();
            follow(spec, order);
        }
        // the change is one line per class, so its reset reaches the class;
        Change::Default { kind, .. } => {
            // the default of an extra is always demoted
            for track in spec.tracks.iter_mut().filter(|t| t.kind == *kind) {
                track.default = None;
                if track.source != 0 && track.is_default(sources) {
                    track.default = Some(false);
                }
            }
        }
        Change::Flag { track, flag, .. } => {
            if let Some(t) = spec.track_mut(*track) {
                *t.flag_mut(*flag) = None;
            }
        }
        Change::Language { track, .. } => {
            if let Some(t) = spec.track_mut(*track) {
                t.language = None;
            }
        }
        Change::Name { track, .. } => {
            if let Some(t) = spec.track_mut(*track) {
                t.name = Edit::Keep;
            }
        }
        Change::DropChapters => spec.keep_chapters = true,
        Change::DropAttachment { id, .. } => keep_attachment(spec, *id),
        Change::Attach { path, .. } => spec.attachments.retain(
            |a| !matches!(a, AttachmentSelection::Attach { path: p, .. } if same_path(p, path)),
        ),
    }
}

/// Back to the identity remux; only the destination survives, with
/// in-place consent ended
pub fn reset_all(edits: &mut Edits, sources: &mut Vec<MediaInfo>) {
    edits.set_in_place(false);
    sources.truncate(1);
    *edits = Edits::new(RemuxSpec::keeping_all_to(
        &sources[0],
        edits.spec.input.clone(),
        edits.spec.destination.clone(),
    ));
}

/// Borrow every `kind` track of `path`, probed as `info`, as kept rows at
/// the end of the section
pub fn add(
    edits: &mut Edits,
    sources: &mut Vec<MediaInfo>,
    kind: TrackKind,
    path: PathBuf,
    info: MediaInfo,
) -> bool {
    if !offers(&info, kind) {
        return false;
    }

    let source = match edits.spec.extras.iter().position(|p| same_path(p, &path)) {
        Some(at) => at + 1,
        None => {
            edits.spec.extras.push(path);
            sources.push(info);
            edits.spec.extras.len()
        }
    };
    borrow(edits, sources, kind, source);
    true
}

/// The `kind` tracks of `source` without a row yet become kept rows at the
/// end of the section
pub fn borrow(edits: &mut Edits, sources: &[MediaInfo], kind: TrackKind, source: usize) {
    let Edits { spec, order, .. } = edits;
    let Some(probe) = sources.get(source) else {
        return;
    };

    for selection in probe
        .tracks
        .iter()
        .filter_map(|t| TrackSelection::keeping_from(source, t))
        .filter(|s| s.kind == kind)
    {
        let track = selection.track_ref();
        if !order.contains(&track) {
            // among its own file's rows in id order: two sections
            // borrowed in any order must not fabricate a Reorder
            let at = order
                .iter()
                .position(|o| o.source == track.source && o.id > track.id)
                .unwrap_or(order.len());

            order.insert(at, track);
            include(spec, order, selection, sources);
        }
    }
}

/// Whether the file has a track of the class to borrow
pub fn offers(info: &MediaInfo, kind: TrackKind) -> bool {
    info.tracks
        .iter()
        .filter_map(TrackSelection::keeping)
        .any(|s| s.kind == kind)
}

/// Same text is no edit, nothing is a clear, anything else is set
fn edit(new: String, source: Option<&str>) -> Edit<String> {
    if new == source.unwrap_or("") {
        Edit::Keep
    } else if new.is_empty() {
        Edit::Clear
    } else {
        Edit::Set(new)
    }
}

/// Completely removes a track from the spec, given it is from an extra
fn remove(
    spec: &mut RemuxSpec,
    parked: &mut Vec<TrackSelection>,
    order: &mut Vec<TrackRef>,
    track: TrackRef,
) {
    if track.source == 0 {
        return;
    }

    spec.tracks.retain(|t| t.track_ref() != track);
    parked.retain(|t| t.track_ref() != track);
    order.retain(|r| *r != track);
}

/// Put a parked track back among the kept ones, where the rows have it. If
/// a new track was made default in the mean time, keep that
fn include(
    spec: &mut RemuxSpec,
    order: &[TrackRef],
    mut selection: TrackSelection,
    sources: &[MediaInfo],
) {
    if selection.default.is_none()
        && selection.is_default(sources)
        && spec
            .tracks
            .iter()
            .any(|t| t.kind == selection.kind && t.default == Some(true))
    {
        selection.default = Some(false);
    }

    spec.tracks.push(selection);
    follow(spec, order);
    spec.yield_borrowed_defaults(sources);
}

/// The kept tracks in row order
fn follow(spec: &mut RemuxSpec, order: &[TrackRef]) {
    spec.tracks
        .sort_by_key(|t| order.iter().position(|r| *r == t.track_ref()));
}

/// Keeps the attachment if it is not already kept, in the order of the
/// spec's attachments.
fn keep_attachment(spec: &mut RemuxSpec, id: u64) {
    let keep = AttachmentSelection::Keep(id);
    if spec.attachments.contains(&keep) {
        return;
    }
    let at = spec
        .attachments
        .iter()
        .position(|a| !matches!(a, AttachmentSelection::Keep(k) if *k < id))
        .unwrap_or(spec.attachments.len());

    spec.attachments.insert(at, keep);
}

fn track(sources: &[MediaInfo], r: TrackRef) -> Option<&Track> {
    sources
        .get(r.source)?
        .tracks
        .iter()
        .find(|t| t.common().is_some_and(|c| u64::from(c.index) == r.id))
}

/// The probed track behind `r`
fn source_track(sources: &[MediaInfo], r: TrackRef) -> Option<&TrackCommon> {
    track(sources, r).and_then(Track::common)
}

/// The centre pane: the active file's container and tracks
pub fn view<'a>(file: Option<&'a FileEntry>, state: &'a State) -> Element<'a, Message> {
    let Some(file) = file else {
        return container(
            column![
                text("No file open").style(theme::text::faint),
                text("Drop video files anywhere on the window, or use the card on the left")
                    .size(theme::text::SMALL)
                    .style(theme::text::faint),
            ]
            .spacing(4)
            .align_x(Center),
        )
        .center(Fill)
        .into();
    };

    match &file.probe {
        Probe::Pending => column![
            heading(file.name()),
            text("probing…").style(theme::text::faint)
        ]
        .spacing(6)
        .into(),
        Probe::Failed(e) => column![
            heading(file.name()),
            text(files::describe(e))
                .style(theme::text::danger)
                .wrapping(Wrapping::WordOrGlyph)
        ]
        .spacing(6)
        .into(),
        Probe::Ready {
            sources,
            edits,
            plan,
        } => {
            let content = column![
                header(file, &sources[0], &edits.spec),
                container(responsive(move |size| tracks(
                    sources,
                    edits,
                    &file.picks,
                    &plan.warnings,
                    state,
                    size.width < COMPACT_BELOW
                )))
                .padding(padding::left(TEXT_INSET))
            ]
            .spacing(16);

            if file.job.is_some() {
                stack![content, widgets::veil(Message::Scroll)].into()
            } else {
                content.into()
            }
        }
    }
}

fn heading<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::TITLE)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::WordOrGlyph)
}

fn header<'a>(
    file: &'a FileEntry,
    info: &'a MediaInfo,
    spec: &'a RemuxSpec,
) -> Element<'a, Message> {
    let title = match &spec.title {
        Edit::Set(title) => title.as_str(),
        Edit::Clear => "",
        Edit::Keep => info.container.title.as_deref().unwrap_or(""),
    };
    let title = text_input(&file.name(), title)
        .on_input(Message::Title)
        .size(theme::text::TITLE)
        .font(theme::font::UI_SEMIBOLD)
        .padding([3.0, TEXT_INSET]);

    let chips = row(summary_chips(info).into_iter().map(|c| chip(c, [3, 8])))
        .spacing(5)
        .wrap();

    column![title, container(chips).padding(padding::left(TEXT_INSET))]
        .spacing(9)
        .into()
}

/// `4K HEVC 10-bit` · `DV P8.1` · `Atmos 7.1` · `3:08:36 · 31.9 GiB` · `1 warning`
fn summary_chips(info: &MediaInfo) -> Vec<Chip> {
    let mut chips = Vec::new();

    let mut warnings = 0;
    if let Some(v) = info.tracks.iter().find_map(|t| match t {
        Track::Video(v) => Some(v),
        _ => None,
    }) {
        let mut label = format!("{} {}", resolution_class(v), codec_label(&v.common.codec));
        if let Some(d) = v.bit_depth {
            label.push_str(&format!(" {d}-bit"));
        }

        chips.push(Chip::new(label, |t| t.video));
        chips.extend(hdr_chip(v));
        warnings = v.mismatches().len();
    }

    let audio: Vec<&AudioTrack> = info
        .tracks
        .iter()
        .filter_map(|t| match t {
            Track::Audio(a) => Some(a),
            _ => None,
        })
        .collect();

    if let Some(a) = audio.iter().find(|a| a.common.default).or(audio.first()) {
        let format = match a.spatial {
            SpatialAudio::Atmos { .. } => "Atmos",
            SpatialAudio::DtsX => "DTS:X",
            SpatialAudio::None => audio_format(a),
        };

        let label = match layout(a) {
            Some(l) => format!("{format} {}", short_layout(&l)),
            None => format.to_owned(),
        };

        chips.push(Chip::new(label, |t| t.audio).tip(spatial_tip(a)));
    }

    let c = &info.container;
    let facts: Vec<String> = [
        c.duration_secs.map(format_duration),
        c.size_bytes.map(format_size),
        c.bit_rate.map(format_bitrate),
    ]
    .into_iter()
    .flatten()
    .collect();

    if !facts.is_empty() {
        chips.push(Chip::new(facts.join(" · "), |t| t.neutral));
    }

    match warnings {
        0 => {}
        1 => chips.push(Chip::new("1 warning", |t| t.warning)),
        n => chips.push(Chip::new(format!("{n} warnings"), |t| t.warning)),
    }

    chips
}

fn resolution_class(v: &VideoTrack) -> String {
    match (v.width, v.height) {
        (w, h) if w >= 3800 || h >= 2100 => "4K".to_owned(),
        (w, h) if w >= 1900 || h >= 1060 => "1080p".to_owned(),
        (w, h) if w >= 1260 || h >= 700 => "720p".to_owned(),
        (_, h) => format!("{h}p"),
    }
}

fn hdr_chip(v: &VideoTrack) -> Option<Chip> {
    let chip = match v.hdr {
        HdrFormat::Sdr => return None,
        HdrFormat::Hdr10 => Chip::new("HDR10", |t| t.video),
        HdrFormat::Hdr10Plus => Chip::new("HDR10+", |t| t.video),
        HdrFormat::DolbyVision(p) => {
            let label = match p {
                DvProfile::P5 => "DV P5".to_owned(),
                DvProfile::P7 => "DV P7".to_owned(),
                DvProfile::P8 { compat_id } => format!("DV P8.{compat_id}"),
                DvProfile::Other(p) => format!("DV P{p}"),
            };
            Chip::new(label, |t| t.dolby_vision)
        }
    };
    Some(chip.tip(hdr_tip(v)))
}

/// In-depth HDR information
fn hdr_tip(v: &VideoTrack) -> Option<String> {
    let mut lines = Vec::new();

    if let Some(d) = &v.dovi {
        let profile = match d.compat_id {
            0 => d.profile.to_string(),
            c => format!("{}.{c}", d.profile),
        };
        let layers: Vec<&str> = [
            (d.bl_present, "BL"),
            (d.el_present, "EL"),
            (d.rpu_present, "RPU"),
        ]
        .into_iter()
        .filter(|(present, _)| *present)
        .map(|(_, layer)| layer)
        .collect();

        lines.push(format!(
            "Dolby Vision {profile} · level {} · {}",
            d.level,
            layers.join(" + ")
        ));
    }

    if let Some(h) = v.hdr10 {
        let mut facts = Vec::new();
        facts.extend(h.max_cll.map(|n| format!("MaxCLL {n}")));
        facts.extend(h.max_fall.map(|n| format!("MaxFALL {n}")));
        if let Some(max) = h.max_luminance {
            facts.push(match h.min_luminance {
                Some(min) => format!("mastered {}–{} nits", nits(min), nits(max)),
                None => format!("mastered {} nits", nits(max)),
            });
        }

        if !facts.is_empty() {
            lines.push(facts.join(" · "));
        }
    }

    let c = &v.color;
    let color: Vec<String> = [
        ("primaries", &c.primaries),
        ("transfer", &c.transfer),
        ("matrix", &c.matrix),
    ]
    .into_iter()
    .filter_map(|(label, value)| value.as_ref().map(|v| format!("{label} {v}")))
    .collect();

    if !color.is_empty() {
        lines.push(color.join(" · "));
    }

    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Mastering display luminance
fn nits(n: f64) -> String {
    if n >= 1.0 {
        format!("{n:.0}")
    } else {
        let s = format!("{n:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Behind the Atmos chip
fn spatial_tip(a: &AudioTrack) -> Option<String> {
    match a.spatial {
        SpatialAudio::Atmos { objects: Some(n) } => Some(format!("{n} audio objects")),
        _ => None,
    }
}

/// Collects all tracks into a scrollable list of rows
fn tracks<'a>(
    sources: &'a [MediaInfo],
    edits: &'a Edits,
    picks: &'a [files::Pick],
    warnings: &'a [Warning],
    state: &'a State,
    compact: bool,
) -> Element<'a, Message> {
    if sources.iter().all(|s| s.tracks.is_empty()) {
        return text("no streams found").style(theme::text::faint).into();
    }

    let mut video = Rows::default();
    let mut audio = Rows::default();
    let mut subtitles = Rows::default();
    let mut other = Rows::default();
    let mut place = |source: usize, track: &'a Track| {
        // where the track sits in the output, if it is kept
        let r = TrackSelection::keeping_from(source, track).map(|s| s.track_ref());
        let kept = r.and_then(|r| edits.spec.tracks.iter().position(|t| t.track_ref() == r));
        let selection = match kept {
            Some(i) => Some(&edits.spec.tracks[i]),
            None => r.and_then(|r| edits.parked.iter().find(|t| t.track_ref() == r)),
        };

        let mut row = match track {
            Track::Video(v) => video_row(v, selection),
            Track::Audio(a) => audio_row(a, selection),
            Track::Subtitle(s) => subtitle_row(s, selection),
            Track::Other { index, codec_type } => TrackRow {
                stand_in: codec_type.clone(),
                meta: vec![format!("#{index}"), "unsupported".to_owned()],
                ..TrackRow::default()
            },
        };
        row.id = r;
        row.out = kept.map(|i| i + 1);
        if let Some(r) = r {
            row.warnings.extend(
                warnings
                    .iter()
                    .filter(|w| w.track() == Some(r))
                    .map(Warning::detail),
            );
        }
        if let Some(path) = r
            .filter(|r| r.source != 0)
            .and_then(|r| edits.spec.source_path(r.source))
        {
            row.source = Some(
                Chip::new(files::short_name(path, 40), |t| t.accent_alt)
                    .tip(Some(path.display().to_string())),
            );
        }

        let rows = match track {
            Track::Video(_) => &mut video,
            Track::Audio(_) => &mut audio,
            Track::Subtitle(_) => &mut subtitles,
            Track::Other { .. } => &mut other,
        };
        match r {
            Some(r) => rows.keyed.push((r, row)),
            None => rows.rest.push(row),
        }
    };
    // the selectable tracks as the user has ordered them, then the input's rest
    for r in &edits.order {
        if let Some(t) = track(sources, *r) {
            place(r.source, t);
        }
    }

    for t in &sources[0].tracks {
        if TrackSelection::keeping(t).is_none() {
            place(0, t);
        }
    }

    // always in this order, the selectable classes even when empty so their
    // `+` is there; a track never moves between sections
    let sections: [(&str, Rows<'a>, Option<TrackKind>); 4] = [
        ("video", video, Some(TrackKind::Video)),
        ("audio", audio, Some(TrackKind::Audio)),
        ("subtitles", subtitles, Some(TrackKind::Subtitle)),
        ("other", other, None),
    ];
    let sections = sections
        .into_iter()
        .filter(|(_, rows, kind)| kind.is_some() || !rows.is_empty())
        .map(|(name, rows, kind)| section(name, rows, kind, picks, state, compact))
        .chain(attachments_section(&sources[0], &edits.spec, warnings));

    scrollable(column(sections).spacing(14).width(Fill))
        .id(TRACKS)
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .height(Fill)
        .into()
}

/// A section's rows: the selectable tracks, keyed by id and sortable
#[derive(Default)]
struct Rows<'a> {
    keyed: Vec<(TrackRef, TrackRow<'a>)>,
    rest: Vec<TrackRow<'a>>,
}

impl Rows<'_> {
    fn is_empty(&self) -> bool {
        self.keyed.is_empty() && self.rest.is_empty()
    }
}

/// A class of tracks under its heading; `kind` brings the `+`, the keep-all
/// and exclude-all links and the picks for the classes mkvmerge can select
fn section<'a>(
    name: &str,
    rows: Rows<'a>,
    kind: Option<TrackKind>,
    picks: &'a [files::Pick],
    state: &'a State,
    compact: bool,
) -> Element<'a, Message> {
    let selectable = rows.keyed.len();
    let kept = rows.keyed.iter().filter(|(_, r)| r.out.is_some()).count();
    let heading = section_heading(
        name,
        kept_count(kept, selectable, rows.keyed.len() + rows.rest.len()),
        kind,
    );

    let mut header = row![heading]
        .spacing(8)
        .align_y(Center)
        .padding(padding::left(HANDLE));
    if let Some(kind) = kind {
        let add = button(theme::icon::glyph(theme::icon::PLUS).size(theme::text::SMALL))
            .on_press(Message::Add(kind))
            .padding([1, 5])
            .style(theme::button::add(kind));
        header = header.push(
            tooltip(
                add,
                text("add from another file").size(theme::text::SMALL),
                tooltip::Position::Bottom,
            )
            .gap(4)
            .padding(8)
            .delay(Duration::from_millis(200))
            .style(theme::container::tooltip),
        );
        if picks.iter().any(|p| p.kind == kind && p.failure.is_none()) {
            header = header.push(
                text("probing…")
                    .size(theme::text::SMALL)
                    .style(theme::text::faint),
            );
        }

        // an empty section has neither
        if selectable > 0 {
            header = header.push(space().width(Fill)).push(all_or_none(
                (kept < selectable).then_some(Message::KeepAll(kind)),
                (kept > 0).then_some(Message::ExcludeAll(kind)),
            ));
        }
    }

    let mut body = column![].spacing(3);
    let failed = picks
        .iter()
        .filter(|p| Some(p.kind) == kind)
        .filter_map(|p| p.failure.as_ref().map(|f| failed_pick(p, f)));
    for strip in failed {
        body = body.push(container(strip).padding(padding::left(HANDLE)));
    }
    if !rows.keyed.is_empty() {
        body = body.push(
            sortable(
                rows.keyed
                    .into_iter()
                    .map(|(key, row)| (key, track_row(row, state, compact))),
                Message::Move,
            )
            .on_scroll(Message::Scroll)
            .spacing(3)
            .handle(HANDLE),
        );
    }

    if !rows.rest.is_empty() {
        body = body.push(
            container(
                column(rows.rest.into_iter().map(|r| track_row(r, state, compact))).spacing(3),
            )
            .padding(padding::left(HANDLE)),
        );
    }

    column![header, body].spacing(6).into()
}

/// `n`, or `k of n kept` once a selectable row is excluded
fn kept_count(kept: usize, selectable: usize, total: usize) -> String {
    if selectable > 0 && kept < selectable {
        format!("{kept} of {selectable} kept")
    } else {
        total.to_string()
    }
}

fn section_heading<'a>(
    name: &str,
    count: String,
    kind: Option<TrackKind>,
) -> text::Text<'a, Theme> {
    text(format!("{} · {count}", name.to_uppercase()))
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .style(theme::text::class(kind))
}

/// The header's keep-all and exclude-all buttons
fn all_or_none<'a>(
    keep_all: Option<Message>,
    exclude_all: Option<Message>,
) -> Element<'a, Message> {
    let action = |label: &'static str, message: Option<Message>| {
        button(text(label).size(theme::text::SMALL))
            .on_press_maybe(message)
            .padding([2, 9])
            .style(theme::button::secondary)
    };
    row![
        action("keep all", keep_all),
        action("exclude all", exclude_all)
    ]
    .spacing(6)
    .into()
}

/// The input's attachments under their heading, a row per item; there is
/// no section until the file has any
fn attachments_section<'a>(
    info: &'a MediaInfo,
    spec: &'a RemuxSpec,
    warnings: &'a [Warning],
) -> Option<Element<'a, Message>> {
    if info.attachments.is_empty() {
        return None;
    }
    let is_kept = |a: &Attachment| spec.kept_attachments().any(|id| id == a.id);
    let total = info.attachments.len();
    let kept = info.attachments.iter().filter(|a| is_kept(a)).count();

    let header = row![
        section_heading("attachments", kept_count(kept, total, total), None),
        space().width(Fill),
        all_or_none(
            (kept < total).then_some(Message::KeepAllAttachments),
            (kept > 0).then_some(Message::ExcludeAllAttachments),
        ),
    ]
    .spacing(8)
    .align_y(Center)
    .padding(padding::left(HANDLE));
    let rows = info
        .attachments
        .iter()
        .map(|a| attachment_row(a, is_kept(a), warnings));
    let body = container(column(rows).spacing(3)).padding(padding::left(HANDLE));

    Some(column![header, body].spacing(6).into())
}

/// One input attachment
fn attachment_row<'a>(
    a: &'a Attachment,
    kept: bool,
    warnings: &'a [Warning],
) -> Element<'a, Message> {
    let out = mono(format!("#{}", a.id))
        .style(if kept {
            theme::text::color(|t| t.accent)
        } else {
            theme::text::color(|t| t.text_faint)
        })
        .width(40)
        .center();

    let name = a.filename.as_deref().unwrap_or("unnamed");
    let name = if kept {
        text(name).font(theme::font::UI_MEDIUM)
    } else {
        text(name).style(theme::text::dim)
    };
    let mut details = column![container(name).padding([3.0, TEXT_INSET])]
        .spacing(2)
        .width(Fill);

    let mut facts = Vec::new();
    facts.extend(a.mimetype.clone());
    facts.extend(a.size.map(format_size));
    facts.extend(a.description.clone());
    if !facts.is_empty() {
        let facts = mono(facts.join(" · ")).style(if kept {
            theme::text::dim
        } else {
            theme::text::faint
        });
        details = details.push(container(facts).padding(padding::left(TEXT_INSET)));
    }

    let card = button(row![out, details].spacing(10).align_y(Center))
        .on_press(Message::ToggleAttachment(a.id))
        .width(Fill)
        .padding(9)
        .style(theme::button::track_row(kept, false));
    let strips = warnings
        .iter()
        .filter(|w| w.attachment() == Some(a.id))
        .map(|w| warning_strip(w.detail()));

    column([card.into()].into_iter().chain(strips))
        .spacing(3)
        .into()
}

/// A strip under the section header for a pick that is not a source
fn failed_pick<'a>(pick: &'a files::Pick, failure: &'a files::PickFailure) -> Element<'a, Message> {
    let line = text(format!(
        "{} · {}",
        files::short_name(&pick.path, 40),
        failure.reason(pick.kind, &pick.path)
    ))
    .size(theme::text::SMALL)
    .wrapping(Wrapping::WordOrGlyph)
    .width(Fill);
    let dismiss = button(theme::icon::glyph(theme::icon::CLOSE).size(theme::text::SMALL))
        .on_press_with(|| Message::Dismiss(pick.kind, pick.path.clone()))
        .padding([2, 4])
        .style(theme::button::ghost);

    container(row![line, dismiss].spacing(8).align_y(Center))
        .width(Fill)
        .padding([7, 10])
        .style(theme::container::danger)
        .into()
}

/// What a row shows, gathered per track kind and laid out by [`track_row`]
#[derive(Default)]
struct TrackRow<'a> {
    /// `None` for what mkvmerge cannot select (unsupported streams)
    id: Option<TrackRef>,
    /// 1-based position in the output while kept
    out: Option<usize>,
    /// The track's title as the spec leaves it
    title: Option<String>,
    /// What the row says instead while there is no title
    stand_in: String,
    /// Capability chips like "HDR10", "Atmos", "DV P8.1"
    chips: Vec<Chip>,
    /// The file a borrowed track comes from
    source: Option<Chip>,
    /// `None` for tracks that have no language at all
    language: Option<&'a str>,
    /// Every flag's effective state, in [`TrackFlag::ALL`] order
    flags: Vec<(TrackFlag, bool)>,
    /// Facts stated as outlined tags: interlaced for example
    tags: Vec<&'static str>,
    /// The facts not already in the name, one mono line
    meta: Vec<String>,
    warnings: Vec<String>,
}

fn video_row<'a>(v: &'a VideoTrack, selection: Option<&'a TrackSelection>) -> TrackRow<'a> {
    let head = {
        let mut h = vec![
            codec_label(&v.common.codec).to_owned(),
            format!("{}×{}", v.width, v.height),
        ];
        h.extend(v.bit_depth.map(|d| format!("{d}-bit")));
        h
    };

    let mut tail = Vec::new();
    tail.extend(v.frame_rate.map(|r| format!("{} fps", format_fps(r))));
    tail.extend(v.common.bit_rate.map(format_bitrate));

    let mut row = common_row(&v.common, selection, head, tail);
    row.chips.extend(hdr_chip(v));

    if v.bitstream.as_ref().is_some_and(|b| b.interlaced) {
        row.tags.push("interlaced");
    }

    row.warnings = v.mismatches().iter().map(ToString::to_string).collect();
    row
}

fn audio_row<'a>(a: &'a AudioTrack, selection: Option<&'a TrackSelection>) -> TrackRow<'a> {
    let layout = layout(a);
    let mut head = vec![audio_format(a).to_owned()];
    head.extend(layout.as_deref().map(short_layout));
    let mut tail = Vec::new();
    tail.extend(a.sample_rate.map(format_khz));
    tail.extend(a.common.bit_rate.map(format_bitrate));

    let mut row = common_row(&a.common, selection, head, tail);
    match a.spatial {
        SpatialAudio::None => {}
        SpatialAudio::Atmos { .. } => row
            .chips
            .push(Chip::new("Atmos", |t| t.audio).tip(spatial_tip(a))),
        SpatialAudio::DtsX => row.chips.push(Chip::new("DTS:X", |t| t.audio)),
    }

    row
}

fn subtitle_row<'a>(s: &'a SubtitleTrack, selection: Option<&'a TrackSelection>) -> TrackRow<'a> {
    let codec = codec_label(&s.common.codec);
    let head = vec![codec.to_owned()];
    let mut tail = Vec::new();

    if codec == s.common.codec {
        tail.extend(match s.kind {
            SubtitleKind::Text => Some("text".to_owned()),
            SubtitleKind::Bitmap => Some("bitmap".to_owned()),
            SubtitleKind::Unknown => None,
        });
    }
    tail.extend(s.common.bit_rate.map(format_bitrate));

    common_row(&s.common, selection, head, tail)
}

/// The parts every track kind shares, as the spec's edits leave them.
/// `head` is what a title would replace ("TrueHD 7.1"); it moves to the
/// metadata line when the track shows a title
fn common_row<'a>(
    c: &'a TrackCommon,
    selection: Option<&'a TrackSelection>,
    head: Vec<String>,
    tail: Vec<String>,
) -> TrackRow<'a> {
    let title = match selection.map(|s| &s.name) {
        Some(Edit::Set(name)) => Some(name.as_str()),
        Some(Edit::Clear) => None,
        Some(Edit::Keep) | None => c.title.as_deref(),
    };

    let mut meta = Vec::new();
    if title.is_some() {
        meta.extend(head.iter().cloned());
    }
    meta.extend(tail);

    let language = selection
        .and_then(|s| s.language.as_deref())
        .or(c.language_ietf.as_deref())
        .or(c.language.as_deref().map(tag_for))
        .unwrap_or("und");

    let flags = TrackFlag::ALL
        .into_iter()
        .map(|flag| {
            let set = selection.and_then(|s| s.flag(flag)).unwrap_or(flag.of(c));
            (flag, set)
        })
        .collect();

    TrackRow {
        title: title.map(str::to_owned),
        stand_in: head.join(" · "),
        language: Some(language),
        flags,
        meta,
        ..TrackRow::default()
    }
}

/// One track. Pressing the row flips keep/exclude
fn track_row<'a>(r: TrackRow<'a>, state: &'a State, compact: bool) -> Element<'a, Message> {
    let kept = r.out.is_some();
    let excluded = r.id.is_some() && !kept;
    let borrowed = r.id.is_some_and(|r| r.source != 0);

    // the track as the change list: `#1`, `#A0`
    let out = mono(match r.id {
        Some(id) => format!("#{id}"),
        None => String::new(),
    })
    .style(if kept {
        theme::text::color(|t| t.accent)
    } else {
        theme::text::color(|t| t.text_faint)
    })
    .width(40)
    .center();

    // kept tracks are named in place; the rest just state theirs
    let name: Element<'_, Message> = match r.id.filter(|_| kept) {
        Some(id) => text_input(&r.stand_in, r.title.as_deref().unwrap_or(""))
            .on_input(move |name| Message::Name(id, name))
            .font(theme::font::UI_MEDIUM)
            .padding([3.0, TEXT_INSET])
            .into(),
        None => container(if excluded {
            text(r.title.unwrap_or(r.stand_in)).style(theme::text::dim)
        } else {
            text(r.title.unwrap_or(r.stand_in)).font(theme::font::UI_MEDIUM)
        })
        .padding([3.0, TEXT_INSET])
        .into(),
    };
    let facts = mono(r.meta.join(" · ")).style(if excluded {
        theme::text::faint
    } else {
        theme::text::dim
    });
    let meta: Option<Element<'_, Message>> = match (r.source, r.meta.is_empty()) {
        (Some(source), _) => Some(
            row![chip(source, [1, 6]), facts]
                .spacing(6)
                .align_y(Center)
                .wrap()
                .into(),
        ),
        (None, false) => Some(facts.into()),
        (None, true) => None,
    };
    let meta = meta.map(|m| container(m).padding(padding::left(TEXT_INSET)).into());
    let details = column([name].into_iter().chain(meta))
        .spacing(2)
        .width(Fill);

    let mut line = row![out, details].spacing(10).align_y(Center);
    if !r.chips.is_empty() {
        line = line.push(row(r.chips.into_iter().map(|c| chip(c, [2, 8]))).spacing(5));
    }
    // the flags: default, forced and the set rarer ones show inline; `…`
    // opens the rest on a second line of the card
    let mut more = None;
    if let Some(id) = r.id.filter(|_| kept) {
        let open = state.flags_open == Some(id);
        let (inline, folded): (Vec<_>, Vec<_>) = if compact {
            (Vec::new(), r.flags)
        } else {
            let (mut inline, folded): (Vec<_>, Vec<_>) = r
                .flags
                .into_iter()
                .partition(|(flag, _)| matches!(flag, TrackFlag::Default | TrackFlag::Forced));

            inline.extend(folded.iter().filter(|(_, set)| *set).copied());
            (inline, folded)
        };

        let shown = inline;
        if open {
            more = Some(
                container(
                    row(folded
                        .into_iter()
                        .map(|(flag, set)| flag_pill(id, flag, set)))
                    .spacing(4)
                    .wrap(),
                )
                .width(Fill)
                .align_x(Right),
            );
        }

        let toggles = shown
            .into_iter()
            .map(|(flag, set)| flag_pill(id, flag, set));
        let ellipsis = button(theme::icon::glyph(theme::icon::MORE).size(theme::text::SMALL))
            .on_press(Message::Flags(id))
            .padding([2, 7])
            .style(theme::button::secondary)
            .into();
        let tags = r.tags.into_iter().map(|tag| {
            container(text(tag).size(theme::text::SMALL))
                .padding([2, 7])
                .style(theme::container::tag)
                .into()
        });

        line = line.push(
            container(
                row(toggles.chain([ellipsis]).chain(tags))
                    .spacing(4)
                    .align_y(Center)
                    .wrap()
                    .vertical_spacing(4)
                    .align_x(Right),
            )
            .max_width(PILLS_MAX_WIDTH),
        );
    }

    match (r.id, r.language) {
        // the box shows the current tag as its placeholder; typing filters
        // the list, so no selection is ever displayed
        (Some(id), Some(language)) if kept => {
            line = line.push(
                combo_box(&state.language_picker, language, None, move |l| {
                    Message::Language(id, l)
                })
                .on_close(Message::LanguagePickerClosed)
                .width(if compact {
                    LANGUAGE_WIDTH_COMPACT
                } else {
                    LANGUAGE_WIDTH
                })
                .size(theme::text::SMALL)
                .padding([3, 8])
                .icon(text_input::Icon {
                    font: theme::font::ICON,
                    code_point: theme::icon::CHEVRON,
                    size: Some(9.into()),
                    spacing: 6.0,
                    side: text_input::Side::Right,
                })
                .input_style(theme::text_input::language)
                .menu_style(theme::menu::default),
            );
        }
        (_, Some(language)) => {
            line = line.push(mono(language.to_owned()).style(theme::text::faint));
        }
        (_, None) => {}
    }

    if let Some(id) = r.id.filter(|_| borrowed) {
        line = line.push(
            button(theme::icon::glyph(theme::icon::CLOSE).size(theme::text::SMALL))
                .on_press(Message::Remove(id))
                .padding([2, 4])
                .style(theme::button::ghost),
        );
    }

    let content = column([line.into()].into_iter().chain(more.map(Into::into))).spacing(8);
    let card: Element<'_, Message> = match r.id {
        Some(id) => button(content)
            .on_press(Message::Toggle(id))
            .width(Fill)
            .padding(9)
            .style(theme::button::track_row(kept, borrowed))
            .into(),
        None => container(content)
            .width(Fill)
            .padding(9)
            .style(theme::container::card)
            .into(),
    };

    let warnings = r.warnings.into_iter().map(warning_strip);

    column([card].into_iter().chain(warnings)).spacing(3).into()
}

/// A warning under the row it is about
fn warning_strip<'a>(w: String) -> Element<'a, Message> {
    container(
        text(w)
            .size(theme::text::SMALL)
            .wrapping(Wrapping::WordOrGlyph),
    )
    .width(Fill)
    .padding([7, 10])
    .style(theme::container::warning)
    .into()
}

fn flag_pill<'a>(id: TrackRef, flag: TrackFlag, set: bool) -> Element<'a, Message> {
    button(text(flag_label(flag)).size(theme::text::SMALL))
        .on_press(Message::Flag(id, flag))
        .padding([2, 7])
        .style(theme::button::pill(set))
        .into()
}

/// The flags as the pills say them
fn flag_label(flag: TrackFlag) -> &'static str {
    match flag {
        TrackFlag::Default => "default",
        TrackFlag::Forced => "forced",
        TrackFlag::HearingImpaired => "sdh",
        TrackFlag::VisualImpaired => "visual impaired",
        TrackFlag::Commentary => "commentary",
        TrackFlag::Original => "original",
        TrackFlag::TextDescriptions => "text descriptions",
    }
}

/// "DTS-HD MA", "TrueHD"
fn audio_format(a: &AudioTrack) -> &str {
    match (a.common.codec.as_str(), a.profile.as_deref()) {
        ("dts", Some(profile)) => profile,
        (codec, _) => codec_label(codec),
    }
}

/// "5.1(side)", or "6ch" when ffprobe only counted
fn layout(a: &AudioTrack) -> Option<String> {
    match (&a.channel_layout, a.channels) {
        (Some(l), _) => Some(l.clone()),
        (None, Some(n)) => Some(format!("{n}ch")),
        (None, None) => None,
    }
}

/// "5.1(side)" → "5.1"
fn short_layout(layout: &str) -> String {
    match layout.split('(').next().unwrap_or(layout) {
        "stereo" => "2.0".to_owned(),
        "mono" => "1.0".to_owned(),
        short => short.to_owned(),
    }
}

/// ffprobe codec names as people write them; unknown ones pass through
fn codec_label(codec: &str) -> &str {
    match codec {
        "hevc" => "HEVC",
        "h264" => "H.264",
        "av1" => "AV1",
        "vp9" => "VP9",
        "vp8" => "VP8",
        "mpeg2video" => "MPEG-2",
        "mpeg4" => "MPEG-4",
        "vc1" => "VC-1",
        "truehd" => "TrueHD",
        "mlp" => "MLP",
        "dts" => "DTS",
        "eac3" => "E-AC-3",
        "ac3" => "AC-3",
        "aac" => "AAC",
        "flac" => "FLAC",
        "opus" => "Opus",
        "vorbis" => "Vorbis",
        "mp3" => "MP3",
        "mp2" => "MP2",
        pcm if pcm.starts_with("pcm_") => "PCM",
        "hdmv_pgs_subtitle" => "PGS",
        "subrip" => "SRT",
        "ass" => "ASS",
        "ssa" => "SSA",
        "webvtt" => "WebVTT",
        "dvd_subtitle" => "VobSub",
        "dvb_subtitle" => "DVB",
        "mov_text" => "tx3g",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::{
        AudioTrack, ColorInfo, ContainerInfo, DoviInfo, Hdr10Info, SubtitleKind, SubtitleTrack,
    };

    use super::*;

    fn audio(index: u32, default: bool) -> Track {
        Track::Audio(AudioTrack {
            common: TrackCommon {
                index,
                codec: "ac3".to_owned(),
                codec_id: None,
                language: Some("eng".to_owned()),
                language_ietf: Some("en".to_owned()),
                title: None,
                default,
                forced: false,
                hearing_impaired: false,
                visual_impaired: false,
                commentary: false,
                original: false,
                text_descriptions: false,
                duration_secs: None,
                bit_rate: None,
                size_bytes: None,
                uid: None,
            },
            channels: Some(6),
            channel_layout: None,
            sample_rate: None,
            profile: None,
            commercial: None,
            spatial: SpatialAudio::None,
        })
    }

    fn subtitle(index: u32) -> Track {
        Track::Subtitle(SubtitleTrack {
            common: match audio(index, false) {
                Track::Audio(a) => a.common,
                _ => unreachable!(),
            },
            kind: SubtitleKind::Text,
        })
    }

    fn file() -> (Vec<MediaInfo>, Edits) {
        let input = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(1, true), audio(2, false), audio(3, false)],
        };
        let spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        let edits = Edits::new(spec);
        (vec![input], edits)
    }

    fn input(id: u64) -> TrackRef {
        TrackRef::input(id)
    }

    fn borrowed(id: u64) -> TrackRef {
        TrackRef { source: 1, id }
    }

    fn refs(spec: &RemuxSpec) -> Vec<TrackRef> {
        spec.tracks.iter().map(TrackSelection::track_ref).collect()
    }

    /// `update`, dropping the task as to not trigger `must_use` lints
    fn send(state: &mut State, edits: &mut Edits, sources: &[MediaInfo], message: Message) {
        let _ = update(state, edits, sources, message);
    }

    fn ids(spec: &RemuxSpec) -> Vec<u64> {
        spec.tracks.iter().map(|t| t.id).collect()
    }

    fn attached(id: u64, filename: &str, mimetype: &str) -> Attachment {
        Attachment {
            id,
            filename: Some(filename.to_owned()),
            mimetype: Some(mimetype.to_owned()),
            size: None,
            description: None,
            uid: None,
        }
    }

    fn file_with_attachments() -> (Vec<MediaInfo>, Edits) {
        let (mut sources, _) = file();
        sources[0].attachments = vec![
            attached(1, "cover.jpg", "image/jpeg"),
            attached(2, "a.ttf", "font/ttf"),
            attached(3, "b.ttf", "font/ttf"),
        ];
        let edits = Edits::new(RemuxSpec::keeping_all(&sources[0], "in.mkv", "out.mkv"));
        (sources, edits)
    }

    fn kept_attachments(spec: &RemuxSpec) -> Vec<u64> {
        spec.kept_attachments().collect()
    }

    fn added(path: &str) -> AttachmentSelection {
        AttachmentSelection::Attach {
            path: path.into(),
            name: None,
        }
    }

    #[test]
    fn picking_a_language_collapses_to_keep_when_unchanged() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        let pick = |tag: &str| {
            languages::entries(&[])
                .into_iter()
                .find(|e| e.tag == tag)
                .unwrap()
        };

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Language(input(2), pick("et")),
        );
        assert_eq!(edits.spec.tracks[1].language.as_deref(), Some("et"));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Language(input(2), pick("en")),
        );
        assert_eq!(
            edits.spec.tracks[1].language, None,
            "the file already says en"
        );

        send(&mut state, &mut edits, &sources, Message::Toggle(input(3)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Language(input(3), pick("et")),
        );
        assert_eq!(
            ids(&edits.spec),
            [1, 2],
            "an excluded track takes no language"
        );
    }

    #[test]
    fn typed_text_becomes_the_smallest_edit() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        assert_eq!(sources[0].container.title, None);

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Title("Mile".to_owned()),
        );
        assert_eq!(edits.spec.title, Edit::Set("Mile".to_owned()));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Title(String::new()),
        );
        assert_eq!(
            edits.spec.title,
            Edit::Keep,
            "nothing over nothing is no edit"
        );

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), "Commentary".to_owned()),
        );
        assert_eq!(
            edits.spec.tracks[1].name,
            Edit::Set("Commentary".to_owned())
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), String::new()),
        );
        assert_eq!(edits.spec.tracks[1].name, Edit::Keep);

        // against a source title, the same text is Keep and nothing is Clear
        assert_eq!(edit("Stereo".to_owned(), Some("Stereo")), Edit::Keep);
        assert_eq!(edit(String::new(), Some("Stereo")), Edit::Clear);
        assert_eq!(
            edit("Mono".to_owned(), Some("Stereo")),
            Edit::Set("Mono".to_owned())
        );

        send(&mut state, &mut edits, &sources, Message::Toggle(input(3)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(3), "gone".to_owned()),
        );
        assert_eq!(ids(&edits.spec), [1, 2], "an excluded track takes no name");
    }

    #[test]
    fn hdr_tip_says_what_the_row_no_longer_does() {
        let Track::Audio(a) = audio(0, true) else {
            unreachable!()
        };
        let mut v = VideoTrack {
            common: a.common,
            width: 3840,
            height: 2160,
            pix_fmt: None,
            bit_depth: Some(10),
            frame_rate: None,
            color: ColorInfo {
                primaries: Some("bt2020".to_owned()),
                transfer: Some("smpte2084".to_owned()),
                matrix: None,
                range: Some("tv".to_owned()),
            },
            hdr: HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 }),
            hdr10: Some(Hdr10Info {
                max_cll: Some(1114),
                max_fall: Some(109),
                min_luminance: Some(0.004_999_999_888),
                max_luminance: Some(4000.0),
            }),
            dovi: Some(DoviInfo {
                profile: 8,
                level: 6,
                rpu_present: true,
                el_present: false,
                bl_present: true,
                compat_id: 1,
            }),
            bitstream: None,
        };
        assert_eq!(
            hdr_tip(&v).as_deref(),
            Some(
                "Dolby Vision 8.1 · level 6 · BL + RPU\n\
                 MaxCLL 1114 · MaxFALL 109 · mastered 0.005–4000 nits\n\
                 primaries bt2020 · transfer smpte2084"
            )
        );

        v.hdr = HdrFormat::Sdr;
        v.hdr10 = None;
        v.dovi = None;
        v.color = ColorInfo::default();
        assert_eq!(hdr_tip(&v), None, "nothing to say, no tooltip");
    }

    #[test]
    fn excluded_tracks_keep_their_edits_and_do_not_double_a_default() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        let named = Edit::Set("Commentary".to_owned());
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), "Commentary".to_owned()),
        );
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(ids(&edits.spec), [1, 3]);
        assert_eq!(edits.parked[0].name, named, "parked with its edits");
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(ids(&edits.spec), [1, 2, 3]);
        assert_eq!(edits.spec.tracks[1].name, named, "and back with them");
        assert!(edits.parked.is_empty());

        // 1 is the file's default: exclude it, promote 2, bring 1 back
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Default),
        );
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(
            edits.spec.tracks[0].default,
            Some(false),
            "the promotion stands"
        );
        assert_eq!(edits.spec.tracks[1].default, Some(true));
    }

    #[test]
    fn rare_flags_flip_and_the_strip_follows_the_track() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(&mut state, &mut edits, &sources, Message::Flags(input(2)));
        assert_eq!(state.flags_open, Some(input(2)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Commentary),
        );
        assert_eq!(edits.spec.tracks[1].commentary, Some(true));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Commentary),
        );
        assert_eq!(
            edits.spec.tracks[1].commentary,
            Some(false),
            "against the source, not Keep"
        );

        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(state.flags_open, None, "an excluded track's strip closes");
        send(&mut state, &mut edits, &sources, Message::Flags(input(3)));
        send(&mut state, &mut edits, &sources, Message::Flags(input(3)));
        assert_eq!(state.flags_open, None, "pressing again closes");
    }

    #[test]
    fn toggle_excludes_and_restores_in_source_order() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(ids(&edits.spec), [1, 3]);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(
            ids(&edits.spec),
            [1, 2, 3],
            "comes back between its neighbours"
        );
        send(&mut state, &mut edits, &sources, Message::Toggle(input(9)));
        assert_eq!(ids(&edits.spec), [1, 2, 3], "unknown ids are ignored");
    }

    #[test]
    fn a_moved_row_reorders_the_output_and_stays_put_across_toggles() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(&mut state, &mut edits, &sources, Message::Move(input(3), 0));
        assert_eq!(edits.order, [3, 1, 2].map(input));
        assert_eq!(ids(&edits.spec), [3, 1, 2], "the spec follows the rows");

        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(ids(&edits.spec), [3, 2]);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(ids(&edits.spec), [3, 1, 2], "back where the row is");

        // an excluded row moves too, and comes back where it was put
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        send(&mut state, &mut edits, &sources, Message::Move(input(2), 0));
        assert_eq!(edits.order, [2, 3, 1].map(input));
        assert_eq!(ids(&edits.spec), [3, 1]);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(ids(&edits.spec), [2, 3, 1]);

        send(&mut state, &mut edits, &sources, Message::Move(input(1), 9));
        assert_eq!(edits.order, [2, 3, 1].map(input), "past the end is the end");
        send(&mut state, &mut edits, &sources, Message::Move(input(9), 0));
        assert_eq!(edits.order, [2, 3, 1].map(input), "unknown ids are ignored");
    }

    #[test]
    fn a_move_stays_within_its_class() {
        let sources = vec![MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(1, true), subtitle(2), audio(3, false), subtitle(4)],
        }];
        let mut edits = Edits::new(RemuxSpec::keeping_all(&sources[0], "in.mkv", "out.mkv"));
        let mut state = State::default();

        // the audio rows swap; the subtitle rows keep their slots
        send(&mut state, &mut edits, &sources, Message::Move(input(3), 0));
        assert_eq!(edits.order, [3, 2, 1, 4].map(input));
        assert_eq!(ids(&edits.spec), [3, 2, 1, 4]);
        send(&mut state, &mut edits, &sources, Message::Move(input(2), 1));
        assert_eq!(
            edits.order,
            [3, 4, 1, 2].map(input),
            "swapped within their slots"
        );
    }

    #[test]
    fn keep_all_and_exclude_all_work_per_class() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ExcludeAll(TrackKind::Audio),
        );
        assert!(edits.spec.tracks.is_empty());
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ExcludeAll(TrackKind::Video),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::KeepAll(TrackKind::Video),
        );
        assert!(edits.spec.tracks.is_empty(), "other classes are untouched");

        send(&mut state, &mut edits, &sources, Message::Toggle(input(3)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::KeepAll(TrackKind::Audio),
        );
        assert_eq!(ids(&edits.spec), [1, 2, 3], "restored in source order");
    }

    #[test]
    fn attachments_toggle_and_return_in_id_order() {
        let (sources, mut edits) = file_with_attachments();
        let mut state = State::default();
        assert_eq!(kept_attachments(&edits.spec), [1, 2, 3]);

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(2),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(1),
        );
        assert_eq!(kept_attachments(&edits.spec), [3]);

        // back among the keeps by id, ahead of any added file
        edits.spec.attachments.push(added("x.ttf"));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(2),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(1),
        );
        assert_eq!(
            edits.spec.attachments,
            [
                AttachmentSelection::Keep(1),
                AttachmentSelection::Keep(2),
                AttachmentSelection::Keep(3),
                added("x.ttf"),
            ]
        );
    }

    #[test]
    fn keep_all_and_exclude_all_attachments_leave_added_files_alone() {
        let (sources, mut edits) = file_with_attachments();
        let mut state = State::default();
        edits.spec.attachments.push(added("x.ttf"));

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ExcludeAllAttachments,
        );
        assert_eq!(edits.spec.attachments, [added("x.ttf")]);

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::KeepAllAttachments,
        );
        assert_eq!(
            edits.spec.attachments,
            [
                AttachmentSelection::Keep(1),
                AttachmentSelection::Keep(2),
                AttachmentSelection::Keep(3),
                added("x.ttf"),
            ]
        );
    }

    #[test]
    fn default_is_exclusive_and_can_be_cleared() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Default),
        );
        let flags: Vec<Option<bool>> = edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(flags, [Some(false), Some(true), Some(false)], "#1 demoted");

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Default),
        );
        assert_eq!(
            edits.spec.tracks[1].default,
            Some(false),
            "second press clears it"
        );

        // the source's default counts as set: pressing it clears, not sets
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(1), TrackFlag::Default),
        );
        assert_eq!(edits.spec.tracks[0].default, Some(false));
    }

    #[test]
    fn reset_undoes_the_edit_behind_each_change() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        // reset reads only the addressing fields, so the rest can be blank
        let name = Change::Name {
            track: TrackRef::input(2),
            kind: TrackKind::Audio,
            from: None,
            to: None,
        };
        let language = Change::Language {
            track: TrackRef::input(2),
            kind: TrackKind::Audio,
            from: None,
            to: String::new(),
        };
        let forced = Change::Flag {
            track: TrackRef::input(3),
            kind: TrackKind::Audio,
            flag: TrackFlag::Forced,
            set: true,
        };

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Title("Mile".to_owned()),
        );
        edits.spec.keep_chapters = false;
        reset(
            &mut edits,
            &sources,
            &Change::Title {
                from: None,
                to: None,
            },
        );
        reset(&mut edits, &sources, &Change::DropChapters);
        assert_eq!(edits.spec.title, Edit::Keep);
        assert!(edits.spec.keep_chapters);

        // a dropped attachment's ↺ restores its Keep among the others
        edits.spec.attachments = vec![
            AttachmentSelection::Keep(1),
            AttachmentSelection::Keep(3),
            AttachmentSelection::Attach {
                path: "cover.png".into(),
                name: None,
            },
        ];
        reset(
            &mut edits,
            &sources,
            &Change::DropAttachment {
                id: 2,
                filename: None,
                size: None,
            },
        );
        assert_eq!(
            edits.spec.attachments[..2],
            [AttachmentSelection::Keep(1), AttachmentSelection::Keep(2)]
        );

        // an attach's ↺ removes its entry
        reset(
            &mut edits,
            &sources,
            &Change::Attach {
                path: "cover.png".into(),
                name: "cover.png".to_owned(),
                size: None,
            },
        );
        assert_eq!(
            edits.spec.attachments,
            [1, 2, 3].map(AttachmentSelection::Keep)
        );

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), "X".to_owned()),
        );
        edits.spec.tracks[1].language = Some("et".to_owned());
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(3), TrackFlag::Forced),
        );
        reset(&mut edits, &sources, &name);
        reset(&mut edits, &sources, &language);
        reset(&mut edits, &sources, &forced);
        assert_eq!(edits.spec.tracks[1].name, Edit::Keep);
        assert_eq!(edits.spec.tracks[1].language, None);
        assert_eq!(edits.spec.tracks[2].forced, None);

        // the promote-and-demote is one change, so one reset clears the class
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Default),
        );
        reset(
            &mut edits,
            &sources,
            &Change::Default {
                kind: TrackKind::Audio,
                from: vec![TrackRef::input(1)],
                to: vec![TrackRef::input(2)],
            },
        );
        let defaults: Vec<Option<bool>> = edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(defaults, [None, None, None]);

        // a drop's reset brings the parked track back between its neighbours
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        reset(
            &mut edits,
            &sources,
            &Change::Drop {
                track: TrackRef::input(2),
                kind: TrackKind::Audio,
                saves: None,
            },
        );
        assert_eq!(ids(&edits.spec), [1, 2, 3]);
        assert!(edits.parked.is_empty());

        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        send(&mut state, &mut edits, &sources, Message::Move(input(3), 0));
        assert_eq!(edits.order, [3, 1, 2].map(input));
        reset(&mut edits, &sources, &Change::Reorder);
        assert_eq!(
            edits.order,
            [1, 2, 3].map(input),
            "every row returns to source order"
        );
        assert_eq!(ids(&edits.spec), [1, 3]);
    }

    #[test]
    fn reset_all_returns_to_the_identity() {
        let (mut sources, mut edits) = file();
        let mut state = State::default();
        edits.spec.destination = remuxkit_core::remux::Destination::new_file("picked.mkv");
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Title("Mile".to_owned()),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), "X".to_owned()),
        );
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        send(&mut state, &mut edits, &sources, Message::Move(input(3), 0));
        edits.spec.keep_chapters = false;

        reset_all(&mut edits, &mut sources);
        assert_eq!(
            edits.spec,
            RemuxSpec::keeping_all(&sources[0], "in.mkv", "picked.mkv"),
            "identity again, with the chosen output"
        );
        assert!(edits.parked.is_empty(), "parked edits do not survive");
        assert_eq!(edits.order, [1, 2, 3].map(input));
    }

    #[test]
    fn forced_flips_against_the_source() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(3), TrackFlag::Forced),
        );
        assert_eq!(edits.spec.tracks[2].forced, Some(true));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(3), TrackFlag::Forced),
        );
        assert_eq!(edits.spec.tracks[2].forced, Some(false));
    }

    #[test]
    fn an_extra_is_addressed_by_its_source() {
        let (mut sources, _) = file();
        let mut extra = audio(0, false);
        if let Track::Audio(a) = &mut extra {
            a.common.language_ietf = Some("et".to_owned());
        }
        sources.push(MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![extra],
        });
        let borrowed = TrackRef { source: 1, id: 0 };
        let mut spec = RemuxSpec::keeping_all(&sources[0], "in.mkv", "out.mkv");
        spec.add_extra("commentary.ac3".into(), &sources[1]);
        let mut edits = Edits::new(spec);
        let mut state = State::default();
        assert_eq!(edits.order, [input(1), input(2), input(3), borrowed]);
        assert_eq!(file_tags(&sources), ["en", "et"]);

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(borrowed, "Cast".to_owned()),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(borrowed, TrackFlag::Default),
        );
        assert_eq!(edits.spec.tracks[3].name, Edit::Set("Cast".to_owned()));
        assert_eq!(edits.spec.tracks[3].default, Some(true));
        assert_eq!(
            edits.spec.tracks[0].default,
            Some(false),
            "demoted across sources"
        );

        send(&mut state, &mut edits, &sources, Message::Move(borrowed, 0));
        assert_eq!(edits.order, [borrowed, input(1), input(2), input(3)]);
        assert_eq!(ids(&edits.spec), [0, 1, 2, 3]);

        let add = Change::Add {
            track: borrowed,
            kind: TrackKind::Audio,
            size: None,
        };
        reset(&mut edits, &sources, &add);
        assert!(edits.spec.track_mut(borrowed).is_none());
        assert_eq!(edits.order, [1, 2, 3].map(input), "its row goes with it");
    }

    #[test]
    fn a_file_without_the_class_is_not_added() {
        let (mut sources, mut edits) = file();
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![subtitle(0)],
        };
        assert!(!add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.mks".into(),
            info
        ));
        assert_eq!(sources.len(), 1);
        assert!(edits.spec.extras.is_empty());
    }

    #[test]
    fn reset_on_the_default_line_makes_a_borrowed_track_yield_again() {
        let (mut sources, mut edits) = file();
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true)],
        };
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.mkv".into(),
            extra,
        );
        let at = edits
            .spec
            .tracks
            .iter()
            .position(|t| t.track_ref() == borrowed(0))
            .unwrap();
        assert_eq!(
            edits.spec.tracks[at].default,
            Some(false),
            "yielded on arrival"
        );

        edits.spec.make_default(borrowed(0)).unwrap();
        assert_eq!(edits.spec.tracks[at].default, Some(true));

        let line = Change::Default {
            kind: TrackKind::Audio,
            from: Vec::new(),
            to: Vec::new(),
        };
        reset(&mut edits, &sources, &line);
        assert_eq!(
            edits.spec.tracks[at].default,
            Some(false),
            "back to yielding, not to its file's flag"
        );
        assert!(
            edits
                .spec
                .tracks
                .iter()
                .filter(|t| t.source == 0 && t.kind == TrackKind::Audio)
                .all(|t| t.default.is_none()),
            "the input's tracks are back to their own flags"
        );
    }

    #[test]
    fn reorder_reset_clears_even_around_an_excluded_row() {
        // audio dragged past a subtitle, the other audio excluded: the
        // slot pattern (A, S, A) cannot hold the kept rows in source
        // order, so only a full restore clears the change
        let input_info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true), subtitle(1), audio(2, false)],
        };
        let sources = vec![input_info.clone()];
        let mut edits = Edits::new(RemuxSpec::keeping_all(&input_info, "in.mkv", "out.mkv"));
        let mut state = State::default();

        edits.order.swap(0, 2);
        follow(&mut edits.spec, &edits.order);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(0)));
        assert!(remuxkit_core::remux::changes(&edits.spec, &sources).contains(&Change::Reorder));

        reset(&mut edits, &sources, &Change::Reorder);
        assert_eq!(edits.order, [0, 1, 2].map(input));
        assert!(
            !remuxkit_core::remux::changes(&edits.spec, &sources).contains(&Change::Reorder),
            "the line resets away"
        );
    }

    #[test]
    fn a_default_line_from_a_borrowed_flag_resets_away() {
        // the input has no default of the class, so the borrowed track's
        // own flag stands and the line reads `default audio: → #A0`
        let input_info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, false)],
        };
        let mut sources = vec![input_info.clone()];
        let mut edits = Edits::new(RemuxSpec::keeping_all(&input_info, "in.mkv", "out.mkv"));
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true)],
        };
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.ac3".into(),
            extra,
        );

        let line = remuxkit_core::remux::changes(&edits.spec, &sources)
            .into_iter()
            .find(|c| matches!(c, Change::Default { .. }))
            .expect("the borrowed flag makes a default line");
        reset(&mut edits, &sources, &line);
        assert!(
            remuxkit_core::remux::changes(&edits.spec, &sources)
                .iter()
                .all(|c| !matches!(c, Change::Default { .. })),
            "the line resets away"
        );
    }

    #[test]
    fn a_reincluded_input_default_wins_back_a_borrowed_flag() {
        let (mut sources, mut edits) = file();
        let mut state = State::default();

        // the input's default parks, then a borrowed flag-default joins
        send(
            &mut state,
            &mut edits,
            &sources.clone(),
            Message::Toggle(input(1)),
        );
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true)],
        };
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.ac3".into(),
            extra,
        );
        assert_eq!(edits.spec.track_mut(borrowed(0)).unwrap().default, None);

        // back in, the input's flag outranks the borrowed one's again
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(edits.spec.track_mut(input(1)).unwrap().default, None);
        assert_eq!(
            edits.spec.track_mut(borrowed(0)).unwrap().default,
            Some(false),
            "the borrowed flag yields"
        );
    }

    #[test]
    fn two_input_flag_defaults_reinclude_without_edits() {
        let input_info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true), audio(1, true)],
        };
        let sources = vec![input_info.clone()];
        let mut edits = Edits::new(RemuxSpec::keeping_all(&input_info, "in.mkv", "out.mkv"));
        let mut state = State::default();

        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        let defaults: Vec<Option<bool>> = edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(
            defaults,
            [None, None],
            "the file flags both, so does the spec"
        );
    }

    #[test]
    fn a_chosen_default_still_demotes_a_reincluded_flag() {
        let (sources, mut edits) = file();
        let mut state = State::default();

        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        edits.spec.track_mut(input(2)).unwrap().default = Some(true);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(
            edits.spec.track_mut(input(1)).unwrap().default,
            Some(false),
            "the user's pick holds"
        );
    }

    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn a_case_respelled_path_is_the_same_source() {
        let (mut sources, mut edits) = file();
        let extra = || MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true), subtitle(1)],
        };

        add(
            &mut edits,
            &mut sources,
            TrackKind::Subtitle,
            "x.mkv".into(),
            extra(),
        );
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "X.MKV".into(),
            extra(),
        );
        assert_eq!(edits.spec.extras, [PathBuf::from("x.mkv")]);
        assert_eq!(sources.len(), 2, "one probe for one file");
    }

    #[test]
    fn add_borrows_one_class_and_reuses_the_probe() {
        let (mut sources, mut edits) = file();
        let extra = || MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true), subtitle(1)],
        };

        add(
            &mut edits,
            &mut sources,
            TrackKind::Subtitle,
            "x.mkv".into(),
            extra(),
        );
        assert_eq!(edits.spec.extras, [PathBuf::from("x.mkv")]);
        assert_eq!(sources.len(), 2);
        assert_eq!(edits.order, [input(1), input(2), input(3), borrowed(1)]);
        assert_eq!(refs(&edits.spec), edits.order, "kept, at the end");

        // the same file for another class: no new probe, its audio joins
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.mkv".into(),
            extra(),
        );
        assert_eq!(sources.len(), 2);
        assert_eq!(
            edits.order,
            [input(1), input(2), input(3), borrowed(0), borrowed(1)],
            "the file's rows sit in its own order"
        );
        assert!(
            !remuxkit_core::remux::changes(&edits.spec, &sources).contains(&Change::Reorder),
            "two sections of one file are not a reorder"
        );
        assert_eq!(
            edits.spec.tracks[3].default,
            Some(false),
            "the input keeps its default"
        );

        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.mkv".into(),
            extra(),
        );
        assert_eq!(edits.order.len(), 5, "nothing left to borrow");
    }

    #[test]
    fn a_borrowed_row_toggles_like_any_and_only_its_cross_removes_it() {
        let (mut sources, mut edits) = file();
        let mut state = State::default();
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, false), audio(1, false)],
        };
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.ac3".into(),
            extra,
        );
        assert_eq!(edits.order.len(), 5);

        // a press excludes, edits parked, as for the input's rows
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(borrowed(0), TrackFlag::Commentary),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Toggle(borrowed(0)),
        );
        assert_eq!(edits.parked.len(), 1);
        assert_eq!(edits.order.len(), 5, "the row stays");
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Toggle(borrowed(0)),
        );
        assert_eq!(
            edits.spec.tracks[3].commentary,
            Some(true),
            "back with its edits"
        );

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flags(borrowed(0)),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Remove(borrowed(0)),
        );
        assert!(edits.spec.track_mut(borrowed(0)).is_none());
        assert_eq!(edits.order, [input(1), input(2), input(3), borrowed(1)]);
        assert_eq!(state.flags_open, None);
        send(&mut state, &mut edits, &sources, Message::Remove(input(1)));
        assert_eq!(edits.order.len(), 4, "the input's rows cannot be removed");

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ExcludeAll(TrackKind::Audio),
        );
        assert_eq!(edits.parked.len(), 4, "excluded like the rest");
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Remove(borrowed(1)),
        );
        assert_eq!(edits.parked.len(), 3, "removed from the parked too");
        assert_eq!(edits.order, [1, 2, 3].map(input));
        assert_eq!(edits.spec.extras.len(), 1, "an unreferenced extra is inert");

        reset_all(&mut edits, &mut sources);
        assert_eq!(sources.len(), 1);
        assert!(edits.spec.extras.is_empty());
    }
}
