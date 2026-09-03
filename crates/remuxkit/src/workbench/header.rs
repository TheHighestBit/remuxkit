use iced::padding;
use iced::widget::{column, container, row, text_input};
use remuxkit_core::probe::display::{format_bitrate, format_duration, format_size};
use remuxkit_core::probe::{AudioTrack, MediaInfo, SpatialAudio, Track, VideoTrack};
use remuxkit_core::remux::{Edit, RemuxSpec};

use super::labels::{audio_format, codec_label, hdr_chip, layout, short_layout, spatial_tip};
use super::{Message, TEXT_INSET};
use crate::files::FileEntry;
use crate::theme::{self, Element};
use crate::widgets::{Chip, chip};

pub(super) fn header<'a>(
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
