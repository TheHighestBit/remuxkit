use std::path::{Path, PathBuf};
use std::sync::Arc;

use iced::Task;
use iced::widget::{operation, text_editor};
use remuxkit_core::changes::{Change, TransformChange};
use remuxkit_core::chapter_file::ChapterFile;
use remuxkit_core::cover::{cover_name, cover_slot};
use remuxkit_core::encoder_parameters::{SavedSet, read_line, table_of, write_line};
use remuxkit_core::ops::extract::{
    attachment_path, chapters_path, derived_path, extension, extraction_refusal, metadata_path,
    output_codec_id, shared_folder,
};
use remuxkit_core::ops::probe_as_the_job_reads;
use remuxkit_core::plan::PlanContext;
use remuxkit_core::probe::{Attachment, MediaInfo, SourceChapters, Track, TrackCommon, TrackKind};
use remuxkit_core::spec::{
    AttachmentSelection, AudioCodec, AudioEncode, ChapterPlan, DolbyVision, DvTarget, Edit,
    EncoderSettings, ExtractRef, Extraction, Intents, RemuxSpec, RpuSource, TrackRef,
    TrackSelection, TrackSync, TrackTransform, VideoEncode, VideoIntents,
    encode_allows_metadata_changes, same_path, webm_rules_out,
};

use super::chapters::shown_time;
use super::keys::{self, CursorRow};
use super::processing::{self, AudioEdit, LineField, Pane, Scope, VideoEdit};
use super::set::{Tracks, set_title};
use super::{EncodeStart, Message, RowField, State, scroll};
use crate::files::{Edits, KeptSettings, LastSet, LineSubject, TypedLine, note_last_set};
use crate::widgets::reveal;

pub fn update(
    state: &mut State,
    edits: &mut Edits,
    context: &PlanContext,
    message: Message,
) -> Task<Message> {
    let task = apply(state, edits, context, message);
    follow_the_encoder_lines(state, edits);

    task
}

/// Reads `text` as the line of `encode`, the encode of `track` in expert
/// mode. A line that reads becomes the encode's parameters. `typed_lines`
/// then holds the text for the track, with why it does not read when it
/// does not
fn take_typed_line(
    typed_lines: &mut Vec<(TrackRef, TypedLine)>,
    track: TrackRef,
    encode: &mut VideoEncode,
    text: String,
) {
    typed_lines.retain(|(of, _)| *of != track);
    let Some(table) = table_of(encode.codec, encode.encoder) else {
        return;
    };

    let problem = match read_line(table, &text) {
        Ok(parameters) => {
            encode.settings = EncoderSettings::expert(parameters);
            None
        }
        Err(error) => Some(error.to_string()),
    };
    if let Some(stands_for) = LineSubject::of_encode(encode) {
        let line = TypedLine {
            text,
            problem,
            stands_for,
        };
        typed_lines.push((track, line));
    }
}

/// Keeps what the encode of `track` held for its encoder when an edit
/// takes it to another encoder, to another codec or into its other mode,
/// and brings back what was kept for where it goes. An edit that takes
/// the encode away keeps what it held too. `before` and `after`
/// are the encode on the two sides of the edit. Simple mode keeps the
/// quality, the preset and the parallelism. Expert mode keeps the line as
/// it was typed, and none for a line no one typed. Where no line was kept,
/// the line starts as `starting_set` when that is a set of the encoder,
/// which `last_sets` then notes, and else as the controls are. An encode
/// switched on in simple mode starts at the encoder's start
fn keep_settings_by_encoder(
    kept_settings: &mut Vec<KeptSettings>,
    typed_lines: &mut Vec<(TrackRef, TypedLine)>,
    last_sets: &mut Vec<LastSet>,
    track: TrackRef,
    before: Option<&VideoEncode>,
    after: Option<&mut VideoEncode>,
    starting_set: Option<&SavedSet>,
) {
    let expert = |encode: &VideoEncode| matches!(encode.settings, EncoderSettings::Expert { .. });
    let place = |encode: &VideoEncode| (encode.codec, encode.encoder, expert(encode));
    if before.map(place) == after.as_deref().map(place) {
        return;
    }

    let of = |codec, encoder| {
        move |kept: &KeptSettings| (kept.track, kept.codec, kept.encoder) == (track, codec, encoder)
    };
    if let Some(before) = before {
        let left = of(before.codec, before.encoder);
        let at = kept_settings.iter().position(left).unwrap_or_else(|| {
            kept_settings.push(KeptSettings {
                track,
                codec: before.codec,
                encoder: before.encoder,
                simple: None,
                line: None,
            });
            kept_settings.len() - 1
        });
        match LineSubject::of_encode(before) {
            Some(subject) => {
                let typed = typed_lines
                    .iter()
                    .find(|(of, line)| *of == track && line.stands_for == subject);
                kept_settings[at].line = typed.map(|(_, line)| line.text.clone());
            }
            None => kept_settings[at].simple = Some(before.settings.clone()),
        }
    }

    let Some(after) = after else {
        return;
    };
    let entered = kept_settings
        .iter()
        .find(|kept| of(after.codec, after.encoder)(kept));
    if expert(after) {
        let set =
            starting_set.filter(|set| (set.codec, set.encoder) == (after.codec, after.encoder));
        if let Some(line) = entered.and_then(|kept| kept.line.clone()) {
            take_typed_line(typed_lines, track, after, line);
        } else if let Some(set) = set {
            after.settings = EncoderSettings::expert(set.parameters.clone());
            note_last_set(last_sets, track, set);
        }
    } else if before.is_some()
        && let Some(simple) = entered.and_then(|kept| kept.simple.clone())
    {
        after.settings = simple;
    }
}

/// Does `action` in `field`, the field of the line of `track`. Text that
/// the action changed is read as the line of the track's encode
/// (`take_typed_line`)
fn type_in_line(
    spec: &mut RemuxSpec,
    typed_lines: &mut Vec<(TrackRef, TypedLine)>,
    track: TrackRef,
    field: &mut LineField,
    action: text_editor::Action,
) {
    if !field.perform(action) {
        return;
    }

    if let Some(subject) = read_as_line(spec, typed_lines, track, field.text()) {
        field.now_shows(subject);
    }
}

/// Reads `text` as the line of the encode of `track` (`take_typed_line`).
/// Returns what the text stands for then. `None` for a track without an
/// encode in expert mode
fn read_as_line(
    spec: &mut RemuxSpec,
    typed_lines: &mut Vec<(TrackRef, TypedLine)>,
    track: TrackRef,
    text: String,
) -> Option<LineSubject> {
    let Some(Intents::Video(mut video)) = spec.transform(track).cloned() else {
        return None;
    };
    let encode = video.encode.as_mut()?;

    take_typed_line(typed_lines, track, encode, text);
    let subject = LineSubject::of_encode(encode);
    set_intents(spec, track, Intents::Video(video));

    subject
}

/// Makes `text` the line of the encode of `track`, as typing it in a field
/// does. Returns what the text stands for then
pub fn type_line(edits: &mut Edits, track: TrackRef, text: String) -> Option<LineSubject> {
    LineSubject::of(&edits.spec, track)?;

    read_as_line(&mut edits.spec, &mut edits.typed_lines, track, text)
}

/// Makes the parameters of `set` the line of the encode of `track`. A set of
/// another encoder than the encode's changes nothing
pub fn type_set(edits: &mut Edits, track: TrackRef, set: &SavedSet) {
    let subject = LineSubject::of(&edits.spec, track);
    let is_of_encoder = |of: &LineSubject| (of.codec, of.encoder) == (set.codec, set.encoder);
    let table = table_of(set.codec, set.encoder);
    if let Some(table) = table.filter(|_| subject.as_ref().is_some_and(is_of_encoder)) {
        type_line(edits, track, write_line(table, &set.parameters));
        edits.note_last_set(track, set);
    }
}

/// Does `action` in `field`, a field of the line of `track` that no pane
/// holds, as `Message::EncoderLine` does it in the pane's
pub fn edit_line(
    edits: &mut Edits,
    track: TrackRef,
    field: &mut LineField,
    action: text_editor::Action,
) {
    type_in_line(
        &mut edits.spec,
        &mut edits.typed_lines,
        track,
        field,
        action,
    );
}

/// Makes the parameters of `set` the whole text of `field`, the field of
/// the line of `track`, and so the line of the track's encode. A set of
/// another encoder than the encode's changes nothing. Returns whether the
/// set became the line
fn take_set_as_line(
    spec: &mut RemuxSpec,
    typed_lines: &mut Vec<(TrackRef, TypedLine)>,
    track: TrackRef,
    field: &mut LineField,
    set: &SavedSet,
) -> bool {
    let subject = field.subject();
    if (set.codec, set.encoder) != (subject.codec, subject.encoder) {
        return false;
    }
    let Some(table) = table_of(set.codec, set.encoder) else {
        return false;
    };

    let line = text_editor::Edit::Paste(Arc::new(write_line(table, &set.parameters)));
    for action in [
        text_editor::Action::SelectAll,
        text_editor::Action::Edit(line),
    ] {
        type_in_line(spec, typed_lines, track, field, action);
    }

    true
}

/// Makes the parameters of `set` the line of `track` in `field`, a field
/// that no pane holds, as `Message::TakeSet` does it in the pane's. The
/// edits note the set as the one the line came from. Returns whether the
/// set became the line
pub fn take_set(edits: &mut Edits, track: TrackRef, field: &mut LineField, set: &SavedSet) -> bool {
    let taken = take_set_as_line(&mut edits.spec, &mut edits.typed_lines, track, field, set);
    if taken {
        edits.note_last_set(track, set);
    }

    taken
}

/// Forgets each line of parameters that was typed for an encode the edits
/// no longer hold, and makes the pane's field show the line of the encode
/// they hold now
fn follow_the_encoder_lines(state: &mut State, edits: &mut Edits) {
    edits.drop_stale_typed_lines();
    if let Some(pane) = state.processing.as_mut() {
        pane.follow_the_line(edits);
    }
}

/// Does `edit` to the encode of the audio track `track`, as
/// `Message::AudioEdit` does it in the pane of one file
pub fn edit_audio(edits: &mut Edits, context: &PlanContext, track: TrackRef, edit: AudioEdit) {
    let Edits {
        spec,
        parked,
        order,
        ..
    } = edits;
    encode_audio(spec, parked, order, &context.sources, track, edit);
    keep_unextracted_derived(spec, parked, order, &context.sources);
}

/// Does `edit` to the video track `track`, as `Message::VideoEdit` does it
/// in the pane of one file. An encode that it switches on starts as `start`
/// says
pub fn edit_video(
    start: &EncodeStart,
    edits: &mut Edits,
    context: &PlanContext,
    track: TrackRef,
    edit: VideoEdit,
) {
    let PlanContext { sources, files, .. } = context;
    let Edits {
        spec,
        parked,
        order,
        dv_by_encode,
        dv_parked_for_webm,
        kept_in_webm,
        typed_lines,
        kept_settings,
        last_sets,
        asked,
        ..
    } = edits;
    if sources.get(track.source).is_none() || !order.contains(&track) {
        return;
    }
    let current = spec.transform(track);
    let dv_of = |intents: Option<&Intents>| intents.and_then(Intents::video)?.dolby_vision.clone();
    let dv_before = dv_of(current);
    let into_webm = kept_in_webm.contains(&track);
    // the track no longer goes where the bulk edit asked
    if edit.picks_rpus_or_target() {
        asked.retain(|asked| asked.track != track);
    }
    // a set the user makes in WebM stands in for the one parked
    if edit.edits_dolby_vision() {
        dv_parked_for_webm.retain(|(t, _)| *t != track);
    }

    let reads = |video: &VideoIntents| {
        let intents = Intents::Video(video.clone());
        probe_as_the_job_reads(spec, context, track, Some(&intents))
    };
    let encode_before = current.and_then(Intents::video_encode);
    let mut intents = processing::edited(
        current,
        track,
        &reads,
        files,
        edit.clone(),
        &start.on,
        into_webm,
    );
    if let Intents::Video(video) = &mut intents {
        if start.expert
            && encode_before.is_none()
            && let Some(encode) = video.encode.as_mut()
        {
            encode.settings = EncoderSettings::expert(encode.parameters());
        }
        keep_settings_by_encoder(
            kept_settings,
            typed_lines,
            last_sets,
            track,
            encode_before.as_ref(),
            video.encode.as_mut(),
            start.set.as_ref(),
        );
    }
    let made = dv_by_encode.iter().position(|(t, _)| *t == track);
    match (&edit, made) {
        // the set goes with the encode that made it. The edits that a bulk
        // edit made of its RPUs stay, for the RPUs that the track keeps
        (VideoEdit::Encode(false), Some(at)) => {
            let (_, set) = dv_by_encode.remove(at);
            if let Intents::Video(video) = &mut intents
                && video.dolby_vision.as_ref() == Some(&set)
            {
                video.dolby_vision = without_encode(set);
            }
        }
        // a set the user edits is theirs
        (edit, Some(at)) if edit.edits_dolby_vision() => {
            dv_by_encode.remove(at);
        }
        // the encode moves its own set along
        (_, Some(at)) => match dv_of(Some(&intents)) {
            Some(set) => dv_by_encode[at].1 = set,
            None => {
                dv_by_encode.remove(at);
            }
        },
        // a pick of a GPU without the encode's codec restarts it too
        (VideoEdit::Encode(true) | VideoEdit::Codec(..) | VideoEdit::EncodeOn(..), None) => {
            let made = made_by_encode(dv_before.as_ref(), dv_of(Some(&intents)));
            dv_by_encode.extend(made.map(|set| (track, set)));
        }
        _ => {}
    }
    follow_codec(spec, parked, sources, track, |spec| {
        set_intents(spec, track, intents);
    });
    // the pane leaves out the sections beside an encode that keeps
    // the metadata from changing, and their extraction pills go with
    // them. The output then carries no RPUs or HDR10+ to extract
    let set = spec.transform(track).and_then(Intents::video);
    let read = probe_as_the_job_reads(spec, context, track, spec.transform(track));
    if !read.is_some_and(|probe| metadata_changes_allowed(&probe, track, set)) {
        drop_extraction(spec, ExtractRef::Rpu(track));
        drop_extraction(spec, ExtractRef::Hdr10Plus(track));
    }

    keep_unextracted_derived(spec, parked, order, sources);
}

/// The set `after`, when an encode made it of the set `before`. The encode
/// picks a target where the set has none of its own. A set that the user
/// chose a source or a target for stays theirs
pub(super) fn made_by_encode(
    before: Option<&DolbyVision>,
    after: Option<DolbyVision>,
) -> Option<DolbyVision> {
    let chosen =
        before.is_some_and(|set| set.source != RpuSource::Track || set.target != DvTarget::Keep);

    after.filter(|after| !chosen && before != Some(after))
}

/// What is left of `set`, which an encode or a goal made, once that is
/// gone: the edits of the RPUs that the track keeps
fn without_encode(set: DolbyVision) -> Option<DolbyVision> {
    let own = DolbyVision {
        source: RpuSource::Track,
        target: DvTarget::Keep,
        ..set
    };

    (!own.asks_nothing()).then_some(own)
}

/// Does `edit` to the RPUs of the video track `track`, one of many. The pane
/// of one file has a switch that starts a set. Here an edit starts it, and
/// taking the last one back ends it. A set that an encode made stays the
/// encode's
pub fn edit_rpus(
    start: &EncodeStart,
    edits: &mut Edits,
    context: &PlanContext,
    track: TrackRef,
    edit: VideoEdit,
) {
    let video = |edits: &Edits| {
        let intents = edits.spec.transform(track).and_then(Intents::video);
        intents.cloned().unwrap_or_default()
    };
    let by_encode = edits.dv_by_encode.iter().any(|(of, _)| *of == track);
    let mut before = video(edits);
    before.dolby_vision.get_or_insert_default();
    set_intents(&mut edits.spec, track, Intents::Video(before));
    edit_video(start, edits, context, track, edit);

    let mut after = video(edits);
    match after.dolby_vision.clone() {
        Some(set) if set == DolbyVision::default() => {
            after.dolby_vision = None;
            set_intents(&mut edits.spec, track, Intents::Video(after));
        }
        Some(set) if by_encode => edits.dv_by_encode.push((track, set)),
        _ => {}
    }
}

/// The encode of a new copy of the audio track `track` once `set` is done
/// to it
fn copy_encode(sources: &[MediaInfo], track: TrackRef, set: &[AudioEdit]) -> Option<AudioEncode> {
    let source = sources.get(track.source)?.audio(track.id)?;
    let start = Some(processing::starting_derived_encode(source));
    let start = Intents::of(TrackKind::Audio).with_audio_encode(start);
    let intents = (set.iter()).fold(start, |intents, edit| {
        processing::audio_edited(Some(&intents), source, *edit)
    });

    intents.audio_encode()
}

/// Adds a track derived from the audio track `track`, which `encode` makes
fn derive(
    spec: &mut RemuxSpec,
    order: &mut Vec<TrackRef>,
    sources: &[MediaInfo],
    track: TrackRef,
    encode: AudioEncode,
) -> Option<TrackRef> {
    let base = track.base();
    // the lowest number no row of the track has
    let number = (1..=u16::MAX).find(|n| !order.contains(&base.nth_derived(*n)))?;
    let derived = base.nth_derived(number);
    let selection = TrackSelection::keeping_derived(derived, probed_track(sources, base)?)?;

    // past the source track's row and the rows derived from it with lower
    // numbers
    let last = order.iter().rposition(|r| r.base() == base && *r < derived);
    order.insert(last.map_or(order.len(), |at| at + 1), derived);
    include(spec, order, selection, sources);
    let intents = Intents::of(TrackKind::Audio).with_audio_encode(Some(encode));
    set_intents(spec, derived, intents);

    Some(derived)
}

/// The codec and the channels of a new copy of the audio track `track` once
/// `set` is done to it
pub fn copy_format(
    context: &PlanContext,
    track: TrackRef,
    set: &[AudioEdit],
) -> Option<(AudioCodec, Option<u32>)> {
    let encode = copy_encode(&context.sources, track, set)?;

    Some((
        encode.codec,
        encode.encoded_channels(channels_of(context, track)),
    ))
}

/// The copy of `track` that has the codec and the channels of a new copy
/// once `set` is done to it
pub fn copy_like(
    edits: &Edits,
    context: &PlanContext,
    track: TrackRef,
    set: &[AudioEdit],
) -> Option<TrackRef> {
    let format = copy_format(context, track, set)?;
    let is_like = |copy: &TrackRef| {
        let encode = edits.spec.transform(*copy).and_then(Intents::audio_encode);
        encode.is_some_and(|encode| {
            (
                encode.codec,
                encode.encoded_channels(channels_of(context, track)),
            ) == format
        })
    };
    let copies = edits.order.iter().copied();

    (copies.filter(|of| of.is_derived() && of.base() == track.base())).find(is_like)
}

fn channels_of(context: &PlanContext, track: TrackRef) -> Option<u32> {
    context.sources.get(track.source)?.audio(track.id)?.channels
}

/// Adds a copy of the audio track `track`, encoded as a new copy is once
/// `set` is done to it. A copy with that codec and those channels takes the
/// bitrate instead, unless it is ignored
pub fn add_copy(edits: &mut Edits, context: &PlanContext, track: TrackRef, set: &[AudioEdit]) {
    let Some(encode) = copy_encode(&context.sources, track, set) else {
        return;
    };

    match copy_like(edits, context, track, set) {
        Some(copy) => {
            let kbps = encode.bitrate_kbps;
            if let Some(kbps) = kbps.filter(|_| !edits.ignored.contains(&copy)) {
                edit_audio(edits, context, copy, AudioEdit::Bitrate(kbps));
            }
        }
        None => {
            let Edits { spec, order, .. } = edits;
            derive(spec, order, &context.sources, track, encode);
        }
    }
}

fn encode_audio(
    spec: &mut RemuxSpec,
    parked: &[TrackSelection],
    order: &[TrackRef],
    sources: &[MediaInfo],
    track: TrackRef,
    edit: AudioEdit,
) {
    let source = sources.get(track.source).and_then(|p| p.audio(track.id));
    let Some(source) = source.filter(|_| order.contains(&track)) else {
        return;
    };

    let intents = processing::audio_edited(spec.transform(track), source, edit);
    follow_codec(spec, parked, sources, track, |spec| {
        set_intents(spec, track, intents);
    });
}

/// Does what `message` says to `state` and to `edits`
fn apply(
    state: &mut State,
    edits: &mut Edits,
    context: &PlanContext,
    message: Message,
) -> Task<Message> {
    match message {
        Message::TableKey(key) => return keys::on_key(state, edits, context, key),
        Message::PlaceCursor => {
            return match context.sources.first() {
                Some(info) => keys::place_cursor(state, edits, info),
                None => Task::none(),
            };
        }
        _ => {}
    }

    if let (Some(row), Some(info)) = (keys::pressed_row(&message), context.sources.first()) {
        keys::point_cursor(state, edits, info, row);
    }

    let message = match message {
        Message::PickEncodeOn(track, pick, before) => {
            state.encode_start.on = pick.clone();
            Message::VideoEdit(track, VideoEdit::EncodeOn(pick, before))
        }
        other => other,
    };

    let PlanContext { sources, .. } = context;
    let Edits {
        spec,
        parked,
        order,
        typed_lines,
        last_sets,
        replaced_covers,
        ..
    } = edits;
    // the field lost focus
    if !matches!(
        message,
        Message::EditName(_)
            | Message::Name(..)
            | Message::EditChapterName(_)
            | Message::ChapterName(..)
            | Message::EditChapterTime(_)
            | Message::ChapterTimeTyped(_)
            | Message::Pressed
            | Message::TypingFocus(true)
            | Message::Hover(..)
            | Message::PointerLeftMap
    ) {
        end_typing(state, spec, sources);
    }
    match message {
        Message::Toggle(track) => {
            let mut tracks = Tracks {
                spec,
                parked,
                order,
                sources,
            };
            let kept = tracks.is_kept(track);
            tracks.keep(track, !kept);
            if kept && state.flags_open == Some(track) {
                state.flags_open = None;
            }
        }
        Message::KeepAll(kind) => include_parked(spec, parked, order, sources, |t| t.kind == kind),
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
            // from now on the cover stands as the user has it
            replaced_covers.retain(|cover| *cover != id);
            let keep = AttachmentSelection::Keep(id);
            match spec.attachments.iter().position(|a| *a == keep) {
                Some(at) => {
                    spec.attachments.remove(at);
                }
                None => keep_attachment(spec, id),
            }
        }
        Message::KeepAllAttachments => keep_attachments(spec, sources),
        Message::ExcludeAllAttachments => exclude_attachments(spec, replaced_covers),
        Message::RemoveAttachment(path) => detach(spec, replaced_covers, sources, &path),
        Message::Add(_)
        | Message::AddAttachment
        | Message::ImportChapters
        | Message::Dismiss(..)
        | Message::ChooseExtract(_)
        | Message::PickFile(..)
        | Message::DetectCrop(_)
        | Message::PickDecodeOn(_)
        // the pane of many files makes these
        | Message::Goal(_)
        | Message::GoalWays(_)
        // a pick is a video edit, sent above
        | Message::PickEncodeOn(..)
        // a key is the message of the row it acts on, sent above
        | Message::TableKey(_)
        | Message::PlaceCursor
        | Message::NotTaken => {}
        Message::Remove(track) => {
            remove(spec, parked, order, track);
            state.close_missing(order);
        }
        Message::Flag(track, flag) => {
            let mut tracks = Tracks {
                spec,
                parked,
                order,
                sources,
            };
            if let Some(set) = tracks.has_flag(track, flag) {
                tracks.set_flag(track, flag, !set);
            }
        }
        Message::Flags(track) => {
            state.flags_open = (state.flags_open != Some(track)).then_some(track);
        }
        Message::VideoEdit(track, edit) => {
            edit_video(&state.encode_start, edits, context, track, edit);
            return Task::none();
        }
        Message::EncoderLine(track, action) => {
            let pane = state.pane_in(Scope::Track(track));
            let Some(field) = pane.and_then(|pane| pane.line.as_mut()) else {
                return Task::none();
            };

            type_in_line(spec, typed_lines, track, field, action);
        }
        Message::TakeSet(track, set) => {
            let pane = state.pane_in(Scope::Track(track));
            let Some(field) = pane.and_then(|pane| pane.line.as_mut()) else {
                return Task::none();
            };

            if take_set_as_line(spec, typed_lines, track, field, &set) {
                note_last_set(last_sets, track, &set);
            }
        }
        Message::AudioEdit(track, edit) => {
            encode_audio(spec, parked, order, sources, track, edit);
        }
        Message::AddDerived(track) => {
            let encode = copy_encode(sources, track, &[]);
            let derived = encode.and_then(|encode| derive(spec, order, sources, track, encode));
            if let Some(derived) = derived {
                state.processing = Some(Pane::new(Scope::Track(derived)));
            }
        }
        Message::Processing(track) => {
            // the open pane's gear opens it again, keeping what is typed
            if state.processing() != track {
                state.processing = track.map(Pane::new);
            }
        }
        Message::SyncSwitch(scope, on) => {
            for track in scope.tracks(spec) {
                let now = spec.transform(track).and_then(Intents::sync);
                // a new sync starts at no shift, which validation holds
                // back until a value is typed
                set_sync(spec, parked, track, on.then(|| now.unwrap_or_default()));
            }
            // switched on or off, the fields start afresh
            if let Some(pane) = state.pane_in(scope) {
                pane.drafts = Default::default();
            }
        }
        Message::SyncDraft(scope, field, typed) => {
            // a keystroke the field cannot hold leaves it as it was
            if !field.accepts(&typed) {
                return Task::none();
            }
            // each track takes the one field, and keeps its other part
            for track in scope.tracks(spec) {
                let now = spec.transform(track).and_then(Intents::sync);
                if let Some(sync) = now.and_then(|sync| field.apply(sync, &typed)) {
                    set_sync(spec, parked, track, Some(sync));
                }
            }
            if let Some(pane) = state.pane_in(scope) {
                pane.drafts.set(field, typed);
            }
        }
        Message::Extract(track) => {
            if !drop_extraction(spec, ExtractRef::Track(track))
                && let Some(path) = extract_path(spec, parked, sources, track)
            {
                spec.extracts.push(Extraction::track(track, path));
            }
        }
        Message::ExtractAttachment(id) => {
            if !drop_extraction(spec, ExtractRef::Attachment(id))
                && sources[0].container.extraction_reads_attachments()
                && let Some(a) = sources[0].attachments.iter().find(|a| a.id == id)
            {
                let path = attachment_path(spec, &extract_folder(spec), a);
                spec.extracts.push(Extraction::attachment(id, path));
            }
        }
        // the row's message once per row, in row order, so names collide
        // and resolve exactly as they would one press at a time
        Message::ExtractAll(kind) => {
            let clear: Vec<TrackRef> = order
                .iter()
                .copied()
                .filter(|r| {
                    spec.tracks
                        .iter()
                        .chain(parked.iter())
                        .any(|t| t.track_ref() == *r && t.kind == kind)
                })
                .filter(|r| {
                    !spec
                        .extracts
                        .iter()
                        .any(|e| e.subject() == ExtractRef::Track(*r))
                })
                .collect();

            for track in clear {
                if let Some(path) = extract_path(spec, parked, sources, track) {
                    spec.extracts.push(Extraction::track(track, path));
                }
            }
        }
        Message::ExtractAllAttachments => extract_attachments(spec, sources, Some(attachment_path)),
        Message::ExtractNone(kind) => {
            let of_kind: Vec<TrackRef> = spec
                .tracks
                .iter()
                .chain(parked.iter())
                .filter(|t| t.kind == kind)
                .map(TrackSelection::track_ref)
                .collect();
            spec.extracts.retain(|e| match e.subject() {
                ExtractRef::Track(track) => !of_kind.contains(&track),
                // a metadata file has its own pill
                ExtractRef::Attachment(_)
                | ExtractRef::Rpu(_)
                | ExtractRef::Hdr10Plus(_)
                | ExtractRef::Chapters => true,
            });
        }
        Message::ExtractNoneAttachments => extract_attachments(spec, sources, None),
        Message::ExtractRpu(track) => extract_metadata(spec, ExtractRef::Rpu(track)),
        Message::ExtractHdr10Plus(track) => extract_metadata(spec, ExtractRef::Hdr10Plus(track)),
        Message::Title(title) => set_title(spec, sources, title),
        Message::EditName(track) => {
            end_typing(state, spec, sources);
            let field = RowField::TrackName(track);
            state.typing_in = Some(field);
            return operation::focus(field.id());
        }
        Message::EditChapterName(index) => {
            end_typing(state, spec, sources);
            let field = RowField::ChapterName(index);
            state.typing_in = Some(field);
            return operation::focus(field.id());
        }
        Message::EditChapterTime(index) => {
            end_typing(state, spec, sources);
            return open_time_field(state, spec, &sources[0].chapters, index);
        }
        Message::TypingDone | Message::TypingFocus(_) => {}
        Message::Pressed => {
            // the field goes with its row: a reset from the jobs pane may have
            // excluded or removed it without a message here
            let has_row = |field: &RowField| match *field {
                RowField::TrackName(track) => spec.tracks.iter().any(|t| t.track_ref() == track),
                RowField::ChapterName(index) | RowField::ChapterTime(index) => {
                    let rows = spec.chapters.rows_to_edit(&sources[0].chapters);
                    rows.is_some_and(|rows| index < rows.len())
                }
            };
            match state.typing_in.filter(has_row) {
                Some(field) => {
                    return operation::is_focused(field.id()).map(Message::TypingFocus);
                }
                None => state.end_typing(),
            }
        }
        Message::ChapterName(index, name) => {
            spec.chapters.rename(index, name, &sources[0].chapters);
        }
        Message::ChapterTimeTyped(typed) => state.time_draft = typed,
        Message::ChapterStart(index, start) => {
            spec.chapters.move_row(index, start, &sources[0].chapters);
        }
        Message::AddChapter => {
            let input = &sources[0].chapters;
            if let Some(index) = spec.chapters.add_row(input) {
                let row = CursorRow::Chapter(index);
                let shown = reveal(row.id());
                state.cursor = Some(row);
                let field = RowField::ChapterTime(index).id();
                // the new chapter's time is a guess, so what is typed takes
                // its place
                return Task::batch([
                    shown,
                    open_time_field(state, spec, input, index),
                    operation::select_all(field),
                ]);
            }
        }
        Message::RemoveChapter(index) => {
            spec.chapters.remove_row(index, &sources[0].chapters);
        }
        Message::NumberChapterNames => spec.chapters.number_names(&sources[0].chapters),
        Message::ClearChapterNames => spec.chapters.clear_names(&sources[0].chapters),
        Message::RemoveAllChapters => spec.chapters = ChapterPlan::Drop,
        Message::DismissChapterFile => state.refused_chapter_file = None,
        Message::ExtractChapters => {
            let set = !extracts(spec, ExtractRef::Chapters);
            extract_chapters(spec, set);
        }
        Message::Name(track, name) => {
            let mut tracks = Tracks {
                spec,
                parked,
                order,
                sources,
            };
            tracks.set_name(track, name);
        }
        Message::Language(track, language) => {
            state.language_open = None;
            state.language_typing = false;
            // the box does not say that it closed when one was picked
            state.reset_picker();
            let mut tracks = Tracks {
                spec,
                parked,
                order,
                sources,
            };
            tracks.set_language(track, language.tag);
        }
        // drop whatever was typed so the next picker opens clean
        Message::LanguagePickerClosed => {
            state.language_open = None;
            state.language_typing = false;
            state.reset_picker();
        }
        Message::LanguagePickerOpened => state.language_typing = true,
        Message::LanguageTyped(typed) => state.rank_picker(&typed),
        Message::Hover(track, entered) => state.hover(track, entered),
        Message::PointerLeftMap => state.clear_hover(),
        // the app opens the page
        Message::Details(_) | Message::OpenParameterEditor(_) => {}
    }

    keep_unextracted_derived(spec, parked, order, sources);

    Task::none()
}

/// Ends the typing in a row's field. A chapter's time that was typed is
/// entered: the chapter moves to it where it reads as a time
fn end_typing(state: &mut State, spec: &mut RemuxSpec, sources: &[MediaInfo]) {
    if let (Some(RowField::ChapterTime(index)), Some(input)) = (state.typing_in, sources.first()) {
        (spec.chapters).move_row_to_typed(index, &state.time_draft, &input.chapters);
    }

    state.end_typing();
}

/// Makes the time of the chapter at `index` a field that holds the time
/// its row shows
fn open_time_field(
    state: &mut State,
    spec: &RemuxSpec,
    input: &SourceChapters,
    index: usize,
) -> Task<Message> {
    let rows = spec.chapters.rows_to_edit(input).unwrap_or_default();
    let Some(row) = rows.iter().find(|row| row.index == index) else {
        return Task::none();
    };
    let field = RowField::ChapterTime(index);
    state.typing_in = Some(field);
    state.time_draft = shown_time(row.start);

    operation::focus(field.id())
}

/// Undo the edit behind one planned change, the jobs pane's `↺`
pub fn reset(state: &mut State, edits: &mut Edits, sources: &[MediaInfo], change: &Change) {
    let Edits {
        spec,
        parked,
        order,
        kept_settings,
        asked,
        replaced_covers,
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
            // the default of an extra is always demoted. An excluded track
            // is reset too, so it brings no old default back
            let class = spec.tracks.iter_mut().chain(parked.iter_mut());
            for track in class.filter(|t| t.kind == *kind) {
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
        Change::Transform {
            track,
            kind,
            change,
            ..
        } => {
            // a track's encode and its sync have a line each, and each
            // line takes back its own intent. A derived track is made of
            // its encode alone, so its encode line removes the track
            match (change, spec.transform(*track).cloned()) {
                (TransformChange::AudioEncode { .. }, _) if track.is_derived() => {
                    remove(spec, parked, order, *track);
                }
                // an encode's line takes the encode back, with what it held
                // for the encoders it left. So does a Dolby Vision line
                // without a Dolby Vision intent, since it shows the pass the
                // encode implies
                (
                    TransformChange::AudioEncode { .. } | TransformChange::VideoEncode { .. },
                    Some(intents),
                )
                | (
                    TransformChange::DolbyVision { .. },
                    Some(
                        intents @ Intents::Video(VideoIntents {
                            dolby_vision: None, ..
                        }),
                    ),
                ) => {
                    follow_codec(spec, parked, sources, *track, |spec| {
                        set_intents(spec, *track, intents.without_encode());
                    });
                    kept_settings.retain(|kept| kept.track != *track);
                }
                (TransformChange::TrackSync(_), Some(intents)) => {
                    set_intents(spec, *track, intents.with_sync(None));
                }
                // a Dolby Vision or HDR10+ line takes back every video intent
                // but the encode. A bare stream's track is extracted only
                // while it is converted
                (_, Some(Intents::Video(video))) => {
                    asked.retain(|asked| asked.track != *track);
                    let encode_alone = VideoIntents {
                        encode: video.encode,
                        ..VideoIntents::default()
                    };
                    follow_codec(spec, parked, sources, *track, |spec| {
                        set_intents(spec, *track, Intents::Video(encode_alone));
                    });
                }
                _ => spec.transforms.retain(|t| t.track != *track),
            }
            // the text typed for it, alone or with its class, goes too
            for scope in [Scope::Track(*track), Scope::Class(*kind)] {
                if let Some(pane) = state.pane_in(scope) {
                    pane.drafts = Default::default();
                }
            }
        }
        Change::Extract { track, .. } => {
            drop_extraction(spec, ExtractRef::Track(*track));
        }
        Change::ExtractAttachment { id, .. } => {
            drop_extraction(spec, ExtractRef::Attachment(*id));
        }
        Change::ExtractRpu { track, .. } => {
            drop_extraction(spec, ExtractRef::Rpu(*track));
        }
        Change::ExtractHdr10Plus { track, .. } => {
            drop_extraction(spec, ExtractRef::Hdr10Plus(*track));
        }
        Change::Chapters(_) => {
            spec.chapters = ChapterPlan::Keep;
            state.end_chapter_typing();
        }
        Change::ExtractChapters { .. } => {
            drop_extraction(spec, ExtractRef::Chapters);
        }
        Change::DropAttachment { id, .. } => keep_attachment(spec, *id),
        Change::Attach { path, .. } => detach(spec, replaced_covers, sources, path),
    }

    keep_unextracted_derived(spec, parked, order, sources);
    state.close_missing(order);
    follow_the_encoder_lines(state, edits);
}

/// Whether `change` has an edit of `spec` behind it for `reset` to take
/// back. A Dolby Vision line of a track with neither a Dolby Vision intent
/// nor an encode has none. The output's container gives that line: the
/// record a bare stream's track gains in Matroska
pub fn has_edit_behind(spec: &RemuxSpec, change: &Change) -> bool {
    let Change::Transform {
        track,
        change: TransformChange::DolbyVision { .. },
        ..
    } = change
    else {
        return true;
    };

    match spec.transform(*track) {
        Some(Intents::Video(set)) => set.dolby_vision.is_some() || set.encode.is_some(),
        _ => false,
    }
}

/// Matches the Dolby Vision set of each track that went into WebM or out
/// of it since the last match (`Edits::kept_in_webm`). Every edit comes
/// here once the destination follows it: a picked output, a destination
/// brought back, the end of in-place consent, and a track included again.
/// Returns whether a set changed.
///
/// Into WebM, the set an encode made is dropped. An encode into WebM leaves
/// the track's RPUs out itself. A set of the user's that the output refuses
/// is parked, and the track is left with no set. Validation then refuses a
/// copy of a track with Dolby Vision until the user removes it.
///
/// Out of WebM, a parked set comes back while the track still has no set.
/// A set of the user's since then stays, and the parked one is dropped. An
/// encode that needs a set and has none gets one, as an encode that starts
/// does
pub fn match_dolby_vision_to_webm(edits: &mut Edits, context: &PlanContext) -> bool {
    let kept_in_webm: Vec<TrackRef> = (edits.order.iter().copied())
        .filter(|&track| edits.keeps_in_webm(track))
        .collect();
    let order = &edits.order;
    edits
        .dv_parked_for_webm
        .retain(|(track, _)| order.contains(track));
    let mut tracks: Vec<TrackRef> = Vec::new();
    let transformed = edits.spec.transforms.iter().map(|t| t.track);
    for track in transformed.chain(edits.dv_parked_for_webm.iter().map(|(track, _)| *track)) {
        if !tracks.contains(&track) {
            tracks.push(track);
        }
    }

    let mut changed = false;
    for track in tracks {
        let into_webm = kept_in_webm.contains(&track);
        let moved = into_webm != edits.kept_in_webm.contains(&track);
        if !moved {
            continue;
        }
        let mut video = match edits.spec.transform(track) {
            Some(Intents::Video(video)) => video.clone(),
            Some(_) => continue,
            None => VideoIntents::default(),
        };
        // a change of the Dolby Vision set leaves the job's read of the
        // file as it is
        let intents = Intents::Video(video.clone());
        let read = probe_as_the_job_reads(&edits.spec, context, track, Some(&intents));
        let Some(probe) = read.as_deref() else {
            continue;
        };

        let before = video.clone();
        match into_webm {
            true => leave_dolby_vision_out_of_webm(edits, track, probe, &mut video),
            false => bring_parked_dolby_vision_back(edits, track, probe, &mut video),
        }

        let own = video.dolby_vision.clone();
        processing::match_dolby_vision_to_output(
            &mut video,
            probe,
            track,
            &context.files,
            into_webm,
        );
        let made = made_by_encode(own.as_ref(), video.dolby_vision.clone());
        edits.dv_by_encode.extend(made.map(|set| (track, set)));

        if video != before {
            set_intents(&mut edits.spec, track, Intents::Video(video));
            changed = true;
        }
    }

    edits.kept_in_webm = kept_in_webm;

    changed
}

/// Takes out of `video`, the intents of `track` of `probe`, the Dolby
/// Vision set that a WebM output takes no RPUs of. A set of the user's is
/// parked in `edits`. Of a set an encode made, only the user's edits are
fn leave_dolby_vision_out_of_webm(
    edits: &mut Edits,
    track: TrackRef,
    probe: &MediaInfo,
    video: &mut VideoIntents,
) {
    let made = (edits.dv_by_encode.iter())
        .position(|(t, set)| *t == track && video.dolby_vision.as_ref() == Some(set));
    if let Some(at) = made {
        let (_, set) = edits.dv_by_encode.remove(at);
        video.dolby_vision = None;
        if let Some(own) = without_encode(set) {
            park_for_webm(edits, track, own);
        }
        return;
    }

    let Some(probed) = probe.video(track.id) else {
        return;
    };
    let refused_by_webm = (video.dolby_vision.as_ref())
        .is_some_and(|dv| webm_rules_out(dv.target, probed, Some(video), true));
    if let Some(set) = video.dolby_vision.take_if(|_| refused_by_webm) {
        park_for_webm(edits, track, set);
    }
}

/// Keeps `set` of `track` for when the track leaves WebM
fn park_for_webm(edits: &mut Edits, track: TrackRef, set: DolbyVision) {
    edits.dv_parked_for_webm.retain(|(t, _)| *t != track);
    edits.dv_parked_for_webm.push((track, set));
}

/// Gives `track`, which goes toward a goal, the set back that was parked
/// while it went into WebM, once it no longer does. A set that holds the
/// goal alone gives way to it, since the goal is decided again
pub(super) fn bring_back_from_webm(edits: &mut Edits, context: &PlanContext, track: TrackRef) {
    let is_parked = edits.dv_parked_for_webm.iter().any(|(of, _)| *of == track);
    if !is_parked || edits.keeps_in_webm(track) {
        return;
    }
    let intents = edits.spec.transform(track).cloned();
    let intents = intents.unwrap_or(Intents::Video(VideoIntents::default()));
    let read = probe_as_the_job_reads(&edits.spec, context, track, Some(&intents));
    if let (Intents::Video(mut video), Some(probe)) = (intents, read.as_deref()) {
        (video.dolby_vision).take_if(|set| without_encode(set.clone()).is_none());
        bring_parked_dolby_vision_back(edits, track, probe, &mut video);
        set_intents(&mut edits.spec, track, Intents::Video(video));
    }
}

/// Gives `video`, the intents of `track` of `probe`, back the Dolby Vision
/// set parked in `edits` when the track went into WebM. A set made since
/// then stays, and the parked one is dropped. The parked set is dropped
/// beside an encode that keeps the metadata from changing too.
/// `processing::edited` drops the pane's sets there
fn bring_parked_dolby_vision_back(
    edits: &mut Edits,
    track: TrackRef,
    probe: &MediaInfo,
    video: &mut VideoIntents,
) {
    let parked = (edits.dv_parked_for_webm.iter()).position(|(t, _)| *t == track);
    let Some((_, set)) = parked.map(|at| edits.dv_parked_for_webm.remove(at)) else {
        return;
    };

    if metadata_changes_allowed(probe, track, Some(video)) {
        video.dolby_vision.get_or_insert(set);
    }
}

/// Whether `set`, the video intents of `track` of `probe`, lets the
/// track's metadata change (`encode_allows_metadata_changes`). `probe` is
/// the track's file as the job reads it (`probe_as_the_job_reads`). `false`
/// for a track the probe has no video of, for which the pane shows no
/// section
fn metadata_changes_allowed(
    probe: &MediaInfo,
    track: TrackRef,
    set: Option<&VideoIntents>,
) -> bool {
    let probed = probe.video(track.id);

    probed.is_some_and(|probed| encode_allows_metadata_changes(probed, set, &probe.container))
}

/// Back to the identity remux; only the destination survives, with
/// in-place consent ended
pub fn reset_all(state: &mut State, edits: &mut Edits, sources: &mut Vec<MediaInfo>) {
    sources.truncate(1);
    edits.reset(&sources[0]);
    state.close_missing(&edits.order);
    state.end_chapter_typing();
    if let Some(pane) = state.processing.as_mut() {
        pane.drafts = Default::default();
    }

    follow_the_encoder_lines(state, edits);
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

/// Attach a picked file. If it's an image, it will be attached under its reserved
/// cover name.
pub fn attach(edits: &mut Edits, sources: &[MediaInfo], path: PathBuf) {
    // the same file twice is one row
    detach(&mut edits.spec, &mut edits.replaced_covers, sources, &path);
    let name = cover_name(&path).ok();
    if let Some(slot) = name.as_deref().and_then(cover_slot) {
        // new cover overrides any existing attachment with the same slot
        let own = covers_in(sources, slot);
        let attachments = &mut edits.spec.attachments;
        let before = attachments.len();
        attachments.retain(|a| match a {
            AttachmentSelection::Attach { name, .. } => {
                name.as_deref().and_then(cover_slot) != Some(slot)
            }
            AttachmentSelection::Keep(_) => true,
        });
        // the covers that the attached one replaced now wait for this one
        if attachments.len() == before {
            edits.replaced_covers.retain(|id| !own.contains(id));
        }
        let gone = attachments.extract_if(
            ..,
            |a| matches!(a, AttachmentSelection::Keep(id) if own.contains(id)),
        );
        edits.replaced_covers.extend(gone.filter_map(|a| match a {
            AttachmentSelection::Keep(id) => Some(id),
            AttachmentSelection::Attach { .. } => None,
        }));
    }
    edits
        .spec
        .attachments
        .push(AttachmentSelection::Attach { path, name });
}

/// The input's own covers that fill `slot`
fn covers_in(sources: &[MediaInfo], slot: &str) -> Vec<u64> {
    let own = sources.first().into_iter().flat_map(|of| &of.attachments);
    let covers = own.filter(|of| of.filename.as_deref().and_then(cover_slot) == Some(slot));

    covers.map(|of| of.id).collect()
}

/// Takes the attached file at `path` out of the output. The input's cover
/// that it took the place of, one of `replaced`, is kept again
pub fn detach(spec: &mut RemuxSpec, replaced: &mut Vec<u64>, sources: &[MediaInfo], path: &Path) {
    let is_it = |a: &mut AttachmentSelection| matches!(a, AttachmentSelection::Attach { path: p, .. } if same_path(p, path));
    let gone: Vec<AttachmentSelection> = spec.attachments.extract_if(.., is_it).collect();
    for attached in gone {
        let AttachmentSelection::Attach { name, .. } = attached else {
            continue;
        };
        let Some(slot) = name.as_deref().and_then(cover_slot) else {
            continue;
        };
        let own = covers_in(sources, slot);
        for id in replaced.extract_if(.., |id| own.contains(id)) {
            keep_attachment(spec, id);
        }
    }
}

/// Takes the chapters that the chapter file at `path` holds in place of
/// the output's. `file` is what was read of it
pub fn import_chapters(
    edits: &mut Edits,
    context: &mut PlanContext,
    path: PathBuf,
    file: ChapterFile,
) {
    let Some(input) = context.sources.first() else {
        return;
    };
    let plan = ChapterPlan::of_imported(&path, &file, &input.chapters);
    // the plan and the job read a chapter file's chapters from the context
    if plan.file().is_some() {
        context.chapter_files.insert(path, Ok(file));
    }

    edits.spec.chapters = plan;
}

/// Removes a track that was added to the file (`remove`)
pub fn remove_track(edits: &mut Edits, track: TrackRef) {
    remove(&mut edits.spec, &mut edits.parked, &mut edits.order, track);
}

/// Removes a borrowed track or a derived track from the spec. A borrowed
/// track takes its derived tracks along. An input track stays
fn remove(
    spec: &mut RemuxSpec,
    parked: &mut Vec<TrackSelection>,
    order: &mut Vec<TrackRef>,
    track: TrackRef,
) {
    if track.source == 0 && !track.is_derived() {
        return;
    }

    let is_removed = |r: TrackRef| r == track || (!track.is_derived() && r.base() == track);
    spec.tracks.retain(|t| !is_removed(t.track_ref()));
    parked.retain(|t| !is_removed(t.track_ref()));
    order.retain(|r| !is_removed(*r));
    // the track's stream, RPUs and HDR10+
    spec.extracts
        .retain(|e| !e.subject().track().is_some_and(is_removed));
    spec.transforms.retain(|t| !is_removed(t.track));
}

/// Keep each excluded derived track that is not extracted. A derived
/// track is made of its encode alone. An excluded derived track that is
/// not extracted writes nothing. Only its × removes it
pub(super) fn keep_unextracted_derived(
    spec: &mut RemuxSpec,
    parked: &mut Vec<TrackSelection>,
    order: &[TrackRef],
    sources: &[MediaInfo],
) {
    let extracted = |track| {
        let subject = ExtractRef::Track(track);
        spec.extracts.iter().any(|e| e.subject() == subject)
    };
    let unextracted: Vec<TrackRef> = (parked.iter())
        .map(TrackSelection::track_ref)
        .filter(|track| track.is_derived() && !extracted(*track))
        .collect();

    include_parked(spec, parked, order, sources, |t| {
        unextracted.contains(&t.track_ref())
    });
}

/// Put each parked track `is_included` picks back among the kept ones
fn include_parked(
    spec: &mut RemuxSpec,
    parked: &mut Vec<TrackSelection>,
    order: &[TrackRef],
    sources: &[MediaInfo],
    mut is_included: impl FnMut(&TrackSelection) -> bool,
) {
    let back: Vec<TrackSelection> = parked.extract_if(.., |t| is_included(t)).collect();
    for selection in back {
        include(spec, order, selection, sources);
    }
}

/// Take the extraction of `subject` out; returns true if it was there
fn drop_extraction(spec: &mut RemuxSpec, subject: ExtractRef) -> bool {
    let before = spec.extracts.len();
    spec.extracts.retain(|e| e.subject() != subject);

    spec.extracts.len() < before
}

fn extracts(spec: &RemuxSpec, subject: ExtractRef) -> bool {
    spec.extracts.iter().any(|e| e.subject() == subject)
}

/// Has the output's chapters written to a file of their own at the derived
/// path, or no more. One that they are written to already stays
pub fn extract_chapters(spec: &mut RemuxSpec, set: bool) {
    if !set {
        drop_extraction(spec, ExtractRef::Chapters);
    } else if !extracts(spec, ExtractRef::Chapters) {
        let path = chapters_path(spec, &extract_folder(spec));
        spec.extracts.push(Extraction::chapters(path));
    }
}

/// Where an attachment goes when it is extracted into a folder
pub type AttachmentPath = fn(&RemuxSpec, &Path, &Attachment) -> PathBuf;

/// Has every attachment of the input written to a file of its own, where
/// `to` says, or none. One that is written to a file already stays
pub fn extract_attachments(
    spec: &mut RemuxSpec,
    sources: &[MediaInfo],
    to: Option<AttachmentPath>,
) {
    let Some(path_of) = to else {
        spec.extracts
            .retain(|e| !matches!(e.subject(), ExtractRef::Attachment(_)));
        return;
    };
    if !sources[0].container.extraction_reads_attachments() {
        return;
    }

    let folder = extract_folder(spec);
    for a in &sources[0].attachments {
        if !extracts(spec, ExtractRef::Attachment(a.id)) {
            let path = path_of(spec, &folder, a);
            spec.extracts.push(Extraction::attachment(a.id, path));
        }
    }
}

/// Whether the file writes `track` to a file of its own. `None` for a track
/// that cannot be written so
pub fn extracts_track(edits: &Edits, context: &PlanContext, track: TrackRef) -> Option<bool> {
    if extracts(&edits.spec, ExtractRef::Track(track)) {
        return Some(true);
    }
    let mut selections = edits.spec.tracks.iter().chain(&edits.parked);
    let selection = selections.find(|selection| selection.track_ref() == track)?;

    extractable(&edits.spec, &context.sources, selection).then_some(false)
}

/// Has the file write `track` to a file of its own, or no longer
pub fn extract_track(edits: &mut Edits, context: &PlanContext, track: TrackRef, on: bool) {
    let Edits {
        spec,
        parked,
        order,
        ..
    } = edits;
    let subject = ExtractRef::Track(track);
    match (on, extracts(spec, subject)) {
        (true, false) => {
            if let Some(path) = extract_path(spec, parked, &context.sources, track) {
                spec.extracts.push(Extraction::track(track, path));
            }
        }
        (false, true) => {
            drop_extraction(spec, subject);
            keep_unextracted_derived(spec, parked, order, &context.sources);
        }
        (true, true) | (false, false) => {}
    }
}

/// Has the file write the RPUs or the HDR10+ that `subject` names to a file
/// of its own, or no longer
pub fn extract_metadata_of(edits: &mut Edits, subject: ExtractRef, on: bool) {
    if extracts(&edits.spec, subject) != on {
        extract_metadata(&mut edits.spec, subject);
    }
}

/// Clear the RPU or HDR10+ extraction of `subject`, or set it at its
/// derived path
fn extract_metadata(spec: &mut RemuxSpec, subject: ExtractRef) {
    if drop_extraction(spec, subject) {
        return;
    }
    let Some(path) = metadata_path(spec, &extract_folder(spec), subject) else {
        return;
    };

    spec.extracts.push(match subject {
        ExtractRef::Rpu(track) => Extraction::rpu(track, path),
        ExtractRef::Hdr10Plus(track) => Extraction::hdr10plus(track, path),
        ExtractRef::Track(_) | ExtractRef::Attachment(_) | ExtractRef::Chapters => return,
    });
}

/// The extension an extraction of `track` gets from the track's codec in
/// the output of `spec`. `common` is the track as probed
fn extraction_extension(
    spec: &RemuxSpec,
    track: TrackRef,
    common: &TrackCommon,
) -> Option<&'static str> {
    output_codec_id(spec, track, common).and_then(extension)
}

/// Apply `edit` to the spec. The extraction of `track` then takes the
/// extension of the codec that the edit leaves the track with. An
/// extraction the track can no longer have is dropped
fn follow_codec(
    spec: &mut RemuxSpec,
    parked: &[TrackSelection],
    sources: &[MediaInfo],
    track: TrackRef,
    edit: impl FnOnce(&mut RemuxSpec),
) {
    let Some(common) = source_track(sources, track) else {
        edit(spec);
        return;
    };
    let before = extraction_extension(spec, track, common);
    edit(spec);
    let after = extraction_extension(spec, track, common);
    replace_extraction_extension(spec, track, before, after);

    let mut selections = spec.tracks.iter().chain(parked);
    let selection = selections.find(|t| t.track_ref() == track);
    if selection.is_some_and(|s| !extractable(spec, sources, s)) {
        drop_extraction(spec, ExtractRef::Track(track));
    }
}

/// Give the extraction of `track` the extension `to` when its path ends in
/// `from`. An edit of the track's codec changes the format of its file. A
/// path with another extension was picked by the user. It keeps its
/// extension
fn replace_extraction_extension(
    spec: &mut RemuxSpec,
    track: TrackRef,
    from: Option<&str>,
    to: Option<&str>,
) {
    let (Some(from), Some(to)) = (from, to) else {
        return;
    };
    let subject = ExtractRef::Track(track);
    let others: Vec<PathBuf> = (spec.extracts.iter())
        .filter(|e| e.subject() != subject)
        .map(|e| e.path().to_owned())
        .collect();
    for extraction in spec.extracts.iter_mut().filter(|e| e.subject() == subject) {
        let path = extraction.path_mut();
        if path.extension().is_some_and(|ext| ext == from) {
            path.set_extension(to);
            // a taken name gets the track's ref, as a new extraction's does
            if others.iter().any(|other| same_path(other, path)) {
                let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                path.set_file_name(format!("{stem}.{track}.{to}"));
            }
        }
    }
}

/// Gives `track`, kept or in `parked`, this sync, or none
pub fn set_sync(
    spec: &mut RemuxSpec,
    parked: &[TrackSelection],
    track: TrackRef,
    sync: Option<TrackSync>,
) {
    let mut selections = spec.tracks.iter().chain(parked);
    let Some(selection) = selections.find(|of| of.track_ref() == track) else {
        return;
    };
    let kind = selection.kind;
    let intents = spec.transform(track).cloned();
    let intents = intents.unwrap_or_else(|| Intents::of(kind));

    set_intents(spec, track, intents.with_sync(sync));
}

/// Replace the track's intents, in place. An empty set takes the entry
/// out
pub(super) fn set_intents(spec: &mut RemuxSpec, track: TrackRef, intents: Intents) {
    let at = spec.transforms.iter().position(|t| t.track == track);
    match (at, intents.is_empty()) {
        (Some(at), true) => {
            spec.transforms.remove(at);
        }
        (Some(at), false) => spec.transforms[at].intents = intents,
        (None, false) => spec.transforms.push(TrackTransform { track, intents }),
        (None, true) => {}
    }
}

/// The folder a new extraction goes to
fn extract_folder(spec: &RemuxSpec) -> PathBuf {
    shared_folder(spec)
        .or_else(|| spec.input.parent())
        .unwrap_or(Path::new(""))
        .to_owned()
}

/// Where a new extraction of `r` goes
fn extract_path(
    spec: &RemuxSpec,
    parked: &[TrackSelection],
    sources: &[MediaInfo],
    r: TrackRef,
) -> Option<PathBuf> {
    let selection = spec
        .tracks
        .iter()
        .chain(parked)
        .find(|t| t.track_ref() == r)
        .filter(|s| extractable(spec, sources, s))?;

    derived_path(
        spec,
        sources,
        &extract_folder(spec),
        source_track(sources, r)?,
        selection,
    )
}

/// Whether the track can be written to a file of its own, as the output
/// of `spec` would carry it. The extraction writes it out of a Matroska file.
/// ffmpeg writes an encoded track out of any file. The last pass writes
/// the converted track of a bare HEVC stream or an IVF file
pub(super) fn extractable(
    spec: &RemuxSpec,
    sources: &[MediaInfo],
    selection: &TrackSelection,
) -> bool {
    let r = selection.track_ref();
    let found = sources.get(r.source).zip(source_track(sources, r));

    found.is_some_and(|(probe, track)| extraction_refusal(spec, probe, r, track).is_none())
}

/// Put a parked track back among the kept ones, where the rows have it. If
/// a new track was made default in the mean time, keep that
pub(super) fn include(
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

/// Keeps every attachment of the input
pub fn keep_attachments(spec: &mut RemuxSpec, sources: &[MediaInfo]) {
    for a in &sources[0].attachments {
        keep_attachment(spec, a.id);
    }
}

/// Excludes every attachment of the input, those too that an attached cover
/// `replaced`. The attached files stay
pub fn exclude_attachments(spec: &mut RemuxSpec, replaced: &mut Vec<u64>) {
    replaced.clear();
    spec.attachments
        .retain(|a| !matches!(a, AttachmentSelection::Keep(_)));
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

/// The probed track of `r` among `sources`. A derived track's ref finds
/// the track it is derived from
pub fn probed_track(sources: &[MediaInfo], r: TrackRef) -> Option<&Track> {
    sources
        .get(r.source)?
        .tracks
        .iter()
        .find(|t| t.common().is_some_and(|c| u64::from(c.index) == r.id))
}

/// The probed track behind `r`
pub(super) fn source_track(sources: &[MediaInfo], r: TrackRef) -> Option<&TrackCommon> {
    probed_track(sources, r).and_then(Track::common)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use remuxkit_core::changes::changes;
    use remuxkit_core::probe::{Attachment, BitstreamInfo, DvProfile, Mp4Answer, Mp4Refusal};
    use remuxkit_core::spec::{
        AudioCodec, AudioEncode, AudioIntents, ChapterChange, Destination, DolbyVision, DvTarget,
        ListedChapters, Offer, Preset, SpecError, TrackFlag, TrackSync, VideoCodec, VideoEncoder,
        VideoIntents, X265Preset,
    };
    use remuxkit_core::testing::{
        self, dolby_vision_7, info, jpeg_file, mp4_extraction_facts, png_file, subtitle,
    };

    use remuxkit_core::encoder_parameters::SavedSets;

    use super::*;
    use crate::workbench::processing::{AudioEdit, Shared, SyncField, VideoEdit};
    use crate::workbench::set::edited_text;
    use crate::workbench::{file_tags, languages};

    /// The format ffprobe names an MP4 file by
    const MP4: &str = "mov,mp4,m4a,3gp,3g2,mj2";

    /// A file open in the workbench, driven as the app drives it
    struct Bench {
        state: State,
        context: PlanContext,
        edits: Edits,
    }

    impl Bench {
        fn new(sources: Vec<MediaInfo>) -> Bench {
            Bench {
                state: State::default(),
                edits: Edits::new(RemuxSpec::keeping_all(&sources[0], "in.mkv", "out.mkv")),
                context: PlanContext {
                    sources,
                    ..PlanContext::default()
                },
            }
        }

        /// `update`, dropping the task as to not trigger `must_use` lints
        fn send(&mut self, message: Message) {
            let _ = update(&mut self.state, &mut self.edits, &self.context, message);
        }

        /// What a session's refresh does to the edits after each edit
        fn refresh(&mut self) {
            self.edits.sync_destination_and_dolby_vision(&self.context);
        }

        fn reset(&mut self, change: &Change) {
            reset(
                &mut self.state,
                &mut self.edits,
                &self.context.sources,
                change,
            );
        }

        fn reset_all(&mut self) {
            reset_all(&mut self.state, &mut self.edits, &mut self.context.sources);
        }

        fn add(&mut self, kind: TrackKind, path: &str, info: MediaInfo) -> bool {
            add(
                &mut self.edits,
                &mut self.context.sources,
                kind,
                path.into(),
                info,
            )
        }

        fn attach(&mut self, path: PathBuf) {
            attach(&mut self.edits, &self.context.sources, path);
        }
    }

    /// An `en` track, so `file_tags` has something to list
    fn audio(index: u32, default: bool) -> Track {
        let mut track = testing::audio(index);
        if let Track::Audio(a) = &mut track {
            a.common.language_ietf = Some("en".to_owned());
            a.common.default = default;
        }
        track
    }

    /// Three audio tracks, the first the file's default
    fn file() -> Bench {
        Bench::new(vec![info(vec![
            audio(1, true),
            audio(2, false),
            audio(3, false),
        ])])
    }

    fn input(id: u64) -> TrackRef {
        TrackRef::input(id)
    }

    fn borrowed(id: u64) -> TrackRef {
        TrackRef::new(1, id)
    }

    fn refs(spec: &RemuxSpec) -> Vec<TrackRef> {
        spec.tracks.iter().map(TrackSelection::track_ref).collect()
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

    /// `file()` as a Matroska file whose tracks the extraction can write
    fn extractable_file() -> Bench {
        let mut b = file();
        matroska(&mut b.context.sources[0]);
        b
    }

    fn matroska(info: &mut MediaInfo) {
        info.container.format = Some("matroska,webm".to_owned());
        for t in &mut info.tracks {
            let common = match t {
                Track::Video(v) => &mut v.common,
                Track::Audio(a) => {
                    a.common.codec_id = Some("A_AC3".to_owned());
                    &mut a.common
                }
                Track::Subtitle(s) => &mut s.common,
                _ => continue,
            };
            common.number = Some(u64::from(common.index) + 1);
        }
    }

    /// A Matroska file whose video is profile 7, the transform's subject
    fn dolby_vision_file() -> Bench {
        let mut b = Bench::new(vec![info(vec![dolby_vision_7(0), audio(1, true)])]);
        matroska(&mut b.context.sources[0]);
        b
    }

    fn dv81() -> Intents {
        Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            hdr10plus: None,
            encode: None,
        })
    }

    /// The Dolby Vision switch of `track`, which starts the conversion at
    /// the first target the fixture offers: profile 8.1
    fn convert(track: TrackRef, on: bool) -> Message {
        Message::VideoEdit(track, VideoEdit::DolbyVision(on))
    }

    fn extracted(spec: &RemuxSpec) -> Vec<(TrackRef, &Path)> {
        spec.extracts
            .iter()
            .filter_map(|e| match e {
                Extraction::Track { track, path } => Some((*track, path.as_path())),
                Extraction::Attachment { .. }
                | Extraction::Rpu { .. }
                | Extraction::Hdr10Plus { .. }
                | Extraction::Chapters { .. } => None,
            })
            .collect()
    }

    /// `file()` with a cover and two fonts attached
    fn file_with_attachments() -> Bench {
        let mut b = file();
        b.context.sources[0].attachments = vec![
            attached(1, "cover.jpg", "image/jpeg"),
            attached(2, "a.ttf", "font/ttf"),
            attached(3, "b.ttf", "font/ttf"),
        ];
        b.edits = Edits::new(RemuxSpec::keeping_all(
            &b.context.sources[0],
            "in.mkv",
            "out.mkv",
        ));
        b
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
    fn the_cursor_walks_the_group_rows_and_the_tracks() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file();
        let key = |b: &mut Bench, key| b.send(Message::TableKey(key));
        key(&mut b, TableKey::Keep);
        assert_eq!(ids(&b.edits.spec), [1, 2, 3], "nothing acts unseen");
        assert_eq!(
            b.state.cursor,
            Some(CursorRow::Group(TrackKind::Video)),
            "the first row"
        );

        key(&mut b, TableKey::Down);
        key(&mut b, TableKey::Down);
        key(&mut b, TableKey::Down);
        assert_eq!(b.state.cursor, Some(CursorRow::Track(input(2))));
        key(&mut b, TableKey::Keep);
        assert_eq!(ids(&b.edits.spec), [1, 3]);
        key(&mut b, TableKey::Last);
        key(&mut b, TableKey::Down);
        assert_eq!(
            b.state.cursor,
            Some(CursorRow::Attachments),
            "the last row holds"
        );

        // a press on a row moves the cursor there
        b.send(Message::Toggle(input(1)));
        assert_eq!(b.state.cursor, Some(CursorRow::Track(input(1))));
        key(&mut b, TableKey::Flag(TrackFlag::Forced));
        assert_eq!(ids(&b.edits.spec), [3], "an excluded row has no flags");

        // the group row keeps all, then excludes all
        key(&mut b, TableKey::Up);
        assert_eq!(b.state.cursor, Some(CursorRow::Group(TrackKind::Audio)));
        key(&mut b, TableKey::Keep);
        assert_eq!(ids(&b.edits.spec), [1, 2, 3]);
        key(&mut b, TableKey::Keep);
        assert_eq!(ids(&b.edits.spec), [] as [u64; 0]);
    }

    #[test]
    fn the_keys_reach_the_attachments_and_open_a_language_box() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file_with_attachments();
        let key = |b: &mut Bench, key| b.send(Message::TableKey(key));
        b.send(Message::ToggleAttachment(2));
        assert_eq!(b.state.cursor, Some(CursorRow::Attachment(2)));
        assert_eq!(kept_attachments(&b.edits.spec), [1, 3]);
        key(&mut b, TableKey::Keep);
        assert_eq!(kept_attachments(&b.edits.spec), [1, 2, 3]);

        // the attachments' group row excludes all once all are kept
        key(&mut b, TableKey::Up);
        key(&mut b, TableKey::Up);
        assert_eq!(b.state.cursor, Some(CursorRow::Attachments));
        key(&mut b, TableKey::Keep);
        assert_eq!(kept_attachments(&b.edits.spec), [] as [u64; 0]);

        // L on a kept track arms its language box
        b.send(Message::Toggle(input(1)));
        b.send(Message::Toggle(input(1)));
        key(&mut b, TableKey::Language);
        assert_eq!(b.state.language_open, Some(input(1)));
        b.send(Message::LanguagePickerClosed);
        assert_eq!(b.state.language_open, None);
    }

    #[test]
    fn delete_takes_a_borrowed_row_away_and_the_cursor_stays_in_its_place() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file();
        b.add(TrackKind::Audio, "x.mkv", info(vec![audio(0, false)]));
        b.send(Message::Flags(borrowed(0)));
        assert_eq!(b.state.cursor, Some(CursorRow::Track(borrowed(0))));

        b.send(Message::TableKey(TableKey::Remove));
        assert!(!b.edits.order.contains(&borrowed(0)));
        assert_eq!(
            b.state.cursor,
            Some(CursorRow::Group(TrackKind::Subtitle)),
            "the row in its place"
        );

        // an input track has no ×
        b.send(Message::Flags(input(1)));
        b.send(Message::TableKey(TableKey::Remove));
        assert!(b.edits.order.contains(&input(1)));
    }

    #[test]
    fn alt_and_an_arrow_move_the_track_in_its_class() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file();
        b.send(Message::Toggle(input(1)));
        b.send(Message::Toggle(input(1)));
        assert_eq!(b.state.cursor, Some(CursorRow::Track(input(1))));
        b.send(Message::TableKey(TableKey::MoveDown));
        assert_eq!(b.edits.order, [2, 1, 3].map(input));
        b.send(Message::TableKey(TableKey::MoveUp));
        b.send(Message::TableKey(TableKey::MoveUp));
        assert_eq!(b.edits.order, [1, 2, 3].map(input), "the first place holds");
    }

    #[test]
    fn picking_a_language_collapses_to_keep_when_unchanged() {
        let mut b = file();
        let pick = |tag: &str| {
            languages::entries(&[])
                .into_iter()
                .find(|e| e.tag == tag)
                .unwrap()
        };

        b.send(Message::Language(input(2), pick("et")));
        assert_eq!(b.edits.spec.tracks[1].language.as_deref(), Some("et"));
        b.send(Message::Language(input(2), pick("en")));
        assert_eq!(
            b.edits.spec.tracks[1].language, None,
            "the file already says en"
        );

        b.send(Message::Toggle(input(3)));
        b.send(Message::Language(input(3), pick("et")));
        assert_eq!(
            ids(&b.edits.spec),
            [1, 2],
            "an excluded track takes no language"
        );
    }

    #[test]
    fn a_picked_language_leaves_no_search_behind() {
        let mut b = file();
        let first = |b: &Bench| b.state.language_picker.options()[0].tag.clone();
        let opens_with = first(&b);
        b.send(Message::LanguageTyped("est".to_owned()));
        assert_eq!(first(&b), "et");

        let picked = b.state.language_picker.options()[0].clone();
        b.send(Message::Language(input(2), picked));
        assert_eq!(first(&b), opens_with);
    }

    #[test]
    fn typed_text_becomes_the_smallest_edit() {
        let mut b = file();
        assert_eq!(b.context.sources[0].container.title, None);

        b.send(Message::Title("Mile".to_owned()));
        assert_eq!(b.edits.spec.title, Edit::Set("Mile".to_owned()));
        b.send(Message::Title(String::new()));
        assert_eq!(
            b.edits.spec.title,
            Edit::Keep,
            "nothing over nothing is no edit"
        );

        b.send(Message::Name(input(2), "Commentary".to_owned()));
        assert_eq!(
            b.edits.spec.tracks[1].name,
            Edit::Set("Commentary".to_owned())
        );
        b.send(Message::Name(input(2), String::new()));
        assert_eq!(b.edits.spec.tracks[1].name, Edit::Keep);

        // against a source title, the same text is Keep and nothing is Clear
        assert_eq!(edited_text("Stereo".to_owned(), Some("Stereo")), Edit::Keep);
        assert_eq!(edited_text(String::new(), Some("Stereo")), Edit::Clear);
        assert_eq!(
            edited_text("Mono".to_owned(), Some("Stereo")),
            Edit::Set("Mono".to_owned())
        );

        b.send(Message::Toggle(input(3)));
        b.send(Message::Name(input(3), "gone".to_owned()));
        assert_eq!(
            ids(&b.edits.spec),
            [1, 2],
            "an excluded track takes no name"
        );
    }

    #[test]
    fn excluded_tracks_keep_their_edits_and_do_not_double_a_default() {
        let mut b = file();
        let named = Edit::Set("Commentary".to_owned());
        b.send(Message::Name(input(2), "Commentary".to_owned()));
        b.send(Message::Toggle(input(2)));
        assert_eq!(ids(&b.edits.spec), [1, 3]);
        assert_eq!(b.edits.parked[0].name, named, "parked with its edits");
        b.send(Message::Toggle(input(2)));
        assert_eq!(ids(&b.edits.spec), [1, 2, 3]);
        assert_eq!(b.edits.spec.tracks[1].name, named, "and back with them");
        assert!(b.edits.parked.is_empty());

        // 1 is the file's default: exclude it, promote 2, bring 1 back
        b.send(Message::Toggle(input(1)));
        b.send(Message::Flag(input(2), TrackFlag::Default));
        b.send(Message::Toggle(input(1)));
        assert_eq!(
            b.edits.spec.tracks[0].default,
            Some(false),
            "the promotion stands"
        );
        assert_eq!(b.edits.spec.tracks[1].default, Some(true));
    }

    #[test]
    fn rare_flags_flip_and_the_strip_follows_the_track() {
        let mut b = file();
        b.send(Message::Flags(input(2)));
        assert_eq!(b.state.flags_open, Some(input(2)));
        b.send(Message::Flag(input(2), TrackFlag::Commentary));
        assert_eq!(b.edits.spec.tracks[1].commentary, Some(true));
        b.send(Message::Flag(input(2), TrackFlag::Commentary));
        assert_eq!(
            b.edits.spec.tracks[1].commentary,
            Some(false),
            "against the source, not Keep"
        );

        b.send(Message::Toggle(input(2)));
        assert_eq!(b.state.flags_open, None, "an excluded track's strip closes");
        b.send(Message::Flags(input(3)));
        b.send(Message::Flags(input(3)));
        assert_eq!(b.state.flags_open, None, "pressing again closes");
    }

    #[test]
    fn toggle_excludes_and_restores_in_source_order() {
        let mut b = file();
        b.send(Message::Toggle(input(2)));
        assert_eq!(ids(&b.edits.spec), [1, 3]);
        b.send(Message::Toggle(input(2)));
        assert_eq!(
            ids(&b.edits.spec),
            [1, 2, 3],
            "comes back between its neighbours"
        );
        b.send(Message::Toggle(input(9)));
        assert_eq!(ids(&b.edits.spec), [1, 2, 3], "unknown ids are ignored");
    }

    #[test]
    fn a_moved_row_reorders_the_output_and_stays_put_across_toggles() {
        let mut b = file();
        b.send(Message::Move(input(3), 0));
        assert_eq!(b.edits.order, [3, 1, 2].map(input));
        assert_eq!(ids(&b.edits.spec), [3, 1, 2], "the spec follows the rows");

        b.send(Message::Toggle(input(1)));
        assert_eq!(ids(&b.edits.spec), [3, 2]);
        b.send(Message::Toggle(input(1)));
        assert_eq!(ids(&b.edits.spec), [3, 1, 2], "back where the row is");

        // an excluded row moves too, and comes back where it was put
        b.send(Message::Toggle(input(2)));
        b.send(Message::Move(input(2), 0));
        assert_eq!(b.edits.order, [2, 3, 1].map(input));
        assert_eq!(ids(&b.edits.spec), [3, 1]);
        b.send(Message::Toggle(input(2)));
        assert_eq!(ids(&b.edits.spec), [2, 3, 1]);

        b.send(Message::Move(input(1), 9));
        assert_eq!(
            b.edits.order,
            [2, 3, 1].map(input),
            "past the end is the end"
        );
        b.send(Message::Move(input(9), 0));
        assert_eq!(
            b.edits.order,
            [2, 3, 1].map(input),
            "unknown ids are ignored"
        );
    }

    #[test]
    fn a_move_stays_within_its_class() {
        let mut b = Bench::new(vec![info(vec![
            audio(1, true),
            subtitle(2),
            audio(3, false),
            subtitle(4),
        ])]);

        // the audio rows swap; the subtitle rows keep their slots
        b.send(Message::Move(input(3), 0));
        assert_eq!(b.edits.order, [3, 2, 1, 4].map(input));
        assert_eq!(ids(&b.edits.spec), [3, 2, 1, 4]);
        b.send(Message::Move(input(2), 1));
        assert_eq!(
            b.edits.order,
            [3, 4, 1, 2].map(input),
            "swapped within their slots"
        );
    }

    #[test]
    fn keep_all_and_exclude_all_work_per_class() {
        let mut b = file();
        b.send(Message::ExcludeAll(TrackKind::Audio));
        assert!(b.edits.spec.tracks.is_empty());
        b.send(Message::ExcludeAll(TrackKind::Video));
        b.send(Message::KeepAll(TrackKind::Video));
        assert!(
            b.edits.spec.tracks.is_empty(),
            "other classes are untouched"
        );

        b.send(Message::Toggle(input(3)));
        b.send(Message::KeepAll(TrackKind::Audio));
        assert_eq!(ids(&b.edits.spec), [1, 2, 3], "restored in source order");
    }

    #[test]
    fn attachments_toggle_and_return_in_id_order() {
        let mut b = file_with_attachments();
        assert_eq!(kept_attachments(&b.edits.spec), [1, 2, 3]);

        b.send(Message::ToggleAttachment(2));
        b.send(Message::ToggleAttachment(1));
        assert_eq!(kept_attachments(&b.edits.spec), [3]);

        // back among the keeps by id, ahead of any added file
        b.edits.spec.attachments.push(added("x.ttf"));
        b.send(Message::ToggleAttachment(2));
        b.send(Message::ToggleAttachment(1));
        assert_eq!(
            b.edits.spec.attachments,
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
        let mut b = file_with_attachments();
        b.edits.spec.attachments.push(added("x.ttf"));

        b.send(Message::ExcludeAllAttachments);
        assert_eq!(b.edits.spec.attachments, [added("x.ttf")]);

        b.send(Message::KeepAllAttachments);
        assert_eq!(
            b.edits.spec.attachments,
            [
                AttachmentSelection::Keep(1),
                AttachmentSelection::Keep(2),
                AttachmentSelection::Keep(3),
                added("x.ttf"),
            ]
        );
    }

    #[test]
    fn an_attached_image_takes_its_cover_slot_and_a_font_keeps_its_name() {
        let dir = std::env::temp_dir().join("remuxkit-workbench-attach");
        std::fs::create_dir_all(&dir).unwrap();
        let mut b = file_with_attachments();
        b.context.sources[0]
            .attachments
            .push(attached(4, "poster.jpg", "image/jpeg"));
        b.edits = Edits::new(RemuxSpec::keeping_all(
            &b.context.sources[0],
            "in.mkv",
            "out.mkv",
        ));

        let portrait = png_file(&dir, "p.png", 64, 96);
        b.attach(portrait.clone());
        assert_eq!(
            b.edits.spec.attachments,
            [
                AttachmentSelection::Keep(2),
                AttachmentSelection::Keep(3),
                AttachmentSelection::Keep(4),
                AttachmentSelection::Attach {
                    path: portrait,
                    name: Some("cover.png".to_owned()),
                },
            ],
            "cover.jpg gave way; poster.jpg is no cover and stays"
        );

        // a second portrait takes the slot from the first; a landscape one
        // has a slot of its own
        let again = png_file(&dir, "q.png", 64, 96);
        let wide = png_file(&dir, "w.png", 96, 64);
        b.attach(again.clone());
        b.attach(wide.clone());
        assert_eq!(
            b.edits.spec.attached_files().collect::<Vec<_>>(),
            [
                (again.as_path(), Some("cover.png")),
                (wide.as_path(), Some("cover_land.png")),
            ]
        );

        // the slot, not the name: a portrait JPEG takes it from the PNG
        let jpeg = jpeg_file(&dir, "r.jpg", 64, 96);
        b.attach(jpeg.clone());
        assert_eq!(
            b.edits.spec.attached_files().collect::<Vec<_>>(),
            [
                (wide.as_path(), Some("cover_land.png")),
                (jpeg.as_path(), Some("cover.jpg")),
            ]
        );

        // anything else keeps its name, once
        let font = PathBuf::from("x.ttf");
        b.attach(font.clone());
        b.attach(font.clone());
        assert_eq!(b.edits.spec.attached_files().count(), 3);
        assert_eq!(
            b.edits.spec.attached_files().last(),
            Some((font.as_path(), None))
        );

        // its × takes it away, and nothing else changes
        b.send(Message::RemoveAttachment(font));
        assert_eq!(b.edits.spec.attached_files().count(), 2);
        assert_eq!(kept_attachments(&b.edits.spec), [2, 3, 4]);

        // the × of the cover brings the one back whose place it took, the
        // first of them
        b.send(Message::RemoveAttachment(jpeg.clone()));
        assert_eq!(kept_attachments(&b.edits.spec), [1, 2, 3, 4]);

        // one that was excluded before stays so
        b.send(Message::ToggleAttachment(1));
        b.attach(jpeg.clone());
        b.send(Message::RemoveAttachment(jpeg));
        assert_eq!(kept_attachments(&b.edits.spec), [2, 3, 4]);

        // the input's toggles still work beside an attached cover, and what
        // they leave out stays out
        b.send(Message::ToggleAttachment(1));
        b.attach(again.clone());
        b.send(Message::ToggleAttachment(1));
        assert_eq!(kept_attachments(&b.edits.spec), [1, 2, 3, 4]);
        b.send(Message::ToggleAttachment(1));
        b.send(Message::RemoveAttachment(again.clone()));
        assert_eq!(kept_attachments(&b.edits.spec), [2, 3, 4]);

        b.send(Message::KeepAllAttachments);
        b.attach(again.clone());
        b.send(Message::ExcludeAllAttachments);
        b.send(Message::RemoveAttachment(again));
        assert_eq!(kept_attachments(&b.edits.spec), [0; 0]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_toggles_a_file_named_beside_the_input() {
        let mut b = extractable_file();
        b.send(Message::Extract(input(2)));
        assert_eq!(
            extracted(&b.edits.spec),
            [(input(2), Path::new("in.en.2.ac3"))],
            "track 1 holds the plain name, extracted or not"
        );
        b.send(Message::Extract(input(2)));
        assert!(b.edits.spec.extracts.is_empty(), "pressing again clears it");

        // the effective language and flags name the file, on an excluded
        // row as on a kept one
        b.send(Message::Flag(input(1), TrackFlag::Forced));
        b.send(Message::Toggle(input(1)));
        b.send(Message::Extract(input(1)));
        assert_eq!(
            extracted(&b.edits.spec),
            [(input(1), Path::new("in.en.forced.ac3"))]
        );
        b.send(Message::Toggle(input(1)));
        assert_eq!(
            ids(&b.edits.spec),
            [1, 2, 3],
            "the keep toggle never touches it"
        );
        assert_eq!(b.edits.spec.extracts.len(), 1);

        b.send(Message::Extract(input(9)));
        assert_eq!(b.edits.spec.extracts.len(), 1, "unknown ids are ignored");
    }

    #[test]
    fn a_taken_name_steps_aside_within_the_jobs_folder() {
        let mut b = extractable_file();
        b.send(Message::Extract(input(2)));
        b.send(Message::Extract(input(3)));
        assert_eq!(
            extracted(&b.edits.spec),
            [
                (input(2), Path::new("in.en.2.ac3")),
                (input(3), Path::new("in.en.3.ac3"))
            ],
            "English tracks after the first carry their ids"
        );

        // the folder the extractions share is the job's; a scattered set
        // sends the next one beside the input
        b.edits.spec.extracts = vec![Extraction::track(input(2), "subs/in.en.ac3")];
        b.send(Message::Extract(input(3)));
        assert_eq!(
            extracted(&b.edits.spec)[1],
            (input(3), Path::new("subs/in.en.3.ac3"))
        );
        b.edits.spec.extracts[1] = Extraction::track(input(3), "more/in.en.ac3");
        b.send(Message::Extract(input(1)));
        assert_eq!(
            extracted(&b.edits.spec)[2],
            (input(1), Path::new("in.en.ac3"))
        );
    }

    #[test]
    fn extract_all_presses_each_clear_pill_in_row_order() {
        let mut b = extractable_file();
        b.send(Message::Extract(input(2)));
        b.send(Message::ExtractAll(TrackKind::Audio));
        assert_eq!(
            extracted(&b.edits.spec),
            [
                (input(2), Path::new("in.en.2.ac3")),
                (input(1), Path::new("in.en.ac3")),
                (input(3), Path::new("in.en.3.ac3")),
            ],
            "each name follows the file, whatever order the rows were pressed in"
        );
        b.send(Message::ExtractAll(TrackKind::Audio));
        assert_eq!(b.edits.spec.extracts.len(), 3, "nothing left to set");
        b.send(Message::ExtractNone(TrackKind::Subtitle));
        assert_eq!(
            b.edits.spec.extracts.len(),
            3,
            "another class is left alone"
        );
        b.send(Message::ExtractNone(TrackKind::Audio));
        assert!(b.edits.spec.extracts.is_empty());

        // an excluded row counts; another class does not
        let mut b = extractable_file();
        b.send(Message::Toggle(input(1)));
        b.send(Message::ExtractAll(TrackKind::Subtitle));
        assert!(b.edits.spec.extracts.is_empty());
        b.send(Message::ExtractAll(TrackKind::Audio));
        assert_eq!(b.edits.spec.extracts.len(), 3);

        let mut b = file();
        b.send(Message::ExtractAll(TrackKind::Audio));
        assert!(b.edits.spec.extracts.is_empty(), "no codec id");

        let mut b = file_with_attachments();
        b.send(Message::ExtractAllAttachments);
        assert!(b.edits.spec.extracts.is_empty(), "not Matroska");
        matroska(&mut b.context.sources[0]);
        b.send(Message::ExtractAttachment(2));
        b.send(Message::ExtractAllAttachments);
        assert_eq!(
            b.edits.spec.extracts,
            [
                Extraction::attachment(2, "a.ttf"),
                Extraction::attachment(1, "cover.jpg"),
                Extraction::attachment(3, "b.ttf"),
            ]
        );

        // each pair clears its own rows only
        b.send(Message::Extract(input(2)));
        b.send(Message::ExtractNoneAttachments);
        assert_eq!(
            b.edits.spec.extracts,
            [Extraction::track(input(2), "in.en.2.ac3")]
        );
        b.send(Message::ExtractAllAttachments);
        b.send(Message::ExtractNone(TrackKind::Audio));
        assert_eq!(b.edits.spec.extracts.len(), 3);
    }

    #[test]
    fn extract_on_an_attachment_row_keeps_its_own_name() {
        let mut b = file_with_attachments();
        matroska(&mut b.context.sources[0]);
        b.send(Message::ExtractAttachment(1));
        b.send(Message::ExtractAttachment(2));
        assert_eq!(
            b.edits.spec.extracts,
            [
                Extraction::attachment(1, "cover.jpg"),
                Extraction::attachment(2, "a.ttf"),
            ]
        );
        b.send(Message::ExtractAttachment(1));
        assert_eq!(
            b.edits.spec.extracts,
            [Extraction::attachment(2, "a.ttf")],
            "pressing again clears it"
        );

        // a name another extraction holds steps aside, in the shared folder
        b.context.sources[0].attachments[2].filename = Some("a.ttf".to_owned());
        b.edits.spec.extracts = vec![Extraction::attachment(2, "fonts/a.ttf")];
        b.send(Message::ExtractAttachment(3));
        assert_eq!(
            b.edits.spec.extracts[1],
            Extraction::attachment(3, "fonts/a.3.ttf")
        );

        // excluding the attachment never touches it; the change's reset does
        b.send(Message::ToggleAttachment(3));
        assert_eq!(b.edits.spec.extracts.len(), 2);
        b.reset(&Change::ExtractAttachment {
            id: 3,
            path: "fonts/a.3.ttf".into(),
            size: None,
        });
        assert_eq!(
            b.edits.spec.extracts,
            [Extraction::attachment(2, "fonts/a.ttf")]
        );

        b.send(Message::ExtractAttachment(9));
        assert_eq!(b.edits.spec.extracts.len(), 1, "unknown ids are ignored");
        let mut b = file_with_attachments();
        b.send(Message::ExtractAttachment(1));
        assert!(b.edits.spec.extracts.is_empty(), "not Matroska");

        // an MP4 file's covers are its attachments
        b.context.sources[0].container.format = Some(MP4.to_owned());
        b.send(Message::ExtractAttachment(1));
        b.send(Message::TableKey(crate::workbench::TableKey::Extract));
        assert_eq!(
            b.edits.spec.extracts,
            [],
            "the key on the extracted row clears it"
        );
        b.send(Message::ExtractAllAttachments);
        assert_eq!(b.edits.spec.extracts.len(), 3);
    }

    #[test]
    fn tracks_of_matroska_and_those_the_mp4_reader_serves_extract() {
        let mut b = file();
        b.send(Message::Extract(input(2)));
        assert!(b.edits.spec.extracts.is_empty(), "no codec id");

        let mut b = extractable_file();
        b.context.sources[0].container.format = Some(MP4.to_owned());
        b.send(Message::Extract(input(2)));
        assert!(b.edits.spec.extracts.is_empty(), "not Matroska");
        assert!(!extractable(
            &b.edits.spec,
            &b.context.sources,
            &b.edits.spec.tracks[1]
        ));

        // an MP4 track extracts when remuxkit's MP4 reader serves it
        let answer = |b: &mut Bench, extraction| {
            let Track::Audio(audio) = &mut b.context.sources[0].tracks[1] else {
                unreachable!("the file holds audio alone");
            };
            audio.common.mp4 = Some(mp4_extraction_facts(extraction));
        };
        answer(&mut b, Mp4Answer::Refused(Mp4Refusal::NoTrack));
        b.send(Message::Extract(input(2)));
        assert!(b.edits.spec.extracts.is_empty(), "refused by the reader");
        answer(&mut b, Mp4Answer::Served);
        b.send(Message::Extract(input(2)));
        assert_eq!(
            extracted(&b.edits.spec),
            [(input(2), Path::new("in.en.2.ac3"))]
        );
        b.edits.spec.extracts.clear();

        // ffmpeg writes an encoded track, out of any container
        b.edits.spec.transforms.push(TrackTransform {
            track: input(2),
            intents: Intents::Audio(AudioIntents {
                encode: Some(AudioEncode {
                    codec: AudioCodec::Flac,
                    bitrate_kbps: None,
                    downmix: None,
                }),
                sync: None,
            }),
        });
        assert!(extractable(
            &b.edits.spec,
            &b.context.sources,
            &b.edits.spec.tracks[1]
        ));
    }

    #[test]
    fn a_borrowed_rows_cross_and_reset_all_take_extractions_along() {
        let mut b = extractable_file();
        let mut extra = info(vec![audio(0, false)]);
        matroska(&mut extra);
        b.add(TrackKind::Audio, "x.mkv", extra);

        b.send(Message::Extract(borrowed(0)));
        assert_eq!(
            extracted(&b.edits.spec),
            [(borrowed(0), Path::new("x.en.ac3"))],
            "named by its own source"
        );
        b.send(Message::Remove(borrowed(0)));
        assert!(b.edits.spec.extracts.is_empty());

        // reset all clears them and brings the container destination back
        b.send(Message::Extract(input(2)));
        b.edits.sync_destination(&b.context);
        assert_eq!(b.edits.spec.destination, Destination::Untouched);
        b.reset_all();
        assert!(b.edits.spec.extracts.is_empty());
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.mkv"));
    }

    #[test]
    fn default_is_exclusive_and_can_be_cleared() {
        let mut b = file();
        b.send(Message::Flag(input(2), TrackFlag::Default));
        let flags: Vec<Option<bool>> = b.edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(flags, [Some(false), Some(true), Some(false)], "#1 demoted");

        b.send(Message::Flag(input(2), TrackFlag::Default));
        assert_eq!(
            b.edits.spec.tracks[1].default,
            Some(false),
            "second press clears it"
        );

        // the source's default counts as set: pressing it clears, not sets
        let mut b = file();
        b.send(Message::Flag(input(1), TrackFlag::Default));
        assert_eq!(b.edits.spec.tracks[0].default, Some(false));
    }

    /// A file with three chapters, named `Chapter 01` onwards
    fn file_with_chapters() -> Bench {
        let mut probe = info(vec![audio(1, true)]);
        probe.chapters = testing::numbered_chapters(3);

        Bench::new(vec![probe])
    }

    /// The names of the chapters the bench's output lists
    fn chapter_names(b: &Bench) -> Vec<String> {
        let (input, files) = (&b.context.sources[0].chapters, &b.context.chapter_files);
        match b.edits.spec.chapters.listed_in_output(input, files) {
            ListedChapters::Plain(rows) => rows.into_iter().map(|(_, name)| name).collect(),
            other => panic!("no list of chapters: {other:?}"),
        }
    }

    #[test]
    fn a_chapters_name_is_typed_in_its_row_until_enter() {
        let mut b = file_with_chapters();

        b.send(Message::EditChapterName(1));
        b.send(Message::ChapterName(1, "Stor".to_owned()));
        b.send(Message::ChapterName(1, "Storm".to_owned()));

        assert_eq!(chapter_names(&b), ["Chapter 01", "Storm", "Chapter 03"]);
        assert!(b.state.typing(), "the field stays while the name is typed");

        b.send(Message::TypingDone);

        assert!(!b.state.typing());
        assert_eq!(chapter_names(&b), ["Chapter 01", "Storm", "Chapter 03"]);
    }

    #[test]
    fn a_chapter_that_gets_its_own_name_back_is_no_change() {
        let mut b = file_with_chapters();
        let change = |b: &Bench| {
            let (input, files) = (&b.context.sources[0].chapters, &b.context.chapter_files);
            b.edits.spec.chapters.change(input, files)
        };

        b.send(Message::ChapterName(2, String::new()));

        assert_eq!(chapter_names(&b), ["Chapter 01", "Chapter 02", ""]);
        assert!(change(&b).is_some());

        b.send(Message::ChapterName(2, "Chapter 03".to_owned()));

        assert_eq!(change(&b), None);
    }

    /// Types `time` into the time field of the chapter at `index`
    fn type_time(b: &mut Bench, index: usize, time: &str) {
        b.send(Message::EditChapterTime(index));
        b.send(Message::ChapterTimeTyped(time.to_owned()));
    }

    #[test]
    fn a_typed_time_moves_its_chapter_once_enter_ends_the_typing() {
        let mut b = file_with_chapters();

        type_time(&mut b, 0, "0:01:30");

        assert!(b.state.typing());
        assert_eq!(b.edits.spec.chapters, ChapterPlan::Keep);

        b.send(Message::TypingDone);

        assert!(!b.state.typing());
        assert_eq!(
            chapter_names(&b),
            ["Chapter 02", "Chapter 01", "Chapter 03"]
        );
    }

    #[test]
    fn a_press_elsewhere_enters_the_typed_time() {
        let mut b = file_with_chapters();
        type_time(&mut b, 0, "0:01:30");

        b.send(Message::TypingFocus(false));

        assert!(!b.state.typing());
        assert_eq!(
            chapter_names(&b),
            ["Chapter 02", "Chapter 01", "Chapter 03"]
        );
    }

    /// A row is named by its index in the list, which a move in time leaves
    /// as it is. So the press that ends the typing reaches the row it was
    /// made on
    #[test]
    fn a_press_on_another_rows_control_reaches_that_row_after_the_typed_time_moved_one() {
        let mut b = file_with_chapters();
        type_time(&mut b, 0, "0:02:30");

        b.send(Message::TypingFocus(false));
        b.send(Message::RemoveChapter(2));

        assert_eq!(chapter_names(&b), ["Chapter 02", "Chapter 01"]);
    }

    #[test]
    fn escape_drops_a_typed_time() {
        let mut b = file_with_chapters();
        type_time(&mut b, 0, "0:01:30");

        b.state.end_typing();
        b.send(Message::TypingDone);

        assert_eq!(b.edits.spec.chapters, ChapterPlan::Keep);
    }

    #[test]
    fn a_typed_text_that_states_no_time_leaves_its_chapter_where_it_was() {
        let mut b = file_with_chapters();
        type_time(&mut b, 0, "later");

        b.send(Message::TypingDone);

        assert!(!b.state.typing());
        assert_eq!(b.edits.spec.chapters, ChapterPlan::Keep);
    }

    #[test]
    fn the_reset_by_a_moved_chapters_time_puts_it_back() {
        let mut b = file_with_chapters();
        type_time(&mut b, 0, "0:01:30");
        b.send(Message::TypingDone);

        b.send(Message::ChapterStart(0, Duration::ZERO));

        assert_eq!(
            chapter_names(&b),
            ["Chapter 01", "Chapter 02", "Chapter 03"]
        );
        let (input, files) = (&b.context.sources[0].chapters, &b.context.chapter_files);
        assert_eq!(b.edits.spec.chapters.change(input, files), None);
    }

    #[test]
    fn a_new_chapter_is_the_lists_last_and_its_time_field_opens() {
        let mut b = file_with_chapters();

        b.send(Message::AddChapter);

        assert_eq!(
            chapter_names(&b),
            ["Chapter 01", "Chapter 02", "Chapter 03", ""]
        );
        assert!(b.state.typing());
        assert_eq!(b.state.time_draft, "0:03:00.000");

        b.send(Message::ChapterTimeTyped("0:30".to_owned()));
        b.send(Message::TypingDone);

        assert_eq!(
            chapter_names(&b),
            ["Chapter 01", "", "Chapter 02", "Chapter 03"]
        );
    }

    #[test]
    fn a_removed_chapter_goes_from_the_list() {
        let mut b = file_with_chapters();

        b.send(Message::RemoveChapter(1));

        assert_eq!(chapter_names(&b), ["Chapter 01", "Chapter 03"]);
    }

    #[test]
    fn the_lists_buttons_clear_and_number_the_chapters_names() {
        let mut b = file_with_chapters();

        b.send(Message::ClearChapterNames);

        assert_eq!(chapter_names(&b), ["", "", ""]);

        b.send(Message::RemoveChapter(1));
        b.send(Message::NumberChapterNames);

        assert_eq!(chapter_names(&b), ["Chapter 01", "Chapter 02"]);
    }

    #[test]
    fn remove_all_drops_a_list_of_chapters_and_chapters_of_an_unsupported_format() {
        let mut unsupported = info(vec![audio(1, true)]);
        unsupported.chapters = SourceChapters::Other {
            editions: 2,
            chapters: 16,
        };

        for mut b in [file_with_chapters(), Bench::new(vec![unsupported])] {
            b.send(Message::RemoveAllChapters);

            let (input, files) = (&b.context.sources[0].chapters, &b.context.chapter_files);
            let change = b.edits.spec.chapters.change(input, files);
            assert_eq!(change, Some(ChapterChange::Dropped));
        }
    }

    #[test]
    fn a_chapter_file_with_a_plain_list_gives_the_list_that_is_edited_on() {
        let mut b = file_with_chapters();
        let file = testing::chapter_file(&[(0, "Start"), (90, "Storm")]);

        import_chapters(&mut b.edits, &mut b.context, "list.txt".into(), file);
        b.send(Message::ChapterName(1, "Calm".to_owned()));

        assert_eq!(chapter_names(&b), ["Start", "Calm"]);
        assert!(b.context.chapter_files.is_empty());
    }

    /// The plan and the job read such a file's chapters from the context
    #[test]
    fn a_chapter_file_with_more_than_a_plain_list_goes_to_the_output_as_it_is() {
        let mut b = file_with_chapters();
        let file = testing::chapter_file_of_two_editions();

        import_chapters(&mut b.edits, &mut b.context, "list.xml".into(), file);

        let (input, files) = (&b.context.sources[0].chapters, &b.context.chapter_files);
        let chapters = &b.edits.spec.chapters;
        assert_eq!(*chapters, ChapterPlan::File("list.xml".into()));
        let change = ChapterChange::OfFile {
            path: "list.xml".into(),
            chapters: Some(2),
        };
        assert_eq!(chapters.change(input, files), Some(change));
    }

    /// The typed time was for a row of the list that the file's chapters
    /// replaced
    #[test]
    fn a_chapter_file_that_is_taken_in_drops_a_time_that_was_typed_and_not_entered() {
        let mut b = file_with_chapters();
        type_time(&mut b, 0, "0:01:30");

        b.state.chapter_file_read(None);
        b.send(Message::TypingDone);

        assert!(!b.state.typing());
        assert_eq!(b.edits.spec.chapters, ChapterPlan::Keep);
    }

    #[test]
    fn the_chapters_pill_extracts_them_beside_the_input_and_a_second_press_clears_it() {
        let mut b = file_with_chapters();

        b.send(Message::ExtractChapters);

        let beside_the_input = Extraction::chapters("in.chapters.xml");
        assert_eq!(b.edits.spec.extracts, [beside_the_input]);

        b.send(Message::ExtractChapters);

        assert!(b.edits.spec.extracts.is_empty());
    }

    /// Presses ↓ from the table's first row until the cursor is on `row`
    fn walk_down_to(b: &mut Bench, row: &crate::workbench::CursorRow) {
        use crate::workbench::TableKey;

        b.send(Message::TableKey(TableKey::First));
        for _ in 0..20 {
            if b.state.cursor.as_ref() == Some(row) {
                return;
            }
            b.send(Message::TableKey(TableKey::Down));
        }

        panic!("the cursor never came to {row:?}");
    }

    #[test]
    fn the_cursor_walks_the_chapters_in_the_order_of_their_times_before_the_attachments() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file_with_chapters();
        // the first chapter now starts between the other two
        b.send(Message::ChapterStart(0, Duration::from_secs(90)));
        let down = |b: &mut Bench| {
            b.send(Message::TableKey(TableKey::Down));
            b.state.cursor.clone()
        };

        walk_down_to(&mut b, &CursorRow::Group(TrackKind::Subtitle));

        assert_eq!(down(&mut b), Some(CursorRow::Chapters));
        assert_eq!(down(&mut b), Some(CursorRow::Chapter(1)));
        assert_eq!(down(&mut b), Some(CursorRow::Chapter(0)));
        assert_eq!(down(&mut b), Some(CursorRow::Chapter(2)));
        assert_eq!(down(&mut b), Some(CursorRow::Attachments));
    }

    #[test]
    fn a_press_on_a_chapters_time_puts_the_cursor_on_its_row() {
        use crate::workbench::CursorRow;

        let mut b = file_with_chapters();

        b.send(Message::EditChapterTime(2));

        assert_eq!(b.state.cursor, Some(CursorRow::Chapter(2)));
    }

    #[test]
    fn enter_on_a_chapters_row_types_its_time_and_f2_its_name() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file_with_chapters();
        walk_down_to(&mut b, &CursorRow::Chapter(1));

        b.send(Message::TableKey(TableKey::Processing));

        assert_eq!(b.state.typing_in, Some(RowField::ChapterTime(1)));
        assert_eq!(b.state.time_draft, "0:01:00.000");

        b.send(Message::TypingDone);
        b.send(Message::TableKey(TableKey::Rename));

        assert_eq!(b.state.typing_in, Some(RowField::ChapterName(1)));
    }

    #[test]
    fn delete_on_a_chapters_row_removes_the_chapter_and_the_cursor_takes_the_row_in_its_place() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file_with_chapters();
        walk_down_to(&mut b, &CursorRow::Chapter(1));

        b.send(Message::TableKey(TableKey::Remove));

        assert_eq!(chapter_names(&b), ["Chapter 01", "Chapter 03"]);
        assert_eq!(
            b.state.cursor,
            Some(CursorRow::Chapter(1)),
            "the chapter that came after"
        );

        b.send(Message::TableKey(TableKey::Remove));

        assert_eq!(chapter_names(&b), ["Chapter 01"]);
        assert_eq!(b.state.cursor, Some(CursorRow::Attachments));
    }

    /// The chapter after the removed one is not the row that takes the
    /// removed row's index
    #[test]
    fn delete_leaves_the_cursor_on_the_next_chapter_in_time_where_the_list_is_out_of_order() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file_with_chapters();
        // shown as Chapter 02, Chapter 03, Chapter 01
        b.send(Message::ChapterStart(0, Duration::from_secs(300)));
        walk_down_to(&mut b, &CursorRow::Chapter(1));

        b.send(Message::TableKey(TableKey::Remove));

        assert_eq!(chapter_names(&b), ["Chapter 03", "Chapter 01"]);
        assert_eq!(b.state.cursor, Some(CursorRow::Chapter(1)), "Chapter 03");
    }

    #[test]
    fn n_adds_a_chapter_from_a_chapters_row_and_the_cursor_goes_to_the_new_row() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file_with_chapters();
        walk_down_to(&mut b, &CursorRow::Chapter(0));

        b.send(Message::TableKey(TableKey::NewChapter));

        assert_eq!(
            chapter_names(&b),
            ["Chapter 01", "Chapter 02", "Chapter 03", ""]
        );
        assert_eq!(b.state.cursor, Some(CursorRow::Chapter(3)));
        assert_eq!(b.state.typing_in, Some(RowField::ChapterTime(3)));
    }

    #[test]
    fn the_chapters_group_row_takes_the_keys_of_its_buttons() {
        use crate::workbench::{CursorRow, TableKey};

        let mut b = file_with_chapters();
        walk_down_to(&mut b, &CursorRow::Chapters);
        let key = |b: &mut Bench, key| b.send(Message::TableKey(key));

        key(&mut b, TableKey::Extract);
        assert_eq!(
            b.edits.spec.extracts,
            [Extraction::chapters("in.chapters.xml")]
        );
        key(&mut b, TableKey::Extract);
        assert!(b.edits.spec.extracts.is_empty());

        key(&mut b, TableKey::ClearNames);
        assert_eq!(chapter_names(&b), ["", "", ""]);
        key(&mut b, TableKey::NumberNames);
        assert_eq!(
            chapter_names(&b),
            ["Chapter 01", "Chapter 02", "Chapter 03"]
        );

        key(&mut b, TableKey::Remove);
        assert_eq!(b.edits.spec.chapters, ChapterPlan::Drop);
        assert_eq!(b.state.cursor, Some(CursorRow::Chapters));

        // no chapter is left to remove, and a new one starts a list
        key(&mut b, TableKey::Remove);
        key(&mut b, TableKey::Extract);
        assert!(b.edits.spec.extracts.is_empty());
        key(&mut b, TableKey::NewChapter);
        assert_eq!(chapter_names(&b), [""]);
    }

    #[test]
    fn a_adds_a_chapter_file_from_the_rows_of_the_chapters() {
        use crate::workbench::{CursorRow, add_for_cursor};

        let mut b = file_with_chapters();
        for row in [CursorRow::Chapters, CursorRow::Chapter(2)] {
            walk_down_to(&mut b, &row);

            let adds = add_for_cursor(&b.state, &b.edits);

            assert!(matches!(adds, Some(Message::ImportChapters)), "{row:?}");
        }
    }

    /// Chapters that are no list of times and names have no rows, and of
    /// their row's buttons only `Remove all` and the extract pill
    #[test]
    fn chapters_of_an_unsupported_format_take_remove_all_and_extract_alone() {
        use crate::workbench::{CursorRow, TableKey};

        let mut probe = info(vec![audio(1, true)]);
        probe.chapters = SourceChapters::Other {
            editions: 2,
            chapters: 16,
        };
        let mut b = Bench::new(vec![probe]);
        walk_down_to(&mut b, &CursorRow::Chapters);
        let key = |b: &mut Bench, key| b.send(Message::TableKey(key));

        key(&mut b, TableKey::Down);
        assert_eq!(b.state.cursor, Some(CursorRow::Attachments), "no rows");
        key(&mut b, TableKey::Up);

        key(&mut b, TableKey::NewChapter);
        key(&mut b, TableKey::NumberNames);
        key(&mut b, TableKey::ClearNames);
        assert_eq!(b.edits.spec.chapters, ChapterPlan::Keep);

        key(&mut b, TableKey::Extract);
        assert_eq!(b.edits.spec.extracts.len(), 1);
        key(&mut b, TableKey::Remove);
        assert_eq!(b.edits.spec.chapters, ChapterPlan::Drop);
    }

    /// The typed time was for a row of the list that the reset replaced
    #[test]
    fn a_reset_of_the_chapters_drops_a_time_that_was_typed_and_not_entered() {
        let mut b = file_with_chapters();
        b.send(Message::RemoveChapter(2));
        type_time(&mut b, 0, "0:01:30");

        b.reset(&Change::Chapters(ChapterChange::Dropped));
        b.send(Message::TypingDone);

        assert!(!b.state.typing());
        assert_eq!(b.edits.spec.chapters, ChapterPlan::Keep);
    }

    /// A reset from the jobs pane sends no message here
    #[test]
    fn a_chapters_name_field_goes_when_its_row_is_gone() {
        let mut b = file_with_chapters();
        b.send(Message::EditChapterName(1));

        b.edits.spec.chapters = ChapterPlan::Drop;
        b.send(Message::Pressed);

        assert!(!b.state.typing());
    }

    #[test]
    fn reset_undoes_the_edit_behind_each_change() {
        let mut b = file();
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

        b.send(Message::Title("Mile".to_owned()));
        b.edits.spec.chapters = ChapterPlan::Drop;
        b.reset(&Change::Title {
            from: None,
            to: None,
        });
        b.reset(&Change::Chapters(ChapterChange::Dropped));
        assert_eq!(b.edits.spec.title, Edit::Keep);
        assert_eq!(b.edits.spec.chapters, ChapterPlan::Keep);

        // a dropped attachment's ↺ restores its Keep among the others
        b.edits.spec.attachments = vec![
            AttachmentSelection::Keep(1),
            AttachmentSelection::Keep(3),
            AttachmentSelection::Attach {
                path: "cover.png".into(),
                name: None,
            },
        ];
        b.reset(&Change::DropAttachment {
            id: 2,
            filename: None,
            size: None,
        });
        assert_eq!(
            b.edits.spec.attachments[..2],
            [AttachmentSelection::Keep(1), AttachmentSelection::Keep(2)]
        );

        // an attach's ↺ removes its entry
        b.reset(&Change::Attach {
            path: "cover.png".into(),
            name: "cover.png".to_owned(),
            size: None,
        });
        assert_eq!(
            b.edits.spec.attachments,
            [1, 2, 3].map(AttachmentSelection::Keep)
        );

        // an extraction's ↺ removes its entry
        b.edits
            .spec
            .extracts
            .push(Extraction::track(input(2), "in.ac3"));
        b.reset(&Change::Extract {
            track: input(2),
            kind: TrackKind::Audio,
            path: "in.ac3".into(),
            size: None,
        });
        assert!(b.edits.spec.extracts.is_empty());

        b.send(Message::Name(input(2), "X".to_owned()));
        b.edits.spec.tracks[1].language = Some("et".to_owned());
        b.send(Message::Flag(input(3), TrackFlag::Forced));
        b.reset(&name);
        b.reset(&language);
        b.reset(&forced);
        assert_eq!(b.edits.spec.tracks[1].name, Edit::Keep);
        assert_eq!(b.edits.spec.tracks[1].language, None);
        assert_eq!(b.edits.spec.tracks[2].forced, None);

        // the promote-and-demote is one change, so one reset clears the class
        b.send(Message::Flag(input(2), TrackFlag::Default));
        b.reset(&Change::Default {
            kind: TrackKind::Audio,
            from: vec![TrackRef::input(1)],
            to: vec![TrackRef::input(2)],
        });
        let defaults: Vec<Option<bool>> = b.edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(defaults, [None, None, None]);

        // a drop's reset brings the parked track back between its neighbours
        b.send(Message::Toggle(input(2)));
        b.reset(&Change::Drop {
            track: TrackRef::input(2),
            kind: TrackKind::Audio,
            saves: None,
        });
        assert_eq!(ids(&b.edits.spec), [1, 2, 3]);
        assert!(b.edits.parked.is_empty());

        b.send(Message::Toggle(input(2)));
        b.send(Message::Move(input(3), 0));
        assert_eq!(b.edits.order, [3, 1, 2].map(input));
        b.reset(&Change::Reorder);
        assert_eq!(
            b.edits.order,
            [1, 2, 3].map(input),
            "every row returns to source order"
        );
        assert_eq!(ids(&b.edits.spec), [1, 3]);
    }

    #[test]
    fn reset_all_returns_to_the_identity() {
        let mut b = file();
        b.edits.spec.destination = remuxkit_core::spec::Destination::new_file("picked.mkv");
        b.send(Message::Title("Mile".to_owned()));
        b.send(Message::Name(input(2), "X".to_owned()));
        b.send(Message::Toggle(input(2)));
        b.send(Message::Move(input(3), 0));
        b.edits.spec.chapters = ChapterPlan::Drop;

        b.reset_all();
        assert_eq!(
            b.edits.spec,
            RemuxSpec::keeping_all(&b.context.sources[0], "in.mkv", "picked.mkv"),
            "identity again, with the chosen output"
        );
        assert!(b.edits.parked.is_empty(), "parked edits do not survive");
        assert_eq!(b.edits.order, [1, 2, 3].map(input));
    }

    #[test]
    fn forced_flips_against_the_source() {
        let mut b = file();
        b.send(Message::Flag(input(3), TrackFlag::Forced));
        assert_eq!(b.edits.spec.tracks[2].forced, Some(true));
        b.send(Message::Flag(input(3), TrackFlag::Forced));
        assert_eq!(b.edits.spec.tracks[2].forced, Some(false));
    }

    #[test]
    fn an_extra_is_addressed_by_its_source() {
        let mut b = file();
        let mut extra = audio(0, false);
        if let Track::Audio(a) = &mut extra {
            a.common.language_ietf = Some("et".to_owned());
        }
        b.context.sources.push(info(vec![extra]));
        let borrowed = TrackRef::new(1, 0);
        let mut spec = b.edits.spec.clone();
        spec.add_extra("commentary.ac3".into(), &b.context.sources[1]);
        b.edits = Edits::new(spec);
        assert_eq!(b.edits.order, [input(1), input(2), input(3), borrowed]);
        assert_eq!(file_tags(&b.context.sources), ["en", "et"]);

        b.send(Message::Name(borrowed, "Cast".to_owned()));
        b.send(Message::Flag(borrowed, TrackFlag::Default));
        assert_eq!(b.edits.spec.tracks[3].name, Edit::Set("Cast".to_owned()));
        assert_eq!(b.edits.spec.tracks[3].default, Some(true));
        assert_eq!(
            b.edits.spec.tracks[0].default,
            Some(false),
            "demoted across b.sources"
        );

        b.send(Message::Move(borrowed, 0));
        assert_eq!(b.edits.order, [borrowed, input(1), input(2), input(3)]);
        assert_eq!(ids(&b.edits.spec), [0, 1, 2, 3]);

        matroska(&mut b.context.sources[1]);
        b.send(Message::Extract(borrowed));
        assert_eq!(extracted(&b.edits.spec).len(), 1);

        let add = Change::Add {
            track: borrowed,
            kind: TrackKind::Audio,
            size: None,
        };
        b.reset(&add);
        assert!(b.edits.spec.track_mut(borrowed).is_none());
        assert_eq!(b.edits.order, [1, 2, 3].map(input), "its row goes with it");
        assert!(b.edits.spec.extracts.is_empty(), "and its extraction");
    }

    #[test]
    fn reset_all_ends_a_parked_in_place_consent() {
        let mut b = extractable_file();
        b.edits.set_in_place(true);
        b.send(Message::Extract(input(1)));
        b.edits.sync_destination(&b.context);
        assert_eq!(
            b.edits.spec.destination,
            Destination::Untouched,
            "in place waits behind the extraction"
        );

        b.reset_all();
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.mkv"));
        assert!(b.edits.spec.extracts.is_empty());
    }

    #[test]
    fn a_file_without_the_class_is_not_added() {
        let mut b = file();
        let probe = info(vec![subtitle(0)]);
        assert!(!b.add(TrackKind::Audio, "x.mks", probe));
        assert_eq!(b.context.sources.len(), 1);
        assert!(b.edits.spec.extras.is_empty());
    }

    #[test]
    fn reset_on_the_default_line_makes_a_borrowed_track_yield_again() {
        let mut b = file();
        let extra = info(vec![audio(0, true)]);
        b.add(TrackKind::Audio, "x.mkv", extra);
        let at = b
            .edits
            .spec
            .tracks
            .iter()
            .position(|t| t.track_ref() == borrowed(0))
            .unwrap();
        assert_eq!(
            b.edits.spec.tracks[at].default,
            Some(false),
            "yielded on arrival"
        );

        b.edits.spec.make_default(borrowed(0)).unwrap();
        assert_eq!(b.edits.spec.tracks[at].default, Some(true));

        let line = Change::Default {
            kind: TrackKind::Audio,
            from: Vec::new(),
            to: Vec::new(),
        };
        b.reset(&line);
        assert_eq!(
            b.edits.spec.tracks[at].default,
            Some(false),
            "back to yielding, not to its file's flag"
        );
        assert!(
            b.edits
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
        let mut b = Bench::new(vec![info(vec![
            audio(0, true),
            subtitle(1),
            audio(2, false),
        ])]);

        b.edits.order.swap(0, 2);
        follow(&mut b.edits.spec, &b.edits.order);
        b.send(Message::Toggle(input(0)));
        assert!(
            remuxkit_core::changes::changes(&b.edits.spec, &b.context).contains(&Change::Reorder)
        );

        b.reset(&Change::Reorder);
        assert_eq!(b.edits.order, [0, 1, 2].map(input));
        assert!(
            !remuxkit_core::changes::changes(&b.edits.spec, &b.context).contains(&Change::Reorder),
            "the line resets away"
        );
    }

    #[test]
    fn a_default_line_from_a_borrowed_flag_resets_away() {
        // the input has no default of the class, so the borrowed track's
        // own flag stands and the line reads `default audio: → #A0`
        let mut b = Bench::new(vec![info(vec![audio(0, false)])]);
        let extra = info(vec![audio(0, true)]);
        b.add(TrackKind::Audio, "x.ac3", extra);

        let line = remuxkit_core::changes::changes(&b.edits.spec, &b.context)
            .into_iter()
            .find(|c| matches!(c, Change::Default { .. }))
            .expect("the borrowed flag makes a default line");
        b.reset(&line);
        assert!(
            remuxkit_core::changes::changes(&b.edits.spec, &b.context)
                .iter()
                .all(|c| !matches!(c, Change::Default { .. })),
            "the line resets away"
        );
    }

    #[test]
    fn a_reincluded_input_default_wins_back_a_borrowed_flag() {
        let mut b = file();

        // the input's default parks, then a borrowed flag-default joins
        b.send(Message::Toggle(input(1)));
        let extra = info(vec![audio(0, true)]);
        b.add(TrackKind::Audio, "x.ac3", extra);
        assert_eq!(b.edits.spec.track_mut(borrowed(0)).unwrap().default, None);

        // back in, the input's flag outranks the borrowed one's again
        b.send(Message::Toggle(input(1)));
        assert_eq!(b.edits.spec.track_mut(input(1)).unwrap().default, None);
        assert_eq!(
            b.edits.spec.track_mut(borrowed(0)).unwrap().default,
            Some(false),
            "the borrowed flag yields"
        );
    }

    #[test]
    fn two_input_flag_defaults_reinclude_without_edits() {
        let mut b = Bench::new(vec![info(vec![audio(0, true), audio(1, true)])]);

        b.send(Message::Toggle(input(1)));
        b.send(Message::Toggle(input(1)));
        let defaults: Vec<Option<bool>> = b.edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(
            defaults,
            [None, None],
            "the file flags both, so does the spec"
        );
    }

    #[test]
    fn a_chosen_default_still_demotes_a_reincluded_flag() {
        let mut b = file();

        b.send(Message::Toggle(input(1)));
        b.edits.spec.track_mut(input(2)).unwrap().default = Some(true);
        b.send(Message::Toggle(input(1)));
        assert_eq!(
            b.edits.spec.track_mut(input(1)).unwrap().default,
            Some(false),
            "the user's pick holds"
        );
    }

    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn a_case_respelled_path_is_the_same_source() {
        let mut b = file();
        let extra = || info(vec![audio(0, true), subtitle(1)]);

        b.add(TrackKind::Subtitle, "x.mkv", extra());
        b.add(TrackKind::Audio, "X.MKV", extra());
        assert_eq!(b.edits.spec.extras, [PathBuf::from("x.mkv")]);
        assert_eq!(b.context.sources.len(), 2, "one probe for one file");
    }

    #[test]
    fn add_borrows_one_class_and_reuses_the_probe() {
        let mut b = file();
        let extra = || info(vec![audio(0, true), subtitle(1)]);

        b.add(TrackKind::Subtitle, "x.mkv", extra());
        assert_eq!(b.edits.spec.extras, [PathBuf::from("x.mkv")]);
        assert_eq!(b.context.sources.len(), 2);
        assert_eq!(b.edits.order, [input(1), input(2), input(3), borrowed(1)]);
        assert_eq!(refs(&b.edits.spec), b.edits.order, "kept, at the end");

        // the same file for another class: no new probe, its audio joins
        b.add(TrackKind::Audio, "x.mkv", extra());
        assert_eq!(b.context.sources.len(), 2);
        assert_eq!(
            b.edits.order,
            [input(1), input(2), input(3), borrowed(0), borrowed(1)],
            "the file's rows sit in its own order"
        );
        assert!(
            !remuxkit_core::changes::changes(&b.edits.spec, &b.context).contains(&Change::Reorder),
            "two sections of one file are not a reorder"
        );
        assert_eq!(
            b.edits.spec.tracks[3].default,
            Some(false),
            "the input keeps its default"
        );

        b.add(TrackKind::Audio, "x.mkv", extra());
        assert_eq!(b.edits.order.len(), 5, "nothing left to borrow");
    }

    #[test]
    fn a_borrowed_row_toggles_like_any_and_only_its_cross_removes_it() {
        let mut b = file();
        let extra = info(vec![audio(0, false), audio(1, false)]);
        b.add(TrackKind::Audio, "x.ac3", extra);
        assert_eq!(b.edits.order.len(), 5);

        // a press excludes, edits parked, as for the input's rows
        b.send(Message::Flag(borrowed(0), TrackFlag::Commentary));
        b.send(Message::Toggle(borrowed(0)));
        assert_eq!(b.edits.parked.len(), 1);
        assert_eq!(b.edits.order.len(), 5, "the row stays");
        b.send(Message::Toggle(borrowed(0)));
        assert_eq!(
            b.edits.spec.tracks[3].commentary,
            Some(true),
            "back with its edits"
        );

        b.send(Message::Flags(borrowed(0)));
        b.send(Message::Remove(borrowed(0)));
        assert!(b.edits.spec.track_mut(borrowed(0)).is_none());
        assert_eq!(b.edits.order, [input(1), input(2), input(3), borrowed(1)]);
        assert_eq!(b.state.flags_open, None);
        b.send(Message::Remove(input(1)));
        assert_eq!(b.edits.order.len(), 4, "the input's rows cannot be removed");

        b.send(Message::ExcludeAll(TrackKind::Audio));
        assert_eq!(b.edits.parked.len(), 4, "excluded like the rest");
        b.send(Message::Remove(borrowed(1)));
        assert_eq!(b.edits.parked.len(), 3, "removed from the parked too");
        assert_eq!(b.edits.order, [1, 2, 3].map(input));
        assert_eq!(
            b.edits.spec.extras.len(),
            1,
            "an unreferenced extra is inert"
        );

        b.reset_all();
        assert_eq!(b.context.sources.len(), 1);
        assert!(b.edits.spec.extras.is_empty());
    }

    #[test]
    fn intents_replace_the_entry_and_an_empty_set_takes_it_out() {
        let mut b = dolby_vision_file();
        let set = || convert(input(0), true);
        b.send(set());
        assert_eq!(b.edits.spec.transform(input(0)), Some(&dv81()));
        b.send(set());
        assert_eq!(b.edits.spec.transforms.len(), 1, "one entry per track");
        b.send(convert(input(0), false));
        assert!(
            b.edits.spec.transforms.is_empty(),
            "an empty set takes the entry out"
        );

        // the line's ↺ and reset all clear it as well
        b.send(set());
        let line = changes(&b.edits.spec, &b.context)
            .into_iter()
            .find(|c| matches!(c, Change::Transform { .. }))
            .expect("the transform has a line");
        b.reset(&line);
        assert!(b.edits.spec.transforms.is_empty());
        b.send(set());
        b.reset_all();
        assert!(b.edits.spec.transforms.is_empty());
    }

    #[test]
    fn a_conversion_of_a_kept_track_brings_the_destination_back() {
        let mut b = dolby_vision_file();
        b.send(Message::Extract(input(0)));
        b.edits.sync_destination(&b.context);
        assert_eq!(b.edits.spec.destination, Destination::Untouched);

        // the output carries the converted track, so the container changes
        b.send(convert(input(0), true));
        b.edits.sync_destination(&b.context);
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.mkv"));

        b.send(convert(input(0), false));
        b.edits.sync_destination(&b.context);
        assert_eq!(b.edits.spec.destination, Destination::Untouched);
    }

    #[test]
    fn a_borrowed_row_takes_its_transform_along() {
        let mut b = extractable_file();
        let mut extra = info(vec![dolby_vision_7(0)]);
        matroska(&mut extra);
        b.add(TrackKind::Video, "x.mkv", extra);
        b.send(convert(borrowed(0), true));
        assert_eq!(b.edits.spec.transform(borrowed(0)), Some(&dv81()));

        // excluded, only its extraction carries the result, and the
        // container is left alone
        b.send(Message::Toggle(borrowed(0)));
        b.send(Message::Extract(borrowed(0)));
        b.edits.sync_destination(&b.context);
        assert_eq!(b.edits.spec.destination, Destination::Untouched);

        b.send(Message::Remove(borrowed(0)));
        assert!(b.edits.spec.transforms.is_empty());
        b.edits.sync_destination(&b.context);
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.mkv"));
    }

    #[test]
    fn a_transform_is_set_and_cleared_on_a_row_with_an_offer() {
        let mut b = dolby_vision_file();
        let offers = |id| remuxkit_core::spec::offers(input(id), &b.context.sources[0]);
        assert!(!offers(0).is_empty(), "the gear shows on the video");
        assert!(
            matches!(
                offers(1)[..],
                [
                    Offer::AudioEncode { .. },
                    Offer::TrackSync {
                        kind: TrackKind::Audio
                    }
                ]
            ),
            "and on the audio for its encode and its sync"
        );

        b.send(Message::Processing(Some(Scope::Track(input(0)))));
        b.send(convert(input(0), true));
        assert_eq!(b.edits.spec.transform(input(0)), Some(&dv81()));

        b.send(convert(input(0), false));
        assert!(
            b.edits.spec.transforms.is_empty(),
            "an empty set takes the entry out"
        );
        assert_eq!(
            b.state.processing(),
            Some(Scope::Track(input(0))),
            "the pane stays open"
        );
    }

    #[test]
    fn the_metadata_pills_extract_beside_the_input() {
        let mut b = dolby_vision_file();
        b.send(Message::ExtractRpu(input(0)));
        b.send(Message::ExtractHdr10Plus(input(0)));
        assert_eq!(
            b.edits.spec.extracts,
            [
                Extraction::rpu(input(0), "in.rpu.bin"),
                Extraction::hdr10plus(input(0), "in.hdr10plus.json")
            ]
        );

        b.send(Message::ExtractRpu(input(0)));
        assert_eq!(
            b.edits.spec.extracts,
            [Extraction::hdr10plus(input(0), "in.hdr10plus.json")],
            "a second press clears it"
        );
    }

    #[test]
    fn an_av1_track_extracts_to_ivf_and_an_ivf_files_track_once_converted() {
        // an AV1 track of Matroska: its stream as IVF, its metadata files
        // as an HEVC track's
        let mut b = Bench::new(vec![testing::green_mile_in_av1()]);
        b.send(Message::Extract(input(0)));
        b.send(Message::ExtractRpu(input(0)));
        b.send(Message::ExtractHdr10Plus(input(0)));
        assert_eq!(
            b.edits.spec.extracts,
            [
                Extraction::track(input(0), "in.ivf"),
                Extraction::rpu(input(0), "in.rpu.bin"),
                Extraction::hdr10plus(input(0), "in.hdr10plus.json"),
            ]
        );

        // the track alone in an IVF file, which gives it no codec ID. The
        // last pass writes it once it converts it. The probe read the
        // sequence header of its first frame
        let mut ivf = testing::green_mile_in_ivf();
        if let remuxkit_core::probe::Track::Video(video) = &mut ivf.tracks[0] {
            video.coded = Some(Default::default());
        }
        let mut b = Bench::new(vec![ivf]);
        b.edits.spec.input = "in.ivf".into();
        b.send(Message::Extract(input(0)));
        assert_eq!(extracted(&b.edits.spec), [], "not converted");
        let converted = |b: &mut Bench| {
            b.send(Message::VideoEdit(input(0), VideoEdit::Hdr10Plus(true)));
            b.send(Message::Extract(input(0)));
            assert_eq!(
                extracted(&b.edits.spec),
                [(input(0), Path::new("in.0.ivf"))]
            );
            assert_eq!(b.edits.spec.validate(&b.context), Ok(()));
        };
        converted(&mut b);

        // the conversion off takes the extraction along
        b.send(Message::VideoEdit(input(0), VideoEdit::Hdr10Plus(false)));
        assert_eq!(extracted(&b.edits.spec), []);
        // so does the ↺ of the conversion's line. The Matroska output gives
        // the track a record, which has a line of its own
        converted(&mut b);
        let line = changes(&b.edits.spec, &b.context)
            .into_iter()
            .find(|c| {
                matches!(
                    c,
                    Change::Transform {
                        change: TransformChange::Hdr10Plus(_),
                        ..
                    }
                )
            })
            .expect("the conversion has a line");
        b.reset(&line);
        assert_eq!(b.edits.spec.transforms, []);
        assert_eq!(extracted(&b.edits.spec), []);
    }

    /// A Matroska file with a subtitle at track 2
    fn subtitle_file() -> Bench {
        let tracks = vec![dolby_vision_7(0), audio(1, true), subtitle(2)];
        let mut b = Bench::new(vec![info(tracks)]);
        matroska(&mut b.context.sources[0]);
        b
    }

    /// What the sync's switch sends
    fn sync_switch(on: bool) -> Message {
        Message::SyncSwitch(Scope::Track(input(2)), on)
    }

    fn typed(field: SyncField, text: &str) -> Message {
        Message::SyncDraft(Scope::Track(input(2)), field, text.to_owned())
    }

    /// Track 2's sync as `Display` writes it, then the text its shift and
    /// stretch fields show in the open pane
    fn sync_fields(b: &Bench) -> [String; 3] {
        let spec = &b.edits.spec;
        let sync = spec.transform(input(2)).and_then(Intents::sync);
        let sync = sync.expect("the sync is on");
        let pane = b.state.pane().expect("the pane is open");
        let (shift, stretch) = pane.drafts.shown(&Shared::of(&[Some(sync)]));
        [sync.to_string(), shift, stretch]
    }

    fn errors(b: &Bench) -> Vec<SpecError> {
        remuxkit_core::plan::plan(&b.edits.spec, &b.context).errors
    }

    #[test]
    fn a_subtitle_row_switches_its_sync_on_at_no_shift() {
        let mut b = subtitle_file();
        let offered = |id| remuxkit_core::spec::offers(input(id), &b.context.sources[0]);
        let sync = |kind| [Offer::TrackSync { kind }];
        assert_eq!(
            offered(2),
            sync(TrackKind::Subtitle),
            "the gear shows on the subtitle"
        );
        assert!(
            offered(1).ends_with(&sync(TrackKind::Audio)),
            "and on the audio"
        );

        b.send(Message::Processing(Some(Scope::Track(input(2)))));
        b.send(sync_switch(true));
        assert_eq!(sync_fields(&b), ["0 ms", "0", ""]);
        // held back until a shift or a stretch is typed
        assert_eq!(
            errors(&b),
            [SpecError::SyncMovesNothing { track: input(2) }]
        );

        b.send(sync_switch(false));
        assert_eq!(b.edits.spec.transforms, []);
        assert_eq!(errors(&b), []);
    }

    #[test]
    fn an_audio_row_syncs_by_its_shift() {
        let mut b = subtitle_file();
        let audio = input(1);
        let synced = |shift_ms| {
            let sync = TrackSync {
                shift_ms,
                stretch: None,
            };
            Intents::of(TrackKind::Audio).with_sync(Some(sync))
        };
        b.send(Message::Processing(Some(Scope::Track(audio))));

        // the audio's switch, held back until a shift is typed
        b.send(Message::SyncSwitch(Scope::Track(audio), true));
        assert_eq!(b.edits.spec.transform(audio), Some(&synced(0)));
        assert_eq!(errors(&b), [SpecError::SyncMovesNothing { track: audio }]);

        b.send(Message::SyncDraft(
            Scope::Track(audio),
            SyncField::Shift,
            "-80".to_owned(),
        ));
        assert_eq!(b.edits.spec.transform(audio), Some(&synced(-80)));
        assert_eq!(errors(&b), []);
    }

    /// A Matroska file with three subtitles, the last one excluded
    fn subtitles_file() -> Bench {
        let tracks = vec![
            dolby_vision_7(0),
            audio(1, true),
            subtitle(2),
            subtitle(3),
            subtitle(4),
        ];
        let mut b = Bench::new(vec![info(tracks)]);
        matroska(&mut b.context.sources[0]);
        b.send(Message::Toggle(input(4)));
        b
    }

    fn sync_of(b: &Bench, id: u64) -> Option<TrackSync> {
        b.edits.spec.transform(input(id)).and_then(Intents::sync)
    }

    #[test]
    fn a_class_gear_shows_where_one_edit_reaches_every_kept_track() {
        let mut b = subtitles_file();
        let gear = |b: &Bench, kind| {
            crate::workbench::processing::class_wide(&b.edits.spec, &b.context.sources, kind)
        };

        assert!(gear(&b, TrackKind::Subtitle), "two kept subtitles");
        assert!(
            !gear(&b, TrackKind::Audio),
            "one audio track has its row's gear"
        );
        assert!(
            !gear(&b, TrackKind::Video),
            "a Dolby Vision edit is the track's own"
        );
        b.send(Message::Toggle(input(3)));
        assert!(!gear(&b, TrackKind::Subtitle), "one kept subtitle left");
    }

    #[test]
    fn a_class_sync_reaches_every_kept_track_of_the_class() {
        let mut b = subtitles_file();
        let class = Scope::Class(TrackKind::Subtitle);
        let draft = |scope, field, text: &str| Message::SyncDraft(scope, field, text.to_owned());
        b.send(Message::Processing(Some(class)));

        // on at no shift for both kept subtitles, each held back on its own
        b.send(Message::SyncSwitch(class, true));
        let off = TrackSync::default();
        assert_eq!([sync_of(&b, 2), sync_of(&b, 3)], [Some(off); 2]);
        assert_eq!(sync_of(&b, 4), None, "the excluded one is left alone");
        assert_eq!(sync_of(&b, 1), None, "and so is the audio");
        assert_eq!(
            errors(&b),
            [2, 3].map(|id| SpecError::SyncMovesNothing { track: input(id) })
        );

        // a shift reaches both, and a stretch of one's own stays through it
        b.send(draft(Scope::Track(input(2)), SyncField::Stretch, "25/24"));
        b.send(draft(class, SyncField::Shift, "-100"));
        let shifted = |stretch: Option<&str>| {
            Some(TrackSync {
                shift_ms: -100,
                stretch: stretch.map(|r| r.parse().unwrap()),
            })
        };
        assert_eq!(
            [sync_of(&b, 2), sync_of(&b, 3)],
            [shifted(Some("25/24")), shifted(None)]
        );
        assert_eq!(errors(&b), []);

        // what is typed for the class goes with the ↺ on one of its lines
        b.send(draft(class, SyncField::Shift, "-"));
        let typed = |b: &Bench| b.state.pane().unwrap().drafts.shown(&Shared::of(&[])).0;
        assert_eq!(typed(&b), "-");
        let line = changes(&b.edits.spec, &b.context)
            .into_iter()
            .find(|c| c.track() == Some(input(2)))
            .unwrap();
        b.reset(&line);
        assert_eq!(typed(&b), "");

        // off takes every one away
        b.send(Message::SyncSwitch(class, false));
        assert_eq!(b.edits.spec.transforms, []);
    }

    #[test]
    fn a_class_switched_on_keeps_a_tracks_own_sync() {
        let mut b = subtitles_file();
        b.send(Message::SyncSwitch(Scope::Track(input(3)), true));
        b.send(Message::SyncDraft(
            Scope::Track(input(3)),
            SyncField::Shift,
            "250".to_owned(),
        ));

        b.send(Message::SyncSwitch(Scope::Class(TrackKind::Subtitle), true));
        assert_eq!(sync_of(&b, 2), Some(TrackSync::default()));
        assert_eq!(sync_of(&b, 3).map(|s| s.shift_ms), Some(250));
    }

    #[test]
    fn the_sync_follows_its_fields_whenever_they_read_as_a_value() {
        let mut b = subtitle_file();
        b.send(Message::Processing(Some(Scope::Track(input(2)))));
        b.send(sync_switch(true));

        // a lone minus stays as typed; the sync waits for a number
        b.send(typed(SyncField::Shift, "-"));
        assert_eq!(sync_fields(&b), ["0 ms", "-", ""]);
        b.send(typed(SyncField::Shift, "-1500"));
        assert_eq!(sync_fields(&b), ["-1500 ms", "-1500", ""]);
        // a letter is refused, and the field keeps what it had
        b.send(typed(SyncField::Shift, "-1500x"));
        assert_eq!(sync_fields(&b), ["-1500 ms", "-1500", ""]);

        b.send(typed(SyncField::Stretch, "25/"));
        assert_eq!(sync_fields(&b), ["-1500 ms", "-1500", "25/"]);
        b.send(typed(SyncField::Stretch, "25/23.976"));
        assert_eq!(
            sync_fields(&b),
            ["-1500 ms × 25000/23976", "-1500", "25/23.976"]
        );
        assert_eq!(errors(&b), []);

        // an emptied field is no shift, then no stretch
        b.send(typed(SyncField::Shift, ""));
        assert_eq!(sync_fields(&b), ["× 25000/23976", "", "25/23.976"]);
        b.send(typed(SyncField::Stretch, ""));
        assert_eq!(sync_fields(&b), ["0 ms", "", ""]);
        assert_eq!(
            errors(&b),
            [SpecError::SyncMovesNothing { track: input(2) }]
        );

        // with the sync off there is nothing for a field to set
        b.send(sync_switch(false));
        b.send(typed(SyncField::Shift, "250"));
        assert_eq!(b.edits.spec.transforms, []);
    }

    #[test]
    fn typed_text_ends_with_the_switch_the_pane_and_a_reset() {
        let mut b = subtitle_file();
        b.send(Message::Processing(Some(Scope::Track(input(2)))));
        b.send(sync_switch(true));

        // off and on again starts afresh
        b.send(typed(SyncField::Shift, "-"));
        b.send(sync_switch(false));
        b.send(sync_switch(true));
        assert_eq!(sync_fields(&b)[1], "0");

        // the gear of the open pane keeps it; another pane does not
        b.send(typed(SyncField::Shift, "-"));
        b.send(Message::Processing(Some(Scope::Track(input(2)))));
        assert_eq!(sync_fields(&b)[1], "-");
        b.send(Message::Processing(Some(Scope::Track(input(0)))));
        b.send(Message::Processing(Some(Scope::Track(input(2)))));
        assert_eq!(sync_fields(&b)[1], "0");

        // the ↺ on the sync's line, then reset all
        b.send(typed(SyncField::Shift, "-25"));
        let line = changes(&b.edits.spec, &b.context)
            .into_iter()
            .find(|c| matches!(c, Change::Transform { .. }))
            .unwrap();
        b.reset(&line);
        assert_eq!(b.edits.spec.transforms, []);
        b.send(sync_switch(true));
        assert_eq!(sync_fields(&b)[1], "0");

        b.send(typed(SyncField::Shift, "-25"));
        b.reset_all();
        assert_eq!(
            b.state.processing(),
            Some(Scope::Track(input(2))),
            "the pane stays"
        );
        b.send(sync_switch(true));
        assert_eq!(sync_fields(&b)[1], "0");
    }

    #[test]
    fn an_excluded_row_keeps_its_transform_until_it_is_cleared() {
        let mut b = dolby_vision_file();
        b.send(convert(input(0), true));
        b.send(Message::Toggle(input(0)));
        assert_eq!(b.edits.spec.transform(input(0)), Some(&dv81()));

        // nothing carries the result until the row is extracted or back
        let plan = remuxkit_core::plan::plan(&b.edits.spec, &b.context);
        assert!(
            plan.errors
                .iter()
                .any(|e| matches!(e, remuxkit_core::spec::SpecError::TransformUnused { .. })),
            "got: {:?}",
            plan.errors
        );
        b.send(Message::Extract(input(0)));
        let plan = remuxkit_core::plan::plan(&b.edits.spec, &b.context);
        assert!(plan.errors.is_empty(), "got: {:?}", plan.errors);
    }

    /// What a control of track 2's encode section sends
    fn encode_edit(edit: AudioEdit) -> Message {
        Message::AudioEdit(input(2), edit)
    }

    /// The extension of the first extraction's path
    fn extracted_ext(b: &Bench) -> Option<String> {
        let path = b.edits.spec.extracts[0].path();

        path.extension().map(|e| e.to_string_lossy().into_owned())
    }

    #[test]
    fn an_audio_edit_sets_the_encode_and_the_extraction_follows_its_codec() {
        let mut b = extractable_file();
        let encode = |b: &Bench| {
            let transform = b.edits.spec.transform(input(2));
            transform.and_then(Intents::audio_encode)
        };
        b.send(Message::Extract(input(2)));
        assert_eq!(extracted_ext(&b).as_deref(), Some("ac3"));

        b.send(encode_edit(AudioEdit::Encode(true)));
        b.send(encode_edit(AudioEdit::Codec(AudioCodec::Opus)));
        assert_eq!(encode(&b).map(|e| e.codec), Some(AudioCodec::Opus));
        assert_eq!(extracted_ext(&b).as_deref(), Some("opus"));
        b.send(encode_edit(AudioEdit::Codec(AudioCodec::Flac)));
        assert_eq!(extracted_ext(&b).as_deref(), Some("flac"));
        b.send(encode_edit(AudioEdit::Encode(false)));
        assert!(b.edits.spec.transforms.is_empty());
        assert_eq!(extracted_ext(&b).as_deref(), Some("ac3"));

        // so does the reset of the encode's line
        b.send(encode_edit(AudioEdit::Encode(true)));
        b.send(encode_edit(AudioEdit::Codec(AudioCodec::Flac)));
        let lines = changes(&b.edits.spec, &b.context);
        let is_encode = |c: &&Change| {
            matches!(
                c,
                Change::Transform {
                    change: TransformChange::AudioEncode { .. },
                    ..
                }
            )
        };
        b.reset(lines.iter().find(is_encode).expect("the encode has a line"));
        assert_eq!(extracted_ext(&b).as_deref(), Some("ac3"));

        // a path picked with another extension stays as it is
        *b.edits.spec.extracts[0].path_mut() = "picked.bin".into();
        b.send(encode_edit(AudioEdit::Encode(true)));
        assert_eq!(extracted_ext(&b).as_deref(), Some("bin"));
    }

    #[test]
    fn the_reset_of_a_dolby_vision_line_keeps_the_encode() {
        let mut b = Bench::new(vec![info(vec![dolby_vision_7(0), audio(1, true)])]);
        matroska(&mut b.context.sources[0]);
        b.send(Message::VideoEdit(input(0), VideoEdit::Encode(true)));
        let video = |b: &Bench| {
            let transform = b.edits.spec.transform(input(0));
            transform.and_then(Intents::video).cloned()
        };
        let both = video(&b).expect("the encode is on");
        assert!(both.encode.is_some() && both.dolby_vision.is_some());

        let lines = changes(&b.edits.spec, &b.context);
        let is_dolby_vision = |c: &&Change| {
            matches!(
                c,
                Change::Transform {
                    change: TransformChange::DolbyVision { .. },
                    ..
                }
            )
        };
        let line = lines.iter().find(is_dolby_vision);
        b.reset(line.expect("the conversion has a line"));
        let encode_alone = VideoIntents {
            encode: both.encode,
            ..VideoIntents::default()
        };
        assert_eq!(video(&b), Some(encode_alone));
    }

    #[test]
    fn the_reset_of_the_dolby_vision_line_an_encode_implies_takes_the_encode_back() {
        let p81 = testing::wide_pq_dolby_vision(0, DvProfile::P8 { compat_id: 1 }, 8, None);
        let mut b = Bench::new(vec![info(vec![p81, audio(1, true)])]);
        matroska(&mut b.context.sources[0]);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        let set = b.edits.spec.transform(input(0)).and_then(Intents::video);
        assert_eq!(set.expect("the encode is on").dolby_vision, None);

        // the encode keeps the RPUs, which AV1 records as profile 10
        let is_dolby_vision = |c: &&Change| {
            matches!(
                c,
                Change::Transform {
                    change: TransformChange::DolbyVision { .. },
                    ..
                }
            )
        };
        let lines = changes(&b.edits.spec, &b.context);
        let line = lines.iter().find(is_dolby_vision);
        b.reset(line.expect("the encode implies a line"));
        let lines = changes(&b.edits.spec, &b.context);
        assert_eq!(lines.iter().find(is_dolby_vision), None);
        let transform = b.edits.spec.transform(input(0));
        assert_eq!(transform.and_then(Intents::video_encode), None);
    }

    #[test]
    fn a_dolby_vision_line_the_container_gives_has_no_edit_behind_it() {
        let is_dolby_vision = |c: &&Change| {
            matches!(
                c,
                Change::Transform {
                    change: TransformChange::DolbyVision { .. },
                    ..
                }
            )
        };
        // the track alone in an IVF file, whose RPUs have no record. The
        // Matroska output gives it one
        let mut b = Bench::new(vec![testing::green_mile_in_ivf()]);
        b.edits.spec.input = "in.ivf".into();
        b.refresh();
        let lines = changes(&b.edits.spec, &b.context);
        let gained = lines.iter().find(is_dolby_vision).expect("P10 → P10.1");
        assert!(!has_edit_behind(&b.edits.spec, gained));

        // a set the user turns on is an edit
        b.send(Message::VideoEdit(input(0), VideoEdit::DolbyVision(true)));
        b.refresh();
        let lines = changes(&b.edits.spec, &b.context);
        let kept = lines.iter().find(is_dolby_vision).expect("the set's line");
        assert!(has_edit_behind(&b.edits.spec, kept));
    }

    /// The Dolby Vision set of track 0
    fn dolby_vision_set(b: &Bench) -> Option<DolbyVision> {
        let video = b.edits.spec.transform(input(0)).and_then(Intents::video);
        video.and_then(|video| video.dolby_vision.clone())
    }

    /// A bench of the AV1 `green-mile` alone, P10.1, whose own RPUs are kept
    /// with an L6 of its own. The output is `out.mkv`
    fn av1_with_a_dolby_vision_set() -> (Bench, DolbyVision) {
        let av1 = testing::green_mile_in_av1().tracks[0].clone();
        let mut b = Bench::new(vec![info(vec![av1])]);
        matroska(&mut b.context.sources[0]);
        b.send(Message::VideoEdit(input(0), VideoEdit::DolbyVision(true)));
        b.send(Message::VideoEdit(input(0), VideoEdit::Level6(true)));
        b.refresh();
        let set = dolby_vision_set(&b).expect("the switch is on");
        assert_eq!((set.target, set.level6.is_some()), (DvTarget::Keep, true));

        (b, set)
    }

    #[test]
    fn a_dolby_vision_set_follows_the_output_into_webm_and_out_of_it() {
        let mut b = Bench::new(vec![info(vec![dolby_vision_7(0)])]);
        matroska(&mut b.context.sources[0]);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        let pick = |b: &mut Bench, path: &str| {
            b.edits.spec.destination = Destination::new_file(path);
            b.refresh();
        };
        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        b.refresh();
        let made = dolby_vision_set(&b).expect("the encode makes a set");
        assert_eq!(b.edits.dv_by_encode, [(input(0), made.clone())]);

        // a WebM output takes no RPUs into AV1. The encode leaves them out
        // itself, so the set it made goes
        pick(&mut b, "out.webm");
        assert_eq!(dolby_vision_set(&b), None);
        assert!(b.edits.dv_by_encode.is_empty());
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));

        // out of WebM, the encode gets its set again
        pick(&mut b, "out.mkv");
        assert_eq!(dolby_vision_set(&b), Some(made.clone()));
        assert_eq!(b.edits.dv_by_encode, [(input(0), made)]);
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));

        // the edits of the RPUs that the encode found come back with it, and
        // stay without it. Its target does neither
        b.send(video_edit(VideoEdit::Encode(false)));
        b.edits.spec.transforms.clear();
        b.send(video_edit(VideoEdit::DolbyVision(true)));
        b.send(video_edit(VideoEdit::Target(DvTarget::Keep)));
        b.send(video_edit(VideoEdit::Level6(true)));
        let own = dolby_vision_set(&b).expect("the edits of the user");
        assert_eq!((own.target, own.level6.is_some()), (DvTarget::Keep, true));
        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        for path in ["out.webm", "out.mkv"] {
            pick(&mut b, path);
        }
        let in_encode = dolby_vision_set(&b).expect("the encode's target");
        assert_eq!(in_encode.level6, own.level6);
        assert_ne!(in_encode.target, DvTarget::Keep);
        b.send(video_edit(VideoEdit::Encode(false)));
        assert_eq!(dolby_vision_set(&b), Some(own));

        // a set of the user's is parked in WebM. A copy would keep the RPUs
        // without a record, which validation refuses
        let (mut b, own) = av1_with_a_dolby_vision_set();
        pick(&mut b, "out.webm");
        assert_eq!(dolby_vision_set(&b), None);
        assert_eq!(b.edits.dv_parked_for_webm, [(input(0), own.clone())]);
        assert!(b.edits.dv_by_encode.is_empty());
        let in_webm = SpecError::DolbyVisionInWebm { track: input(0) };
        assert_eq!(b.edits.spec.validate(&b.context), Err(vec![in_webm]));

        // out of WebM, it comes back whole
        pick(&mut b, "out.mkv");
        assert_eq!(dolby_vision_set(&b), Some(own.clone()));
        assert!(b.edits.dv_parked_for_webm.is_empty());
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));

        // a choice made in WebM stays: the switch there starts at the
        // removal, and the parked set is dropped
        pick(&mut b, "out.webm");
        b.send(video_edit(VideoEdit::DolbyVision(true)));
        b.refresh();
        let removed = dolby_vision_set(&b).map(|dv| dv.target);
        assert_eq!(removed, Some(DvTarget::Removed));
        assert!(b.edits.dv_parked_for_webm.is_empty());
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));
        pick(&mut b, "out.mkv");
        assert_eq!(dolby_vision_set(&b).map(|dv| dv.target), removed);
    }

    /// `track`, a video, in an MP4 file whose reader serves the track for
    /// the pass and not for the carry. The track's track_ID is 1
    fn carry_refused_in_mp4(mut track: Track) -> Bench {
        let Track::Video(video) = &mut track else {
            unreachable!("a video track")
        };
        video.common.number = Some(1);
        video.common.mp4 = Some(testing::mp4_pass_facts());
        let mut b = Bench::new(vec![info(vec![track])]);
        b.context.sources[0].container.format = Some(MP4.to_owned());
        b
    }

    /// `track`, a video, in an MP4 file whose reader serves the track for
    /// the pass. The reader refuses its carry to an encode that reads the
    /// file itself, for a cut. The muxer takes the track by its track_ID, 1
    fn cut_in_mp4(mut track: Track) -> Bench {
        let Track::Video(video) = &mut track else {
            unreachable!("a video track")
        };
        video.common.mp4 = Some(testing::mp4_cut_facts());
        video.common.number = Some(1);
        let mut b = Bench::new(vec![info(vec![track])]);
        b.context.sources[0].container.format = Some(MP4.to_owned());
        b
    }

    /// The mux feeds an MP4 video to its encode as remuxkit's reader reads
    /// it, so a cut lets the metadata change across the encode, as validate
    /// answers. The encode that starts drops the profile 7 video's
    /// enhancement layer, so it takes a set of profile 8.1. The RPU and
    /// HDR10+ extractions stay beside it
    #[test]
    fn the_metadata_extractions_stay_beside_an_encode_the_mux_feeds() {
        let mut video = testing::dolby_vision_7(0);
        if let Track::Video(video) = &mut video {
            video.bitstream = Some(BitstreamInfo {
                dv_rpu: true,
                hdr10plus: true,
                hdr10plus_version: Some(1),
                ..BitstreamInfo::default()
            });
        }
        let mut b = cut_in_mp4(video);
        b.send(Message::ExtractRpu(input(0)));
        b.send(Message::ExtractHdr10Plus(input(0)));
        assert_eq!(b.edits.spec.extracts.len(), 2);

        b.send(Message::VideoEdit(input(0), VideoEdit::Encode(true)));
        b.refresh();
        assert_eq!(b.edits.spec.extracts.len(), 2);
        let target = dolby_vision_set(&b).map(|dv| dv.target);
        assert_eq!(target, Some(DvTarget::Profile81));
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));
    }

    /// The RPU and HDR10+ extractions go with the pane's sections, whose
    /// pills set them, when an encode the carry refuses keeps the metadata
    /// from changing. The output carries none of either
    #[test]
    fn an_encode_the_carry_refuses_takes_the_metadata_extractions_with_it() {
        let p81 = DvProfile::P8 { compat_id: 1 };
        let mut video = testing::wide_pq_dolby_vision(0, p81, 8, None);
        if let Track::Video(video) = &mut video {
            video.bitstream = Some(BitstreamInfo {
                dv_rpu: true,
                hdr10plus: true,
                hdr10plus_version: Some(1),
                ..BitstreamInfo::default()
            });
        }
        let mut b = carry_refused_in_mp4(video);
        b.send(Message::ExtractRpu(input(0)));
        b.send(Message::ExtractHdr10Plus(input(0)));
        assert_eq!(b.edits.spec.extracts.len(), 2);
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));

        b.send(Message::VideoEdit(input(0), VideoEdit::Encode(true)));
        b.refresh();
        assert_eq!(b.edits.spec.extracts, []);
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));
    }

    /// A Dolby Vision set parked by a WebM output stays out once the output
    /// is Matroska again, beside an encode the carry refuses. The pane shows
    /// no Dolby Vision section beside that encode
    #[test]
    fn a_parked_dolby_vision_set_stays_out_beside_an_encode_the_carry_refuses() {
        let av1 = testing::green_mile_in_av1().tracks[0].clone();
        let mut b = carry_refused_in_mp4(av1);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        let pick = |b: &mut Bench, path: &str| {
            b.edits.spec.destination = Destination::new_file(path);
            b.refresh();
        };
        b.send(video_edit(VideoEdit::DolbyVision(true)));
        b.send(video_edit(VideoEdit::Level6(true)));
        b.refresh();
        let own = dolby_vision_set(&b).expect("the switch is on");
        pick(&mut b, "out.webm");
        assert_eq!(b.edits.dv_parked_for_webm, [(input(0), own)]);

        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        b.refresh();
        pick(&mut b, "out.mkv");
        assert_eq!(dolby_vision_set(&b), None);
        assert!(b.edits.dv_parked_for_webm.is_empty());
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));
    }

    /// A Dolby Vision set parked by a WebM output comes back once the output
    /// is Matroska again, beside an encode of an MP4 cut that the mux feeds.
    /// The metadata changes across that encode, as validate answers
    #[test]
    fn a_parked_dolby_vision_set_comes_back_beside_an_encode_the_mux_feeds() {
        let av1 = testing::green_mile_in_av1().tracks[0].clone();
        let mut b = cut_in_mp4(av1);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        let pick = |b: &mut Bench, path: &str| {
            b.edits.spec.destination = Destination::new_file(path);
            b.refresh();
        };
        b.send(video_edit(VideoEdit::DolbyVision(true)));
        b.send(video_edit(VideoEdit::Level6(true)));
        b.refresh();
        let own = dolby_vision_set(&b).expect("the switch is on");
        pick(&mut b, "out.webm");
        assert_eq!(b.edits.dv_parked_for_webm, [(input(0), own)]);

        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        b.refresh();
        pick(&mut b, "out.mkv");
        assert!(dolby_vision_set(&b).is_some());
        assert!(b.edits.dv_parked_for_webm.is_empty());
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));
    }

    #[test]
    fn a_dolby_vision_set_is_parked_when_in_place_consent_ends_into_webm() {
        let (mut b, own) = av1_with_a_dolby_vision_set();
        b.edits.spec.destination = Destination::new_file("out.webm");
        b.edits.set_in_place(true);
        // the set's remux ends the consent, and the picked output is back
        b.refresh();
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.webm"));
        assert_eq!(dolby_vision_set(&b), None);
        assert_eq!(b.edits.dv_parked_for_webm, [(input(0), own)]);
    }

    /// An edit in place leaves the track as it is, so it takes no set out of
    /// WebM. The set would need a new file
    #[test]
    fn a_dolby_vision_set_parked_for_webm_stays_so_in_place() {
        let retitled = || {
            let (mut b, own) = av1_with_a_dolby_vision_set();
            b.edits.spec.destination = Destination::new_file("out.webm");
            b.edits.spec.title = Edit::Set("Retitled".to_owned());
            b.refresh();
            b.edits.set_in_place(true);
            b.refresh();
            (b, own)
        };

        let (mut b, own) = retitled();
        assert!(b.edits.spec.in_place());
        assert_eq!(dolby_vision_set(&b), None);
        assert_eq!(b.edits.dv_parked_for_webm, [(input(0), own.clone())]);
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));

        // the consent ends, and the output is the WebM again
        b.edits.set_in_place(false);
        b.refresh();
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.webm"));
        assert_eq!(b.edits.dv_parked_for_webm, [(input(0), own.clone())]);
        b.edits.set_output_path("out.mkv".into());
        b.refresh();
        assert_eq!(dolby_vision_set(&b), Some(own));

        // an MKV output takes the set, which then needs the new file
        let (mut b, own) = retitled();
        b.edits.set_output_path("out.mkv".into());
        b.refresh();
        assert_eq!(dolby_vision_set(&b), Some(own));
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.mkv"));
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));
    }

    #[test]
    fn a_dolby_vision_set_is_parked_when_its_track_is_kept_again_in_webm() {
        for keep_again in [
            Message::Toggle(input(0)),
            Message::KeepAll(TrackKind::Video),
        ] {
            let (mut b, own) = av1_with_a_dolby_vision_set();
            b.send(Message::Toggle(input(0)));
            b.edits.spec.destination = Destination::new_file("out.webm");
            b.refresh();
            assert_eq!(dolby_vision_set(&b), Some(own.clone()), "not kept");

            b.send(keep_again.clone());
            b.refresh();
            assert_eq!(dolby_vision_set(&b), None, "{keep_again:?}");
            assert_eq!(b.edits.dv_parked_for_webm, [(input(0), own)]);
        }
    }

    #[test]
    fn the_switch_starts_at_the_removal_while_a_webm_output_waits_behind_an_extraction() {
        // nothing changes the container, so the job only extracts, and the
        // output waits
        let av1 = testing::green_mile_in_ivf().tracks[0].clone();
        let mut b = Bench::new(vec![info(vec![av1])]);
        matroska(&mut b.context.sources[0]);
        b.edits.spec.destination = Destination::new_file("out.webm");
        b.send(Message::Extract(input(0)));
        b.refresh();
        assert_eq!(b.edits.spec.destination, Destination::Untouched);
        assert_eq!(b.edits.kept_in_webm, [input(0)]);

        // the removal changes the container, and the output comes back
        b.send(Message::VideoEdit(input(0), VideoEdit::DolbyVision(true)));
        b.refresh();
        let set = dolby_vision_set(&b).map(|dv| dv.target);
        assert_eq!(set, Some(DvTarget::Removed));
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.webm"));
        assert_eq!(b.edits.spec.validate(&b.context), Ok(()));
    }

    /// Types `text` over the whole line of parameters of track 0
    fn type_line(b: &mut Bench, text: &str) {
        use iced::widget::text_editor::{Action, Edit};

        let paste = Edit::Paste(std::sync::Arc::new(text.to_owned()));
        b.send(Message::EncoderLine(input(0), Action::SelectAll));
        b.send(Message::EncoderLine(input(0), Action::Edit(paste)));
    }

    /// The encode of track 0
    fn video_encode_of(b: &Bench) -> VideoEncode {
        let transform = b.edits.spec.transform(input(0));

        transform.and_then(Intents::video_encode).unwrap()
    }

    /// The text the field of the line of parameters shows, and what keeps
    /// a job from running with it
    fn line_field_of(b: &Bench) -> Option<(String, Vec<String>)> {
        let field = b.state.pane().and_then(|pane| pane.line.as_ref())?;

        Some((field.text(), field.problems().to_vec()))
    }

    #[test]
    fn expert_mode_gives_the_encode_a_line_in_place_of_its_controls() {
        let mut b = Bench::new(vec![info(vec![testing::hdr10(0), audio(1, true)])]);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        // the line a job runs with, the text the field shows, and what
        // the field holds against the text
        let line = |b: &Bench| video_encode_of(b).expert_line();
        let shown = |b: &Bench| line_field_of(b).map(|(text, _)| text);
        let problems = |b: &Bench| line_field_of(b).map_or_else(Vec::new, |(_, held)| held);
        let held = |b: &Bench| {
            let errors = b.edits.unread_line_errors();
            errors.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        let pane = Message::Processing(Some(Scope::Track(input(0))));
        b.send(pane.clone());
        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Quality(22)));
        assert_eq!((line(&b), shown(&b)), (None, None));

        // the line starts as the controls were
        b.send(video_edit(VideoEdit::Expert(true, None)));
        let started = Some("--preset slow --crf 22".to_owned());
        assert_eq!((line(&b), shown(&b)), (started.clone(), started));

        let typed = "--preset slower   --crf 17 --no-sao";
        type_line(&mut b, typed);
        let read = Some("--preset slower --crf 17 --no-sao".to_owned());
        assert_eq!(line(&b), read);
        assert_eq!(shown(&b).as_deref(), Some(typed), "as it was typed");
        assert_eq!(problems(&b), [""; 0]);
        // a press of the mode in use changes nothing
        b.send(video_edit(VideoEdit::Expert(true, None)));
        assert_eq!(
            (line(&b), shown(&b).as_deref()),
            (read.clone(), Some(typed))
        );

        // a line that does not read stays in the field. The job keeps the
        // line that read last, and waits
        type_line(&mut b, "--preset slower --crf");
        let unread = "\"crf\" needs a value";
        assert_eq!(line(&b), read);
        assert_eq!(shown(&b).as_deref(), Some("--preset slower --crf"));
        assert_eq!(problems(&b), [unread]);
        assert_eq!(
            held(&b),
            [format!("track 0: invalid encoder parameters ({unread})")]
        );
        // a pane opened again shows what was typed
        b.send(Message::Processing(None));
        b.send(pane.clone());
        assert_eq!(shown(&b).as_deref(), Some("--preset slower --crf"));
        assert_eq!(problems(&b), [unread]);

        // the field holds what the encoder's table has against a line that
        // reads. Validation holds the job
        type_line(&mut b, "--crf 20 --bogus 1");
        assert_eq!(line(&b).as_deref(), Some("--crf 20 --bogus 1"));
        assert_eq!(held(&b), [""; 0]);
        let refused = problems(&b);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].starts_with("x265 4.3 has no parameter \"bogus\""));
        assert!(b.edits.spec.validate(&b.context).is_err());

        type_line(&mut b, "--crf 20");
        assert_eq!(line(&b).as_deref(), Some("--crf 20"));
        assert_eq!(problems(&b), [""; 0]);

        // Simple brings the controls back as they were, and Expert the
        // line as it was typed
        b.send(video_edit(VideoEdit::Expert(false, Some(30))));
        let slow = Some(Preset::X265(X265Preset::Slow));
        assert_eq!(
            video_encode_of(&b).settings,
            EncoderSettings::simple(22, slow)
        );
        assert_eq!(shown(&b), None);
        b.send(video_edit(VideoEdit::Quality(23)));
        b.send(video_edit(VideoEdit::Expert(true, None)));
        let typed_last = Some("--crf 20".to_owned());
        assert_eq!(
            (line(&b), shown(&b)),
            (typed_last.clone(), typed_last.clone())
        );

        // another codec starts at its own line, in expert mode still
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        let av1 = Some("--preset 4 --crf 25".to_owned());
        assert_eq!((line(&b), shown(&b)), (av1.clone(), av1.clone()));
        // each codec's line comes back with the codec, a line that does not
        // read too
        type_line(&mut b, "--crf");
        assert_eq!(held(&b).len(), 1);
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Hevc, None)));
        assert_eq!(
            (line(&b), shown(&b)),
            (typed_last.clone(), typed_last.clone())
        );
        assert_eq!(held(&b), [""; 0]);
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        assert_eq!(
            (line(&b), shown(&b).as_deref()),
            (av1.clone(), Some("--crf"))
        );
        assert_eq!(held(&b).len(), 1);

        // the reset of the encode's line in the Jobs pane takes the encode,
        // its field and a line that does not read
        let lines = changes(&b.edits.spec, &b.context);
        let of_the_encode = |change: &&Change| {
            matches!(
                change,
                Change::Transform {
                    change: TransformChange::VideoEncode { .. },
                    ..
                }
            )
        };
        let encode_line = lines.iter().find(of_the_encode).unwrap().clone();
        b.reset(&encode_line);
        assert_eq!(b.edits.spec.transform(input(0)), None);
        assert_eq!((shown(&b), held(&b).len()), (None, 0));
        // the reset forgets what was typed for each encoder too
        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Expert(true, None)));
        let hevc = Some("--preset slow --crf 18".to_owned());
        assert_eq!((line(&b), shown(&b)), (hevc.clone(), hevc));
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        assert_eq!((line(&b), shown(&b)), (av1.clone(), av1));
    }

    #[test]
    fn an_encode_switched_off_and_on_gets_the_line_typed_last_back_in_expert_mode() {
        let mut b = bench_with_a_line();
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        let shown = |b: &Bench| line_field_of(b).map(|(text, _)| text);
        type_line(&mut b, "--crf 18");
        b.send(video_edit(VideoEdit::Expert(false, None)));
        b.send(video_edit(VideoEdit::Expert(true, None)));
        type_line(&mut b, "--crf 22");

        b.send(video_edit(VideoEdit::Encode(false)));
        b.send(video_edit(VideoEdit::Encode(true)));
        assert_eq!(
            shown(&b),
            None,
            "no app told the workbench to start in expert mode"
        );
        b.send(video_edit(VideoEdit::Expert(true, None)));

        let typed_last = Some("--crf 22".to_owned());
        assert_eq!(video_encode_of(&b).expert_line(), typed_last);
        assert_eq!(shown(&b), typed_last);
    }

    #[test]
    fn an_encode_switched_off_and_on_in_simple_mode_starts_anew() {
        let mut b = Bench::new(vec![info(vec![testing::hdr10(0), audio(1, true)])]);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        b.send(video_edit(VideoEdit::Encode(true)));
        let started = video_encode_of(&b);
        b.send(video_edit(VideoEdit::Quality(22)));

        b.send(video_edit(VideoEdit::Encode(false)));
        b.send(video_edit(VideoEdit::Encode(true)));

        assert_eq!(video_encode_of(&b), started);
    }

    #[test]
    fn a_line_no_one_typed_follows_the_controls() {
        let mut b = Bench::new(vec![info(vec![testing::hdr10(0), audio(1, true)])]);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        b.send(Message::Processing(Some(Scope::Track(input(0)))));
        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Expert(true, None)));
        let line = video_encode_of(&b).expert_line();
        assert_eq!(line.as_deref(), Some("--preset slow --crf 18"));

        b.send(video_edit(VideoEdit::Expert(false, None)));
        b.send(video_edit(VideoEdit::Quality(22)));
        b.send(video_edit(VideoEdit::Expert(true, None)));
        let line = video_encode_of(&b).expert_line();
        assert_eq!(line.as_deref(), Some("--preset slow --crf 22"));
        let shown = line_field_of(&b).map(|(text, _)| text);
        assert_eq!(shown, line);
    }

    /// A set of `line` for the CPU's encoder of `codec`, under `name`
    fn saved_set(name: &str, codec: VideoCodec, line: &str) -> SavedSet {
        let table = table_of(codec, VideoEncoder::Cpu).unwrap();
        let parameters = read_line(table, line).unwrap();

        SavedSet::new(name, table, parameters).unwrap()
    }

    /// A bench whose pane shows track 0, with an HEVC encode in expert
    /// mode
    fn bench_with_a_line() -> Bench {
        let mut b = Bench::new(vec![info(vec![testing::hdr10(0), audio(1, true)])]);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        b.send(Message::Processing(Some(Scope::Track(input(0)))));
        b.send(video_edit(VideoEdit::Encode(true)));
        b.send(video_edit(VideoEdit::Expert(true, None)));

        b
    }

    #[test]
    fn a_set_picked_in_the_pane_becomes_the_line() {
        let mut b = bench_with_a_line();
        type_line(&mut b, "--crf 20 --bogus 1");
        let line = "--preset slower --crf 17 --no-sao";

        b.send(Message::TakeSet(
            input(0),
            saved_set("grain", VideoCodec::Hevc, line),
        ));

        assert_eq!(video_encode_of(&b).expert_line().as_deref(), Some(line));
        assert_eq!(line_field_of(&b), Some((line.to_owned(), Vec::new())));
    }

    #[test]
    fn a_set_picked_in_the_pane_takes_the_place_of_a_line_that_does_not_read() {
        let mut b = bench_with_a_line();
        type_line(&mut b, "--crf");
        assert_eq!(b.edits.unread_line_errors().len(), 1);

        b.send(Message::TakeSet(
            input(0),
            saved_set("grain", VideoCodec::Hevc, "--crf 17"),
        ));

        assert_eq!(b.edits.unread_line_errors().len(), 0);
        assert_eq!(line_field_of(&b), Some(("--crf 17".to_owned(), Vec::new())));
    }

    #[test]
    fn a_set_of_another_encoder_picked_in_the_pane_changes_no_line() {
        let mut b = bench_with_a_line();
        type_line(&mut b, "--crf 20");

        b.send(Message::TakeSet(
            input(0),
            saved_set("grain", VideoCodec::Av1, "--crf 30"),
        ));

        assert_eq!(
            video_encode_of(&b).expert_line().as_deref(),
            Some("--crf 20")
        );
        assert_eq!(line_field_of(&b), Some(("--crf 20".to_owned(), Vec::new())));
    }

    #[test]
    fn a_set_picked_in_the_pane_is_the_lines_set_among_sets_of_the_same_parameters() {
        let mut b = bench_with_a_line();
        let mut sets = SavedSets::default();
        let (first, second) = ("first", "second");
        sets.save(saved_set(first, VideoCodec::Hevc, "--crf 17"));
        sets.save(saved_set(second, VideoCodec::Hevc, "--crf 17"));
        let named = |b: &Bench| {
            let field = b.state.pane().and_then(|pane| pane.line.as_ref()).unwrap();

            field.saved_set(&sets).map(|set| set.name.clone())
        };

        type_line(&mut b, "--crf 17");
        assert_eq!(named(&b).as_deref(), Some(first), "a typed line");

        let picked = saved_set(second, VideoCodec::Hevc, "--crf 17");
        b.send(Message::TakeSet(input(0), picked));
        assert_eq!(named(&b).as_deref(), Some(second));

        // a set of other parameters is no longer the line's
        type_line(&mut b, "--crf 18");
        assert_eq!(named(&b), None);
    }

    #[test]
    fn the_line_is_a_saved_set_while_it_gives_that_sets_parameters() {
        let mut b = bench_with_a_line();
        let mut sets = SavedSets::default();
        sets.save(saved_set("grain", VideoCodec::Hevc, "--crf 17 --no-sao"));
        sets.save(saved_set(
            "fast",
            VideoCodec::Hevc,
            "--preset fast --crf 22",
        ));
        // SVT-AV1's set is not offered to x265
        sets.save(saved_set("other", VideoCodec::Av1, "--crf 20"));
        let named = |b: &Bench| {
            let field = b.state.pane().and_then(|pane| pane.line.as_ref()).unwrap();

            field.saved_set(&sets).map(|set| set.name.clone())
        };

        type_line(&mut b, "--crf 20");
        assert_eq!(named(&b), None);

        type_line(&mut b, "--preset fast --crf 22");
        assert_eq!(named(&b).as_deref(), Some("fast"));

        // the parameters count, however the line is typed
        type_line(&mut b, "--crf   17 --no-sao");
        assert_eq!(named(&b).as_deref(), Some("grain"));

        type_line(&mut b, "--crf 17 --no-sao --aq-mode 3");
        assert_eq!(named(&b), None);

        // a line that does not read holds the parameters that read last
        type_line(&mut b, "--crf 17 --no-sao");
        type_line(&mut b, "--crf 17 --no-sao --aq-mode");
        assert_eq!(named(&b), None);
    }

    #[test]
    fn a_video_edit_sets_the_encode_and_the_extraction_follows_its_codec() {
        let mut b = Bench::new(vec![info(vec![testing::hdr10(0), audio(1, true)])]);
        matroska(&mut b.context.sources[0]);
        let video_edit = |edit| Message::VideoEdit(input(0), edit);
        let encode = |b: &Bench| {
            let transform = b.edits.spec.transform(input(0));
            let encode = transform.and_then(Intents::video_encode);
            encode.and_then(|e| Some((e.codec, e.settings.quality()?, e.settings.preset())))
        };
        b.send(Message::Extract(input(0)));
        assert_eq!(extracted_ext(&b).as_deref(), Some("hevc"));

        b.send(video_edit(VideoEdit::Encode(true)));
        let slow = Preset::X265(X265Preset::Slow);
        assert_eq!(encode(&b), Some((VideoCodec::Hevc, 18, Some(slow))));
        b.send(video_edit(VideoEdit::Quality(22)));
        let slower = Preset::X265(X265Preset::Slower);
        b.send(video_edit(VideoEdit::Preset(slower)));
        assert_eq!(encode(&b), Some((VideoCodec::Hevc, 22, Some(slower))));

        // AV1 starts at its own CRF and preset, and is extracted as IVF
        b.send(video_edit(VideoEdit::Codec(VideoCodec::Av1, None)));
        let preset_4 = Preset::SvtAv1(4);
        assert_eq!(encode(&b), Some((VideoCodec::Av1, 25, Some(preset_4))));
        assert_eq!(extracted_ext(&b).as_deref(), Some("ivf"));

        // the reset of the encode's line takes the encode back
        let lines = changes(&b.edits.spec, &b.context);
        let is_encode = |c: &&Change| {
            matches!(
                c,
                Change::Transform {
                    change: TransformChange::VideoEncode { .. },
                    ..
                }
            )
        };
        b.reset(lines.iter().find(is_encode).expect("the encode has a line"));
        assert!(b.edits.spec.transforms.is_empty());
        assert_eq!(extracted_ext(&b).as_deref(), Some("hevc"));

        // a control of a section that is off changes nothing
        b.send(video_edit(VideoEdit::Quality(30)));
        assert!(b.edits.spec.transforms.is_empty());
    }

    #[test]
    fn an_audio_edit_on_a_gone_row_does_nothing() {
        let mut b = extractable_file();
        b.send(Message::AudioEdit(input(9), AudioEdit::Encode(true)));
        assert!(b.edits.spec.transforms.is_empty());
    }

    #[test]
    fn the_lines_of_an_encode_and_of_a_sync_each_take_back_their_own_intent() {
        let mut b = extractable_file();
        let lines = |b: &Bench| -> Vec<Change> {
            changes(&b.edits.spec, &b.context)
                .into_iter()
                .filter(|c| matches!(c, Change::Transform { .. }))
                .collect()
        };
        let encode_and_sync = |b: &mut Bench| {
            b.send(encode_edit(AudioEdit::Encode(true)));
            b.send(sync_switch(true));
            b.send(typed(SyncField::Shift, "40"));
        };
        // whether track 2 has an encode, and whether it has a sync
        let left = |b: &Bench| {
            let intents = b.edits.spec.transform(input(2));
            let encoded = intents.and_then(Intents::encode).is_some();
            (encoded, intents.and_then(Intents::sync).is_some())
        };

        encode_and_sync(&mut b);
        let [encode, sync] = &lines(&b)[..] else {
            panic!("a line for the encode and one for the sync");
        };
        b.reset(encode);
        assert_eq!(left(&b), (false, true), "the sync stays");
        b.reset(sync);
        assert!(b.edits.spec.transforms.is_empty());

        encode_and_sync(&mut b);
        let [_, sync] = &lines(&b)[..] else {
            panic!("a line for the encode and one for the sync");
        };
        b.reset(sync);
        assert_eq!(left(&b), (true, false), "the encode stays");
    }

    /// The first track derived from track 2
    fn derived() -> TrackRef {
        input(2).nth_derived(1)
    }

    /// Whether the spec keeps the first track derived from track 2
    fn keeps_derived(b: &Bench) -> bool {
        refs(&b.edits.spec).contains(&derived())
    }

    #[test]
    fn a_derived_track_is_added_after_its_source_track_and_opens_its_processing() {
        let mut b = extractable_file();
        b.send(Message::AddDerived(input(2)));
        let rows = [input(1), input(2), derived(), input(3)];
        assert_eq!(b.edits.order, rows);
        assert_eq!(refs(&b.edits.spec), rows);
        let transform = b.edits.spec.transform(derived());
        let encode = transform.and_then(Intents::audio_encode);
        let encode = encode.expect("a derived track is made of its encode");
        assert_eq!(
            (encode.codec, encode.bitrate_kbps),
            (AudioCodec::Ac3, Some(640))
        );
        assert_eq!(b.state.processing(), Some(Scope::Track(derived())));
        assert_eq!(errors(&b), Vec::new());

        // the next one takes the next number, and the place after the first
        b.send(Message::AddDerived(input(2)));
        let second = input(2).nth_derived(2);
        assert_eq!(
            b.edits.order,
            [input(1), input(2), derived(), second, input(3)]
        );

        // a number a removed row leaves free is taken again, in its place
        b.send(Message::Remove(derived()));
        b.send(Message::AddDerived(input(2)));
        assert_eq!(
            b.edits.order,
            [input(1), input(2), derived(), second, input(3)]
        );
    }

    #[test]
    fn a_derived_row_leaves_through_its_close() {
        let mut b = extractable_file();
        b.send(Message::AddDerived(input(2)));
        b.send(Message::Extract(derived()));
        b.send(Message::Remove(derived()));
        assert_eq!(b.edits.order, [1, 2, 3].map(input));
        assert!(b.edits.spec.transforms.is_empty());
        assert!(b.edits.spec.extracts.is_empty());
        assert_eq!(b.state.processing(), None, "its pane closes with it");

        // a borrowed row takes the rows derived from it along
        b.add(TrackKind::Audio, "x.mkv", info(vec![audio(0, false)]));
        b.send(Message::AddDerived(borrowed(0)));
        assert!(b.edits.order.contains(&borrowed(0).nth_derived(1)));
        b.send(Message::Remove(borrowed(0)));
        assert_eq!(b.edits.order, [1, 2, 3].map(input));
        assert!(b.edits.spec.transforms.is_empty());

        // an input row has no ×
        b.send(Message::Remove(input(2)));
        assert_eq!(b.edits.order, [1, 2, 3].map(input));
    }

    #[test]
    fn a_derived_track_is_excluded_only_while_it_is_extracted() {
        let mut b = extractable_file();
        b.send(Message::AddDerived(input(2)));
        b.send(Message::Toggle(derived()));
        assert!(keeps_derived(&b), "nothing else would carry it");
        b.send(Message::ExcludeAll(TrackKind::Audio));
        assert_eq!(refs(&b.edits.spec), [derived()]);

        // excluding its source track leaves it kept
        b.send(Message::KeepAll(TrackKind::Audio));
        b.send(Message::Toggle(input(2)));
        assert!(keeps_derived(&b));
        assert_eq!(errors(&b), Vec::new());

        b.send(Message::Extract(derived()));
        b.send(Message::Toggle(derived()));
        assert!(!keeps_derived(&b), "its extraction carries it");
        assert_eq!(errors(&b), Vec::new());

        // once the extraction is cleared, the track is kept again
        b.send(Message::Extract(derived()));
        assert!(keeps_derived(&b));
        b.send(Message::Extract(derived()));
        b.send(Message::Toggle(derived()));
        b.send(Message::ExtractNone(TrackKind::Audio));
        assert!(keeps_derived(&b));
    }

    #[test]
    fn the_add_line_and_the_encode_line_of_a_derived_track_take_it_away() {
        let mut b = extractable_file();
        let line = |b: &Bench, wanted: fn(&Change) -> bool| {
            let mut lines = changes(&b.edits.spec, &b.context).into_iter();
            lines.find(wanted).expect("the derived track has the line")
        };
        let is_add = |c: &Change| matches!(c, Change::Add { .. });
        let is_encode = |c: &Change| {
            matches!(
                c,
                Change::Transform {
                    change: TransformChange::AudioEncode { .. },
                    ..
                }
            )
        };

        b.send(Message::AddDerived(input(2)));
        b.reset(&line(&b, is_add));
        assert_eq!(b.edits.order, [1, 2, 3].map(input));
        assert!(b.edits.spec.transforms.is_empty());

        b.send(Message::AddDerived(input(2)));
        b.send(Message::SyncSwitch(Scope::Track(derived()), true));
        b.reset(&line(&b, is_encode));
        assert_eq!(b.edits.order, [1, 2, 3].map(input));
        assert!(b.edits.spec.transforms.is_empty(), "its sync goes with it");
        assert_eq!(b.state.processing(), None);
    }

    #[test]
    fn a_derived_track_starts_without_a_name_and_with_its_default_off() {
        let mut b = extractable_file();
        if let Track::Audio(source) = &mut b.context.sources[0].tracks[0] {
            source.common.title = Some("Main".to_owned());
        }
        let first = input(1).nth_derived(1);
        b.send(Message::AddDerived(input(1)));
        let selection = |b: &Bench| b.edits.spec.tracks[1].clone();
        assert_eq!(selection(&b).track_ref(), first);

        // the name of its source track is a name it has to be given
        b.send(Message::Name(first, "Main".to_owned()));
        assert_eq!(selection(&b).name, Edit::Set("Main".to_owned()));
        b.send(Message::Name(first, String::new()));
        assert_eq!(selection(&b).name, Edit::Keep);

        // its source track is the default, and the derived track is not
        b.send(Message::Flag(first, TrackFlag::Default));
        assert_eq!(selection(&b).default, Some(true));
    }

    #[test]
    fn a_kept_derived_track_changes_the_container_and_an_extracted_one_does_not() {
        let mut b = extractable_file();
        b.send(Message::AddDerived(input(2)));
        b.send(Message::Extract(derived()));
        b.edits.sync_destination(&b.context);
        assert_eq!(b.edits.spec.destination, Destination::new_file("out.mkv"));

        b.send(Message::Toggle(derived()));
        b.edits.sync_destination(&b.context);
        assert_eq!(b.edits.spec.destination, Destination::Untouched);
    }

    #[test]
    fn processing_opens_on_a_row_and_closes_with_it() {
        let mut b = file();
        let extra = info(vec![audio(0, false)]);
        b.add(TrackKind::Audio, "x.mkv", extra);

        b.send(Message::Processing(Some(Scope::Track(borrowed(0)))));
        assert_eq!(b.state.processing(), Some(Scope::Track(borrowed(0))));
        b.send(Message::Remove(borrowed(0)));
        assert_eq!(b.state.processing(), None, "the row is gone");

        b.send(Message::Processing(Some(Scope::Track(input(1)))));
        b.send(Message::Processing(None));
        assert_eq!(b.state.processing(), None);

        // the row can also go through the jobs pane
        b.add(TrackKind::Audio, "x.mkv", info(vec![audio(0, false)]));
        b.send(Message::Processing(Some(Scope::Track(borrowed(0)))));
        b.reset(&Change::Add {
            track: borrowed(0),
            kind: TrackKind::Audio,
            size: None,
        });
        assert_eq!(b.state.processing(), None, "the ↺ on the add");

        b.add(TrackKind::Audio, "x.mkv", info(vec![audio(0, false)]));
        b.send(Message::Processing(Some(Scope::Track(borrowed(0)))));
        b.reset_all();
        assert_eq!(b.state.processing(), None, "reset all");
    }
}
