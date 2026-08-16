use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, scrollable, space, text};
use iced::{Center, Color, Fill};
use remuxkit_core::probe::display::{
    format_bitrate, format_duration, format_fps, format_khz, format_size,
};
use remuxkit_core::probe::{
    AudioTrack, DvProfile, HdrFormat, MediaInfo, SpatialAudio, SubtitleKind, SubtitleTrack, Track,
    TrackCommon, VideoTrack,
};
use remuxkit_core::remux::{Edit, RemuxSpec, TrackKind, TrackSelection};

use crate::files::{self, FileEntry, Probe};
use crate::theme::{self, Element, Theme};

/// Edits to the active file's spec; tracks are addressed by mkvmerge id
#[derive(Debug, Clone)]
pub enum Message {
    /// Keep the track if excluded, exclude it if kept
    Toggle(u64),
    KeepAll(TrackKind),
    ExcludeAll(TrackKind),
    /// Flip the default flag; setting it demotes the rest of the class
    Default(u64),
    Forced(u64),
}

pub fn update(spec: &mut RemuxSpec, info: &MediaInfo, message: Message) {
    match message {
        Message::Toggle(id) => {
            if spec.tracks.iter().any(|t| t.id == id) {
                spec.tracks.retain(|t| t.id != id);
            } else if let Some(selection) = info
                .tracks
                .iter()
                .filter_map(TrackSelection::keeping)
                .find(|s| s.id == id)
            {
                include(spec, selection);
            }
        }
        Message::KeepAll(kind) => {
            for selection in info.tracks.iter().filter_map(TrackSelection::keeping) {
                if selection.kind == kind && !spec.tracks.iter().any(|t| t.id == selection.id) {
                    include(spec, selection);
                }
            }
        }
        Message::ExcludeAll(kind) => spec.tracks.retain(|t| t.kind != kind),
        Message::Default(id) => {
            let Some(source) = source_track(info, id) else {
                return;
            };
            let set = spec
                .track_mut(id)
                .is_some_and(|t| t.default.unwrap_or(source.default));
            if set {
                if let Some(t) = spec.track_mut(id) {
                    t.default = Some(false);
                }
            } else {
                // NotSelected can't happen: excluded rows have no toggles
                let _ = spec.make_default(id);
            }
        }
        Message::Forced(id) => {
            let Some(source) = source_track(info, id) else {
                return;
            };
            if let Some(t) = spec.track_mut(id) {
                t.forced = Some(!t.forced.unwrap_or(source.forced));
            }
        }
    }
}

/// Put an excluded track back among the kept ones, in source order
fn include(spec: &mut RemuxSpec, selection: TrackSelection) {
    let at = spec
        .tracks
        .iter()
        .position(|t| t.id > selection.id)
        .unwrap_or(spec.tracks.len());

    spec.tracks.insert(at, selection);
}

/// The probed track behind mkvmerge id `id`
fn source_track(info: &MediaInfo, id: u64) -> Option<&TrackCommon> {
    info.tracks
        .iter()
        .find(|t| TrackSelection::keeping(t).is_some_and(|s| s.id == id))
        .and_then(Track::common)
}

/// The centre pane: the active file's container and tracks
pub fn view(file: Option<&FileEntry>) -> Element<'_, Message> {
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
        Probe::Ready { info, spec } => column![header(file, info), tracks(info, spec)]
            .spacing(16)
            .into(),
    }
}

fn heading<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::TITLE)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::WordOrGlyph)
}

fn header<'a>(file: &'a FileEntry, info: &'a MediaInfo) -> Element<'a, Message> {
    let title = heading(info.container.title.clone().unwrap_or_else(|| file.name()));

    let chips = row(summary_chips(info).into_iter().map(|(label, color)| {
        container(mono(label))
            .padding([3, 8])
            .style(theme::container::chip(color))
            .into()
    }))
    .spacing(5)
    .wrap();

    column![title, chips].spacing(9).into()
}

type Pick = fn(&Theme) -> Color;

/// `4K HEVC 10-bit` · `DV P8.1` · `Atmos 7.1` · `3:08:36 · 31.9 GiB` · `1 warning`
fn summary_chips(info: &MediaInfo) -> Vec<(String, Pick)> {
    let mut chips: Vec<(String, Pick)> = Vec::new();

    let mut warnings = 0;
    if let Some(v) = info.tracks.iter().find_map(|t| match t {
        Track::Video(v) if !v.attached_pic => Some(v),
        _ => None,
    }) {
        let mut label = format!("{} {}", resolution_class(v), codec_label(&v.common.codec));
        if let Some(d) = v.bit_depth {
            label.push_str(&format!(" {d}-bit"));
        }

        chips.push((label, |t| t.video));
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

        chips.push((label, |t| t.audio));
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
        chips.push((facts.join(" · "), |t| t.neutral));
    }

    match warnings {
        0 => {}
        1 => chips.push(("1 warning".to_owned(), |t| t.warning)),
        n => chips.push((format!("{n} warnings"), |t| t.warning)),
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

fn hdr_chip(v: &VideoTrack) -> Option<(String, Pick)> {
    match v.hdr {
        HdrFormat::Sdr => None,
        HdrFormat::Hdr10 => Some(("HDR10".to_owned(), |t| t.video)),
        HdrFormat::Hdr10Plus => Some(("HDR10+".to_owned(), |t| t.video)),
        HdrFormat::DolbyVision(p) => {
            let label = match p {
                DvProfile::P5 => "DV P5".to_owned(),
                DvProfile::P7 => "DV P7".to_owned(),
                DvProfile::P8 { compat_id } => format!("DV P8.{compat_id}"),
                DvProfile::Other(p) => format!("DV P{p}"),
            };
            Some((label, |t| t.dolby_vision))
        }
    }
}

/// Collects all tracks into a scrollable list of rows
fn tracks<'a>(info: &'a MediaInfo, spec: &'a RemuxSpec) -> Element<'a, Message> {
    if info.tracks.is_empty() {
        return text("no streams found").style(theme::text::faint).into();
    }

    let mut video = Vec::new();
    let mut audio = Vec::new();
    let mut subtitles = Vec::new();
    let mut other = Vec::new();
    for track in &info.tracks {
        // where the track sits in the output, if it is kept
        let id = TrackSelection::keeping(track).map(|s| s.id);
        let kept = id.and_then(|id| spec.tracks.iter().position(|t| t.id == id));
        let selection = kept.map(|i| &spec.tracks[i]);

        let mut row = match track {
            Track::Video(v) => video_row(v, selection),
            Track::Audio(a) => audio_row(a, selection),
            Track::Subtitle(s) => subtitle_row(s, selection),
            Track::Attachment(a) => TrackRow {
                name: a
                    .filename
                    .clone()
                    .unwrap_or_else(|| "attachment".to_owned()),
                meta: [Some(format!("#{}", a.index)), a.mimetype.clone()]
                    .into_iter()
                    .flatten()
                    .collect(),
                ..TrackRow::default()
            },
            Track::Other { index, codec_type } => TrackRow {
                name: codec_type.clone(),
                meta: vec![format!("#{index}"), "unsupported".to_owned()],
                ..TrackRow::default()
            },
        };
        row.id = id;
        row.out = kept.map(|i| i + 1);

        match track {
            Track::Video(_) => video.push(row),
            Track::Audio(_) => audio.push(row),
            Track::Subtitle(_) => subtitles.push(row),
            Track::Attachment(_) | Track::Other { .. } => other.push(row),
        }
    }

    // always in this order; a track never moves between sections
    let sections: [(&str, Vec<TrackRow<'a>>, Pick, Option<TrackKind>); 4] = [
        ("video", video, |t| t.video, Some(TrackKind::Video)),
        ("audio", audio, |t| t.audio, Some(TrackKind::Audio)),
        (
            "subtitles",
            subtitles,
            |t| t.subtitle,
            Some(TrackKind::Subtitle),
        ),
        ("other", other, |t| t.text_dim, None),
    ];
    let sections = sections
        .into_iter()
        .filter(|(_, rows, _, _)| !rows.is_empty())
        .map(|(name, rows, color, kind)| section(name, rows, color, kind));

    scrollable(column(sections).spacing(14).width(Fill))
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .height(Fill)
        .into()
}

/// A class of tracks under its heading; `kind` brings the keep-all and
/// exclude-all links for the classes mkvmerge can select
fn section<'a>(
    name: &str,
    rows: Vec<TrackRow<'a>>,
    color: Pick,
    kind: Option<TrackKind>,
) -> Element<'a, Message> {
    let selectable = rows.iter().filter(|r| r.id.is_some()).count();
    let kept = rows.iter().filter(|r| r.out.is_some()).count();
    let count = if selectable > 0 && kept < selectable {
        format!("{kept} of {selectable} kept")
    } else {
        rows.len().to_string()
    };
    let heading = text(format!("{} · {count}", name.to_uppercase()))
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .style(theme::text::color(color));

    let mut header = row![heading].spacing(12).align_y(Center);
    if let Some(kind) = kind {
        // whichever would change nothing is disabled
        let action = |label: &'static str, message: Option<Message>| {
            button(text(label).size(theme::text::SMALL))
                .on_press_maybe(message)
                .padding([2, 9])
                .style(theme::button::secondary)
        };

        header = header.push(space().width(Fill)).push(
            row![
                action(
                    "keep all",
                    (kept < selectable).then_some(Message::KeepAll(kind)),
                ),
                action(
                    "exclude all",
                    (kept > 0).then_some(Message::ExcludeAll(kind)),
                ),
            ]
            .spacing(6),
        );
    }

    column![header, column(rows.into_iter().map(track_row)).spacing(3)]
        .spacing(6)
        .into()
}

/// What a row shows, gathered per track kind and laid out by [`track_row`]
#[derive(Default)]
struct TrackRow<'a> {
    /// The mkvmerge id; `None` for what it cannot select (attachments)
    id: Option<u64>,
    /// 1-based position in the output while kept
    out: Option<usize>,
    /// The track's title, or a stand-in built from its format
    name: String,
    /// Capability chips like "HDR10", "Atmos", "Dolby Vision P8.1"
    chips: Vec<(String, Pick)>,
    /// `None` for tracks that have no language at all (attachments)
    language: Option<&'a str>,
    /// The togglable flags and their effective state
    flags: Vec<(Flag, bool)>,
    tags: Vec<&'static str>,
    /// `#id` and the facts not already in the name, one mono line
    meta: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
enum Flag {
    Default,
    Forced,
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
    if let Some(h) = v.hdr10 {
        tail.extend(h.max_cll.map(|n| format!("MaxCLL {n}")));
        tail.extend(h.max_fall.map(|n| format!("MaxFALL {n}")));
        tail.extend(h.max_luminance.map(|n| format!("{n:.0}-nit master")));
    }
    tail.extend(v.common.bit_rate.map(format_bitrate));

    let mut row = common_row(&v.common, selection, head, tail);
    row.chips.extend(hdr_chip(v));

    if v.bitstream.as_ref().is_some_and(|b| b.interlaced) {
        row.tags.push("interlaced");
    }

    if v.attached_pic {
        row.tags.push("cover");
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

    if let SpatialAudio::Atmos { objects: Some(n) } = a.spatial {
        tail.push(format!("{n} objects"));
    }
    tail.extend(a.common.bit_rate.map(format_bitrate));

    let mut row = common_row(&a.common, selection, head, tail);
    match a.spatial {
        SpatialAudio::None => {}
        SpatialAudio::Atmos { .. } => row.chips.push(("Atmos".to_owned(), |t| t.audio)),
        SpatialAudio::DtsX => row.chips.push(("DTS:X".to_owned(), |t| t.audio)),
    }

    row
}

fn subtitle_row<'a>(s: &'a SubtitleTrack, selection: Option<&'a TrackSelection>) -> TrackRow<'a> {
    let head = vec![codec_label(&s.common.codec).to_owned()];
    let mut tail = Vec::new();
    tail.extend(match s.kind {
        SubtitleKind::Text => Some("text".to_owned()),
        SubtitleKind::Bitmap => Some("bitmap".to_owned()),
        SubtitleKind::Unknown => None,
    });
    tail.extend(s.common.bit_rate.map(format_bitrate));

    let mut row = common_row(&s.common, selection, head, tail);
    if s.hearing_impaired {
        row.tags.push("sdh");
    }

    row
}

/// The parts every track kind shares, as the spec's edits leave them.
/// `head` is what a title would replace ("TrueHD 7.1"); it moves to the
/// metadata line, as the raw codec name, when the track shows a title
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

    let mut meta = vec![format!("#{}", c.index)];
    let name = match title {
        Some(title) => {
            meta.push(c.codec.clone());
            meta.extend(head.into_iter().skip(1));
            title.to_owned()
        }
        None => head.join(" · "),
    };
    meta.extend(tail);

    let language = selection
        .and_then(|s| s.language.as_deref())
        .or(c.language_ietf.as_deref())
        .or(c.language.as_deref())
        .unwrap_or("und");

    let default = selection.and_then(|s| s.default).unwrap_or(c.default);
    let forced = selection.and_then(|s| s.forced).unwrap_or(c.forced);

    TrackRow {
        name,
        language: Some(language),
        flags: vec![(Flag::Default, default), (Flag::Forced, forced)],
        meta,
        ..TrackRow::default()
    }
}

/// One track. Pressing the row flips keep/exclude
fn track_row(r: TrackRow<'_>) -> Element<'_, Message> {
    let kept = r.out.is_some();
    let excluded = r.id.is_some() && !kept;

    // the output position, or a dash while excluded
    let out = mono(match (r.id, r.out) {
        (Some(_), Some(n)) => n.to_string(),
        (Some(_), None) => "—".to_owned(),
        (None, _) => String::new(),
    })
    .style(if kept {
        theme::text::color(|t| t.accent)
    } else {
        theme::text::color(|t| t.text_faint)
    })
    .width(30)
    .center();

    let name = if excluded {
        text(r.name).style(theme::text::dim)
    } else {
        text(r.name).font(theme::font::UI_MEDIUM)
    }
    .wrapping(Wrapping::WordOrGlyph);
    let chips = r.chips.into_iter().map(|(label, color)| {
        container(mono(label))
            .padding([2, 8])
            .style(theme::container::chip(color))
            .into()
    });
    let title_line = row([name.into()].into_iter().chain(chips))
        .spacing(6)
        .align_y(Center);
    let meta = mono(r.meta.join(" · ")).style(if excluded {
        theme::text::faint
    } else {
        theme::text::dim
    });
    let details = column![title_line, meta].spacing(2).width(Fill);

    let mut line = row![out, details].spacing(10).align_y(Center);
    match r.language {
        Some(language) if kept => {
            line = line.push(
                container(mono(language.to_owned()))
                    .padding([3, 8])
                    .style(theme::container::outline),
            );
        }
        Some(language) => line = line.push(mono(language.to_owned()).style(theme::text::faint)),
        None => {}
    }

    if let Some(id) = r.id.filter(|_| kept) {
        let toggles = r.flags.into_iter().map(|(flag, set)| {
            let (label, message) = match flag {
                Flag::Default => ("default", Message::Default(id)),
                Flag::Forced => ("forced", Message::Forced(id)),
            };

            button(text(label).size(theme::text::SMALL))
                .on_press(message)
                .padding([2, 7])
                .style(theme::button::pill(set))
                .into()
        });

        let tags = r.tags.into_iter().map(|tag| {
            container(text(tag).size(theme::text::SMALL))
                .padding([2, 7])
                .style(theme::container::tag)
                .into()
        });
        line = line.push(row(toggles.chain(tags)).spacing(4));
    }

    let card: Element<'_, Message> = match r.id {
        Some(id) => button(line)
            .on_press(Message::Toggle(id))
            .width(Fill)
            .padding(9)
            .style(theme::button::track_row(kept))
            .into(),
        None => container(line)
            .width(Fill)
            .padding(9)
            .style(theme::container::card)
            .into(),
    };

    let warnings = r.warnings.into_iter().map(|w| {
        container(
            text(w)
                .size(theme::text::SMALL)
                .wrapping(Wrapping::WordOrGlyph),
        )
        .width(Fill)
        .padding([7, 10])
        .style(theme::container::warning)
        .into()
    });

    column([card].into_iter().chain(warnings)).spacing(3).into()
}

/// Small monospace text
fn mono<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::SMALL)
        .font(theme::font::MONO)
        .wrapping(Wrapping::WordOrGlyph)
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
    layout.split('(').next().unwrap_or(layout).to_owned()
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
    use remuxkit_core::probe::{AudioTrack, ContainerInfo};

    use super::*;

    fn audio(index: u32, default: bool) -> Track {
        Track::Audio(AudioTrack {
            common: TrackCommon {
                index,
                codec: "ac3".to_owned(),
                codec_id: None,
                language: Some("eng".to_owned()),
                language_ietf: None,
                title: None,
                default,
                forced: false,
                duration_secs: None,
                bit_rate: None,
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

    fn file() -> (MediaInfo, RemuxSpec) {
        let info = MediaInfo {
            container: ContainerInfo::default(),
            tracks: vec![audio(1, true), audio(2, false), audio(3, false)],
        };
        let spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");
        (info, spec)
    }

    fn ids(spec: &RemuxSpec) -> Vec<u64> {
        spec.tracks.iter().map(|t| t.id).collect()
    }

    #[test]
    fn toggle_excludes_and_restores_in_source_order() {
        let (info, mut spec) = file();
        update(&mut spec, &info, Message::Toggle(2));
        assert_eq!(ids(&spec), [1, 3]);
        update(&mut spec, &info, Message::Toggle(2));
        assert_eq!(ids(&spec), [1, 2, 3], "comes back between its neighbours");
        update(&mut spec, &info, Message::Toggle(9));
        assert_eq!(ids(&spec), [1, 2, 3], "unknown ids are ignored");
    }

    #[test]
    fn keep_all_and_exclude_all_work_per_class() {
        let (info, mut spec) = file();
        update(&mut spec, &info, Message::ExcludeAll(TrackKind::Audio));
        assert!(spec.tracks.is_empty());
        update(&mut spec, &info, Message::ExcludeAll(TrackKind::Video));
        update(&mut spec, &info, Message::KeepAll(TrackKind::Video));
        assert!(spec.tracks.is_empty(), "other classes are untouched");

        update(&mut spec, &info, Message::Toggle(3));
        update(&mut spec, &info, Message::KeepAll(TrackKind::Audio));
        assert_eq!(ids(&spec), [1, 2, 3], "restored in source order");
    }

    #[test]
    fn default_is_exclusive_and_can_be_cleared() {
        let (info, mut spec) = file();
        update(&mut spec, &info, Message::Default(2));
        let flags: Vec<Option<bool>> = spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(flags, [Some(false), Some(true), Some(false)], "#1 demoted");

        update(&mut spec, &info, Message::Default(2));
        assert_eq!(
            spec.tracks[1].default,
            Some(false),
            "second press clears it"
        );

        // the source's default counts as set: pressing it clears, not sets
        let (info, mut spec) = file();
        update(&mut spec, &info, Message::Default(1));
        assert_eq!(spec.tracks[0].default, Some(false));
    }

    #[test]
    fn forced_flips_against_the_source() {
        let (info, mut spec) = file();
        update(&mut spec, &info, Message::Forced(3));
        assert_eq!(spec.tracks[2].forced, Some(true));
        update(&mut spec, &info, Message::Forced(3));
        assert_eq!(spec.tracks[2].forced, Some(false));
    }
}
