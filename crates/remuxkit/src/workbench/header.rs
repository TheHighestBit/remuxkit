use std::path::Path;

use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, container, row, text_input};
use iced::{Center, Fill, FillPortion, Right};
use remuxkit_core::probe::display::{
    format_bitrate, format_duration, format_size, resolution_class,
};
use remuxkit_core::probe::{AudioTrack, MediaInfo, SpatialAudio, Track};
use remuxkit_core::spec::{Edit, RemuxSpec};

use super::labels::{
    audio_format, codec_label, extended_surround_tip, hdr_chips, layout, short_layout, spatial_tip,
};
use super::{Message, TITLE_PADDING};
use crate::files::FileEntry;
use crate::focus::{Area, Focus};
use crate::theme::{self, Element};
use crate::widgets::{self, Chip, fact, selectable_mono};

/// The title box; the file name is the usual title and fits this
const TITLE_WIDTH: f32 = 480.0;

const TITLE: Id = Id::new("header.title");
const TITLE_RESET: Id = Id::new("header.title_reset");
const USE_FILE_NAME: Id = Id::new("header.use_file_name");

/// The title of the output of `spec`, whose input is read as `info`. Empty
/// for none
pub fn shown_title<'a>(info: &'a MediaInfo, spec: &'a RemuxSpec) -> &'a str {
    match &spec.title {
        Edit::Set(title) => title,
        Edit::Clear => "",
        Edit::Keep => info.container.title.as_deref().unwrap_or(""),
    }
}

/// The name of the file at `path` as its title
pub fn name_as_title(path: &Path) -> Option<String> {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
}

/// The container title with the source path beside it, then one line of
/// colour-coded facts. `locked` while a job runs
pub(super) fn header<'a>(
    file: &'a FileEntry,
    info: &'a MediaInfo,
    spec: &'a RemuxSpec,
    locked: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let source = info.container.title.as_deref();
    let title = shown_title(info, spec);
    let empty = title.is_empty();
    // an empty box is what says "untitled"
    let title = text_input("untitled", title)
        .on_input_maybe((!locked).then_some(Message::Title))
        .size(theme::text::TITLE)
        .font(if empty {
            theme::font::UI_ITALIC
        } else {
            theme::font::UI_SEMIBOLD
        })
        .padding(TITLE_PADDING)
        .style(theme::text_input::title(empty));
    // a locked title takes no typing, so the keys pass it by
    let title: Element<'_, Message> = match locked {
        true => title.into(),
        false => focus.field(Area::Workbench, TITLE, title),
    };

    let mut line = row![
        container(title)
            .width(FillPortion(2))
            .max_width(TITLE_WIDTH)
    ]
    .spacing(9)
    .align_y(Center);

    if !locked {
        if spec.title != Edit::Keep {
            let reset = button(theme::icon::glyph(theme::icon::RESET).size(theme::text::SMALL))
                .on_press_with(move || Message::Title(source.unwrap_or("").to_owned()))
                .padding([1, 2])
                .style(theme::button::ghost);
            line = line.push(focus.control(Area::Workbench, TITLE_RESET, reset));
        }

        if empty {
            let stem = name_as_title(&file.path);
            let has_stem = stem.is_some();
            let use_file_name = widgets::small_button("Use file name")
                .on_press_maybe(stem.map(Message::Title))
                .style(theme::button::secondary);
            line = line.push(focus.control_if(
                has_stem,
                Area::Workbench,
                USE_FILE_NAME,
                use_file_name,
            ));
        }
    }

    line = line.push(
        container(
            selectable_mono(file.path.display().to_string())
                .wrapping(Wrapping::WordOrGlyph)
                .style(theme::text::dim),
        )
        .width(FillPortion(3))
        .align_x(Right),
    );

    let facts = row(facts(info).into_iter().map(fact)).spacing(14).wrap();

    column![line, facts].spacing(9).width(Fill).into()
}

/// `4K HEVC 10-bit` · `DV P8.1` · `Atmos 7.1` · `3:08:36 · 31.9 GiB` ·
/// `1 warning` · `MP4 not read`
fn facts(info: &MediaInfo) -> Vec<Chip> {
    let mut facts = Vec::new();

    let mut warnings = 0;
    if let Some(v) = info.tracks.iter().find_map(|t| match t {
        Track::Video(v) => Some(v),
        _ => None,
    }) {
        let mut label = format!("{} {}", resolution_class(v), codec_label(&v.common.codec));
        if let Some(d) = v.bit_depth {
            label.push_str(&format!(" {d}-bit"));
        }

        facts.push(Chip::new(label, |t| t.video));
        facts.extend(hdr_chips(v));
        warnings = v.mismatches(&info.container).len();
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
            SpatialAudio::Atmos { .. } => "Atmos".to_owned(),
            SpatialAudio::DtsX => "DTS:X".to_owned(),
            SpatialAudio::None => match a.extended_surround {
                Some(extended) => format!("{} {extended}", audio_format(a)),
                None => audio_format(a).to_owned(),
            },
        };

        let label = match layout(a) {
            Some(l) => format!("{format} {}", short_layout(&l)),
            None => format,
        };

        let tip = spatial_tip(a).or_else(|| extended_surround_tip(a));
        facts.push(Chip::new(label, |t| t.audio).tip(tip));
    }

    let c = &info.container;
    let container: Vec<String> = [
        c.duration_secs.map(format_duration),
        c.size_bytes.map(format_size),
        c.bit_rate.map(format_bitrate),
    ]
    .into_iter()
    .flatten()
    .collect();

    if !container.is_empty() {
        facts.push(Chip::new(container.join(" · "), |t| t.text_dim));
    }

    match warnings {
        0 => {}
        1 => facts.push(Chip::new("1 warning", |t| t.warning)),
        n => facts.push(Chip::new(format!("{n} warnings"), |t| t.warning)),
    }

    // the reason is the file's, and no row shows it
    if let Some(note) = c.mp4_reader_note() {
        let label = if c.mp4_fragmented {
            "Fragmented MP4"
        } else {
            "MP4 not read"
        };
        facts.push(Chip::new(label, |t| t.warning).tip(Some(note)));
    }

    facts
}
