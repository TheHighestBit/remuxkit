use std::path::Path;

use iced::widget::text::Wrapping;
use iced::widget::{button, column, combo_box, container, row, text, text_input};
use iced::{Center, Fill, Right, padding};
use remuxkit_core::languages::tag_for;
use remuxkit_core::probe::display::{format_bitrate, format_fps, format_khz};
use remuxkit_core::probe::{
    AudioTrack, SpatialAudio, SubtitleKind, SubtitleTrack, TrackCommon, VideoTrack,
};
use remuxkit_core::remux::{Edit, TrackFlag, TrackKind, TrackRef, TrackSelection};

use super::labels::{audio_format, codec_label, hdr_chip, layout, short_layout, spatial_tip};
use super::{Message, State, TEXT_INSET};
use crate::files::short_name;
use crate::theme::{self, Element, Theme};
use crate::widgets::{self, Chip, chip, mono};

/// The picker's list is exactly as wide as its box, so the box is as wide
/// as the longest entry (`es-419 · Spanish (LatAm)`) plus the chevron
const LANGUAGE_WIDTH: f32 = 180.0;
/// So we don't clobber more important information
const LANGUAGE_WIDTH_COMPACT: f32 = 120.0;

/// The inline flag pills wrap within this
const PILLS_MAX_WIDTH: f32 = 300.0;

/// What a row shows, gathered per track kind and laid out by [`track_row`]
#[derive(Default)]
pub(super) struct TrackRow<'a> {
    /// `None` for what mkvmerge cannot select (unsupported streams)
    pub(super) id: Option<TrackRef>,
    /// The class, for the colour of what crosses a file boundary
    pub(super) kind: Option<TrackKind>,
    /// 1-based position in the output while kept
    pub(super) out: Option<usize>,
    /// The track's title as the spec leaves it
    pub(super) title: Option<String>,
    /// What the row says instead while there is no title
    pub(super) stand_in: String,
    /// Capability chips like "HDR10", "Atmos", "DV P8.1"
    pub(super) chips: Vec<Chip>,
    /// The file a borrowed track comes from
    pub(super) source: Option<Chip>,
    /// mkvextract can write the track, so the row offers the pill
    pub(super) extractable: bool,
    /// The file the track goes to while the pill is set
    pub(super) extract: Option<&'a Path>,
    /// `None` for tracks that have no language at all
    pub(super) language: Option<&'a str>,
    /// Every flag's effective state, in [`TrackFlag::ALL`] order
    pub(super) flags: Vec<(TrackFlag, bool)>,
    /// Facts stated as outlined tags: interlaced for example
    pub(super) tags: Vec<&'static str>,
    /// The facts not already in the name, one mono line
    pub(super) meta: Vec<String>,
    pub(super) warnings: Vec<String>,
}

pub(super) fn video_row<'a>(
    v: &'a VideoTrack,
    selection: Option<&'a TrackSelection>,
) -> TrackRow<'a> {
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

pub(super) fn audio_row<'a>(
    a: &'a AudioTrack,
    selection: Option<&'a TrackSelection>,
) -> TrackRow<'a> {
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

pub(super) fn subtitle_row<'a>(
    s: &'a SubtitleTrack,
    selection: Option<&'a TrackSelection>,
) -> TrackRow<'a> {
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
pub(super) fn track_row<'a>(
    r: TrackRow<'a>,
    state: &'a State,
    compact: bool,
) -> Element<'a, Message> {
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

    // the chips say where a borrowed track comes from and where an
    // extracted one goes
    // TODO: pressing the extract chip opens the save dialog seeded with its path
    let extract = r.extract.map(|path| {
        Chip::new(short_name(path, 40), class_paint(r.kind)).tip(Some(path.display().to_string()))
    });
    let chips: Vec<Element<'_, Message>> = r
        .source
        .into_iter()
        .chain(extract)
        .map(|c| chip(c, [1, 6]))
        .collect();
    let meta: Option<Element<'_, Message>> = match (chips.is_empty(), r.meta.is_empty()) {
        (false, _) => Some(
            row(chips)
                .push(facts)
                .spacing(6)
                .align_y(Center)
                .wrap()
                .into(),
        ),
        (true, false) => Some(facts.into()),
        (true, true) => None,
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

    // extract is separate from the flags
    if let Some(id) = r.id.filter(|_| r.extractable) {
        line = line.push(
            button(text("extract").size(theme::text::SMALL))
                .on_press(Message::Extract(id))
                .padding([2, 7])
                .style(theme::button::extract(r.kind, r.extract.is_some())),
        );
    }

    if let Some(id) = r.id.filter(|_| borrowed) {
        line = line.push(widgets::close().on_press(Message::Remove(id)));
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

/// [`Theme::class_color`] as a chip takes it
fn class_paint(kind: Option<TrackKind>) -> fn(&Theme) -> iced::Color {
    match kind {
        Some(TrackKind::Video) => |t| t.video,
        Some(TrackKind::Audio) => |t| t.audio,
        Some(TrackKind::Subtitle) => |t| t.subtitle,
        None => |t| t.text_dim,
    }
}

/// A warning under the row it is about
pub(super) fn warning_strip<'a>(w: String) -> Element<'a, Message> {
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
