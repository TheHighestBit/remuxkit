use std::path::PathBuf;

use iced::Task;
use remuxkit_core::languages::tag_for;
use remuxkit_core::probe::{MediaInfo, Track, TrackCommon};
use remuxkit_core::remux::{
    AttachmentSelection, Change, Edit, RemuxSpec, TrackFlag, TrackKind, TrackRef, TrackSelection,
    cover_name, cover_slot, same_path,
};

use super::{Message, State, scroll};
use crate::files::Edits;

pub fn update(
    state: &mut State,
    edits: &mut Edits,
    sources: &[MediaInfo],
    message: Message,
) -> Task<Message> {
    let Edits {
        spec,
        parked,
        order,
        ..
    } = edits;
    match message {
        Message::Toggle(track) => {
            if let Some(at) = spec.tracks.iter().position(|t| t.track_ref() == track) {
                parked.push(spec.tracks.remove(at));
                if state.flags_open == Some(track) {
                    state.flags_open = None;
                }
            } else if let Some(at) = parked.iter().position(|t| t.track_ref() == track) {
                include(spec, order, parked.remove(at), sources);
            }
        }
        Message::KeepAll(kind) => {
            let (back, stay) = std::mem::take(parked)
                .into_iter()
                .partition(|t| t.kind == kind);
            *parked = stay;
            for selection in back {
                include(spec, order, selection, sources);
            }
        }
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
            let keep = AttachmentSelection::Keep(id);
            match spec.attachments.iter().position(|a| *a == keep) {
                Some(at) => {
                    spec.attachments.remove(at);
                }
                None => keep_attachment(spec, id),
            }
        }
        Message::KeepAllAttachments => {
            for a in &sources[0].attachments {
                keep_attachment(spec, a.id);
            }
        }
        Message::ExcludeAllAttachments => spec
            .attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(_))),
        Message::RemoveAttachment(path) => spec.attachments.retain(
            |a| !matches!(a, AttachmentSelection::Attach { path: p, .. } if same_path(p, &path)),
        ),
        Message::Add(_) | Message::AddAttachment | Message::Dismiss(..) => {}
        Message::Remove(track) => {
            remove(spec, parked, order, track);
            if state.flags_open == Some(track) {
                state.flags_open = None;
            }
        }
        Message::Flag(track, flag) => {
            let Some(source) = source_track(sources, track) else {
                return Task::none();
            };
            let Some(set) = spec
                .track_mut(track)
                .map(|t| t.flag(flag).unwrap_or(flag.of(source)))
            else {
                return Task::none();
            };
            if flag == TrackFlag::Default && !set {
                // NotSelected can't happen: excluded rows have no toggles
                let _ = spec.make_default(track);
            } else if let Some(t) = spec.track_mut(track) {
                *t.flag_mut(flag) = Some(!set);
            }
        }
        Message::Flags(track) => {
            state.flags_open = (state.flags_open != Some(track)).then_some(track);
        }
        Message::Title(title) => spec.title = edit(title, sources[0].container.title.as_deref()),
        Message::Name(track, name) => {
            let Some(source) = source_track(sources, track) else {
                return Task::none();
            };
            if let Some(t) = spec.track_mut(track) {
                t.name = edit(name, source.title.as_deref());
            }
        }
        Message::Language(track, language) => {
            let Some(source) = source_track(sources, track) else {
                return Task::none();
            };

            if let Some(t) = spec.track_mut(track) {
                let current = source
                    .language_ietf
                    .as_deref()
                    .or(source.language.as_deref().map(tag_for));
                t.language = (current != Some(language.tag.as_str())).then_some(language.tag);
            }
        }
        // drop whatever was typed so the next picker opens clean
        Message::LanguagePickerClosed => state.reset_picker(),
    }
    Task::none()
}

/// Undo the edit behind one planned change, the jobs pane's `↺`
pub fn reset(edits: &mut Edits, sources: &[MediaInfo], change: &Change) {
    let Edits {
        spec,
        parked,
        order,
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
            // the default of an extra is always demoted
            for track in spec.tracks.iter_mut().filter(|t| t.kind == *kind) {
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
        Change::DropChapters => spec.keep_chapters = true,
        Change::DropAttachment { id, .. } => keep_attachment(spec, *id),
        Change::Attach { path, .. } => spec.attachments.retain(
            |a| !matches!(a, AttachmentSelection::Attach { path: p, .. } if same_path(p, path)),
        ),
    }
}

/// Back to the identity remux; only the destination survives, with
/// in-place consent ended
pub fn reset_all(edits: &mut Edits, sources: &mut Vec<MediaInfo>) {
    edits.set_in_place(false);
    sources.truncate(1);
    *edits = Edits::new(RemuxSpec::keeping_all_to(
        &sources[0],
        edits.spec.input.clone(),
        edits.spec.destination.clone(),
    ));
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
    let spec = &mut edits.spec;
    let name = cover_name(&path).ok();
    if let Some(slot) = name.as_deref().and_then(cover_slot) {
        // new cover overrides any existing attachment with the same slot
        let fills = |filename: Option<&str>| filename.and_then(cover_slot) == Some(slot);
        let input = &sources[0].attachments;
        spec.attachments.retain(|a| match a {
            AttachmentSelection::Keep(id) => !input
                .iter()
                .any(|x| x.id == *id && fills(x.filename.as_deref())),
            AttachmentSelection::Attach { name: n, .. } => !fills(n.as_deref()),
        });
    }
    // the same file twice is one row
    spec.attachments.retain(
        |a| !matches!(a, AttachmentSelection::Attach { path: p, .. } if same_path(p, &path)),
    );
    spec.attachments
        .push(AttachmentSelection::Attach { path, name });
}

/// Same text is no edit, nothing is a clear, anything else is set
fn edit(new: String, source: Option<&str>) -> Edit<String> {
    if new == source.unwrap_or("") {
        Edit::Keep
    } else if new.is_empty() {
        Edit::Clear
    } else {
        Edit::Set(new)
    }
}

/// Completely removes a track from the spec, given it is from an extra
fn remove(
    spec: &mut RemuxSpec,
    parked: &mut Vec<TrackSelection>,
    order: &mut Vec<TrackRef>,
    track: TrackRef,
) {
    if track.source == 0 {
        return;
    }

    spec.tracks.retain(|t| t.track_ref() != track);
    parked.retain(|t| t.track_ref() != track);
    order.retain(|r| *r != track);
}

/// Put a parked track back among the kept ones, where the rows have it. If
/// a new track was made default in the mean time, keep that
fn include(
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

pub(super) fn track(sources: &[MediaInfo], r: TrackRef) -> Option<&Track> {
    sources
        .get(r.source)?
        .tracks
        .iter()
        .find(|t| t.common().is_some_and(|c| u64::from(c.index) == r.id))
}

/// The probed track behind `r`
fn source_track(sources: &[MediaInfo], r: TrackRef) -> Option<&TrackCommon> {
    track(sources, r).and_then(Track::common)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use remuxkit_core::probe::{
        Attachment, AudioTrack, ContainerInfo, SpatialAudio, SubtitleKind, SubtitleTrack,
    };

    use super::*;
    use crate::workbench::{file_tags, languages};

    fn audio(index: u32, default: bool) -> Track {
        Track::Audio(AudioTrack {
            common: TrackCommon {
                index,
                codec: "ac3".to_owned(),
                codec_id: None,
                language: Some("eng".to_owned()),
                language_ietf: Some("en".to_owned()),
                title: None,
                default,
                forced: false,
                hearing_impaired: false,
                visual_impaired: false,
                commentary: false,
                original: false,
                text_descriptions: false,
                duration_secs: None,
                bit_rate: None,
                size_bytes: None,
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

    fn subtitle(index: u32) -> Track {
        Track::Subtitle(SubtitleTrack {
            common: match audio(index, false) {
                Track::Audio(a) => a.common,
                _ => unreachable!(),
            },
            kind: SubtitleKind::Text,
        })
    }

    fn file() -> (Vec<MediaInfo>, Edits) {
        let input = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(1, true), audio(2, false), audio(3, false)],
        };
        let spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        let edits = Edits::new(spec);
        (vec![input], edits)
    }

    fn input(id: u64) -> TrackRef {
        TrackRef::input(id)
    }

    fn borrowed(id: u64) -> TrackRef {
        TrackRef { source: 1, id }
    }

    fn refs(spec: &RemuxSpec) -> Vec<TrackRef> {
        spec.tracks.iter().map(TrackSelection::track_ref).collect()
    }

    /// `update`, dropping the task as to not trigger `must_use` lints
    fn send(state: &mut State, edits: &mut Edits, sources: &[MediaInfo], message: Message) {
        let _ = update(state, edits, sources, message);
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

    fn file_with_attachments() -> (Vec<MediaInfo>, Edits) {
        let (mut sources, _) = file();
        sources[0].attachments = vec![
            attached(1, "cover.jpg", "image/jpeg"),
            attached(2, "a.ttf", "font/ttf"),
            attached(3, "b.ttf", "font/ttf"),
        ];
        let edits = Edits::new(RemuxSpec::keeping_all(&sources[0], "in.mkv", "out.mkv"));
        (sources, edits)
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
    fn picking_a_language_collapses_to_keep_when_unchanged() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        let pick = |tag: &str| {
            languages::entries(&[])
                .into_iter()
                .find(|e| e.tag == tag)
                .unwrap()
        };

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Language(input(2), pick("et")),
        );
        assert_eq!(edits.spec.tracks[1].language.as_deref(), Some("et"));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Language(input(2), pick("en")),
        );
        assert_eq!(
            edits.spec.tracks[1].language, None,
            "the file already says en"
        );

        send(&mut state, &mut edits, &sources, Message::Toggle(input(3)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Language(input(3), pick("et")),
        );
        assert_eq!(
            ids(&edits.spec),
            [1, 2],
            "an excluded track takes no language"
        );
    }

    #[test]
    fn typed_text_becomes_the_smallest_edit() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        assert_eq!(sources[0].container.title, None);

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Title("Mile".to_owned()),
        );
        assert_eq!(edits.spec.title, Edit::Set("Mile".to_owned()));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Title(String::new()),
        );
        assert_eq!(
            edits.spec.title,
            Edit::Keep,
            "nothing over nothing is no edit"
        );

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), "Commentary".to_owned()),
        );
        assert_eq!(
            edits.spec.tracks[1].name,
            Edit::Set("Commentary".to_owned())
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), String::new()),
        );
        assert_eq!(edits.spec.tracks[1].name, Edit::Keep);

        // against a source title, the same text is Keep and nothing is Clear
        assert_eq!(edit("Stereo".to_owned(), Some("Stereo")), Edit::Keep);
        assert_eq!(edit(String::new(), Some("Stereo")), Edit::Clear);
        assert_eq!(
            edit("Mono".to_owned(), Some("Stereo")),
            Edit::Set("Mono".to_owned())
        );

        send(&mut state, &mut edits, &sources, Message::Toggle(input(3)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(3), "gone".to_owned()),
        );
        assert_eq!(ids(&edits.spec), [1, 2], "an excluded track takes no name");
    }

    #[test]
    fn excluded_tracks_keep_their_edits_and_do_not_double_a_default() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        let named = Edit::Set("Commentary".to_owned());
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), "Commentary".to_owned()),
        );
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(ids(&edits.spec), [1, 3]);
        assert_eq!(edits.parked[0].name, named, "parked with its edits");
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(ids(&edits.spec), [1, 2, 3]);
        assert_eq!(edits.spec.tracks[1].name, named, "and back with them");
        assert!(edits.parked.is_empty());

        // 1 is the file's default: exclude it, promote 2, bring 1 back
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Default),
        );
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(
            edits.spec.tracks[0].default,
            Some(false),
            "the promotion stands"
        );
        assert_eq!(edits.spec.tracks[1].default, Some(true));
    }

    #[test]
    fn rare_flags_flip_and_the_strip_follows_the_track() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(&mut state, &mut edits, &sources, Message::Flags(input(2)));
        assert_eq!(state.flags_open, Some(input(2)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Commentary),
        );
        assert_eq!(edits.spec.tracks[1].commentary, Some(true));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Commentary),
        );
        assert_eq!(
            edits.spec.tracks[1].commentary,
            Some(false),
            "against the source, not Keep"
        );

        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(state.flags_open, None, "an excluded track's strip closes");
        send(&mut state, &mut edits, &sources, Message::Flags(input(3)));
        send(&mut state, &mut edits, &sources, Message::Flags(input(3)));
        assert_eq!(state.flags_open, None, "pressing again closes");
    }

    #[test]
    fn toggle_excludes_and_restores_in_source_order() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(ids(&edits.spec), [1, 3]);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(
            ids(&edits.spec),
            [1, 2, 3],
            "comes back between its neighbours"
        );
        send(&mut state, &mut edits, &sources, Message::Toggle(input(9)));
        assert_eq!(ids(&edits.spec), [1, 2, 3], "unknown ids are ignored");
    }

    #[test]
    fn a_moved_row_reorders_the_output_and_stays_put_across_toggles() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(&mut state, &mut edits, &sources, Message::Move(input(3), 0));
        assert_eq!(edits.order, [3, 1, 2].map(input));
        assert_eq!(ids(&edits.spec), [3, 1, 2], "the spec follows the rows");

        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(ids(&edits.spec), [3, 2]);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(ids(&edits.spec), [3, 1, 2], "back where the row is");

        // an excluded row moves too, and comes back where it was put
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        send(&mut state, &mut edits, &sources, Message::Move(input(2), 0));
        assert_eq!(edits.order, [2, 3, 1].map(input));
        assert_eq!(ids(&edits.spec), [3, 1]);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        assert_eq!(ids(&edits.spec), [2, 3, 1]);

        send(&mut state, &mut edits, &sources, Message::Move(input(1), 9));
        assert_eq!(edits.order, [2, 3, 1].map(input), "past the end is the end");
        send(&mut state, &mut edits, &sources, Message::Move(input(9), 0));
        assert_eq!(edits.order, [2, 3, 1].map(input), "unknown ids are ignored");
    }

    #[test]
    fn a_move_stays_within_its_class() {
        let sources = vec![MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(1, true), subtitle(2), audio(3, false), subtitle(4)],
        }];
        let mut edits = Edits::new(RemuxSpec::keeping_all(&sources[0], "in.mkv", "out.mkv"));
        let mut state = State::default();

        // the audio rows swap; the subtitle rows keep their slots
        send(&mut state, &mut edits, &sources, Message::Move(input(3), 0));
        assert_eq!(edits.order, [3, 2, 1, 4].map(input));
        assert_eq!(ids(&edits.spec), [3, 2, 1, 4]);
        send(&mut state, &mut edits, &sources, Message::Move(input(2), 1));
        assert_eq!(
            edits.order,
            [3, 4, 1, 2].map(input),
            "swapped within their slots"
        );
    }

    #[test]
    fn keep_all_and_exclude_all_work_per_class() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ExcludeAll(TrackKind::Audio),
        );
        assert!(edits.spec.tracks.is_empty());
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ExcludeAll(TrackKind::Video),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::KeepAll(TrackKind::Video),
        );
        assert!(edits.spec.tracks.is_empty(), "other classes are untouched");

        send(&mut state, &mut edits, &sources, Message::Toggle(input(3)));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::KeepAll(TrackKind::Audio),
        );
        assert_eq!(ids(&edits.spec), [1, 2, 3], "restored in source order");
    }

    #[test]
    fn attachments_toggle_and_return_in_id_order() {
        let (sources, mut edits) = file_with_attachments();
        let mut state = State::default();
        assert_eq!(kept_attachments(&edits.spec), [1, 2, 3]);

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(2),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(1),
        );
        assert_eq!(kept_attachments(&edits.spec), [3]);

        // back among the keeps by id, ahead of any added file
        edits.spec.attachments.push(added("x.ttf"));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(2),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(1),
        );
        assert_eq!(
            edits.spec.attachments,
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
        let (sources, mut edits) = file_with_attachments();
        let mut state = State::default();
        edits.spec.attachments.push(added("x.ttf"));

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ExcludeAllAttachments,
        );
        assert_eq!(edits.spec.attachments, [added("x.ttf")]);

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::KeepAllAttachments,
        );
        assert_eq!(
            edits.spec.attachments,
            [
                AttachmentSelection::Keep(1),
                AttachmentSelection::Keep(2),
                AttachmentSelection::Keep(3),
                added("x.ttf"),
            ]
        );
    }

    /// A PNG signature and IHDR chunk, all `cover_name` reads
    fn png_file(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend(13u32.to_be_bytes());
        bytes.extend(b"IHDR");
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0]);
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// A JPEG start-of-image and frame header, all `cover_name` reads
    fn jpeg_file(dir: &Path, name: &str, width: u16, height: u16) -> PathBuf {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
        bytes.extend(height.to_be_bytes());
        bytes.extend(width.to_be_bytes());
        // the format sniff reads a header longer than the frame header
        bytes.resize(32, 0);
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn an_attached_image_takes_its_cover_slot_and_a_font_keeps_its_name() {
        let dir = std::env::temp_dir().join("remuxkit-workbench-attach");
        std::fs::create_dir_all(&dir).unwrap();
        let (mut sources, _) = file_with_attachments();
        sources[0]
            .attachments
            .push(attached(4, "poster.jpg", "image/jpeg"));
        let mut edits = Edits::new(RemuxSpec::keeping_all(&sources[0], "in.mkv", "out.mkv"));

        let portrait = png_file(&dir, "p.png", 64, 96);
        attach(&mut edits, &sources, portrait.clone());
        assert_eq!(
            edits.spec.attachments,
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
        attach(&mut edits, &sources, again.clone());
        attach(&mut edits, &sources, wide.clone());
        assert_eq!(
            edits.spec.attached_files().collect::<Vec<_>>(),
            [
                (again.as_path(), Some("cover.png")),
                (wide.as_path(), Some("cover_land.png")),
            ]
        );

        // the slot, not the name: a portrait JPEG takes it from the PNG
        let jpeg = jpeg_file(&dir, "r.jpg", 64, 96);
        attach(&mut edits, &sources, jpeg.clone());
        assert_eq!(
            edits.spec.attached_files().collect::<Vec<_>>(),
            [
                (wide.as_path(), Some("cover_land.png")),
                (jpeg.as_path(), Some("cover.jpg")),
            ]
        );

        // anything else keeps its name, once
        let font = PathBuf::from("x.ttf");
        attach(&mut edits, &sources, font.clone());
        attach(&mut edits, &sources, font.clone());
        assert_eq!(edits.spec.attached_files().count(), 3);
        assert_eq!(
            edits.spec.attached_files().last(),
            Some((font.as_path(), None))
        );

        // its × takes it away; the input's toggles still work, so the old
        // cover can come back
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::RemoveAttachment(font),
        );
        assert_eq!(edits.spec.attached_files().count(), 2);
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ToggleAttachment(1),
        );
        assert_eq!(kept_attachments(&edits.spec), [1, 2, 3, 4]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_is_exclusive_and_can_be_cleared() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Default),
        );
        let flags: Vec<Option<bool>> = edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(flags, [Some(false), Some(true), Some(false)], "#1 demoted");

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Default),
        );
        assert_eq!(
            edits.spec.tracks[1].default,
            Some(false),
            "second press clears it"
        );

        // the source's default counts as set: pressing it clears, not sets
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(1), TrackFlag::Default),
        );
        assert_eq!(edits.spec.tracks[0].default, Some(false));
    }

    #[test]
    fn reset_undoes_the_edit_behind_each_change() {
        let (sources, mut edits) = file();
        let mut state = State::default();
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

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Title("Mile".to_owned()),
        );
        edits.spec.keep_chapters = false;
        reset(
            &mut edits,
            &sources,
            &Change::Title {
                from: None,
                to: None,
            },
        );
        reset(&mut edits, &sources, &Change::DropChapters);
        assert_eq!(edits.spec.title, Edit::Keep);
        assert!(edits.spec.keep_chapters);

        // a dropped attachment's ↺ restores its Keep among the others
        edits.spec.attachments = vec![
            AttachmentSelection::Keep(1),
            AttachmentSelection::Keep(3),
            AttachmentSelection::Attach {
                path: "cover.png".into(),
                name: None,
            },
        ];
        reset(
            &mut edits,
            &sources,
            &Change::DropAttachment {
                id: 2,
                filename: None,
                size: None,
            },
        );
        assert_eq!(
            edits.spec.attachments[..2],
            [AttachmentSelection::Keep(1), AttachmentSelection::Keep(2)]
        );

        // an attach's ↺ removes its entry
        reset(
            &mut edits,
            &sources,
            &Change::Attach {
                path: "cover.png".into(),
                name: "cover.png".to_owned(),
                size: None,
            },
        );
        assert_eq!(
            edits.spec.attachments,
            [1, 2, 3].map(AttachmentSelection::Keep)
        );

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), "X".to_owned()),
        );
        edits.spec.tracks[1].language = Some("et".to_owned());
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(3), TrackFlag::Forced),
        );
        reset(&mut edits, &sources, &name);
        reset(&mut edits, &sources, &language);
        reset(&mut edits, &sources, &forced);
        assert_eq!(edits.spec.tracks[1].name, Edit::Keep);
        assert_eq!(edits.spec.tracks[1].language, None);
        assert_eq!(edits.spec.tracks[2].forced, None);

        // the promote-and-demote is one change, so one reset clears the class
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(2), TrackFlag::Default),
        );
        reset(
            &mut edits,
            &sources,
            &Change::Default {
                kind: TrackKind::Audio,
                from: vec![TrackRef::input(1)],
                to: vec![TrackRef::input(2)],
            },
        );
        let defaults: Vec<Option<bool>> = edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(defaults, [None, None, None]);

        // a drop's reset brings the parked track back between its neighbours
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        reset(
            &mut edits,
            &sources,
            &Change::Drop {
                track: TrackRef::input(2),
                kind: TrackKind::Audio,
                saves: None,
            },
        );
        assert_eq!(ids(&edits.spec), [1, 2, 3]);
        assert!(edits.parked.is_empty());

        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        send(&mut state, &mut edits, &sources, Message::Move(input(3), 0));
        assert_eq!(edits.order, [3, 1, 2].map(input));
        reset(&mut edits, &sources, &Change::Reorder);
        assert_eq!(
            edits.order,
            [1, 2, 3].map(input),
            "every row returns to source order"
        );
        assert_eq!(ids(&edits.spec), [1, 3]);
    }

    #[test]
    fn reset_all_returns_to_the_identity() {
        let (mut sources, mut edits) = file();
        let mut state = State::default();
        edits.spec.destination = remuxkit_core::remux::Destination::new_file("picked.mkv");
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Title("Mile".to_owned()),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(input(2), "X".to_owned()),
        );
        send(&mut state, &mut edits, &sources, Message::Toggle(input(2)));
        send(&mut state, &mut edits, &sources, Message::Move(input(3), 0));
        edits.spec.keep_chapters = false;

        reset_all(&mut edits, &mut sources);
        assert_eq!(
            edits.spec,
            RemuxSpec::keeping_all(&sources[0], "in.mkv", "picked.mkv"),
            "identity again, with the chosen output"
        );
        assert!(edits.parked.is_empty(), "parked edits do not survive");
        assert_eq!(edits.order, [1, 2, 3].map(input));
    }

    #[test]
    fn forced_flips_against_the_source() {
        let (sources, mut edits) = file();
        let mut state = State::default();
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(3), TrackFlag::Forced),
        );
        assert_eq!(edits.spec.tracks[2].forced, Some(true));
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(input(3), TrackFlag::Forced),
        );
        assert_eq!(edits.spec.tracks[2].forced, Some(false));
    }

    #[test]
    fn an_extra_is_addressed_by_its_source() {
        let (mut sources, _) = file();
        let mut extra = audio(0, false);
        if let Track::Audio(a) = &mut extra {
            a.common.language_ietf = Some("et".to_owned());
        }
        sources.push(MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![extra],
        });
        let borrowed = TrackRef { source: 1, id: 0 };
        let mut spec = RemuxSpec::keeping_all(&sources[0], "in.mkv", "out.mkv");
        spec.add_extra("commentary.ac3".into(), &sources[1]);
        let mut edits = Edits::new(spec);
        let mut state = State::default();
        assert_eq!(edits.order, [input(1), input(2), input(3), borrowed]);
        assert_eq!(file_tags(&sources), ["en", "et"]);

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Name(borrowed, "Cast".to_owned()),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(borrowed, TrackFlag::Default),
        );
        assert_eq!(edits.spec.tracks[3].name, Edit::Set("Cast".to_owned()));
        assert_eq!(edits.spec.tracks[3].default, Some(true));
        assert_eq!(
            edits.spec.tracks[0].default,
            Some(false),
            "demoted across sources"
        );

        send(&mut state, &mut edits, &sources, Message::Move(borrowed, 0));
        assert_eq!(edits.order, [borrowed, input(1), input(2), input(3)]);
        assert_eq!(ids(&edits.spec), [0, 1, 2, 3]);

        let add = Change::Add {
            track: borrowed,
            kind: TrackKind::Audio,
            size: None,
        };
        reset(&mut edits, &sources, &add);
        assert!(edits.spec.track_mut(borrowed).is_none());
        assert_eq!(edits.order, [1, 2, 3].map(input), "its row goes with it");
    }

    #[test]
    fn a_file_without_the_class_is_not_added() {
        let (mut sources, mut edits) = file();
        let info = MediaInfo {
            attachments: Vec::new(),
            container: Default::default(),
            tracks: vec![subtitle(0)],
        };
        assert!(!add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.mks".into(),
            info
        ));
        assert_eq!(sources.len(), 1);
        assert!(edits.spec.extras.is_empty());
    }

    #[test]
    fn reset_on_the_default_line_makes_a_borrowed_track_yield_again() {
        let (mut sources, mut edits) = file();
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true)],
        };
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.mkv".into(),
            extra,
        );
        let at = edits
            .spec
            .tracks
            .iter()
            .position(|t| t.track_ref() == borrowed(0))
            .unwrap();
        assert_eq!(
            edits.spec.tracks[at].default,
            Some(false),
            "yielded on arrival"
        );

        edits.spec.make_default(borrowed(0)).unwrap();
        assert_eq!(edits.spec.tracks[at].default, Some(true));

        let line = Change::Default {
            kind: TrackKind::Audio,
            from: Vec::new(),
            to: Vec::new(),
        };
        reset(&mut edits, &sources, &line);
        assert_eq!(
            edits.spec.tracks[at].default,
            Some(false),
            "back to yielding, not to its file's flag"
        );
        assert!(
            edits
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
        let input_info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true), subtitle(1), audio(2, false)],
        };
        let sources = vec![input_info.clone()];
        let mut edits = Edits::new(RemuxSpec::keeping_all(&input_info, "in.mkv", "out.mkv"));
        let mut state = State::default();

        edits.order.swap(0, 2);
        follow(&mut edits.spec, &edits.order);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(0)));
        assert!(remuxkit_core::remux::changes(&edits.spec, &sources).contains(&Change::Reorder));

        reset(&mut edits, &sources, &Change::Reorder);
        assert_eq!(edits.order, [0, 1, 2].map(input));
        assert!(
            !remuxkit_core::remux::changes(&edits.spec, &sources).contains(&Change::Reorder),
            "the line resets away"
        );
    }

    #[test]
    fn a_default_line_from_a_borrowed_flag_resets_away() {
        // the input has no default of the class, so the borrowed track's
        // own flag stands and the line reads `default audio: → #A0`
        let input_info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, false)],
        };
        let mut sources = vec![input_info.clone()];
        let mut edits = Edits::new(RemuxSpec::keeping_all(&input_info, "in.mkv", "out.mkv"));
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true)],
        };
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.ac3".into(),
            extra,
        );

        let line = remuxkit_core::remux::changes(&edits.spec, &sources)
            .into_iter()
            .find(|c| matches!(c, Change::Default { .. }))
            .expect("the borrowed flag makes a default line");
        reset(&mut edits, &sources, &line);
        assert!(
            remuxkit_core::remux::changes(&edits.spec, &sources)
                .iter()
                .all(|c| !matches!(c, Change::Default { .. })),
            "the line resets away"
        );
    }

    #[test]
    fn a_reincluded_input_default_wins_back_a_borrowed_flag() {
        let (mut sources, mut edits) = file();
        let mut state = State::default();

        // the input's default parks, then a borrowed flag-default joins
        send(
            &mut state,
            &mut edits,
            &sources.clone(),
            Message::Toggle(input(1)),
        );
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true)],
        };
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.ac3".into(),
            extra,
        );
        assert_eq!(edits.spec.track_mut(borrowed(0)).unwrap().default, None);

        // back in, the input's flag outranks the borrowed one's again
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(edits.spec.track_mut(input(1)).unwrap().default, None);
        assert_eq!(
            edits.spec.track_mut(borrowed(0)).unwrap().default,
            Some(false),
            "the borrowed flag yields"
        );
    }

    #[test]
    fn two_input_flag_defaults_reinclude_without_edits() {
        let input_info = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true), audio(1, true)],
        };
        let sources = vec![input_info.clone()];
        let mut edits = Edits::new(RemuxSpec::keeping_all(&input_info, "in.mkv", "out.mkv"));
        let mut state = State::default();

        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        let defaults: Vec<Option<bool>> = edits.spec.tracks.iter().map(|t| t.default).collect();
        assert_eq!(
            defaults,
            [None, None],
            "the file flags both, so does the spec"
        );
    }

    #[test]
    fn a_chosen_default_still_demotes_a_reincluded_flag() {
        let (sources, mut edits) = file();
        let mut state = State::default();

        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        edits.spec.track_mut(input(2)).unwrap().default = Some(true);
        send(&mut state, &mut edits, &sources, Message::Toggle(input(1)));
        assert_eq!(
            edits.spec.track_mut(input(1)).unwrap().default,
            Some(false),
            "the user's pick holds"
        );
    }

    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn a_case_respelled_path_is_the_same_source() {
        let (mut sources, mut edits) = file();
        let extra = || MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true), subtitle(1)],
        };

        add(
            &mut edits,
            &mut sources,
            TrackKind::Subtitle,
            "x.mkv".into(),
            extra(),
        );
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "X.MKV".into(),
            extra(),
        );
        assert_eq!(edits.spec.extras, [PathBuf::from("x.mkv")]);
        assert_eq!(sources.len(), 2, "one probe for one file");
    }

    #[test]
    fn add_borrows_one_class_and_reuses_the_probe() {
        let (mut sources, mut edits) = file();
        let extra = || MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, true), subtitle(1)],
        };

        add(
            &mut edits,
            &mut sources,
            TrackKind::Subtitle,
            "x.mkv".into(),
            extra(),
        );
        assert_eq!(edits.spec.extras, [PathBuf::from("x.mkv")]);
        assert_eq!(sources.len(), 2);
        assert_eq!(edits.order, [input(1), input(2), input(3), borrowed(1)]);
        assert_eq!(refs(&edits.spec), edits.order, "kept, at the end");

        // the same file for another class: no new probe, its audio joins
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.mkv".into(),
            extra(),
        );
        assert_eq!(sources.len(), 2);
        assert_eq!(
            edits.order,
            [input(1), input(2), input(3), borrowed(0), borrowed(1)],
            "the file's rows sit in its own order"
        );
        assert!(
            !remuxkit_core::remux::changes(&edits.spec, &sources).contains(&Change::Reorder),
            "two sections of one file are not a reorder"
        );
        assert_eq!(
            edits.spec.tracks[3].default,
            Some(false),
            "the input keeps its default"
        );

        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.mkv".into(),
            extra(),
        );
        assert_eq!(edits.order.len(), 5, "nothing left to borrow");
    }

    #[test]
    fn a_borrowed_row_toggles_like_any_and_only_its_cross_removes_it() {
        let (mut sources, mut edits) = file();
        let mut state = State::default();
        let extra = MediaInfo {
            attachments: Vec::new(),
            container: ContainerInfo::default(),
            tracks: vec![audio(0, false), audio(1, false)],
        };
        add(
            &mut edits,
            &mut sources,
            TrackKind::Audio,
            "x.ac3".into(),
            extra,
        );
        assert_eq!(edits.order.len(), 5);

        // a press excludes, edits parked, as for the input's rows
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flag(borrowed(0), TrackFlag::Commentary),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Toggle(borrowed(0)),
        );
        assert_eq!(edits.parked.len(), 1);
        assert_eq!(edits.order.len(), 5, "the row stays");
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Toggle(borrowed(0)),
        );
        assert_eq!(
            edits.spec.tracks[3].commentary,
            Some(true),
            "back with its edits"
        );

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Flags(borrowed(0)),
        );
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Remove(borrowed(0)),
        );
        assert!(edits.spec.track_mut(borrowed(0)).is_none());
        assert_eq!(edits.order, [input(1), input(2), input(3), borrowed(1)]);
        assert_eq!(state.flags_open, None);
        send(&mut state, &mut edits, &sources, Message::Remove(input(1)));
        assert_eq!(edits.order.len(), 4, "the input's rows cannot be removed");

        send(
            &mut state,
            &mut edits,
            &sources,
            Message::ExcludeAll(TrackKind::Audio),
        );
        assert_eq!(edits.parked.len(), 4, "excluded like the rest");
        send(
            &mut state,
            &mut edits,
            &sources,
            Message::Remove(borrowed(1)),
        );
        assert_eq!(edits.parked.len(), 3, "removed from the parked too");
        assert_eq!(edits.order, [1, 2, 3].map(input));
        assert_eq!(edits.spec.extras.len(), 1, "an unreferenced extra is inert");

        reset_all(&mut edits, &mut sources);
        assert_eq!(sources.len(), 1);
        assert!(edits.spec.extras.is_empty());
    }
}
