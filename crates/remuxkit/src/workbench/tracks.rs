use iced::widget::text::Wrapping;
use iced::widget::{Button, Id, Row, column, container, row, scrollable, space, text};
use iced::{Center, Fill, Padding, Right};
use remuxkit_core::estimate::encoded_size;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::{MediaInfo, Track, TrackKind};
use remuxkit_core::spec::{
    Encode, ExtractRef, Extraction, Intents, RemuxSpec, TrackRef, TrackSelection, offers,
};
use remuxkit_core::warnings::Warning;

use super::attachments::attachments_section;
use super::chapters::chapters_section;
use super::processing::{Scope, class_wide};
use super::rows::{
    CLOSE, EXTRACT, FLAGS, GAP, GROUP_HEIGHT, HANDLE, INFO, NAME_X, OP, OUT, OptionalColumns,
    ROW_PAD, SIZE, SIZE_INSET, STRIP_PADDING, TrackRow, Widest, audio_row, derived_row, op_cell,
    row_strip, subtitle_row, track_row, video_row,
};
use super::update::{extractable, probed_track};
use super::{Message, State, TRACKS, keys};
use crate::covers::Covers;
use crate::files::{self, Edits, Session};
use crate::theme::{self, Element, Section, Theme};
use crate::widgets;
use crate::widgets::sortable::sortable;

/// The main workbench tracks table
pub(super) fn tracks<'a>(
    context: &'a PlanContext,
    edits: &'a Edits,
    picks: &'a [files::Pick],
    warnings: &'a [Warning],
    state: &'a State,
    covers: &'a Covers,
    pane: f32,
) -> Element<'a, Message> {
    let sources: &'a [MediaInfo] = &context.sources;
    // a borrowed row, a derived row and an attached file leave by their ×
    let close = (edits.order.iter()).any(|r| r.source != 0 || r.is_derived())
        || edits.spec.attached_files().next().is_some();
    if sources.iter().all(|s| s.tracks.is_empty()) {
        return widgets::nothing_here(theme::icon::FILM, "No streams found", None);
    }

    let mut video = Rows::default();
    let mut audio = Rows::default();
    let mut subtitles = Rows::default();
    let mut other = Rows::default();
    // `r` is the row's ref, and `None` for a track a job cannot select
    let mut place = |r: Option<TrackRef>, track: &'a Track| {
        let mut row = row_of(r, track, sources, edits, warnings);
        row.cursor = state.cursor_shown
            && r.is_some_and(|r| state.cursor == Some(keys::CursorRow::Track(r)));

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
        if let Some(t) = probed_track(sources, *r) {
            place(Some(*r), t);
        }
    }

    for t in &sources[0].tracks {
        if TrackSelection::keeping(t).is_none() {
            place(None, t);
        }
    }

    // the track rows set how NAME and FORMAT share the room. The
    // attachments' rows follow them
    let widest = [&video, &audio, &subtitles, &other]
        .into_iter()
        .flat_map(Rows::iter)
        .fold(Widest::default(), |widest, row| Widest {
            name: widest.name.max(row.name_width()),
            format: widest.format.max(row.format_width()),
        });
    let columns = OptionalColumns::new(pane, close, Some(widest));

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
        .map(|(name, rows, kind)| {
            // a gear of its own when one edit can reach every kept track
            let gear = kind
                .filter(|&kind| class_wide(&edits.spec, sources, kind))
                .map(|kind| class_gear(kind, &edits.spec, state));
            let class = kind.map(|kind| (kind, class_counts(edits, sources, kind)));
            section(name, rows, class, gear, picks, warnings, state, columns)
        })
        .chain([
            chapters_section(
                &sources[0],
                &edits.spec,
                &context.chapter_files,
                warnings,
                state,
                columns,
            ),
            attachments_section(&sources[0], &edits.spec, warnings, covers, state, columns),
        ]);

    let list = scrollable(column(sections).width(Fill))
        .id(TRACKS)
        .direction(scrollable::Direction::Vertical(
            theme::scrollable::thin_scrollbar(),
        ))
        .height(Fill);

    column![column_labels("OUT", columns), list].into()
}

/// What the row of `track` shows in its own file. `None` when the file has
/// no such track
pub fn shown_track(track: TrackRef, session: &Session) -> Option<TrackRow<'_>> {
    let (context, edits) = (session.context(), session.edits());
    let probed = probed_track(&context.sources, track)?;
    let warnings = &session.plan().warnings;

    Some(row_of(
        Some(track),
        probed,
        &context.sources,
        edits,
        warnings,
    ))
}

/// What the row of a track shows. `r` is the row's ref, and `None` for a
/// track a job cannot select. For a derived row, `track` is the probed track
/// it is derived from
pub(super) fn row_of<'a>(
    r: Option<TrackRef>,
    track: &'a Track,
    sources: &'a [MediaInfo],
    edits: &'a Edits,
    warnings: &[Warning],
) -> TrackRow<'a> {
    let source = r.map_or(0, |r| r.source);
    // where the track sits in the output, if it is kept
    let kept = r.and_then(|r| edits.spec.tracks.iter().position(|t| t.track_ref() == r));
    let selection = match kept {
        Some(i) => Some(&edits.spec.tracks[i]),
        None => r.and_then(|r| edits.parked.iter().find(|t| t.track_ref() == r)),
    };
    let derived = r.filter(|r| r.is_derived());
    let intents = r.and_then(|r| edits.spec.transform(r));
    let audio_encode = derived.and(intents).and_then(Intents::audio_encode);
    let video_encode = intents.and_then(Intents::video_encode);

    let mut row = match (track, derived) {
        (Track::Audio(a), Some(_)) => derived_row(a, selection, audio_encode),
        (Track::Audio(a), None) => audio_row(a, selection),
        (Track::Video(v), _) => video_row(
            v,
            &sources[source].container,
            selection,
            video_encode.as_ref(),
        ),
        (Track::Subtitle(s), _) => subtitle_row(s, selection),
        (Track::Other { codec_type, .. }, _) => TrackRow {
            title: Some(codec_type.clone()),
            facts: vec!["unsupported".to_owned()],
            ..TrackRow::default()
        },
    };
    row.id = r;
    row.details = derived.is_none();
    row.derived_from = derived.map(TrackRef::base);
    row.kept = kept.is_some();
    row.size = output_bytes(track, r, &edits.spec, &sources[source]);
    if let Some(selection) = selection {
        let track = selection.track_ref();
        row.kind = Some(selection.kind);
        row.extractable = extractable(&edits.spec, sources, selection);
        row.transformable = !offers(track, &sources[source]).is_empty();
        row.transformed = edits.spec.transform(track).is_some();
        row.extract = edits
            .spec
            .extracts
            .iter()
            .find(|e| e.subject() == ExtractRef::Track(selection.track_ref()))
            .map(Extraction::path);
        row.hdr_metadata_extracts = (edits.spec.extracts.iter())
            .filter(|e| e.is_hdr_metadata() && e.subject().track() == Some(track))
            .map(|e| (e.subject(), e.path()))
            .collect();
    }
    if let Some(r) = r {
        let of_track = warnings.iter().filter(|w| w.track() == Some(r));
        row.warnings.extend(of_track.map(Warning::detail));
    }
    row.source = r
        .filter(|r| r.source != 0)
        .and_then(|r| edits.spec.source_path(r.source));

    row
}

/// How many bytes `track` takes in the output. `r` is its ref, and `None`
/// for a track a job cannot select. A derived track and an encoded
/// video track are as big as their encodes are estimated to be. `None`
/// when that is not known
pub(super) fn output_bytes(
    track: &Track,
    r: Option<TrackRef>,
    spec: &RemuxSpec,
    source: &MediaInfo,
) -> Option<u64> {
    let common = track.common()?;
    let intents = r.and_then(|r| spec.transform(r));
    if r.is_some_and(TrackRef::is_derived) {
        let encode = intents.and_then(Intents::audio_encode)?;
        encoded_size(&Encode::Audio(encode), common, source)
    } else if let Some(encode) = intents.and_then(Intents::video_encode) {
        encoded_size(&Encode::Video(encode), common, source)
    } else {
        source.track_size(common)
    }
}

/// The column labels, outside the scrollable so they never scroll away.
/// Each sits over its column's values as they are aligned. `out` is over
/// what stands before the names
pub fn column_labels<'a, M: 'a>(out: &'static str, columns: OptionalColumns) -> Element<'a, M> {
    let label = |s: &'static str| {
        text(s)
            .size(theme::text::MICRO)
            .wrapping(Wrapping::None)
            .style(theme::text::dim)
    };
    let mut line = row![
        space().width(HANDLE),
        space().width(INFO),
        label(out).width(OUT).center(),
        label("NAME").width(Fill),
    ]
    .spacing(GAP)
    .align_y(Center);

    if !columns.compact {
        line = line.push(label("FORMAT").width(columns.format)).push(
            container(label("SIZE"))
                .width(SIZE)
                .padding(Padding::ZERO.right(SIZE_INSET))
                .align_x(Right),
        );
    }

    line = line
        .push(label("LANG").width(columns.lang))
        .push(label("FLAGS").width(FLAGS))
        .push(label("EXTRACT").width(EXTRACT).center())
        .push(label("OP").width(OP).center());
    if columns.close {
        line = line.push(space().width(CLOSE));
    }

    column![
        widgets::hairline(|t| t.border),
        container(line)
            .width(Fill)
            .padding([7.0, ROW_PAD.right])
            .style(theme::container::rail),
        widgets::hairline(|t| t.border),
    ]
    .into()
}

/// A section's rows: the selectable tracks, keyed by id and sortable
#[derive(Default)]
struct Rows<'a> {
    keyed: Vec<(TrackRef, TrackRow<'a>)>,
    rest: Vec<TrackRow<'a>>,
}

impl<'a> Rows<'a> {
    fn is_empty(&self) -> bool {
        self.keyed.is_empty() && self.rest.is_empty()
    }

    fn iter(&self) -> impl Iterator<Item = &TrackRow<'a>> {
        (self.keyed.iter().map(|(_, row)| row)).chain(&self.rest)
    }
}

/// What a class's rows hold, for its group row's buttons and keys
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ClassCounts {
    /// The rows a job can select
    pub(super) selectable: usize,
    pub(super) kept: usize,
    /// The kept rows that can be excluded. A derived row is excluded only
    /// while it is extracted
    pub(super) excludable: usize,
    pub(super) extractable: usize,
    /// The rows that can be extracted and are not
    pub(super) clear: usize,
}

/// Counts the rows of the class `kind`
pub(super) fn class_counts(edits: &Edits, sources: &[MediaInfo], kind: TrackKind) -> ClassCounts {
    let spec = &edits.spec;
    let mut counts = ClassCounts::default();
    for &r in &edits.order {
        let kept = spec.tracks.iter().find(|t| t.track_ref() == r);
        let Some(selection) = kept.or_else(|| edits.parked.iter().find(|t| t.track_ref() == r))
        else {
            continue;
        };
        if selection.kind != kind {
            continue;
        }

        let extracted = (spec.extracts.iter()).any(|e| e.subject() == ExtractRef::Track(r));
        let extractable = extractable(spec, sources, selection);
        counts.selectable += 1;
        counts.kept += usize::from(kept.is_some());
        counts.excludable += usize::from(kept.is_some() && !(r.is_derived() && !extracted));
        counts.extractable += usize::from(extractable);
        counts.clear += usize::from(extractable && !extracted);
    }

    counts
}

/// A class of tracks under its group row. `class` brings the `+`, the
/// keep-all and exclude-all buttons and the picks for the classes a job
/// can select, with what the class's rows hold. `gear` is the class's
/// PROCESSING. Those of `warnings` that are about the class stand under its
/// group row
#[allow(clippy::too_many_arguments)]
fn section<'a>(
    name: &str,
    rows: Rows<'a>,
    class: Option<(TrackKind, ClassCounts)>,
    gear: Option<Element<'a, Message>>,
    picks: &'a [files::Pick],
    warnings: &[Warning],
    state: &'a State,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let kind = class.map(|(kind, _)| kind);
    let counts = class.map(|(_, counts)| counts).unwrap_or_default();
    let heading = section_heading(
        name,
        kept_count(
            counts.kept,
            counts.selectable,
            rows.keyed.len() + rows.rest.len(),
            columns,
        ),
        Section::Tracks(kind),
    );

    let mut body = column![match kind {
        Some(kind) => {
            let row = keys::CursorRow::Group(kind);
            let ringed = state.cursor_shown && state.cursor.as_ref() == Some(&row);
            let ClassCounts {
                selectable,
                kept,
                excludable,
                extractable,
                clear,
            } = counts;
            group_row(
                heading,
                Some(add_button(
                    Section::Tracks(Some(kind)),
                    Message::Add(kind),
                    "Add from another file",
                )),
                picks.iter().any(|p| p.kind == kind && p.failure.is_none()),
                // the extract pair only where a row can be extracted at all
                (selectable > 0).then(|| {
                    let actions = all_or_none(
                        (kept < selectable).then_some(Message::KeepAll(kind)),
                        (excludable > 0).then_some(Message::ExcludeAll(kind)),
                        columns,
                    );
                    extract_pair(
                        actions,
                        extractable > 0,
                        (clear > 0).then_some(Message::ExtractAll(kind)),
                        (clear < extractable).then_some(Message::ExtractNone(kind)),
                        columns,
                    )
                }),
                gear,
                columns,
                Some((row.id(), ringed)),
            )
        }
        None => group_row(heading, None, false, None, None, columns, None),
    }];
    let failed = picks
        .iter()
        .filter(|p| Some(p.kind) == kind)
        .filter_map(|p| p.failure.as_ref().map(|f| failed_pick(p, f)));
    body = body.extend(failed);
    body = body.extend(kind.into_iter().flat_map(|kind| {
        class_warnings(warnings, kind).map(|line| {
            let strip = row_strip(line, |t| t.warning);
            column![strip, widgets::hairline(|t| t.border_subtle)].into()
        })
    }));
    if !rows.keyed.is_empty() {
        body = body.push(
            sortable(
                rows.keyed
                    .into_iter()
                    .map(|(key, row)| (key, row_of_file(row, state, columns))),
                Message::Move,
            )
            .on_scroll(Message::Scroll)
            .handle(ROW_PAD.left + HANDLE),
        );
    }

    body.extend((rows.rest.into_iter()).map(|r| row_of_file(r, state, columns)))
        .into()
}

/// The row `r` of the open file. Its first chip, such as `DV P8.1` or
/// `Atmos`, shows in a narrow table too, where the name gives way to it. No
/// other column says what it does. Only one stays, since two would leave
/// the name no room
fn row_of_file<'a>(
    mut r: TrackRow<'a>,
    state: &'a State,
    columns: OptionalColumns,
) -> Element<'a, Message> {
    let track = r.id;
    if let Some(first) = r.chips.first_mut() {
        *first = first.clone().stay();
    }

    track_row(r, state.of_row(track), columns).map(move |press| match track {
        Some(track) => press.on(track),
        // the row of a track a job cannot select has no control
        None => Message::NotTaken,
    })
}

/// A section's heading row, in the table's grid: the class and count and
/// its `+` over NAME, then `Keep all` and `Exclude all` ending where
/// EXTRACT ends, and the class's gear in OP. The heading gives way to the
/// rest of a narrow row. `cursor` holds the row's id and whether the
/// table's cursor is on the row
#[allow(clippy::too_many_arguments)]
pub fn group_row<'a, M: 'a>(
    heading: Element<'a, M>,
    add: Option<Element<'a, M>>,
    probing: bool,
    actions: Option<Element<'a, M>>,
    gear: Option<Element<'a, M>>,
    columns: OptionalColumns,
    cursor: Option<(Id, bool)>,
) -> Element<'a, M> {
    let probing = probing.then(|| {
        let word = widgets::mono("probing…".to_owned())
            .size(theme::text::SMALL)
            .style(theme::text::dim);

        row![widgets::spinner(10.0, true), word]
            .spacing(6)
            .align_y(Center)
            .into()
    });
    let left = widgets::lead(heading).extend(add).extend(probing);

    let mut line = row![space().width(NAME_X - ROW_PAD.left - GAP), left]
        .spacing(GAP)
        .align_y(Center);
    if let Some(actions) = actions {
        line = line.push(actions).push(op_cell(gear));
        if columns.close {
            line = line.push(space().width(CLOSE));
        }
    }

    let (id, ringed) = cursor.map_or((None, false), |(id, ringed)| (Some(id), ringed));
    let mut card = container(line)
        .width(Fill)
        .height(GROUP_HEIGHT)
        .padding([0.0, ROW_PAD.right])
        .align_y(Center)
        .style(theme::container::group_row(ringed));
    if let Some(id) = id {
        card = card.id(id);
    }

    column![card, widgets::hairline(|t| t.border_subtle)].into()
}

/// A class's gear: the PROCESSING view for every kept track of it, lit
/// while each of them is transformed
fn class_gear<'a>(kind: TrackKind, spec: &RemuxSpec, state: &State) -> Element<'a, Message> {
    let scope = Scope::Class(kind);
    let transformed = (scope.tracks(spec).iter()).all(|&track| spec.transform(track).is_some());
    let open = state.processing() == Some(scope);

    gear_of_all(kind, Message::Processing(Some(scope)), open, transformed)
}

/// The gear of every kept track of `kind`. `open` says that its pane is
pub fn gear_of_all<'a, M: Clone + 'a>(
    kind: TrackKind,
    message: M,
    open: bool,
    transformed: bool,
) -> Element<'a, M> {
    let gear = widgets::glyph_square(theme::icon::SETTINGS)
        .on_press(message)
        .style(theme::button::gear(open, transformed));

    widgets::hinted(gear, format!("Processing for every kept {kind} track"))
}

/// A section header's `+`
pub fn add_button<'a, M: Clone + 'a>(
    section: Section,
    message: M,
    tip: &'static str,
) -> Element<'a, M> {
    let add = widgets::glyph_square(theme::icon::PLUS)
        .on_press(message)
        .style(theme::button::add(section));

    widgets::hinted(add, tip)
}

/// `n`, or `k of n kept` once a selectable row is excluded. It is `k of n`
/// in a table that gives its group rows short labels
pub fn kept_count(
    kept: usize,
    selectable: usize,
    total: usize,
    columns: OptionalColumns,
) -> String {
    let excluded = selectable > 0 && kept < selectable;
    match (excluded, columns.short_labels) {
        (false, _) => total.to_string(),
        (true, true) => format!("{kept} of {selectable}"),
        (true, false) => format!("{kept} of {selectable} kept"),
    }
}

pub fn section_heading<'a, M: 'a>(name: &str, count: String, section: Section) -> Element<'a, M> {
    widgets::cut_text(
        format!("{} · {count}", name.to_uppercase()),
        theme::font::UI_SEMIBOLD,
        theme::text::SMALL,
        theme::text::section(section),
    )
}

/// The header's keep-all and exclude-all buttons
pub fn all_or_none<'a, M: Clone + 'a>(
    keep_all: Option<M>,
    exclude_all: Option<M>,
    columns: OptionalColumns,
) -> Row<'a, M, Theme> {
    row![
        group_button("Keep all", "Keep", "Keep all", keep_all, columns),
        group_button(
            "Exclude all",
            "Exclude",
            "Exclude all",
            exclude_all,
            columns
        ),
    ]
    .spacing(6)
}

/// The extract-none and extract-all buttons after `actions`, when `shown`
pub fn extract_pair<'a, M: Clone + 'a>(
    actions: Row<'a, M, Theme>,
    shown: bool,
    all: Option<M>,
    none: Option<M>,
    columns: OptionalColumns,
) -> Element<'a, M> {
    if shown {
        actions
            .push(header_action("Extract none", none))
            .push(group_button(
                "Extract all",
                "Extract",
                "Extract all",
                all,
                columns,
            ))
            .into()
    } else {
        actions.into()
    }
}

/// A text button of a group row. It takes no press without a `message`
fn header_action<'a, M>(label: &'static str, message: Option<M>) -> Button<'a, M, Theme> {
    widgets::small_button(label)
        .on_press_maybe(message)
        .style(theme::button::secondary)
}

/// A [`header_action`] that reads `short` in a table without the room for
/// `label`, where a hint says `whole`
pub fn group_button<'a, M: Clone + 'a>(
    label: &'static str,
    short: &'static str,
    whole: &'static str,
    message: Option<M>,
    columns: OptionalColumns,
) -> Element<'a, M> {
    if columns.short_labels {
        widgets::hinted(header_action(short, message), whole)
    } else {
        header_action(label, message).into()
    }
}

/// What `warnings` say of the class `kind` and of no single track in it
fn class_warnings(warnings: &[Warning], kind: TrackKind) -> impl Iterator<Item = String> {
    (warnings.iter())
        .filter(move |warning| warning.class() == Some(kind))
        .map(Warning::detail)
}

/// A strip under the section's row for a pick that is not a source
fn failed_pick<'a>(pick: &'a files::Pick, failure: &'a files::PickFailure) -> Element<'a, Message> {
    let line = widgets::selectable(format!(
        "{}: {}",
        files::short_name(&pick.path, 40),
        failure.reason(pick.kind, &pick.path)
    ))
    .size(theme::text::SMALL)
    .wrapping(Wrapping::WordOrGlyph)
    .style(theme::text::danger)
    .width(Fill);
    let dismiss = widgets::close().on_press_with(|| Message::Dismiss(pick.kind, pick.path.clone()));
    let strip = widgets::strip_with(
        row![line, dismiss].spacing(8).align_y(Center).into(),
        |t| t.danger,
        STRIP_PADDING,
    );

    column![strip, widgets::hairline(|t| t.border_subtle)].into()
}

#[cfg(test)]
mod tests {
    use iced::advanced::layout::{self, Layout};
    use iced::advanced::widget::{Id, Operation, Tree};
    use iced::{Pixels, Rectangle, Renderer, Size};
    use remuxkit_core::probe::SpatialAudio;
    use remuxkit_core::testing::{audio, hdr10, info, plan_context, subtitle, video};
    use remuxkit_core::warnings::warnings;

    use super::*;

    /// The texts of the row of `track` in a workbench `pane` wide, with the
    /// width each is given
    fn texts(track: &Track, pane: f32) -> Vec<(String, f32)> {
        struct Texts(Vec<(String, f32)>);

        impl Operation for Texts {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }

            fn text(&mut self, _id: Option<&Id>, bounds: Rectangle, text: &str) {
                self.0.push((text.to_owned(), bounds.width));
            }
        }

        let row = match track {
            Track::Video(v) => video_row(v, &Default::default(), None, None),
            Track::Audio(a) => audio_row(a, None),
            _ => unreachable!("a video or an audio track"),
        };
        let row = TrackRow {
            id: Some(TrackRef::input(0)),
            kept: true,
            ..row
        };
        let widest = Widest {
            name: row.name_width(),
            format: row.format_width(),
        };
        let columns = OptionalColumns::new(pane, false, Some(widest));
        let state = State::default();
        let mut row = row_of_file(row, &state, columns);

        let size = Pixels(theme::text::BODY);
        let renderer = Renderer::Secondary(iced_tiny_skia::Renderer::new(theme::font::UI, size));
        let mut tree = Tree::new(&row);
        let limits = layout::Limits::new(Size::ZERO, Size::new(pane, 200.0));
        let node = (row.as_widget_mut()).layout(&mut tree, &renderer, &limits);
        let mut texts = Texts(Vec::new());
        (row.as_widget_mut()).operate(&mut tree, Layout::new(&node), &renderer, &mut texts);

        texts.0
    }

    /// 640 is the least the panes leave the workbench
    #[test]
    fn a_narrow_table_still_says_what_a_track_is_of_hdr_or_object_audio() {
        let name = "A name too long for the column of a narrow table";
        let sound = |spatial| {
            let mut track = audio(1);
            if let Track::Audio(a) = &mut track {
                a.common.title = Some(name.to_owned());
                a.spatial = spatial;
            }
            track
        };
        let atmos = SpatialAudio::Atmos {
            objects: Some(15),
            bed: Some("LFE".to_owned()),
        };
        let mut picture = hdr10(0);
        if let Track::Video(v) = &mut picture {
            v.common.title = Some(name.to_owned());
        }

        for (track, chip) in [
            (sound(atmos), "Atmos"),
            (sound(SpatialAudio::DtsX), "DTS:X"),
            (picture, "HDR10"),
        ] {
            for pane in [640.0, 900.0, 1100.0, 1600.0] {
                let texts = texts(&track, pane);
                let width = |of: &str| texts.iter().find(|(text, _)| text == of).map(|(_, w)| *w);
                assert!(width(chip).is_some_and(|w| w > 0.0), "{chip} at {pane}");
                assert!(width(name).is_some_and(|w| w > 0.0), "the name at {pane}");
            }
        }
    }

    /// The warning is about no track, so no row shows it. AUDIO does, and
    /// no other section
    #[test]
    fn audio_says_that_its_default_track_is_left_out() {
        let mut main = audio(1);
        if let Track::Audio(track) = &mut main {
            track.common.default = true;
        }
        let probe = info(vec![video(0), main, audio(2), subtitle(3)]);
        let context = plan_context(&probe);
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let said = |spec: &RemuxSpec, kind| -> Vec<String> {
            class_warnings(&warnings(spec, &context), kind).collect()
        };
        assert!(said(&spec, TrackKind::Audio).is_empty());

        spec.tracks.retain(|t| t.id != 1);
        assert_eq!(said(&spec, TrackKind::Audio), ["no default track"]);
        assert!(said(&spec, TrackKind::Video).is_empty());
        assert!(said(&spec, TrackKind::Subtitle).is_empty());

        spec.make_default(TrackRef::input(2)).unwrap();
        assert!(said(&spec, TrackKind::Audio).is_empty());
    }
}
