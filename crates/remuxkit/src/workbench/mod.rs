use iced::widget::text::Wrapping;
use iced::widget::{column, container, row, scrollable, text};
use iced::{Center, Color, Fill};
use remuxkit_core::probe::display::{
    format_bitrate, format_duration, format_fps, format_khz, format_size,
};
use remuxkit_core::probe::{
    AudioTrack, DvProfile, HdrFormat, MediaInfo, SpatialAudio, SubtitleKind, SubtitleTrack, Track,
    TrackCommon, VideoTrack,
};

use crate::files::{self, FileEntry, Probe};
use crate::theme::{self, Element, Theme};

/// The centre pane: the active file's container and tracks
pub fn view<'a, M: 'a>(file: Option<&'a FileEntry>) -> Element<'a, M> {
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
        Probe::Ready(info) => column![header(file, info), tracks(info)].spacing(16).into(),
    }
}

fn heading<'a>(s: String) -> text::Text<'a, Theme> {
    text(s)
        .size(theme::text::TITLE)
        .font(theme::font::UI_SEMIBOLD)
        .wrapping(Wrapping::WordOrGlyph)
}

fn header<'a, M: 'a>(file: &'a FileEntry, info: &'a MediaInfo) -> Element<'a, M> {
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

//// Collects all tracks into a scrollable list of rows
fn tracks<'a, M: 'a>(info: &'a MediaInfo) -> Element<'a, M> {
    if info.tracks.is_empty() {
        return text("no streams found").style(theme::text::faint).into();
    }

    let mut video = Vec::new();
    let mut audio = Vec::new();
    let mut subtitles = Vec::new();
    let mut other = Vec::new();
    for track in &info.tracks {
        match track {
            Track::Video(v) => video.push(video_row(v)),
            Track::Audio(a) => audio.push(audio_row(a)),
            Track::Subtitle(s) => subtitles.push(subtitle_row(s)),
            Track::Attachment(a) => other.push(TrackRow {
                name: a
                    .filename
                    .clone()
                    .unwrap_or_else(|| "attachment".to_owned()),
                meta: [Some(format!("#{}", a.index)), a.mimetype.clone()]
                    .into_iter()
                    .flatten()
                    .collect(),
                ..TrackRow::default()
            }),
            Track::Other { index, codec_type } => other.push(TrackRow {
                name: codec_type.clone(),
                meta: vec![format!("#{index}"), "unsupported".to_owned()],
                ..TrackRow::default()
            }),
        }
    }

    // always in this order; a track never moves between sections
    let sections: [(&str, Vec<TrackRow<'a>>, Pick); 4] = [
        ("video", video, |t| t.video),
        ("audio", audio, |t| t.audio),
        ("subtitles", subtitles, |t| t.subtitle),
        ("other", other, |t| t.text_dim),
    ];
    let sections = sections
        .into_iter()
        .filter(|(_, rows, _)| !rows.is_empty())
        .map(|(name, rows, color)| section(name, rows, color));

    scrollable(column(sections).spacing(14).width(Fill))
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .height(Fill)
        .into()
}

fn section<'a, M: 'a>(name: &str, rows: Vec<TrackRow<'a>>, color: Pick) -> Element<'a, M> {
    let heading = text(format!("{} · {}", name.to_uppercase(), rows.len()))
        .size(theme::text::SMALL)
        .font(theme::font::UI_SEMIBOLD)
        .style(theme::text::color(color));

    column![heading, column(rows.into_iter().map(track_row)).spacing(3)]
        .spacing(6)
        .into()
}

/// What a row shows, gathered per track kind and laid out by [`track_row`]
#[derive(Default)]
struct TrackRow<'a> {
    /// The track's title, or a stand-in built from its format
    name: String,
    /// Capability chips like "HDR10", "Atmos", "Dolby Vision P8.1"
    chips: Vec<(String, Pick)>,
    /// `None` for tracks that have no language at all (attachments)
    language: Option<&'a str>,
    flags: Vec<(&'static str, bool)>,
    /// `#id` and the facts not already in the name, one mono line
    meta: Vec<String>,
    warnings: Vec<String>,
}

fn video_row(v: &VideoTrack) -> TrackRow<'_> {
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

    let mut row = common_row(&v.common, head, tail);
    row.chips.extend(hdr_chip(v));

    if v.bitstream.as_ref().is_some_and(|b| b.interlaced) {
        row.flags.push(("interlaced", false));
    }

    if v.attached_pic {
        row.flags.push(("cover", false));
    }

    row.warnings = v.mismatches().iter().map(ToString::to_string).collect();
    row
}

fn audio_row(a: &AudioTrack) -> TrackRow<'_> {
    let layout = layout(a);
    let mut head = vec![audio_format(a).to_owned()];
    head.extend(layout.as_deref().map(short_layout));
    let mut tail = Vec::new();
    tail.extend(a.sample_rate.map(format_khz));

    if let SpatialAudio::Atmos { objects: Some(n) } = a.spatial {
        tail.push(format!("{n} objects"));
    }
    tail.extend(a.common.bit_rate.map(format_bitrate));

    let mut row = common_row(&a.common, head, tail);
    match a.spatial {
        SpatialAudio::None => {}
        SpatialAudio::Atmos { .. } => row.chips.push(("Atmos".to_owned(), |t| t.audio)),
        SpatialAudio::DtsX => row.chips.push(("DTS:X".to_owned(), |t| t.audio)),
    }

    row
}

fn subtitle_row(s: &SubtitleTrack) -> TrackRow<'_> {
    let head = vec![codec_label(&s.common.codec).to_owned()];
    let mut tail = Vec::new();
    tail.extend(match s.kind {
        SubtitleKind::Text => Some("text".to_owned()),
        SubtitleKind::Bitmap => Some("bitmap".to_owned()),
        SubtitleKind::Unknown => None,
    });
    tail.extend(s.common.bit_rate.map(format_bitrate));

    let mut row = common_row(&s.common, head, tail);
    if s.hearing_impaired {
        row.flags.push(("sdh", false));
    }

    row
}

/// The parts every track kind shares. `head` is what a title would
/// replace ("TrueHD 7.1"); it moves to the metadata line, as the raw
/// codec name, when the track has a title of its own
fn common_row(c: &TrackCommon, head: Vec<String>, tail: Vec<String>) -> TrackRow<'_> {
    let mut meta = vec![format!("#{}", c.index)];
    let name = match &c.title {
        Some(title) => {
            meta.push(c.codec.clone());
            meta.extend(head.into_iter().skip(1));
            title.clone()
        }
        None => head.join(" · "),
    };
    meta.extend(tail);

    let language = c
        .language_ietf
        .as_deref()
        .or(c.language.as_deref())
        .unwrap_or("und");

    let flags = [("default", c.default), ("forced", c.forced)]
        .into_iter()
        .filter(|(_, set)| *set)
        .collect();

    TrackRow {
        name,
        language: Some(language),
        flags,
        meta,
        ..TrackRow::default()
    }
}

fn track_row<'a, M: 'a>(r: TrackRow<'a>) -> Element<'a, M> {
    let name = text(r.name)
        .font(theme::font::UI_MEDIUM)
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
    let details = column![title_line, mono(r.meta.join(" · ")).style(theme::text::dim)]
        .spacing(2)
        .width(Fill);

    let mut line = row![details].spacing(10).align_y(Center);
    if let Some(language) = r.language {
        line = line.push(
            container(mono(language.to_owned()))
                .padding([3, 8])
                .style(theme::container::outline),
        );
    }

    if !r.flags.is_empty() {
        line = line.push(
            row(r.flags.into_iter().map(|(flag, set)| {
                container(text(flag).size(theme::text::SMALL))
                    .padding([2, 7])
                    .style(theme::container::pill(set))
                    .into()
            }))
            .spacing(4),
        );
    }

    let card = container(line)
        .width(Fill)
        .padding(9)
        .style(theme::container::card);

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

    column([card.into()].into_iter().chain(warnings))
        .spacing(3)
        .into()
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
