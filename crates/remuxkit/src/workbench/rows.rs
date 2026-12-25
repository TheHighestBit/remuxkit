use std::path::Path;

use iced::widget::text::LineHeight;
use iced::widget::{
    Button, ComboBox, Id, TextInput, button, column, combo_box, container, mouse_area, row, space,
    text, text_input,
};
use iced::{Center, Color, Fill, Font, Padding, Right};
use remuxkit_core::languages::tag_for;
use remuxkit_core::probe::display::{format_bitrate, format_fps, format_khz, format_size};
use remuxkit_core::probe::{
    AudioTrack, ContainerInfo, SpatialAudio, SubtitleKind, SubtitleTrack, TrackCommon, TrackKind,
    VideoTrack,
};
use remuxkit_core::spec::{
    AudioEncode, Edit, ExtractRef, TrackFlag, TrackRef, TrackSelection, VideoEncode,
    derived_baseline, kbps_label, quality_label,
};

use super::keys::CursorRow;
use super::labels::{
    audio_format, channels_label, codec_label, extended_surround_chip, hdr_chips, layout,
    short_layout, spatial_tip,
};
use super::languages::Entry;
use super::row_press::{RowPress, RowState};
use crate::focus::Area;
use crate::theme::{self, Element, Section, Theme};
use crate::widgets::{self, Chip, chip, hinted, lead, mono, tipped};

/// The drag grip's gutter
pub const HANDLE: f32 = 18.0;
/// The ⓘ that opens a track's details, before its id
pub const INFO: f32 = 16.0;
/// Wide enough for a derived track of an extra, `#A0.1`
pub const OUT: f32 = 46.0;
/// The least FORMAT gets while the table shows it
pub(super) const FORMAT_LEAST: f32 = 200.0;
pub const SIZE: f32 = 112.0;
/// What SIZE keeps clear on its right, so the right-aligned sizes stand
/// apart from LANG
pub const SIZE_INSET: f32 = 14.0;
/// The picker's menu is exactly as wide as its box,
/// so it must be wide enough to read every lang tag in full
pub(super) const LANG: f32 = 150.0;
/// The least width of LANG, for a tag like `zh-Hant`
const LANG_NARROW: f32 = 100.0;
pub const FLAGS: f32 = 96.0;
/// Wide enough for a strip's `Choose…`, which stands in this column
pub const EXTRACT: f32 = 70.0;
/// The gear that opens a track's PROCESSING
pub const OP: f32 = 26.0;
/// The × of a borrowed row or a derived row, past every column. Every
/// row and strip keeps the slot while one row has it
pub const CLOSE: f32 = 22.0;
pub const GAP: f32 = 10.0;
/// Around a row's cells. A row of the small controls comes to 40 high
pub const ROW_PAD: Padding = Padding {
    top: 10.0,
    right: 18.0,
    bottom: 10.0,
    left: 18.0,
};
/// A group row's height without its hairline. It is the same with and
/// without the row's buttons
pub(super) const GROUP_HEIGHT: f32 = 36.0;
/// Where NAME, the only flexible column, starts
pub const NAME_X: f32 = ROW_PAD.left + HANDLE + GAP + INFO + GAP + OUT + GAP;
/// Around a strip's line under a row. The line starts where the names do,
/// past the strip's rule
pub const STRIP_PADDING: Padding = Padding {
    top: 6.0,
    right: ROW_PAD.right,
    bottom: 6.0,
    left: NAME_X - widgets::STRIP_RULE,
};
/// The edit-coloured rule at a borrowed row's left edge
const BORROWED_RULE: f32 = 2.0;
/// The language box's padding above and below its tag
const LANG_PAD_Y: f32 = 2.0;
/// The least NAME gets before FORMAT and SIZE make way for it
const NAME_MIN: f32 = 200.0;
/// A full row's columns other than NAME, FORMAT and CLOSE, with the gaps
/// between all of them and the row's padding
const ROW_FIXED: f32 = HANDLE
    + INFO
    + OUT
    + SIZE
    + LANG
    + FLAGS
    + EXTRACT
    + OP
    + 9.0 * GAP
    + ROW_PAD.left
    + ROW_PAD.right;
/// Below this workbench width, FORMAT and SIZE are dropped whole. It is
/// every other column of a full row, with its gaps, and NAME's least
const COMPACT_BELOW: f32 = ROW_FIXED + CLOSE + GAP + FORMAT_LEAST + NAME_MIN;
/// Below this workbench width, the group rows' buttons take their short
/// labels. The long ones of CHAPTERS fit beside its heading from here
const SHORT_LABELS_BELOW: f32 = 820.0;
/// Around the pencil and the ↺ in a row's NAME
const NAME_GLYPH_PADDING: [u16; 2] = [1, 2];
/// Around a chip in a row's NAME
pub(super) const NAME_CHIP_PADDING: [u16; 2] = [1, 6];

/// The columns that come and go, and FORMAT's width. Every row of the
/// table shows the same ones, so the columns line up
#[derive(Debug, Clone, Copy)]
pub struct OptionalColumns {
    /// FORMAT and SIZE are dropped in a narrow pane
    pub compact: bool,
    /// The group rows' buttons have no room for their long labels
    pub(super) short_labels: bool,
    /// A row can be taken away, so every row keeps the slot of its ×
    pub close: bool,
    pub format: f32,
    pub lang: f32,
}

/// How wide the widest cells of NAME and FORMAT are, whole
#[derive(Debug, Clone, Copy, Default)]
pub struct Widest {
    pub name: f32,
    pub format: f32,
}

impl OptionalColumns {
    /// FORMAT takes what the widest NAME leaves of the room the two share,
    /// up to the width of its own widest value. It never takes less than
    /// [`FORMAT_LEAST`]. Without `widest`, it takes that least
    pub fn new(pane: f32, close: bool, widest: Option<Widest>) -> OptionalColumns {
        let format = match widest {
            Some(widest) => {
                let close = if close { CLOSE + GAP } else { 0.0 };
                let room = pane - ROW_FIXED - close;
                (room - widest.name).min(widest.format).max(FORMAT_LEAST)
            }
            None => FORMAT_LEAST,
        };

        OptionalColumns {
            compact: is_compact(pane),
            short_labels: pane < SHORT_LABELS_BELOW,
            close,
            format,
            lang: LANG,
        }
    }

    /// The columns of the table of many files. The names of its rows stand
    /// beside what tells the rows apart, so in a narrow pane LANG makes
    /// room for them
    pub fn of_many(self) -> OptionalColumns {
        OptionalColumns {
            lang: if self.compact { LANG_NARROW } else { LANG },
            ..self
        }
    }
}

pub(super) fn is_compact(pane: f32) -> bool {
    pane < COMPACT_BELOW
}

/// What a row shows, gathered per track kind and laid out by [`track_row`]
#[derive(Default)]
pub struct TrackRow<'a> {
    /// `None` for what a job cannot select (unsupported streams)
    pub id: Option<TrackRef>,
    /// The class, for the colour of what crosses a file boundary
    pub kind: Option<TrackKind>,
    pub kept: bool,
    /// The track's title as the spec leaves it
    pub title: Option<String>,
    /// The title `↺` restores while the spec renames the track. It is the
    /// title the `Keep` edit keeps
    pub reset: Option<String>,
    /// The facts of the stream's format: its codec, its geometry, its rate
    pub facts: Vec<String>,
    pub size: Option<u64>,
    /// Capability chips like "HDR10" and "Atmos"
    pub chips: Vec<Chip>,
    /// A borrowed track's file, behind its `#A0`
    pub source: Option<&'a Path>,
    /// The track a derived track is made of, behind its `#1.1`
    pub derived_from: Option<TrackRef>,
    /// The extraction can write the track, so the row offers the pill
    pub extractable: bool,
    /// The file the track goes to while the pill is set
    pub extract: Option<&'a Path>,
    /// The files the track's RPUs and HDR10+ metadata go to while the
    /// pills in its PROCESSING sections are set
    pub hdr_metadata_extracts: Vec<(ExtractRef, &'a Path)>,
    /// A transform applies to the track, so the row offers the gear
    pub transformable: bool,
    /// An intent is set on the track
    pub transformed: bool,
    /// `None` for tracks that have no language at all
    pub language: Option<&'a str>,
    /// Every flag's effective state, in [`TrackFlag::ALL`] order
    pub flags: Vec<(TrackFlag, bool)>,
    pub warnings: Vec<String>,
    /// The table's keys act on this row
    pub cursor: bool,
    /// The row's ⓘ opens what the probe knows of its track. A derived
    /// track has no probe of its own
    pub details: bool,
    /// The row stands for a track in each of many files
    pub many: Option<InMany>,
}

/// What a row shows of its tracks in many files, beside what these have in
/// common
#[derive(Debug, Default)]
pub struct InMany {
    /// How many of the files it is in, where its number would be: `9/10`
    pub count: String,
    /// What the tracks are, for a table without FORMAT: `AC-3 5.1`
    pub called: String,
    /// The files show under the row
    pub open: bool,
    pub names_differ: bool,
    /// The flags that only some of the tracks have
    pub some_flags: Vec<TrackFlag>,
    /// Whether the tracks are extracted. `None` while only some are
    pub extracted: Option<bool>,
}

impl TrackRow<'_> {
    /// How wide NAME must be to show this row's name whole, as
    /// [`track_row`] draws it. The `· size` shows only in a compact table,
    /// which has no FORMAT to make room for
    pub fn name_width(&self) -> f32 {
        let editable = self.id.is_some() && self.kept;
        let glyph = |c: char| {
            let padding = f32::from(NAME_GLYPH_PADDING[1]);
            widgets::text_width(&c.to_string(), theme::font::ICON, theme::text::SMALL)
                + 2.0 * padding
        };
        let (label, font) = name_face(self.title.as_deref(), self.without_name(), self.kept);
        let widths = [widgets::text_width(label, font, theme::text::BODY)]
            .into_iter()
            .chain(editable.then(|| glyph(theme::icon::PENCIL)))
            .chain((editable && self.reset.is_some()).then(|| glyph(theme::icon::RESET)))
            .chain(self.chips.iter().map(|c| c.width(NAME_CHIP_PADDING)));

        widgets::lead_width(widths)
    }

    /// What stands for the name while there is none to show
    fn without_name(&self) -> &'static str {
        match &self.many {
            Some(many) if many.names_differ => "names differ",
            _ => UNNAMED,
        }
    }

    /// What FORMAT shows: `HEVC · 3840×2160 · 10-bit`
    pub fn format(&self) -> String {
        self.facts.join(" · ")
    }

    /// How wide FORMAT must be to show this row's format whole. The pixel
    /// over keeps the last glyph from the cell's clip
    pub fn format_width(&self) -> f32 {
        widgets::mono_width(&self.format()).ceil() + 1.0
    }
}

/// The row of the video track `v`. With an `encode`, FORMAT shows what the
/// encode makes of the track, such as `HEVC · 3840×1608 · crf 18`
pub(super) fn video_row<'a>(
    v: &'a VideoTrack,
    container: &ContainerInfo,
    selection: Option<&'a TrackSelection>,
    encode: Option<&VideoEncode>,
) -> TrackRow<'a> {
    let facts = match encode {
        Some(encode) => {
            let (width, height) = v.shown_size();
            let (width, height) = encode.picture_size(width, height);
            vec![
                encode.codec.to_string(),
                format!("{width}×{height}"),
                quality_label(encode),
            ]
        }
        None => {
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

            facts
        }
    };

    let mut row = common_row(&v.common, &v.common, selection, facts);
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

    let mut row = common_row(&a.common, &a.common, selection, facts);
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

/// The row of a track derived from `a`. FORMAT shows what `encode` makes
/// of the track, such as `AC-3 · 5.1 · 640 kbps`. The name and the flags
/// start at the derived track's baseline. The baseline has no name and
/// has the default flag off
pub(super) fn derived_row<'a>(
    a: &'a AudioTrack,
    selection: Option<&'a TrackSelection>,
    encode: Option<AudioEncode>,
) -> TrackRow<'a> {
    let mut facts = Vec::new();
    if let Some(encode) = encode {
        facts.push(encode.codec.to_string());
        facts.extend(encode.encoded_channels(a.channels).map(channels_label));
        facts.extend(encode.bitrate_kbps.map(kbps_label));
    }

    common_row(&a.common, &derived_baseline(&a.common), selection, facts)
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

    common_row(&s.common, &s.common, selection, facts)
}

/// The parts every track kind shares. `c` is the probed track.
/// `kept_values` holds the values the selection's `Keep` edits keep. They
/// are the probed track's own, or the baseline of a derived track
fn common_row<'a>(
    c: &'a TrackCommon,
    kept_values: &TrackCommon,
    selection: Option<&'a TrackSelection>,
    facts: Vec<String>,
) -> TrackRow<'a> {
    let kept_title = || kept_values.title.clone().unwrap_or_default();
    let (title, reset) = match selection.map(|s| &s.name) {
        Some(Edit::Set(name)) => (Some(name.clone()), Some(kept_title())),
        Some(Edit::Clear) => (None, Some(kept_title())),
        Some(Edit::Keep) | None => (kept_values.title.clone(), None),
    };

    let language = selection
        .and_then(|s| s.language.as_deref())
        .or(c.language_ietf.as_deref())
        .or(c.language.as_deref().map(tag_for))
        .unwrap_or("und");

    let flags = TrackFlag::ALL
        .into_iter()
        .map(|flag| {
            let kept = flag.of(kept_values);
            (flag, selection.and_then(|s| s.flag(flag)).unwrap_or(kept))
        })
        .collect();

    TrackRow {
        title,
        reset,
        facts,
        language: Some(language),
        flags,
        ..TrackRow::default()
    }
}

/// One track. Pressing the row flips keep/exclude. A derived row flips
/// only while it is extracted. `state` is what is open of the row
pub fn track_row<'a>(
    r: TrackRow<'a>,
    state: RowState<'a>,
    columns: OptionalColumns,
) -> Element<'a, RowPress> {
    let compact = columns.compact;
    let format = r.format();
    let without_name = r.without_name();
    let TrackRow {
        id,
        kind,
        kept,
        title,
        reset,
        facts: _,
        size,
        chips,
        source,
        derived_from,
        extractable,
        extract,
        hdr_metadata_extracts,
        transformable,
        transformed,
        language,
        flags,
        warnings,
        cursor,
        details,
        many,
    } = r;
    let borrowed = id.is_some_and(|r| r.source != 0);
    // a borrowed row and a derived row leave through their ×
    let removable = borrowed || derived_from.is_some();
    // a derived track is made of its encode alone, so it is excluded only
    // while an extraction carries it
    let toggles = derived_from.is_none() || extract.is_some();
    let editable = id.filter(|_| kept);

    // full-strength ink means a value exists; dim means the row is off
    let ink: fn(&Theme) -> text::Style = if kept {
        theme::text::soft
    } else {
        theme::text::faint
    };

    let fact_ink: fn(&Theme) -> text::Style = if kept {
        theme::text::dim
    } else {
        theme::text::faint
    };

    let out: fn(&Theme) -> Color = if kept { |t| t.accent } else { |t| t.text_faint };
    let shown = match (&many, editable) {
        (Some(many), _) => many.count.clone(),
        (None, Some(id)) => format!("#{id}"),
        (None, None) => "#·".to_owned(),
    };
    let fits = (OUT / widgets::mono_width(&shown)).min(1.0);
    let out = mono(shown)
        .size((theme::text::MONO * fits).floor())
        .style(theme::text::color(out))
        .width(OUT)
        .center();
    let out_tip = match (&many, derived_from) {
        (Some(_), _) => Some("How many of the files have the track".to_owned()),
        (None, Some(from)) => Some(format!("from #{from}")),
        (None, None) => source.map(|p| p.display().to_string()),
    };
    let out = tipped(out.into(), out_tip);

    let name: Element<'_, RowPress> = match state.name_field.filter(|_| editable.is_some()) {
        Some(field) => {
            let typed = title.as_deref().unwrap_or("");
            let input = name_field(typed, without_name, RowPress::Name, RowPress::NameDone);

            match &state.stops {
                Some(stops) => stops.focus.field(Area::Workbench, field, input),
                None => input.id(field).into(),
            }
        }
        None => {
            let pencil = editable.map(|_| name_glyph(theme::icon::PENCIL, RowPress::EditName));
            let undo = editable.and(reset).map(|original| {
                let undo = name_glyph(theme::icon::RESET, RowPress::Reset(original));
                match many {
                    Some(_) => hinted(undo, "Put the tracks back as the files have them"),
                    None => undo,
                }
            });
            let called = many.as_ref().filter(|_| compact);
            let called = called.map(|many| many.called.clone());
            // without a name, what the tracks are says more than `unnamed`
            let (without_name, called) = match (&title, called) {
                (None, Some(called)) => (called, None),
                (_, called) => (without_name.to_owned(), called),
            };
            let called = called.map(|called| mono(called).style(fact_ink));
            let size = size
                .filter(|_| compact && !kept && id.is_some())
                .map(|bytes| mono(format!("· {}", format_size(bytes))).style(theme::text::faint));

            let mut chips = chips.into_iter().map(|c| chip(c, NAME_CHIP_PADDING));
            let called = called.map(Into::into);
            // the videos of many files are told apart by what they are of
            // HDR, so that stays where the codec has no room
            let by_hdr = many.is_some() && kind == Some(TrackKind::Video);
            let first = by_hdr.then(|| chips.next()).flatten();

            lead(name_text(title.as_deref(), &without_name, kept))
                .extend(pencil)
                .extend(undo)
                .extend(first)
                .spare(
                    (called.into_iter())
                        .chain(chips)
                        .chain(size.map(Into::into)),
                )
                .into()
        }
    };

    let info = match &many {
        Some(many) if many.open => Some((theme::icon::CHEVRON, "Hide the files")),
        Some(_) => Some((theme::icon::CHEVRON_RIGHT, "Show the files")),
        None => id
            .filter(|_| details)
            .map(|_| (theme::icon::INFO, "Details")),
    };
    let info: Element<'_, RowPress> = match info {
        Some((glyph, hint)) => hinted(
            widgets::glyph_button(glyph)
                .padding(0)
                .on_press(RowPress::Details),
            hint,
        ),
        None => space().into(),
    };

    let mut line = row![
        space().width(HANDLE),
        container(info).center_x(INFO),
        out,
        name
    ]
    .spacing(GAP)
    .align_y(Center);
    if !compact {
        line = line
            .push(format_cell(format, fact_ink, columns.format))
            .push(size_cell(size, ink));
    }

    let lang: Element<'_, RowPress> = match (editable, language) {
        // the tag is the box's selection, which shows while the box is not
        // focused: the typed text lives in the state every row shares, so
        // a closed box must never display it
        (Some(_), Some(language)) => {
            let picker = language_box(state.languages, language, RowPress::Language)
                .on_input(RowPress::LanguageTyped)
                .on_open(RowPress::LanguageOpened)
                .on_close(RowPress::LanguageClosed);

            match state.stops {
                Some(stops) => (stops.focus).search(Area::Workbench, stops.language, picker),
                None => widgets::press_when(state.language_open, picker),
            }
        }
        // where the box shows its tag
        (None, Some(language)) => container(mono(language.to_owned()).style(ink))
            .padding([0, 8])
            .into(),
        (_, None) => space().into(),
    };
    line = line.push(container(lang).width(columns.lang));

    // the four rarer flags open on a second line
    let is_rare_flag = |flag: &TrackFlag| {
        !matches!(
            flag,
            TrackFlag::Default | TrackFlag::Forced | TrackFlag::HearingImpaired
        )
    };
    let mut more = None;
    if editable.is_some() {
        let lit = flags.iter().any(|(f, set)| *set && is_rare_flag(f));
        let of_some =
            |flag: TrackFlag| (many.as_ref()).is_some_and(|many| many.some_flags.contains(&flag));
        let lit = lit || flags.iter().any(|(f, _)| is_rare_flag(f) && of_some(*f));
        let state_of = |flag, set| (!of_some(flag)).then_some(set);
        line = line.push(container(flag_field(&flags, lit, state_of)).width(FLAGS));

        if state.flags_open {
            let pills = flags
                .iter()
                .filter(|(f, _)| is_rare_flag(f))
                .map(|&(flag, set)| {
                    flag_pill(flag)
                        .on_press(RowPress::Flag(flag))
                        .style(theme::button::pill_of_many(state_of(flag, set)))
                        .into()
                });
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
    let extracted = match &many {
        Some(many) => many.extracted,
        None => Some(extract.is_some()),
    };
    let pill: Element<'_, RowPress> = match (id.filter(|_| extractable), extracted) {
        (Some(_), Some(set)) => extract_pill(Section::Tracks(kind), set, RowPress::Extract),
        (Some(_), None) => widgets::small_button("Extract")
            .on_press(RowPress::Extract)
            .style(theme::button::pill_of_some)
            .into(),
        (None, _) => space().into(),
    };
    line = line.push(extract_cell(pill));
    let gear = id.filter(|_| transformable).map(|_| {
        hinted(
            widgets::glyph_square(theme::icon::SETTINGS)
                .on_press(RowPress::Processing)
                .style(theme::button::gear(state.in_pane, transformed)),
            "Processing",
        )
    });
    line = line.push(op_cell(gear));

    // past every column, so the width of nothing else can hide it
    match id.filter(|_| removable) {
        Some(_) => line = line.push(widgets::close().width(CLOSE).on_press(RowPress::Remove)),
        None if columns.close => line = line.push(space().width(CLOSE)),
        None => {}
    }

    let strips = extract
        .map(|path| {
            let choose = id.map(ExtractRef::Track).map(RowPress::ChooseExtract);
            extract_strip(path, choose, columns)
        })
        .into_iter()
        .chain((hdr_metadata_extracts.into_iter()).map(|(subject, path)| {
            extract_strip(path, Some(RowPress::ChooseExtract(subject)), columns)
        }))
        .chain(warnings.into_iter().map(|w| row_strip(w, |t| t.warning)))
        .collect();

    let row = table_row(
        column([line.into()].into_iter().chain(more.map(Into::into)))
            .spacing(8)
            .into(),
        id.filter(|_| toggles).map(|_| RowPress::Toggle),
        kept,
        borrowed,
        state.lit,
        id.map(|id| (CursorRow::Track(id).id(), cursor)),
        strips,
    );

    // the row and its block on the output map light up together
    match id {
        Some(_) => mouse_area(row)
            .on_enter(RowPress::Hover(true))
            .on_exit(RowPress::Hover(false))
            .into(),
        None => row,
    }
}

/// Formats the row's body and wraps it in a button if `on_press` is set.
/// `lit` raises the row as a hover does. `cursor` holds the row's id and
/// whether the table's cursor is on the row. The keys scroll the row into
/// view by the id. The cursor rings the row
pub(super) fn table_row<'a, M: Clone + 'a>(
    cells: Element<'a, M>,
    on_press: Option<M>,
    kept: bool,
    borrowed: bool,
    lit: bool,
    cursor: Option<(Id, bool)>,
    strips: Vec<Element<'a, M>>,
) -> Element<'a, M> {
    let (id, ringed) = cursor.map_or((None, false), |(id, ringed)| (Some(id), ringed));
    let body: Element<'_, M> = if borrowed {
        // the rule takes its width out of the padding, so the cells stay
        // on the table's columns
        let padding = Padding {
            left: ROW_PAD.left - BORROWED_RULE,
            ..ROW_PAD
        };
        row![
            container(space())
                .width(BORROWED_RULE)
                .height(Fill)
                .style(theme::container::rule(|t| t.accent_alt)),
            container(cells).width(Fill).padding(padding)
        ]
        .into()
    } else {
        container(cells).width(Fill).padding(ROW_PAD).into()
    };
    let card: Element<'_, M> = match on_press {
        Some(message) => button(body)
            .on_press(message)
            .width(Fill)
            .padding(0)
            .style(theme::button::track_row(kept, borrowed, lit, ringed))
            .into(),
        None => container(body)
            .width(Fill)
            .style(theme::container::table_row(lit, ringed))
            .into(),
    };
    // the grip of a sortable row stands by its first block, so the id
    // goes on the card alone
    let card = match id {
        Some(id) => container(card).id(id).into(),
        None => card,
    };

    column(
        [card]
            .into_iter()
            .chain(strips)
            .flat_map(|e| [e, widgets::hairline(|t| t.border_subtle)]),
    )
    .into()
}

/// The name in the row's ink, by whether the row is kept or not. A name
/// longer than its cell ends in an ellipsis, and shows whole on hover
pub(super) fn name_text<'a, M: 'a>(
    title: Option<&str>,
    without: &str,
    kept: bool,
) -> Element<'a, M> {
    let (label, font) = name_face(title, without, kept);
    let ink: fn(&Theme) -> Color = match (title, kept) {
        (Some(_), true) => |t| t.text,
        (None, true) => |t| t.text_dim,
        (_, false) => |t| t.text_faint,
    };

    widgets::cut_text(
        label.to_owned(),
        font,
        theme::text::BODY,
        theme::text::color(ink),
    )
}

/// What a track without a name shows for it
pub(super) const UNNAMED: &str = "unnamed";

/// What a name shows, and in which font. `without` stands for none
fn name_face<'a>(title: Option<&'a str>, without: &'a str, kept: bool) -> (&'a str, Font) {
    match title {
        Some(name) if kept => (name, theme::font::UI_MEDIUM),
        Some(name) => (name, theme::font::UI),
        None => (without, theme::font::UI_ITALIC),
    }
}

/// The FORMAT cell, `width` wide: the mono line cut with an ellipsis where
/// the column ends, the whole of it on hover
pub fn format_cell<'a, M: 'a>(
    format: String,
    ink: fn(&Theme) -> text::Style,
    width: f32,
) -> Element<'a, M> {
    let (shown, tip) = match widgets::cut_mono(&format, width, theme::text::MONO) {
        Some(cut) => (cut, Some(format)),
        None => (format, None),
    };

    tipped(
        container(mono(shown).style(ink))
            .width(width)
            .clip(true)
            .into(),
        tip,
    )
}

/// The SIZE cell: the size right-aligned, so the units line up down the
/// column. `None` is a dash
pub fn size_cell<'a, M: 'a>(size: Option<u64>, ink: fn(&Theme) -> text::Style) -> Element<'a, M> {
    container(mono(size.map_or("—".to_owned(), format_size)).style(ink))
        .width(SIZE)
        .padding(Padding::ZERO.right(SIZE_INSET))
        .align_x(Right)
        .into()
}

/// The EXTRACT cell, with its pill or `Choose…` in the middle
pub fn extract_cell<'a, M: 'a>(content: impl Into<Element<'a, M>>) -> Element<'a, M> {
    container(content).center_x(EXTRACT).into()
}

/// The OP cell, with its gear in the middle
pub(super) fn op_cell<'a, M: 'a>(gear: Option<Element<'a, M>>) -> Element<'a, M> {
    match gear {
        Some(gear) => container(gear).center_x(OP).into(),
        None => space().width(OP).into(),
    }
}

/// A warning under a row, its text in line with the names
pub(super) fn row_strip<'a, M: 'a>(line: String, color: fn(&Theme) -> Color) -> Element<'a, M> {
    let line = widgets::strip_text(line).style(theme::text::color(color));

    widgets::strip_with(line.into(), color, STRIP_PADDING)
}

/// The field a name is typed in, in its row. It shows `without` while it is
/// empty. Enter sends `done`
pub(super) fn name_field<'a, M: Clone + 'a>(
    name: &str,
    without: &'static str,
    on_input: impl Fn(String) -> M + 'a,
    done: M,
) -> TextInput<'a, M, Theme> {
    text_input(without, name)
        .on_input(on_input)
        .on_submit(done)
        .font(theme::font::UI_MEDIUM)
        .size(theme::text::BODY)
        .padding([2, 8])
}

/// A glyph's button after a name: its `✎` or its `↺`
pub(super) fn name_glyph<'a, M: Clone + 'a>(glyph: char, on_press: M) -> Element<'a, M> {
    button(theme::icon::glyph(glyph).size(theme::text::SMALL))
        .on_press(on_press)
        .padding(NAME_GLYPH_PADDING)
        .style(theme::button::ghost)
        .into()
}

/// `D | F | S  ⋯`: the three main flags, then the rest. `state_of` tells
/// whether a flag is set, and `None` for one that only some tracks have
fn flag_field<'a>(
    flags: &[(TrackFlag, bool)],
    lit: bool,
    state_of: impl Fn(TrackFlag, bool) -> Option<bool>,
) -> Element<'a, RowPress> {
    let slot = |flag: TrackFlag, letter: &'static str| {
        let set = flags.iter().any(|(f, set)| *f == flag && *set);
        let slot = button(mono(letter.to_owned()).width(Fill).height(Fill).center())
            .on_press(RowPress::Flag(flag))
            .width(theme::CONTROL_HEIGHT)
            .height(theme::CONTROL_HEIGHT)
            .padding(0)
            .style(theme::button::pill_of_many(state_of(flag, set)));
        hinted(slot, flag_label(flag))
    };
    let more = button(theme::icon::glyph(theme::icon::MORE).size(theme::text::SMALL))
        .on_press(RowPress::Flags)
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

/// The extract toggle of a row, in its section's colour
pub fn extract_pill<'a, M: Clone + 'a>(section: Section, set: bool, message: M) -> Element<'a, M> {
    widgets::small_button("Extract")
        .on_press(message)
        .style(theme::button::extract(section, set))
        .into()
}

/// Where the row's extracted file goes, and `choose`, which picks another
/// path. It keeps the row's columns past EXTRACT
pub(super) fn extract_strip<'a, M: Clone + 'a>(
    path: &Path,
    choose: Option<M>,
    columns: OptionalColumns,
) -> Element<'a, M> {
    let line = widgets::strip_text(format!("→ {}", path.display()))
        .style(theme::text::soft)
        .width(Fill);
    let choose: Element<'_, M> = match choose {
        Some(choose) => widgets::small_button("Choose…")
            .on_press(choose)
            .style(theme::button::secondary)
            .into(),
        None => space().into(),
    };
    // Choose… stands in the pill's column, so the two line up
    let mut content = row![line, extract_cell(choose), op_cell(None)]
        .spacing(GAP)
        .align_y(Center);
    if columns.close {
        content = content.push(space().width(CLOSE));
    }

    widgets::strip_with(content.into(), |t| t.text_dim, STRIP_PADDING)
}

/// The box of a track's language, which shows `language` while it is closed
pub fn language_box<'a, M: Clone + 'a>(
    picker: &'a combo_box::State<Entry>,
    language: &str,
    on_pick: impl Fn(Entry) -> M + 'static,
) -> ComboBox<'a, Entry, M, Theme> {
    combo_box(picker, language, Some(&Entry::bare(language)), on_pick)
        .width(LANG)
        .size(theme::text::MONO)
        .font(theme::font::MONO)
        // the small controls' height, with the menu's entries as tall
        .line_height(LineHeight::Absolute(
            (theme::CONTROL_HEIGHT - 2.0 * LANG_PAD_Y).into(),
        ))
        .padding([LANG_PAD_Y, 7.0])
        .icon(text_input::Icon {
            font: theme::font::ICON,
            code_point: theme::icon::CHEVRON,
            size: Some(9.into()),
            spacing: 6.0,
            side: text_input::Side::Right,
        })
        .menu_style(theme::menu::default)
}

/// The button of a flag with its name in full
pub fn flag_pill<'a, M: Clone + 'a>(flag: TrackFlag) -> Button<'a, M, Theme> {
    widgets::small_button(flag_label(flag))
}

/// The flags as the pills say them
fn flag_label(flag: TrackFlag) -> &'static str {
    match flag {
        TrackFlag::Default => "Default",
        TrackFlag::Forced => "Forced",
        TrackFlag::HearingImpaired => "SDH",
        TrackFlag::VisualImpaired => "Visual impaired",
        TrackFlag::Commentary => "Commentary",
        TrackFlag::Original => "Original",
        TrackFlag::TextDescriptions => "Text descriptions",
    }
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::spec::{AudioCodec, PictureCrop};
    use remuxkit_core::testing::{audio, hdr10, x265_encode};

    use super::*;

    #[test]
    fn an_encoded_video_row_shows_what_its_encode_makes() {
        let Track::Video(mut source) = hdr10(0) else {
            unreachable!()
        };
        (source.width, source.height) = (3840, 2160);
        let container = ContainerInfo::default();
        let letterbox = PictureCrop {
            left: 0,
            right: 0,
            top: 276,
            bottom: 276,
        };
        let encode = VideoEncode {
            crop: Some(letterbox),
            ..x265_encode()
        };

        let encoded = video_row(&source, &container, None, Some(&encode));
        assert_eq!(encoded.format(), "HEVC · 3840×1608 · crf 18");
        let kept = video_row(&source, &container, None, None);
        assert!(kept.format().starts_with("HEVC · 3840×2160"));
    }

    #[test]
    fn a_derived_row_shows_what_its_encode_makes_and_starts_at_its_baseline() {
        let Track::Audio(mut source) = audio(1) else {
            unreachable!()
        };
        source.common.title = Some("Main".to_owned());
        source.common.default = true;
        source.channels = Some(8);
        let encode = AudioEncode {
            codec: AudioCodec::Ac3,
            bitrate_kbps: Some(640),
            downmix: None,
        };

        let row = derived_row(&source, None, Some(encode));
        assert_eq!(row.format(), "AC-3 · 5.1 · 640 kbps");
        assert_eq!(row.title, None);
        assert!(row.flags.contains(&(TrackFlag::Default, false)));

        let flac = AudioEncode {
            codec: AudioCodec::Flac,
            bitrate_kbps: None,
            downmix: None,
        };
        assert_eq!(
            derived_row(&source, None, Some(flac)).format(),
            "FLAC · 7.1"
        );
        assert!(
            audio_row(&source, None)
                .flags
                .contains(&(TrackFlag::Default, true))
        );
    }
}
