use super::spec::{Edit, RemuxSpec, SpecError, TrackFlag, TrackKind, TrackSelection, selectable};
use crate::languages;
use crate::probe::{MediaInfo, Track, TrackCommon};

/// How the output differs from the source
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Change {
    Title {
        from: Option<String>,
        to: Option<String>,
    },
    Drop {
        id: u64,
        kind: TrackKind,
        /// The track's size, when the probe knows it
        saves: Option<u64>,
    },
    /// Kept tracks leave source order
    Reorder,
    /// The class's default tracks change; both sides list kept tracks in
    /// output order, since files often flag several
    Default {
        kind: TrackKind,
        from: Vec<u64>,
        to: Vec<u64>,
    },
    /// Every flag but default
    Flag {
        id: u64,
        kind: TrackKind,
        flag: TrackFlag,
        set: bool,
    },
    Language {
        id: u64,
        kind: TrackKind,
        from: Option<String>,
        to: String,
    },
    Name {
        id: u64,
        kind: TrackKind,
        from: Option<String>,
        to: Option<String>,
    },
    DropChapters,
    DropAttachments,
}

impl Change {
    /// Whether realizing this change takes a full mkvmerge remux, or
    /// whether mkvpropedit can apply it to the file in place.
    ///
    /// TODO: mkvpropedit can also drop attachments and chapters but
    /// first remuxkit needs to actually support editing those.
    pub fn needs_remux(&self) -> bool {
        match self {
            Change::Drop { .. }
            | Change::Reorder
            | Change::DropChapters
            | Change::DropAttachments => true,
            Change::Title { .. }
            | Change::Default { .. }
            | Change::Flag { .. }
            | Change::Language { .. }
            | Change::Name { .. } => false,
        }
    }
}

/// The dry-run wording
impl std::fmt::Display for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Change::Title { from, to } => {
                write!(f, "title: {} → {}", quoted(from), quoted(to))
            }
            Change::Drop {
                id,
                kind,
                saves: Some(bytes),
            } => write!(
                f,
                "drop {kind} #{id} (saves {})",
                crate::probe::display::format_size(*bytes)
            ),
            Change::Drop {
                id,
                kind,
                saves: None,
            } => write!(f, "drop {kind} #{id}"),
            Change::Reorder => f.write_str("reorder tracks"),
            Change::Default { kind, from, to } => {
                write!(f, "default {kind}: {} → {}", id_list(from), id_list(to))
            }
            Change::Flag {
                id,
                kind,
                flag,
                set,
            } => {
                let action = if *set { "set" } else { "clear" };
                write!(f, "{kind} #{id}: {action} {flag}")
            }
            Change::Language { id, kind, from, to } => write!(
                f,
                "{kind} #{id} language: {} → {to}",
                from.as_deref().unwrap_or("none")
            ),
            Change::Name { id, kind, from, to } => {
                write!(f, "{kind} #{id} name: {} → {}", quoted(from), quoted(to))
            }
            Change::DropChapters => f.write_str("drop chapters"),
            Change::DropAttachments => f.write_str("drop attachments"),
        }
    }
}

/// `"The Title"`, or `none` when absent
pub fn quoted(s: &Option<String>) -> String {
    match s {
        Some(s) => format!("\"{s}\""),
        None => "none".to_owned(),
    }
}

/// `#1, #2`, or `none` when the class has no default
pub fn id_list(ids: &[u64]) -> String {
    if ids.is_empty() {
        return "none".to_owned();
    }

    let ids: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    ids.join(", ")
}

/// Why this spec cannot run in place; empty = mkvpropedit can realize it
/// against this source.
pub(super) fn in_place_blockers(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<SpecError> {
    let mut errors = Vec::new();

    if !probes[0].container.is_matroska() {
        errors.push(SpecError::InPlaceNotMatroska);
    }

    let changes = changes(spec, probes);
    if changes.is_empty() {
        errors.push(SpecError::InPlaceNothingToDo);
    }

    for change in changes.iter().filter(|c| c.needs_remux()) {
        errors.push(SpecError::InPlaceNeedsRemux {
            change: change.to_string(),
        });
    }

    errors
}

/// Whether mkvpropedit can realize this spec against this source in
/// place: a Matroska file, at least one change, and no change that needs
/// a full remux.
pub fn in_place_possible(spec: &RemuxSpec, probes: &[MediaInfo]) -> bool {
    in_place_blockers(spec, probes).is_empty()
}

/// Calculates the differences between the source and the resulting file.
/// `probes` holds one probe per source, the input's first
pub fn changes(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<Change> {
    let mut out = Vec::new();
    let probe = &probes[0];

    let source_title = present(probe.container.title.as_deref());
    match &spec.title {
        Edit::Keep => {}
        Edit::Set(title) if source_title == Some(title.as_str()) => {}
        Edit::Set(title) => out.push(Change::Title {
            from: source_title.map(str::to_owned),
            to: Some(title.clone()),
        }),
        Edit::Clear => {
            if let Some(from) = source_title {
                out.push(Change::Title {
                    from: Some(from.to_owned()),
                    to: None,
                });
            }
        }
    }

    let source: Vec<(u64, TrackKind, &TrackCommon)> = probe
        .tracks
        .iter()
        .filter_map(|t| {
            let (id, kind, _) = selectable(t)?;
            Some((id, kind, t.common()?))
        })
        .collect();

    for &(id, kind, common) in &source {
        match spec.tracks.iter().find(|t| t.id == id) {
            None => out.push(Change::Drop {
                id,
                kind,
                saves: common.size_estimate(),
            }),
            Some(selected) => track_changes(&mut out, selected, kind, common),
        }
    }

    for kind in [TrackKind::Video, TrackKind::Audio, TrackKind::Subtitle] {
        // kept tracks of the class in output order, with their source
        let kept = spec
            .tracks
            .iter()
            .filter(|t| t.kind == kind)
            .filter_map(|t| {
                let (_, _, common) = source.iter().find(|(id, ..)| *id == t.id)?;
                Some((t, *common))
            });

        let (mut from, mut to) = (Vec::new(), Vec::new());
        for (selected, common) in kept {
            if common.default {
                from.push(selected.id);
            }
            if selected.default.unwrap_or(common.default) {
                to.push(selected.id);
            }
        }

        if from != to {
            out.push(Change::Default { kind, from, to });
        }
    }

    // ids are source positions, so sorted ids are source order
    let kept: Vec<u64> = spec.tracks.iter().map(|t| t.id).collect();
    if !kept.is_sorted() {
        out.push(Change::Reorder);
    }

    // chapters are not probed yet, so dropping them is always a change
    // TODO actually implement chapter probing
    if !spec.keep_chapters {
        out.push(Change::DropChapters);
    }
    if !spec.keep_attachments && probe.tracks.iter().any(is_attachment) {
        out.push(Change::DropAttachments);
    }

    out
}

/// The kept track's edits that take effect, in flag, language, name order
fn track_changes(
    out: &mut Vec<Change>,
    selected: &TrackSelection,
    kind: TrackKind,
    common: &TrackCommon,
) {
    let id = selected.id;

    for flag in TrackFlag::ALL {
        if flag == TrackFlag::Default {
            continue; // reported per class, not per track
        }

        if let Some(set) = selected.flag(flag)
            && flag.of(common) != set
        {
            out.push(Change::Flag {
                id,
                kind,
                flag,
                set,
            });
        }
    }

    if let Some(to) = &selected.language {
        // the BCP-47 form is what mkvmerge writes back; older files only
        // have the 639-2 code
        let from = common
            .language_ietf
            .as_deref()
            .or(common.language.as_deref());

        if !from.is_some_and(|from| languages::is_same(from, to)) {
            out.push(Change::Language {
                id,
                kind,
                from: from.map(str::to_owned),
                to: to.clone(),
            });
        }
    }

    let source_name = present(common.title.as_deref());
    match &selected.name {
        Edit::Keep => {}
        Edit::Set(name) if source_name == Some(name.as_str()) => {}
        Edit::Set(name) => out.push(Change::Name {
            id,
            kind,
            from: source_name.map(str::to_owned),
            to: Some(name.clone()),
        }),
        Edit::Clear => {
            if let Some(from) = source_name {
                out.push(Change::Name {
                    id,
                    kind,
                    from: Some(from.to_owned()),
                    to: None,
                });
            }
        }
    }
}

/// An empty string is as good as no value
fn present(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

fn is_attachment(track: &Track) -> bool {
    matches!(track, Track::Attachment(_)) || matches!(track, Track::Video(v) if v.attached_pic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remux::TrackRef;
    use crate::remux::testutil::{attachment, audio, info, subtitle, video};
    use std::slice::from_ref;

    fn spec(probe: &MediaInfo) -> RemuxSpec {
        RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv")
    }

    /// Video 0, audio 1 (default, `eng`/`en-US`, "Surround"), audio 2
    /// (`ger`, 1.5 MB), subtitle 3
    fn sample() -> MediaInfo {
        let mut a1 = audio(1);
        let mut a2 = audio(2);
        {
            let c1 = a1.common_mut().unwrap();
            c1.default = true;
            c1.language = Some("eng".to_owned());
            c1.language_ietf = Some("en-US".to_owned());
            c1.title = Some("Surround".to_owned());
            let c2 = a2.common_mut().unwrap();
            c2.language = Some("ger".to_owned());
            c2.size_bytes = Some(1_500_000);
        }
        let mut probe = info(vec![video(0), a1, a2, subtitle(3)]);
        probe.container.title = Some("Film".to_owned());
        probe
    }

    #[test]
    fn identity_changes_nothing() {
        let probe = sample();
        assert_eq!(changes(&spec(&probe), from_ref(&probe)), Vec::new());
    }

    #[test]
    fn edits_that_match_the_source_are_invisible() {
        let probe = sample();
        let mut s = spec(&probe);
        s.title = Edit::Set("Film".to_owned());
        s.tracks[1].default = Some(true); // already the default
        s.tracks[1].name = Edit::Set("Surround".to_owned());
        s.tracks[1].forced = Some(false); // was not forced
        s.tracks[2].language = Some("de".to_owned()); // `ger` already
        s.tracks[2].name = Edit::Clear; // had no name
        assert_eq!(changes(&s, from_ref(&probe)), Vec::new());
    }

    #[test]
    fn title_name_language_and_flags() {
        let probe = sample();
        let mut s = spec(&probe);
        s.title = Edit::Clear;
        s.tracks[1].language = Some("en".to_owned()); // en-US → en is a change
        s.tracks[1].name = Edit::Clear;
        s.tracks[2].forced = Some(true);
        s.tracks[2].name = Edit::Set("German".to_owned());
        assert_eq!(
            changes(&s, from_ref(&probe)),
            vec![
                Change::Title {
                    from: Some("Film".to_owned()),
                    to: None
                },
                Change::Language {
                    id: 1,
                    kind: TrackKind::Audio,
                    from: Some("en-US".to_owned()),
                    to: "en".to_owned()
                },
                Change::Name {
                    id: 1,
                    kind: TrackKind::Audio,
                    from: Some("Surround".to_owned()),
                    to: None
                },
                Change::Flag {
                    id: 2,
                    kind: TrackKind::Audio,
                    flag: TrackFlag::Forced,
                    set: true
                },
                Change::Name {
                    id: 2,
                    kind: TrackKind::Audio,
                    from: None,
                    to: Some("German".to_owned())
                },
            ]
        );
    }

    #[test]
    fn default_is_one_change_per_class() {
        let probe = sample();
        let mut s = spec(&probe);
        s.make_default(TrackRef::input(2)).unwrap(); // promotes 2, demotes 1
        assert_eq!(
            changes(&s, from_ref(&probe)),
            vec![Change::Default {
                kind: TrackKind::Audio,
                from: vec![1],
                to: vec![2]
            }]
        );

        // a file flagging every audio track, trimmed to one
        let mut both = sample();
        both.tracks[2].common_mut().unwrap().default = true;
        let mut s = spec(&both);
        s.tracks[1].default = Some(false);
        assert_eq!(
            changes(&s, from_ref(&both)),
            vec![Change::Default {
                kind: TrackKind::Audio,
                from: vec![1, 2],
                to: vec![2]
            }]
        );

        // dropping the default track is a drop, not a cleared default
        let mut s = spec(&probe);
        s.select_tracks(&[0, 2, 3].map(TrackRef::input)).unwrap();
        assert_eq!(
            changes(&s, from_ref(&probe)),
            vec![Change::Drop {
                id: 1,
                kind: TrackKind::Audio,
                saves: None
            }]
        );
    }

    #[test]
    fn drops_reorders_chapters_attachments_in_order() {
        let mut probe = sample();
        probe.tracks.push(attachment(4));
        let mut s = spec(&probe);
        s.select_tracks(&[0, 3, 1].map(TrackRef::input)).unwrap(); // drops 2, subtitle before audio
        s.keep_chapters = false;
        s.keep_attachments = false;
        assert_eq!(
            changes(&s, from_ref(&probe)),
            vec![
                Change::Drop {
                    id: 2,
                    kind: TrackKind::Audio,
                    saves: Some(1_500_000)
                },
                Change::Reorder,
                Change::DropChapters,
                Change::DropAttachments,
            ]
        );

        // no attachments to drop: only chapters
        let probe = sample();
        let mut s = spec(&probe);
        s.keep_chapters = false;
        s.keep_attachments = false;
        assert_eq!(changes(&s, from_ref(&probe)), vec![Change::DropChapters]);
    }

    #[test]
    fn in_place_possible_needs_matroska_and_quick_changes() {
        let mut probe = sample();
        probe.container.format = Some("matroska,webm".to_owned());

        // no changes: nothing to apply
        assert!(!in_place_possible(&spec(&probe), from_ref(&probe)));

        // a metadata edit qualifies
        let mut s = spec(&probe);
        s.tracks[1].forced = Some(true);
        assert!(in_place_possible(&s, from_ref(&probe)));

        // a drop alongside poisons the whole set
        s.select_tracks(&[0, 1, 3].map(TrackRef::input)).unwrap();
        assert!(!in_place_possible(&s, from_ref(&probe)));

        // never for a non-Matroska source
        let mut mp4 = sample();
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let mut s = spec(&mp4);
        s.tracks[1].forced = Some(true);
        assert!(!in_place_possible(&s, from_ref(&mp4)));
    }

    #[test]
    fn structural_changes_need_a_remux() {
        let need: &[Change] = &[
            Change::Drop {
                id: 1,
                kind: TrackKind::Audio,
                saves: None,
            },
            Change::Reorder,
            Change::DropChapters,
            Change::DropAttachments,
        ];
        let metadata: &[Change] = &[
            Change::Title {
                from: None,
                to: Some("New".to_owned()),
            },
            Change::Default {
                kind: TrackKind::Audio,
                from: vec![1],
                to: vec![2],
            },
            Change::Flag {
                id: 1,
                kind: TrackKind::Audio,
                flag: TrackFlag::Forced,
                set: true,
            },
            Change::Language {
                id: 1,
                kind: TrackKind::Audio,
                from: None,
                to: "en".to_owned(),
            },
            Change::Name {
                id: 1,
                kind: TrackKind::Audio,
                from: None,
                to: None,
            },
        ];

        for c in need {
            assert!(c.needs_remux(), "{c}");
        }
        for c in metadata {
            assert!(!c.needs_remux(), "{c}");
        }
    }

    #[test]
    fn display_wording() {
        let cases: Vec<(Change, &str)> = vec![
            (
                Change::Title {
                    from: None,
                    to: Some("New".to_owned()),
                },
                "title: none → \"New\"",
            ),
            (
                Change::Drop {
                    id: 3,
                    kind: TrackKind::Audio,
                    saves: Some(271_573_248),
                },
                "drop audio #3 (saves 259.0 MiB)",
            ),
            (
                Change::Default {
                    kind: TrackKind::Subtitle,
                    from: Vec::new(),
                    to: vec![4],
                },
                "default subtitle: none → #4",
            ),
            (
                Change::Flag {
                    id: 4,
                    kind: TrackKind::Subtitle,
                    flag: TrackFlag::Forced,
                    set: true,
                },
                "subtitle #4: set forced",
            ),
            (
                Change::Language {
                    id: 2,
                    kind: TrackKind::Audio,
                    from: Some("eng".to_owned()),
                    to: "ja".to_owned(),
                },
                "audio #2 language: eng → ja",
            ),
            (
                Change::Name {
                    id: 2,
                    kind: TrackKind::Audio,
                    from: Some("Surround".to_owned()),
                    to: None,
                },
                "audio #2 name: \"Surround\" → none",
            ),
            (Change::Reorder, "reorder tracks"),
        ];

        for (change, expected) in cases {
            assert_eq!(change.to_string(), expected);
        }
    }
}
