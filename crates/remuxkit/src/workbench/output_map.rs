use std::collections::HashMap;

use iced::widget::{button, column, container, mouse_area, responsive, row, space};
use iced::{Center, Fill};
use remuxkit_core::estimate::Estimate;
use remuxkit_core::probe::display::format_size;
use remuxkit_core::probe::{Attachment, MediaInfo, Track, TrackKind};
use remuxkit_core::spec::{
    Destination, Edit, Encode, ExtractRef, Extraction, Intents, RemuxSpec, TrackRef, TrackSelection,
};

use super::labels::{audio_format, codec_label};
use super::tracks::output_bytes;
use super::update::probed_track;
use super::{CursorRow, Message, State};
use crate::files::{Edits, file_name_from_path};
use crate::theme::button::Block as Look;
use crate::theme::{self, Element};
use crate::widgets::{mono, tipped};

/// The map's height, with its edges
const HEIGHT: f32 = 24.0;
/// The narrowest block, so the smallest track can still be pointed at
const MIN_WIDTH: f32 = 5.0;
/// A block whose size is not known at all
const UNKNOWN_WIDTH: f32 = 44.0;
/// Between two blocks of a part
const GAP: f32 = 1.0;
/// Between the output and what it sheds
const SHED_GAP: f32 = 10.0;
/// The column of the total at the right end. It fits
/// `≈ 31.9 GiB  saves ≈ 774.9 MiB`
const TOTAL_WIDTH: f32 = 210.0;
const TOTAL_GAP: f32 = 12.0;
/// The room a label keeps on either side inside its block
const LABEL_PAD: f32 = 6.0;
/// A mono glyph's advance at the label size
const ADVANCE: f32 = theme::font::MONO_ADVANCE * theme::text::MICRO;
/// The thickness of a block's top and bottom edges
const EDGE: f32 = 2.0;

/// The output file drawn to scale: a block per kept track in output
/// order, then a grey tail of what the output sheds. A press on a block
/// keeps or excludes its track as a press on its row does. The total and
/// what the remux saves stand at the right end
pub(super) fn output_map<'a>(
    sources: &'a [MediaInfo],
    edits: &'a Edits,
    estimate: &Estimate,
    state: &State,
    locked: bool,
) -> Element<'a, Message> {
    let map = FileMap::of(sources, edits, estimate, locked);
    // the cursor's block is ringed as its row is
    let cursor = match &state.cursor {
        Some(CursorRow::Track(track)) if state.cursor_shown => Some(*track),
        _ => None,
    };
    let total = match map.is_new_file {
        true => total(map.output, map.input),
        false => space().into(),
    };
    let pointed = |blocks: Vec<Block<Message>>| -> Vec<Block<Message>> {
        let blocks = blocks.into_iter().map(|block| match block.of {
            Of::Track(track) => Block {
                lit: state.hovered == Some(track),
                ringed: cursor == Some(track),
                on_hover: Some([true, false].map(|over| Message::Hover(track, over))),
                ..block
            },
            Of::Unsupported | Of::Attachments => block,
        });

        blocks.collect()
    };

    let bar = view(pointed(map.kept), pointed(map.shed), map.look, total);

    mouse_area(bar).on_exit(Message::PointerLeftMap).into()
}

/// The blocks `kept` and `shed` in a bar, with `total` at its right end
fn view<'a, M: Clone + 'a>(
    kept: Vec<Block<M>>,
    shed: Vec<Block<M>>,
    written: Look,
    total: Element<'a, M>,
) -> Element<'a, M> {
    let bar = responsive(move |size| bar(&kept, &shed, size.width, written));
    let bar = container(bar).width(Fill).height(HEIGHT);
    // the total hugs the bar's end in a column of its own, so a longer
    // total never moves the blocks
    row![bar, container(total).width(TOTAL_WIDTH)]
        .spacing(TOTAL_GAP)
        .align_y(Center)
        .into()
}

/// What the map shows of one file
pub struct FileMap {
    kept: Vec<Block<Message>>,
    shed: Vec<Block<Message>>,
    look: Look,
    is_new_file: bool,
    input: Option<u64>,
    /// Of an edit in place, which has no estimate, it is the input's. `None`
    /// while it is not known
    output: Option<Size>,
}

impl FileMap {
    pub fn of(sources: &[MediaInfo], edits: &Edits, estimate: &Estimate, locked: bool) -> FileMap {
        let spec = &edits.spec;
        let measures: Vec<HashMap<u64, Size>> = sources.iter().map(measures).collect();
        let block = |r: TrackRef| track_block(sources, &measures, edits, r, locked);
        let kept: Vec<Block<Message>> = (spec.tracks.iter())
            .filter_map(|s| block(s.track_ref()))
            .chain(attachments_block(&sources[0], spec, true, locked))
            .collect();
        let shed: Vec<Block<Message>> = (edits.order.iter())
            .filter(|r| !spec.tracks.iter().any(|s| s.track_ref() == **r))
            .filter_map(|r| block(*r))
            .chain(unsupported_blocks(&sources[0], &measures[0]))
            .chain(attachments_block(&sources[0], spec, false, locked))
            .collect();

        let is_new_file = matches!(spec.destination, Destination::NewFile { .. });
        let input = estimate.input_bytes;
        // where the estimate has no size, the map's own sizes stand in
        let output = match is_new_file {
            true => (estimate.output_bytes.map(Size::Known)).or_else(|| {
                let guessed = approximate(input?, &kept, &shed)?;

                Some(Size::Guessed(guessed))
            }),
            false => input.map(Size::Known),
        };

        FileMap {
            kept,
            shed,
            look: match spec.destination.writes_container() {
                true => Look::Written,
                false => Look::Unwritten,
            },
            is_new_file,
            input,
            output,
        }
    }
}

/// A row of the table of many files, as their map shows it
pub struct RowOfMany<M> {
    /// The place of a file among those of the map, and its track
    pub tracks: Vec<(usize, TrackRef)>,
    pub name: Option<String>,
    /// `AC-3 5.1`
    pub codec: String,
    pub lit: bool,
    pub ringed: bool,
    pub on_hover: [M; 2],
    pub on_press: Option<M>,
}

/// The outputs of `files` drawn to scale as those of one file, with a block
/// for each of `rows`. `keep` and `exclude` are the presses on the block of
/// the attachments
pub fn map_of_many<'a, M: Clone + 'a>(
    files: &[FileMap],
    rows: &[RowOfMany<M>],
    keep: Option<M>,
    exclude: Option<M>,
) -> Element<'a, M> {
    let kept = blocks_of_many(files, rows, |map| &map.kept, exclude);
    let shed = blocks_of_many(files, rows, |map| &map.shed, keep);

    let written = || files.iter().filter(|map| map.look == Look::Written);
    // the map also draws the files that are only extracted from, and no
    // output of theirs adds to a total
    let all_written = written().count() == files.len();
    let total = match all_written && files.iter().any(|map| map.is_new_file) {
        true => {
            let outputs = written().map(|map| map.output);
            let output = outputs.reduce(|one, other| Some(one?.and(other?)));

            total(output.flatten(), written().map(|map| map.input).sum())
        }
        false => space().into(),
    };
    let look = match written().next() {
        Some(_) => Look::Written,
        None => Look::Unwritten,
    };

    view(kept, shed, look, total)
}

/// Those `blocks` of `files` as one for each of `rows`, then one for what a
/// job cannot select and one for the attachments, whose press is
/// `attachments`
fn blocks_of_many<M: Clone>(
    files: &[FileMap],
    rows: &[RowOfMany<M>],
    blocks: fn(&FileMap) -> &[Block<Message>],
    attachments: Option<M>,
) -> Vec<Block<M>> {
    // a track that could be of several rows counts in the first of them
    let mut rows_of: HashMap<(usize, TrackRef), usize> = HashMap::new();
    for (at, row) in rows.iter().enumerate() {
        for track in &row.tracks {
            rows_of.entry(*track).or_insert(at);
        }
    }

    let mut of_rows: Vec<Vec<(usize, &Block<Message>)>> = vec![Vec::new(); rows.len()];
    let (mut unsupported, mut attached) = (Vec::new(), Vec::new());
    for (file, map) in files.iter().enumerate() {
        for block in blocks(map) {
            match block.of {
                Of::Track(track) => {
                    if let Some(row) = rows_of.get(&(file, track)) {
                        of_rows[*row].push((file, block));
                    }
                }
                Of::Unsupported => unsupported.push((file, block)),
                Of::Attachments => attached.push((file, block)),
            }
        }
    }
    let of_rows = rows.iter().zip(of_rows).filter_map(|(row, blocks)| {
        let merged = merged(&blocks, files.len(), row.name.as_deref(), &row.codec)?;

        Some(Block {
            lit: row.lit,
            ringed: row.ringed,
            on_hover: Some(row.on_hover.clone()),
            on_press: row.on_press.clone(),
            ..merged
        })
    });
    let attached = merged(&attached, files.len(), None, "attachments");
    let attached = attached.map(|block| Block {
        on_press: attachments,
        ..block
    });

    of_rows
        .chain(merged(&unsupported, files.len(), None, "unsupported"))
        .chain(attached)
        .collect()
}

/// One block for `blocks`, each with the place of its file among `of` files.
/// `None` for no block
fn merged<M>(
    blocks: &[(usize, &Block<Message>)],
    of: usize,
    name: Option<&str>,
    codec: &str,
) -> Option<Block<M>> {
    let (_, first) = blocks.first()?;
    let sizes = blocks.iter().map(|(_, block)| block.size);
    let size = sizes.reduce(Size::and)?;
    let rooms = blocks.iter().filter_map(|(_, block)| block.room);
    let mut in_files: Vec<usize> = blocks.iter().map(|(file, _)| *file).collect();
    in_files.dedup();

    let count = format!("{}/{of}", in_files.len());
    let label = size.label();
    let tip = [Some(count.as_str()), name, Some(codec), Some(&label)];
    let tip: Vec<&str> = tip.into_iter().flatten().collect();

    Some(Block {
        of: first.of,
        kind: first.kind,
        room: rooms.reduce(|one, other| one + other),
        size,
        added: false,
        tip: tip.join(" · "),
        labels: vec![
            format!("{count} {codec} · {label}"),
            format!("{count} · {label}"),
            count,
        ],
        extracted: blocks.iter().any(|(_, block)| block.extracted),
        lit: false,
        ringed: false,
        on_hover: None,
        on_press: None,
    })
}

/// Where the map will be while the probe is out, so the table below it
/// does not move once it comes
pub(super) fn placeholder<'a>() -> Element<'a, Message> {
    row![
        container(space())
            .width(Fill)
            .height(HEIGHT)
            .style(theme::container::map_placeholder),
        space().width(TOTAL_WIDTH),
    ]
    .spacing(TOTAL_GAP)
    .into()
}

/// What the map knows of a block's bytes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Size {
    /// As the table's SIZE column has it
    Known(u64),
    /// The map's own guess. Its label is marked with `≈`
    Guessed(u64),
    /// What an encode makes, whose size is not known
    Encoded,
    Unknown,
}

impl Size {
    fn bytes(self) -> Option<u64> {
        match self {
            Size::Known(bytes) | Size::Guessed(bytes) => Some(bytes),
            Size::Encoded | Size::Unknown => None,
        }
    }

    fn label(self) -> String {
        match self {
            Size::Known(bytes) => format_size(bytes),
            Size::Guessed(bytes) => format!("≈ {}", format_size(bytes)),
            Size::Encoded | Size::Unknown => "?".to_owned(),
        }
    }

    /// The two together, which are known only where both are
    fn and(self, other: Size) -> Size {
        match (self, other) {
            (Size::Known(one), Size::Known(other)) => Size::Known(one + other),
            (Size::Encoded, _) | (_, Size::Encoded) => Size::Encoded,
            (one, other) => match (one.bytes(), other.bytes()) {
                (Some(one), Some(other)) => Size::Guessed(one + other),
                _ => Size::Unknown,
            },
        }
    }
}

/// What a block stands for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Of {
    Track(TrackRef),
    /// A track that a job cannot select
    Unsupported,
    Attachments,
}

/// One track's share of the map, or the attachments'
#[derive(Debug, Clone)]
struct Block<M> {
    of: Of,
    kind: Option<TrackKind>,
    /// What the block's width stands for. `None` draws it at
    /// [`UNKNOWN_WIDTH`]
    room: Option<u64>,
    size: Size,
    /// The bytes are not the input's: the track is borrowed or derived
    added: bool,
    /// The block's label, longest first. The first that fits is shown
    labels: Vec<String>,
    /// What a hover shows
    tip: String,
    /// The track is also written to a file of its own
    extracted: bool,
    /// Its row is hovered
    lit: bool,
    /// The table's cursor is on its row
    ringed: bool,
    /// What the pointer sends as it comes over the block and as it leaves
    on_hover: Option<[M; 2]>,
    on_press: Option<M>,
}

impl<M> Block<M> {
    /// The bytes a total counts for the block. A subtitle or another
    /// small stream of unknown size counts as nothing beside a film
    fn counted(&self) -> Option<u64> {
        match self.size {
            Size::Known(bytes) | Size::Guessed(bytes) => Some(bytes),
            Size::Unknown if !matches!(self.kind, Some(TrackKind::Video | TrackKind::Audio)) => {
                Some(0)
            }
            Size::Unknown | Size::Encoded => None,
        }
    }
}

/// What each track of `info` takes in its file, by track id, as far as
/// the map can tell. A size the probe has is known. A track without one
/// is guessed at its bitrate over the file's length. When one audio or
/// video track is still unknown, it is guessed at the rest of the file
fn measures(info: &MediaInfo) -> HashMap<u64, Size> {
    let mut measures = HashMap::new();
    let mut unknown = Vec::new();
    for found in &info.tracks {
        let Some(common) = found.common() else {
            continue;
        };

        let id = u64::from(common.index);
        let length = (common.duration_secs.or(info.container.duration_secs))
            .filter(|secs| secs.is_finite() && *secs >= 0.0);

        if let Some(bytes) = info.track_size(common) {
            measures.insert(id, Size::Known(bytes));
        } else if let (Some(rate), Some(secs)) = (common.bit_rate, length) {
            let bytes = (rate as f64 * secs / 8.0).round() as u64;
            measures.insert(id, Size::Guessed(bytes));
        } else if matches!(found, Track::Video(_) | Track::Audio(_)) {
            unknown.push(id);
        }
    }

    if let ([id], Some(size)) = (unknown.as_slice(), info.container.size_bytes) {
        let measured: u64 = measures.values().filter_map(|s| s.bytes()).sum();
        let attachments: u64 = info.attachments.iter().filter_map(|a| a.size).sum();
        if let Some(rest) = size.checked_sub(measured + attachments).filter(|r| *r > 0) {
            measures.insert(*id, Size::Guessed(rest));
        }
    }

    measures
}

/// The block of the selectable track `r`. Its press is the row's
fn track_block(
    sources: &[MediaInfo],
    measures: &[HashMap<u64, Size>],
    edits: &Edits,
    r: TrackRef,
    locked: bool,
) -> Option<Block<Message>> {
    let spec = &edits.spec;
    let found = probed_track(sources, r)?;
    let measure = measures.get(r.source).and_then(|m| m.get(&r.id)).copied();
    let encodes = r.is_derived() || spec.transform(r).and_then(Intents::video_encode).is_some();
    let size = match output_bytes(found, Some(r), spec, &sources[r.source]) {
        Some(bytes) => Size::Known(bytes),
        None if encodes => Size::Encoded,
        None => measure.unwrap_or(Size::Unknown),
    };
    // an encode of unknown size is drawn as big as what it encodes, and a
    // subtitle of unknown size as small as a block can be
    let room = match size {
        Size::Encoded => measure.and_then(Size::bytes),
        size => size.bytes(),
    }
    .or((found.kind() == Some(TrackKind::Subtitle)).then_some(0));

    let extract = (spec.extracts.iter())
        .find(|e| e.subject() == ExtractRef::Track(r))
        .map(Extraction::path);
    // a derived track is made of its encode alone, so it is excluded only
    // while an extraction carries it
    let toggles = !r.is_derived() || extract.is_some();
    let selection = (spec.tracks.iter())
        .chain(&edits.parked)
        .find(|s| s.track_ref() == r);

    let id = format!("#{r}");
    let codec = codec(found, r, spec);
    let mut tip: Vec<String> = vec![id.clone()];
    tip.extend(title(found, r, selection));
    tip.push(codec.clone());
    tip.push(match size {
        Size::Encoded | Size::Unknown => "size unknown".to_owned(),
        size => size.label(),
    });

    let mut tip = tip.join(" · ");
    if let Some(path) = extract {
        tip.push_str(&format!(" → {}", file_name_from_path(path)));
    }

    Some(Block {
        of: Of::Track(r),
        kind: found.kind(),
        room,
        size,
        added: r.source != 0 || r.is_derived(),
        labels: vec![
            format!("{id} {codec} · {}", size.label()),
            format!("{id} · {}", size.label()),
            id,
        ],
        tip,
        extracted: extract.is_some(),
        lit: false,
        ringed: false,
        on_hover: None,
        on_press: (toggles && !locked).then_some(Message::Toggle(r)),
    })
}

/// The codec the output carries the track in, after its encode
fn codec(found: &Track, r: TrackRef, spec: &RemuxSpec) -> String {
    match spec.transform(r).and_then(Intents::encode) {
        Some(Encode::Audio(encode)) if r.is_derived() => return encode.codec.to_string(),
        Some(Encode::Video(encode)) => return encode.codec.to_string(),
        _ => {}
    }

    match found {
        Track::Video(v) => codec_label(&v.common.codec).to_owned(),
        Track::Audio(a) => audio_format(a).to_owned(),
        Track::Subtitle(s) => codec_label(&s.common.codec).to_owned(),
        Track::Other { codec_type, .. } => codec_type.clone(),
    }
}

/// The track's name as the spec leaves it
fn title(found: &Track, r: TrackRef, selection: Option<&TrackSelection>) -> Option<String> {
    match selection.map(|s| &s.name) {
        Some(Edit::Set(name)) => Some(name.clone()),
        Some(Edit::Clear) => None,
        // a derived track starts unnamed
        Some(Edit::Keep) | None if r.is_derived() => None,
        Some(Edit::Keep) | None => found.common()?.title.clone(),
    }
}

/// The input's streams a job cannot select, which never reach the output
fn unsupported_blocks<'a>(
    info: &'a MediaInfo,
    measures: &'a HashMap<u64, Size>,
) -> impl Iterator<Item = Block<Message>> + 'a {
    (info.tracks.iter())
        .filter(|t| TrackSelection::keeping(t).is_none())
        .map(|t| {
            let codec = match t {
                Track::Other { codec_type, .. } => codec_type.clone(),
                _ => "unsupported".to_owned(),
            };
            let size = (t.common())
                .and_then(|c| measures.get(&u64::from(c.index)))
                .copied()
                .unwrap_or(Size::Unknown);

            Block {
                of: Of::Unsupported,
                kind: t.kind(),
                room: size.bytes().or(Some(0)),
                size,
                added: false,
                labels: vec![format!("#· {codec}"), "#·".to_owned()],
                tip: format!("{codec} · unsupported"),
                extracted: false,
                lit: false,
                ringed: false,
                on_hover: None,
                on_press: None,
            }
        })
}

/// One block for every attachment of the input the output keeps (`kept`)
/// or sheds. A file attached by hand counts among the kept, without a
/// size. A press excludes the input's kept attachments, or keeps the shed
/// ones
fn attachments_block(
    info: &MediaInfo,
    spec: &RemuxSpec,
    kept: bool,
    locked: bool,
) -> Option<Block<Message>> {
    let is_kept = |a: &&Attachment| spec.kept_attachments().any(|id| id == a.id);
    let input: Vec<&Attachment> = (info.attachments.iter())
        .filter(|a| is_kept(a) == kept)
        .collect();
    let attached = if kept {
        spec.attached_files().count()
    } else {
        0
    };

    let count = input.len() + attached;
    if count == 0 {
        return None;
    }

    let bytes: u64 = input.iter().filter_map(|a| a.size).sum();
    let noun = if count == 1 {
        "attachment"
    } else {
        "attachments"
    };

    let line = format!("{count} {noun} · {}", format_size(bytes));
    let press = if kept {
        Message::ExcludeAllAttachments
    } else {
        Message::KeepAllAttachments
    };

    Some(Block {
        of: Of::Attachments,
        kind: None,
        room: Some(bytes),
        size: Size::Known(bytes),
        added: false,
        labels: vec![line.clone(), noun.to_owned()],
        tip: line,
        extracted: false,
        lit: false,
        ringed: false,
        on_hover: None,
        // files attached by hand leave through their own rows' ×
        on_press: (!input.is_empty() && !locked).then_some(press),
    })
}

/// The blocks laid out in a bar `width` wide
fn bar<'a, M: Clone + 'a>(
    kept: &[Block<M>],
    shed: &[Block<M>],
    width: f32,
    written: Look,
) -> Element<'a, M> {
    let between = |n: usize| n.saturating_sub(1) as f32 * GAP;
    let mut available = width - between(kept.len()) - between(shed.len());
    if !kept.is_empty() && !shed.is_empty() {
        available -= SHED_GAP;
    }

    let rooms: Vec<Option<u64>> = kept.iter().chain(shed).map(|b| b.room).collect();
    let widths = widths(&rooms, available.max(0.0));
    let (kept_widths, shed_widths) = widths.split_at(kept.len());
    let part = |blocks: &[Block<M>], widths: &[f32], look: Look| {
        row(blocks
            .iter()
            .zip(widths)
            .map(|(b, w)| block(b.clone(), *w, look)))
        .spacing(GAP)
        .height(Fill)
    };

    let mut parts = row![].spacing(SHED_GAP).height(Fill);
    if !kept.is_empty() {
        parts = parts.push(part(kept, kept_widths, written));
    }

    if !shed.is_empty() {
        parts = parts.push(part(shed, shed_widths, Look::Shed));
    }

    container(parts).clip(true).into()
}

/// One block, `width` wide
fn block<'a, M: Clone + 'a>(b: Block<M>, width: f32, look: Look) -> Element<'a, M> {
    let room = width - 2.0 * LABEL_PAD;
    let label = (b.labels.into_iter()).find(|l| l.chars().count() as f32 * ADVANCE <= room);
    let edge = |shown: bool| -> Element<'a, M> {
        if shown {
            container(space())
                .width(Fill)
                .height(EDGE)
                .style(theme::container::map_edge(b.kind))
                .into()
        } else {
            space().height(EDGE).into()
        }
    };

    let middle = container(label.map(|l| mono(l).size(theme::text::MICRO)))
        .height(Fill)
        .padding([0.0, LABEL_PAD])
        .align_y(Center)
        .clip(true);

    let body = button(column![
        edge(look == Look::Written),
        middle,
        edge(b.extracted)
    ])
    .on_press_maybe(b.on_press)
    .width(width)
    .height(Fill)
    .padding(0)
    .style(theme::button::map_block(b.kind, look, b.lit, b.ringed));
    let body = tipped(body.into(), Some(b.tip));

    match b.on_hover {
        Some([enter, exit]) => mouse_area(body).on_enter(enter).on_exit(exit).into(),
        None => body,
    }
}

/// The size of the `output` and what the remux saves of the `input`
fn total<'a, M: 'a>(output: Option<Size>, input: Option<u64>) -> Element<'a, M> {
    let Some(output) = output else {
        return mono("size unknown".to_owned())
            .style(theme::text::dim)
            .into();
    };

    let mut line = row![mono(output.label()).style(theme::text::soft)].spacing(8);
    let saves = input
        .zip(output.bytes())
        .map(|(input, output)| input.saturating_sub(output))
        .filter(|saves| *saves > 0);
    if let Some(saves) = saves {
        let saves = match output {
            Size::Guessed(_) => Size::Guessed(saves),
            _ => Size::Known(saves),
        };

        line = line.push(
            mono(format!("saves {}", saves.label())).style(theme::text::color(|t| t.success)),
        );
    }

    line.into()
}

/// The output's size from the map's own sizes: the `input`, less what it
/// sheds, plus what is added to it. `None` while a kept encode, or an
/// audio or video track that counts, has no size
fn approximate<M>(input: u64, kept: &[Block<M>], shed: &[Block<M>]) -> Option<u64> {
    let mut output = input;
    for b in kept {
        if b.size == Size::Encoded {
            return None;
        }

        if b.added {
            output += b.counted()?;
        }
    }

    for b in shed.iter().filter(|b| !b.added) {
        output = output.saturating_sub(b.counted()?);
    }

    Some(output)
}

/// The widths of blocks whose rooms are `rooms`, sharing `available`
/// pixels. A block of unknown room is [`UNKNOWN_WIDTH`] wide. The others
/// share the rest by their rooms, none narrower than [`MIN_WIDTH`]. Every
/// edge lands on a whole pixel
fn widths(rooms: &[Option<u64>], available: f32) -> Vec<f32> {
    let unknown = rooms.iter().filter(|r| r.is_none()).count() as f64 * f64::from(UNKNOWN_WIDTH);
    let mut narrow = vec![false; rooms.len()];
    // a block too small for the minimum is held at it, which leaves the
    // rest less to share, so others may fall under it in turn
    let per_byte = loop {
        let held = narrow.iter().filter(|n| **n).count() as f64 * f64::from(MIN_WIDTH);
        let shared: u64 = (rooms.iter().zip(&narrow))
            .filter(|(_, narrow)| !**narrow)
            .filter_map(|(room, _)| *room)
            .sum();
        let left = (f64::from(available) - unknown - held).max(0.0);
        let per_byte = if shared > 0 {
            left / shared as f64
        } else {
            0.0
        };

        let mut changed = false;
        for (room, narrow) in rooms.iter().zip(&mut narrow) {
            if let Some(room) = room
                && !*narrow
                && (*room as f64 * per_byte) < f64::from(MIN_WIDTH)
            {
                *narrow = true;
                changed = true;
            }
        }

        if !changed {
            break per_byte;
        }
    };

    let mut edge = 0.0_f64;
    (rooms.iter().zip(&narrow))
        .map(|(room, narrow)| {
            let width = match room {
                None => f64::from(UNKNOWN_WIDTH),
                Some(_) if *narrow => f64::from(MIN_WIDTH),
                Some(room) => *room as f64 * per_byte,
            };
            let start = edge.round();
            edge += width;

            (edge.round() - start) as f32
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::TrackCommon;
    use remuxkit_core::testing::{audio, info, subtitle, video};

    use super::*;

    #[test]
    fn blocks_share_the_bar_by_their_bytes() {
        assert_eq!(widths(&[Some(300), Some(100)], 400.0), [300.0, 100.0]);
    }

    #[test]
    fn a_tiny_block_keeps_the_minimum_and_the_rest_give_way() {
        let widths = widths(&[Some(1_000_000), Some(1), Some(0)], 100.0);
        assert_eq!(widths, [90.0, MIN_WIDTH, MIN_WIDTH]);
    }

    #[test]
    fn a_block_of_unknown_size_takes_a_fixed_width() {
        let widths = widths(&[None, Some(10), Some(30)], 200.0);
        assert_eq!(widths[0], UNKNOWN_WIDTH);
        assert_eq!(widths.iter().sum::<f32>(), 200.0);
    }

    #[test]
    fn every_edge_lands_on_a_whole_pixel_and_the_bar_is_filled() {
        let widths = widths(&[Some(7), Some(11), Some(13), Some(17)], 333.0);
        assert!(widths.iter().all(|w| w.fract() == 0.0), "{widths:?}");
        assert_eq!(widths.iter().sum::<f32>(), 333.0);
    }

    fn common(t: &mut Track) -> &mut TrackCommon {
        match t {
            Track::Video(v) => &mut v.common,
            Track::Audio(a) => &mut a.common,
            Track::Subtitle(s) => &mut s.common,
            Track::Other { .. } => unreachable!("the tests make no other track"),
        }
    }

    /// A file without statistics: a video with nothing, an audio track
    /// with a bitrate, a subtitle with neither
    fn bare_web_file() -> MediaInfo {
        let mut probe = info(vec![video(0), audio(1), subtitle(2)]);
        for t in &mut probe.tracks {
            let c = common(t);
            (c.size_bytes, c.bit_rate, c.duration_secs) = (None, None, None);
        }

        common(&mut probe.tracks[1]).bit_rate = Some(640_000);
        probe.container.duration_secs = Some(100.0);
        probe.container.size_bytes = Some(10_000_000);
        probe
    }

    #[test]
    fn a_track_without_statistics_is_guessed_at_its_bitrate_over_the_length() {
        let measures = measures(&bare_web_file());
        assert_eq!(measures.get(&1), Some(&Size::Guessed(8_000_000)));
        assert_eq!(measures.get(&2), None, "a subtitle stays unknown");
    }

    #[test]
    fn the_one_unknown_video_track_is_guessed_at_the_rest_of_the_file() {
        let measures = measures(&bare_web_file());
        assert_eq!(measures.get(&0), Some(&Size::Guessed(2_000_000)));

        // with two unknown, neither can be told apart
        let mut probe = bare_web_file();
        common(&mut probe.tracks[1]).bit_rate = None;
        let measures = super::measures(&probe);
        assert_eq!((measures.get(&0), measures.get(&1)), (None, None));
    }

    /// The files of `sizes`, each with a video track of its size and two
    /// audio tracks of 100 bytes, the second of which is not kept
    fn maps(sizes: &[u64]) -> Vec<FileMap> {
        let maps = sizes.iter().map(|size| {
            let mut probe = info(vec![video(0), audio(1), audio(2)]);
            for (track, size) in probe.tracks.iter_mut().zip([*size, 100, 100]) {
                common(track).size_bytes = Some(size);
            }
            probe.container.size_bytes = Some(size + 200);
            let mut edits = Edits::new(RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv"));
            edits.spec.tracks.retain(|track| track.track_ref().id != 2);
            let estimate = Estimate {
                input_bytes: Some(size + 200),
                output_bytes: Some(size + 100),
            };

            FileMap::of(&[probe], &edits, &estimate, true)
        });

        maps.collect()
    }

    fn row(tracks: &[(usize, u64)], codec: &str) -> RowOfMany<()> {
        RowOfMany {
            tracks: (tracks.iter())
                .map(|(file, id)| (*file, TrackRef::input(*id)))
                .collect(),
            name: None,
            codec: codec.to_owned(),
            lit: false,
            ringed: false,
            on_hover: [(), ()],
            on_press: None,
        }
    }

    fn tips(blocks: &[Block<()>]) -> Vec<&str> {
        blocks.iter().map(|block| block.tip.as_str()).collect()
    }

    #[test]
    fn a_row_of_many_files_is_one_block_as_big_as_its_tracks() {
        let files = maps(&[1000, 2000, 3000]);
        let rows = [
            row(&[(0, 0), (1, 0), (2, 0)], "HEVC"),
            // the first file has this one in its second audio track
            row(&[(0, 2), (1, 1), (2, 1)], "AC-3"),
        ];
        let kept = blocks_of_many(&files, &rows, |map| &map.kept, None);
        assert_eq!(tips(&kept), ["3/3 · HEVC · 5.9 KiB", "2/3 · AC-3 · 200 B"]);
        assert_eq!(kept[0].room, Some(6000));
        let shed = blocks_of_many(&files, &rows, |map| &map.shed, None);
        assert_eq!(tips(&shed), ["1/3 · AC-3 · 100 B"], "a part of a row");
    }

    #[test]
    fn sizes_together_are_as_sure_as_the_least_sure_one() {
        let [known, guessed] = [Size::Known(1), Size::Guessed(2)];
        assert_eq!(known.and(known), Size::Known(2));
        assert_eq!(known.and(guessed), Size::Guessed(3));
        assert_eq!(guessed.and(Size::Unknown), Size::Unknown);
        assert_eq!(Size::Unknown.and(Size::Encoded), Size::Encoded);
    }
}
