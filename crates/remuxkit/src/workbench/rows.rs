use std::path::Path;

use iced::widget::text::Wrapping;
use iced::widget::{Id, button, column, combo_box, container, row, space, text, text_input};
use iced::{Center, Color, Fill, Padding, Right};
use remuxkit_core::languages::tag_for;
use remuxkit_core::probe::display::{format_bitrate, format_fps, format_khz, format_size};
use remuxkit_core::probe::{
    AudioTrack, ContainerInfo, SpatialAudio, SubtitleKind, SubtitleTrack, TrackCommon, TrackKind,
    VideoTrack,
};
use remuxkit_core::spec::{Edit, ExtractRef, TrackFlag, TrackRef, TrackSelection};

use super::labels::{
    audio_format, codec_label, extended_surround_chip, hdr_chips, layout, short_layout, spatial_tip,
};
use super::languages::Entry;
use super::{Message, Scope, State};
use crate::theme::{self, Element, Theme};
use crate::widgets::{self, Chip, chip, lead, mono, tipped};

/// The drag grip's gutter
pub(super) const HANDLE: f32 = 18.0;
pub(super) const OUT: f32 = 34.0;
pub(super) const FORMAT: f32 = 200.0;
pub(super) const SIZE: f32 = 112.0;
/// The picker's menu is exactly as wide as its box,
/// so it must be wide enough to read every lang tag in full
pub(super) const LANG: f32 = 150.0;
pub(super) const FLAGS: f32 = 96.0;
pub(super) const EXTRACT: f32 = 64.0;
/// The gear that opens a track's PROCESSING
pub(super) const OP: f32 = 26.0;
/// A borrowed row's ×, past every column; its strips keep the slot
pub(super) const CLOSE: f32 = 22.0;
pub(super) const GAP: f32 = 10.0;
pub(super) const ROW_PAD: Padding = Padding {
    top: 9.0,
    right: 18.0,
    bottom: 9.0,
    left: 18.0,
};
/// Where NAME, the only flexible column, starts
pub(super) const NAME_X: f32 = ROW_PAD.left + HANDLE + GAP + OUT + GAP;
/// The mono glyphs that fit FORMAT: its width over the 0.6 em advance at MONO
const FORMAT_CHARS: usize = 27;
/// Below this workbench width, FORMAT and SIZE are dropped whole
const COMPACT_BELOW: f32 = 900.0;

pub(super) fn is_compact(pane: f32) -> bool {
    pane < COMPACT_BELOW
}

/// What a row shows, gathered per track kind and laid out by [`track_row`]
#[derive(Default)]
pub(super) struct TrackRow<'a> {
    /// `None` for what mkvmerge cannot select (unsupported streams)
    pub(super) id: Option<TrackRef>,
    /// The class, for the colour of what crosses a file boundary
    pub(super) kind: Option<TrackKind>,
    pub(super) kept: bool,
    /// The track's title as the spec leaves it
    pub(super) title: Option<String>,
    /// The source's title while the spec renames the track: what `↺` restores
    pub(super) reset: Option<String>,
    /// The format of the stream: codec · geometry · rate
    pub(super) format: String,
    pub(super) size: Option<u64>,
    /// Capability chips like "HDR10" and "Atmos"
    pub(super) chips: Vec<Chip>,
    /// A borrowed track's file, behind its `#A0`
    pub(super) source: Option<&'a Path>,
    /// mkvextract can write the track, so the row offers the pill
    pub(super) extractable: bool,
    /// The file the track goes to while the pill is set
    pub(super) extract: Option<&'a Path>,
    /// The files the track's RPUs and HDR10+ metadata go to while the
    /// pills in its PROCESSING sections are set
    pub(super) hdr_metadata_extracts: Vec<(ExtractRef, &'a Path)>,
    /// A transform applies to the track, so the row offers the gear
    pub(super) transformable: bool,
    /// An intent is set on the track
    pub(super) transformed: bool,
    /// `None` for tracks that have no language at all
    pub(super) language: Option<&'a str>,
    /// Every flag's effective state, in [`TrackFlag::ALL`] order
    pub(super) flags: Vec<(TrackFlag, bool)>,
    pub(super) warnings: Vec<String>,
}

pub(super) fn video_row<'a>(
    v: &'a VideoTrack,
    container: &ContainerInfo,
    selection: Option<&'a TrackSelection>,
) -> TrackRow<'a> {
    let mut facts = vec![
        codec_label(&v.common.codec).to_owned(),
        format!("{}×{}", v.width, v.height),
    ];
    facts.extend(v.bit_depth.map(|d| format!("{d}-bit")));
    facts.extend(v.frame_rate.map(|r| format!("{} fps", format_fps(r))));
    facts.extend(v.common.bit_rate.map(format_bitrate));
    if v.bitstream.as_ref().is_some_and(|b| b.interlaced) {
        facts.push("interlaced".to_owned());
    }

    let mut row = common_row(&v.common, selection, facts);
    row.chips.extend(hdr_chips(v));
    row.warnings = v
        .mismatches(container)
        .iter()
        .map(ToString::to_string)
        .collect();
    row
}

pub(super) fn audio_row<'a>(
    a: &'a AudioTrack,
    selection: Option<&'a TrackSelection>,
) -> TrackRow<'a> {
    let mut facts = vec![audio_format(a).to_owned()];
    facts.extend(layout(a).as_deref().map(short_layout));
    facts.extend(a.bit_depth.map(|d| format!("{d}-bit")));
    facts.extend(a.sample_rate.map(format_khz));
    facts.extend(a.common.bit_rate.map(format_bitrate));

    let mut row = common_row(&a.common, selection, facts);
    match a.spatial {
        SpatialAudio::None => {}
        SpatialAudio::Atmos { .. } => row
            .chips
            .push(Chip::new("Atmos", |t| t.audio).tip(spatial_tip(a))),
        SpatialAudio::DtsX => row.chips.push(Chip::new("DTS:X", |t| t.audio)),
    }
    row.chips.extend(extended_surround_chip(a));

    row
}

pub(super) fn subtitle_row<'a>(
    s: &'a SubtitleTrack,
    selection: Option<&'a TrackSelection>,
) -> TrackRow<'a> {
    let codec = codec_label(&s.common.codec);
    let mut facts = vec![codec.to_owned()];
    if codec == s.common.codec {
        facts.extend(match s.kind {
            SubtitleKind::Text => Some("text".to_owned()),
            SubtitleKind::Bitmap => Some("bitmap".to_owned()),
            SubtitleKind::Unknown => None,
        });
    }
    facts.extend(s.common.bit_rate.map(format_bitrate));

    common_row(&s.common, selection, facts)
}

/// The parts every track kind shares
fn common_row<'a>(
    c: &'a TrackCommon,
    selection: Option<&'a TrackSelection>,
    facts: Vec<String>,
) -> TrackRow<'a> {
    let source = || c.title.clone().unwrap_or_default();
    let (title, reset) = match selection.map(|s| &s.name) {
        Some(Edit::Set(name)) => (Some(name.clone()), Some(source())),
        Some(Edit::Clear) => (None, Some(source())),
        Some(Edit::Keep) | None => (c.title.clone(), None),
    };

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
        title,
        reset,
        format: facts.join(" · "),
        language: Some(language),
        flags,
        ..TrackRow::default()
    }
}

/// One track. Pressing the row flips keep/exclude
pub(super) fn track_row<'a>(
    r: TrackRow<'a>,
    state: &'a State,
    compact: bool,
) -> Element<'a, Message> {
    let TrackRow {
        id,
        kind,
        kept,
        title,
        reset,
        format,
        size,
        chips,
        source,
        extractable,
        extract,
        hdr_metadata_extracts,
        transformable,
        transformed,
        language,
        flags,
        warnings,
    } = r;
    let borrowed = id.is_some_and(|r| r.source != 0);
    let editable = id.filter(|_| kept);

    // full-strength ink means a value exists; dim means the row is off
    let ink: fn(&Theme) -> text::Style = if kept {
        theme::text::soft
    } else {
        theme::text::faint
    };

    let derived: fn(&Theme) -> text::Style = if kept {
        theme::text::dim
    } else {
        theme::text::faint
    };

    let out: fn(&Theme) -> Color = if kept { |t| t.accent } else { |t| t.text_faint };
    let out = mono(match editable {
        Some(id) => format!("#{id}"),
        None => "#·".to_owned(),
    })
    .style(theme::text::color(out))
    .width(OUT)
    .center();
    let out = tipped(out.into(), source.map(|p| p.display().to_string()));

    let name: Element<'_, Message> = match editable {
        Some(id) if state.naming == Some(id) => {
            text_input("unnamed", title.as_deref().unwrap_or(""))
                .id(name_id(id))
                .on_input(move |name| Message::Name(id, name))
                .on_submit(Message::NameDone)
                .font(theme::font::UI_MEDIUM)
                .size(theme::text::BODY)
                .padding([2, 8])
                .into()
        }
        _ => {
            let pencil = editable.map(|id| {
                button(theme::icon::glyph(theme::icon::PENCIL).size(theme::text::SMALL))
                    .on_press(Message::EditName(id))
                    .padding([1, 2])
                    .style(theme::button::ghost)
            });
            let undo = editable.zip(reset).map(|(id, original)| {
                button(theme::icon::glyph(theme::icon::RESET).size(theme::text::SMALL))
                    .on_press_with(move || Message::Name(id, original.clone()))
                    .padding([1, 2])
                    .style(theme::button::ghost)
            });
            let size = size
                .filter(|_| compact && !kept && id.is_some())
                .map(|bytes| mono(format!("· {}", format_size(bytes))).style(theme::text::faint));

            lead(name_text(title.as_deref(), kept))
                .extend(pencil.map(Into::into))
                .extend(undo.map(Into::into))
                .extend(chips.into_iter().map(|c| chip(c, [1, 6])))
                .extend(size.map(Into::into))
                .into()
        }
    };

    let mut line = row![space().width(HANDLE), out, name]
        .spacing(GAP)
        .align_y(Center);
    if !compact {
        line = line
            .push(format_cell(format, derived))
            .push(container(mono(size.map_or("—".to_owned(), format_size)).style(ink)).width(SIZE));
    }

    let lang: Element<'_, Message> = match (editable, language) {
        // the tag is the box's selection, which shows while the box is not
        // focused: the typed text lives in the state every row shares, so
        // a closed box must never display it
        (Some(id), Some(language)) => combo_box(
            &state.language_picker,
            language,
            Some(&Entry::bare(language)),
            move |l| Message::Language(id, l),
        )
        .on_close(Message::LanguagePickerClosed)
        .width(LANG)
        .size(theme::text::MONO)
        .font(theme::font::MONO)
        .padding([3, 7])
        .icon(text_input::Icon {
            font: theme::font::ICON,
            code_point: theme::icon::CHEVRON,
            size: Some(9.into()),
            spacing: 6.0,
            side: text_input::Side::Right,
        })
        .menu_style(theme::menu::default)
        .into(),
        (None, Some(language)) => container(mono(language.to_owned()).style(ink))
            .padding([4, 8])
            .into(),
        (_, None) => space().into(),
    };
    line = line.push(container(lang).width(LANG));

    // the four rarer flags open on a second line
    let is_rare_flag = |flag: &TrackFlag| {
        !matches!(
            flag,
            TrackFlag::Default | TrackFlag::Forced | TrackFlag::HearingImpaired
        )
    };
    let mut more = None;
    if let Some(id) = editable {
        let lit = flags.iter().any(|(f, set)| *set && is_rare_flag(f));
        line = line.push(container(flag_field(id, &flags, lit)).width(FLAGS));

        if state.flags_open == Some(id) {
            let pills = flags
                .iter()
                .filter(|(f, _)| is_rare_flag(f))
                .map(|&(flag, set)| flag_pill(id, flag, set));
            more = Some(
                container(row(pills).spacing(4).align_y(Center).wrap())
                    .width(Fill)
                    .align_x(Right),
            );
        }
    } else {
        line = line.push(space().width(FLAGS));
    }

    // extract is an operation of its own, in the last column,
    // regardless if the track is kept or not
    let pill: Element<'_, Message> = match id.filter(|_| extractable) {
        Some(id) => extract_pill(kind, extract.is_some(), Message::Extract(id)),
        None => space().into(),
    };
    line = line.push(container(pill).width(EXTRACT));
    let gear: Element<'_, Message> = match id.filter(|_| transformable) {
        Some(id) => tipped(
            button(theme::icon::glyph(theme::icon::SETTINGS).size(theme::text::SMALL))
                .on_press(Message::Processing(Some(Scope::Track(id))))
                .padding([1, 4])
                .style(theme::button::gear(
                    state.processing() == Some(Scope::Track(id)),
                    transformed,
                ))
                .into(),
            Some("processing".to_owned()),
        ),
        None => space().into(),
    };
    line = line.push(container(gear).width(OP));

    // past every column, so the width of nothing else can hide it
    if let Some(id) = id.filter(|_| borrowed) {
        line = line.push(widgets::close().width(CLOSE).on_press(Message::Remove(id)));
    }

    let strips = extract
        .map(|path| extract_strip(path, id.map(ExtractRef::Track), borrowed))
        .into_iter()
        .chain(
            (hdr_metadata_extracts.into_iter())
                .map(|(subject, path)| extract_strip(path, Some(subject), borrowed)),
        )
        .chain(
            warnings
                .into_iter()
                .map(|w| widgets::strip(w, |t| t.warning)),
        )
        .collect();

    table_row(
        column([line.into()].into_iter().chain(more.map(Into::into)))
            .spacing(8)
            .into(),
        id.map(Message::Toggle),
        kept,
        borrowed,
        strips,
    )
}

/// Formats the row's body and wraps it in a button if `on_press` is set
pub(super) fn table_row<'a>(
    cells: Element<'a, Message>,
    on_press: Option<Message>,
    kept: bool,
    borrowed: bool,
    strips: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    let body = container(cells).width(Fill).padding(ROW_PAD);
    let body: Element<'_, Message> = if borrowed {
        row![
            container(space())
                .width(2)
                .height(Fill)
                .style(theme::container::rule(|t| t.accent_alt)),
            body
        ]
        .into()
    } else {
        body.into()
    };
    let card: Element<'_, Message> = match on_press {
        Some(message) => button(body)
            .on_press(message)
            .width(Fill)
            .padding(0)
            .style(theme::button::track_row(kept, borrowed))
            .into(),
        None => body,
    };

    column(
        [card]
            .into_iter()
            .chain(strips)
            .flat_map(|e| [e, widgets::hairline(|t| t.border_subtle)]),
    )
    .into()
}

/// Styles the text according to whether the row is kept or not
pub(super) fn name_text<'a>(title: Option<&str>, kept: bool) -> text::Text<'a, Theme> {
    let (label, font) = match title {
        Some(name) if kept => (name.to_owned(), theme::font::UI_MEDIUM),
        Some(name) => (name.to_owned(), theme::font::UI),
        None => ("unnamed".to_owned(), theme::font::UI_ITALIC),
    };
    let ink: fn(&Theme) -> Color = match (title, kept) {
        (Some(_), true) => |t| t.text,
        (None, true) => |t| t.text_dim,
        (_, false) => |t| t.text_faint,
    };

    text(label)
        .size(theme::text::BODY)
        .font(font)
        .wrapping(Wrapping::None)
        .style(theme::text::color(ink))
}

/// The FORMAT cell: the mono line cut with an ellipsis where the column
/// ends, the whole of it on hover
pub(super) fn format_cell<'a>(
    format: String,
    ink: fn(&Theme) -> text::Style,
) -> Element<'a, Message> {
    let mut shown: String = format.chars().take(FORMAT_CHARS).collect();
    let cut = shown.len() < format.len();
    if cut {
        shown.pop();
        shown.push('…');
    }

    tipped(
        container(mono(shown).style(ink))
            .width(FORMAT)
            .clip(true)
            .into(),
        cut.then_some(format),
    )
}

/// The name input's id, so `✎` can focus it
pub(super) fn name_id(id: TrackRef) -> Id {
    Id::from(format!("name.{id}"))
}

/// `D | F | S  ⋯`: the three main flags, then the rest
fn flag_field<'a>(id: TrackRef, flags: &[(TrackFlag, bool)], lit: bool) -> Element<'a, Message> {
    let slot = |flag: TrackFlag, letter: &'static str| {
        let set = flags.iter().any(|(f, set)| *f == flag && *set);
        let slot = button(mono(letter.to_owned()).width(Fill).height(Fill).center())
            .on_press(Message::Flag(id, flag))
            .width(19)
            .height(18)
            .padding(0)
            .style(theme::button::pill(set));
        tipped(slot.into(), Some(flag_label(flag).to_owned()))
    };
    let more = button(theme::icon::glyph(theme::icon::MORE).size(theme::text::SMALL))
        .on_press(Message::Flags(id))
        .padding([0, 2])
        .style(theme::button::more(lit));

    row![
        slot(TrackFlag::Default, "D"),
        slot(TrackFlag::Forced, "F"),
        slot(TrackFlag::HearingImpaired, "S"),
        more
    ]
    .spacing(3)
    .align_y(Center)
    .into()
}

/// The row's extract toggle, in the class's colour
pub(super) fn extract_pill<'a>(
    kind: Option<TrackKind>,
    set: bool,
    message: Message,
) -> Element<'a, Message> {
    button(text("extract").size(theme::text::SMALL))
        .on_press(message)
        .padding([2, 7])
        .style(theme::button::extract(kind, set))
        .into()
}

/// Where the row's extracted file goes; `trailing` leaves the row's ×
/// its slot
pub(super) fn extract_strip<'a>(
    path: &Path,
    subject: Option<ExtractRef>,
    trailing: bool,
) -> Element<'a, Message> {
    let line = mono(format!("→ {}", path.display()))
        .size(theme::text::SMALL)
        .wrapping(Wrapping::WordOrGlyph)
        .style(theme::text::soft)
        .width(Fill);
    let choose: Element<'_, Message> = match subject {
        Some(subject) => button(text("Choose…").size(theme::text::SMALL))
            .on_press(Message::ChooseExtract(subject))
            .padding([2, 7])
            .style(theme::button::secondary)
            .into(),
        None => space().into(),
    };
    // Choose… stands in the pill's column, so the two line up
    let mut content = row![line, container(choose).width(EXTRACT), space().width(OP)]
        .spacing(GAP)
        .align_y(Center);
    if trailing {
        content = content.push(space().width(CLOSE));
    }
    let padding = Padding {
        top: 6.0,
        right: ROW_PAD.right,
        bottom: 6.0,
        left: 10.0,
    };

    widgets::strip_with(content.into(), |t| t.text_dim, padding)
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
        TrackFlag::HearingImpaired => "hearing impaired",
        TrackFlag::VisualImpaired => "visual impaired",
        TrackFlag::Commentary => "commentary",
        TrackFlag::Original => "original",
        TrackFlag::TextDescriptions => "text descriptions",
    }
}
