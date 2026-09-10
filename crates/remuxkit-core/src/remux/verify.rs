use super::changes::attachment_name;
use super::spec::{Edit, RemuxSpec, TrackFlag, TrackKind, TrackRef, selectable};
use crate::languages;
use crate::probe::{Attachment, MediaInfo, Track, TrackCommon};

/// One disagreement between the spec and a probe of the produced output.
/// Despite errors the output might still be usable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Divergence {
    /// Output track position (spec order); `None` = container level
    pub track: Option<usize>,
    pub field: String,
    pub expected: String,
    pub actual: String,
}

impl std::fmt::Display for Divergence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(i) = self.track {
            write!(f, "track {i} ")?;
        }
        write!(
            f,
            "{}: expected {}, got {}",
            self.field, self.expected, self.actual
        )
    }
}

/// Check a probe of the produced output against the spec that produced
/// it: track count, order, kinds, every explicitly requested edit, and the
/// attachment set item by item. `input` is the source as probed before
/// the job ran.
pub(crate) fn verify(spec: &RemuxSpec, input: &MediaInfo, output: &MediaInfo) -> Vec<Divergence> {
    let mut out = Vec::new();

    match &spec.title {
        Edit::Keep => {}
        Edit::Set(title) => {
            if output.container.title.as_deref() != Some(title) {
                out.push(Divergence {
                    track: None,
                    field: "title".to_owned(),
                    expected: format!("{title:?}"),
                    actual: show(output.container.title.as_deref()),
                });
            }
        }
        Edit::Clear => {
            if has_value(output.container.title.as_deref()) {
                out.push(Divergence {
                    track: None,
                    field: "title".to_owned(),
                    expected: "(none)".to_owned(),
                    actual: show(output.container.title.as_deref()),
                });
            }
        }
    }

    let actual = selectable_tracks(output);

    if actual.len() != spec.tracks.len() {
        out.push(Divergence {
            track: None,
            field: "track count".to_owned(),
            expected: spec.tracks.len().to_string(),
            actual: actual.len().to_string(),
        });
    }

    for (position, (selected, (kind, common))) in spec.tracks.iter().zip(&actual).enumerate() {
        let diverged = |field: &str, expected: String, actual: String| Divergence {
            track: Some(position),
            field: field.to_owned(),
            expected,
            actual,
        };

        if *kind != selected.kind {
            out.push(diverged(
                "kind",
                selected.kind.to_string(),
                kind.to_string(),
            ));

            continue; // the per-field checks would only cascade
        }

        if let (Some(expected), Some(actual)) = (selected.uid, common.uid)
            && expected != actual
        {
            out.push(diverged("uid", expected.to_string(), actual.to_string()));
            continue;
        }

        for f in TrackFlag::ALL {
            if let Some(expected) = selected.flag(f)
                && f.of(common) != expected
            {
                out.push(diverged(flag_field(f), flag(expected), flag(f.of(common))));
            }
        }

        if let Some(language) = &selected.language {
            // either the 639-2 or the BCP-47 form may carry what the
            // spec asked for
            let is = |v: Option<&str>| v.is_some_and(|v| languages::is_same(v, language));
            let matches = is(common.language.as_deref()) || is(common.language_ietf.as_deref());

            if !matches {
                out.push(diverged(
                    "language",
                    format!("{language:?}"),
                    show(
                        common
                            .language_ietf
                            .as_deref()
                            .or(common.language.as_deref()),
                    ),
                ));
            }
        }

        match &selected.name {
            Edit::Keep => {}
            Edit::Set(name) => {
                if common.title.as_deref() != Some(name) {
                    out.push(diverged(
                        "name",
                        format!("{name:?}"),
                        show(common.title.as_deref()),
                    ));
                }
            }
            Edit::Clear => {
                if has_value(common.title.as_deref()) {
                    out.push(diverged(
                        "name",
                        "(none)".to_owned(),
                        show(common.title.as_deref()),
                    ));
                }
            }
        }
    }

    out.extend(attachments(spec, input, output));

    out
}

/// The video, audio and subtitle tracks of a probe, in file order
fn selectable_tracks(info: &MediaInfo) -> Vec<(TrackKind, &TrackCommon)> {
    info.tracks
        .iter()
        .filter_map(|t| match t {
            Track::Video(v) => Some((TrackKind::Video, &v.common)),
            Track::Audio(a) => Some((TrackKind::Audio, &a.common)),
            Track::Subtitle(s) => Some((TrackKind::Subtitle, &s.common)),
            _ => None,
        })
        .collect()
}

/// What the driver found at an extraction's path
pub(crate) enum Found {
    Missing,
    Empty,
    /// The probe could not read it
    Unreadable,
    Probed(MediaInfo),
}

/// The kind and ffprobe codec name of `track` as its source was probed.
/// `probes` holds one probe per source
pub(crate) fn source_codec(probes: &[MediaInfo], track: TrackRef) -> Option<(TrackKind, &str)> {
    probes.get(track.source)?.tracks.iter().find_map(|t| {
        let (id, kind, _) = selectable(t)?;
        (id == track.id).then_some((kind, t.common()?.codec.as_str()))
    })
}

/// An extracted file against the track it came from
pub(crate) fn extraction(
    name: &str,
    kind: TrackKind,
    codec: &str,
    found: Found,
) -> Option<Divergence> {
    let actual = match found {
        Found::Missing => "(missing)".to_owned(),
        Found::Empty => "(empty)".to_owned(),
        Found::Unreadable => "(unreadable)".to_owned(),
        Found::Probed(file) => {
            let tracks = selectable_tracks(&file);
            match tracks[..] {
                [(k, c)] if k == kind && same_codec(codec, &c.codec) => return None,
                [(k, c)] => format!("{k} ({})", c.codec),
                [] => "no tracks".to_owned(),
                _ => format!("{} tracks", tracks.len()),
            }
        }
    };

    Some(Divergence {
        track: None,
        field: format!("extracted {name}"),
        expected: format!("{kind} ({codec})"),
        actual,
    })
}

/// ffprobe's name for the stream in Matroska against its name in the
/// bare file mkvextract writes, where the two differ
fn same_codec(source: &str, extracted: &str) -> bool {
    source == extracted
        || matches!(
            (source, extracted),
            // S_TEXT/ASCII is `text` in Matroska and SubRip on its own;
            // big-endian PCM is byte-swapped into WAV
            ("text", "subrip")
                | ("pcm_s16be", "pcm_s16le")
                | ("pcm_s24be", "pcm_s24le")
                | ("pcm_s32be", "pcm_s32le")
        )
}

/// An extracted attachment against its source: mkvextract copies the
/// bytes, so the size is exact whenever the probe knows it
pub(crate) fn attachment_extraction(
    name: &str,
    expected: Option<u64>,
    size: Option<u64>,
) -> Option<Divergence> {
    let actual = match size {
        None => "(missing)".to_owned(),
        Some(bytes) if expected.is_some_and(|e| e == bytes) => return None,
        Some(0) => "(empty)".to_owned(),
        Some(_) if expected.is_none() => return None,
        Some(bytes) => format!("{bytes} bytes"),
    };

    Some(Divergence {
        track: None,
        field: format!("extracted {name}"),
        expected: expected.map_or_else(|| "a file".to_owned(), |e| format!("{e} bytes")),
        actual,
    })
}

/// Every kept and added attachment present, every dropped one gone, and
/// nothing else there. Compared using filename and size, not the mkvmerge-assigned id,
/// since we don't know it in advance for new attachments.
fn attachments(spec: &RemuxSpec, input: &MediaInfo, output: &MediaInfo) -> Vec<Divergence> {
    let mut out = Vec::new();
    let mut present: Vec<Identity> = output.attachments.iter().map(identity).collect();

    let (kept, dropped): (Vec<&Attachment>, Vec<&Attachment>) = input
        .attachments
        .iter()
        .partition(|a| spec.kept_attachments().any(|id| id == a.id));
    for a in kept {
        if !take(&mut present, identity(a)) {
            out.push(missing("kept attachment", identity(a)));
        }
    }

    for (path, name) in spec.attached_files() {
        let name = attachment_name(path, name);
        let size = std::fs::metadata(path).ok().map(|m| m.len());
        if !take(&mut present, (Some(&name), size)) {
            out.push(missing("added attachment", (Some(&name), size)));
        }
    }

    // whatever is left either survived its drop or was never asked for
    for extra in present {
        let survived = dropped.iter().any(|a| same(identity(a), extra));
        out.push(Divergence {
            track: None,
            field: if survived {
                "dropped attachment"
            } else {
                "attachment"
            }
            .to_owned(),
            expected: "(none)".to_owned(),
            actual: describe(extra),
        });
    }

    out
}

/// How verify tells attachments apart: filename and size
type Identity<'a> = (Option<&'a str>, Option<u64>);

fn identity(a: &Attachment) -> Identity<'_> {
    (a.filename.as_deref(), a.size)
}

/// Sizes compare only when both are known
fn same(a: Identity, b: Identity) -> bool {
    a.0 == b.0 && (a.1.is_none() || b.1.is_none() || a.1 == b.1)
}

/// Remove one match for `wanted` from `present`
fn take(present: &mut Vec<Identity>, wanted: Identity) -> bool {
    match present.iter().position(|p| same(*p, wanted)) {
        Some(i) => {
            present.remove(i);
            true
        }
        None => false,
    }
}

fn missing(field: &str, wanted: Identity) -> Divergence {
    Divergence {
        track: None,
        field: field.to_owned(),
        expected: describe(wanted),
        actual: "(missing)".to_owned(),
    }
}

/// `"cover.jpg" (86513 bytes)`; either half may be unknown
fn describe((filename, size): Identity) -> String {
    let name = filename.map_or_else(|| "(unnamed)".to_owned(), |f| format!("{f:?}"));
    match size {
        Some(size) => format!("{name} ({size} bytes)"),
        None => name,
    }
}

/// A cleared value may come back as absent or as an empty string
fn has_value(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// `Divergence::field` for a flag
fn flag_field(f: TrackFlag) -> &'static str {
    match f {
        TrackFlag::Default => "default flag",
        TrackFlag::Forced => "forced flag",
        TrackFlag::HearingImpaired => "sdh flag",
        TrackFlag::VisualImpaired => "visual-impaired flag",
        TrackFlag::Commentary => "commentary flag",
        TrackFlag::Original => "original flag",
        TrackFlag::TextDescriptions => "text-descriptions flag",
    }
}

fn flag(set: bool) -> String {
    if set { "set" } else { "unset" }.to_owned()
}

fn show(value: Option<&str>) -> String {
    value.map_or_else(|| "(none)".to_owned(), |v| format!("{v:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remux::spec::AttachmentSelection;
    use crate::testing::{common, info, subtitle, video};

    fn audio(c: TrackCommon) -> Track {
        let mut track = crate::testing::audio(c.index);
        *track.common_mut().unwrap() = c;
        track
    }

    fn att(id: u64, filename: &str, size: u64) -> Attachment {
        Attachment {
            id,
            filename: Some(filename.to_owned()),
            mimetype: None,
            size: Some(size),
            description: None,
            uid: None,
        }
    }

    fn lines(divergences: &[Divergence]) -> Vec<String> {
        divergences.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn extracted_files_check_presence_kind_and_codec() {
        let coded = |mut track: Track, codec: &str| {
            track.common_mut().unwrap().codec = codec.to_owned();
            track
        };
        let check = |found: Found| {
            extraction("clip.eng.srt", TrackKind::Subtitle, "subrip", found).map(|d| d.to_string())
        };
        let diverged = |got: &str| {
            Some(format!(
                "extracted clip.eng.srt: expected subtitle (subrip), got {got}"
            ))
        };

        assert_eq!(check(Found::Missing), diverged("(missing)"));
        assert_eq!(check(Found::Empty), diverged("(empty)"));
        assert_eq!(check(Found::Unreadable), diverged("(unreadable)"));
        assert_eq!(
            check(Found::Probed(info(vec![coded(subtitle(0), "subrip")]))),
            None
        );
        assert_eq!(
            extraction(
                "clip.srt",
                TrackKind::Subtitle,
                "text",
                Found::Probed(info(vec![coded(subtitle(0), "subrip")]))
            ),
            None,
            "S_TEXT/ASCII probes as text in Matroska, subrip on its own"
        );
        assert_eq!(
            extraction(
                "clip.wav",
                TrackKind::Audio,
                "pcm_s16be",
                Found::Probed(info(vec![coded(audio(common(0)), "pcm_s16le")]))
            ),
            None
        );
        assert!(!same_codec("subrip", "text"), "one way only");
        assert_eq!(
            check(Found::Probed(info(vec![coded(subtitle(0), "ass")]))),
            diverged("subtitle (ass)")
        );
        assert_eq!(
            check(Found::Probed(info(vec![coded(audio(common(0)), "ac3")]))),
            diverged("audio (ac3)")
        );
        assert_eq!(check(Found::Probed(info(vec![]))), diverged("no tracks"));
        assert_eq!(
            check(Found::Probed(info(vec![
                video(0),
                coded(subtitle(1), "subrip")
            ]))),
            diverged("2 tracks")
        );

        // the expectation comes from the track's own probe
        let probes = [info(vec![video(0), coded(subtitle(1), "subrip")])];
        assert_eq!(
            source_codec(&probes, TrackRef::input(1)),
            Some((TrackKind::Subtitle, "subrip"))
        );
        assert_eq!(source_codec(&probes, TrackRef::input(9)), None);
        assert_eq!(source_codec(&probes, TrackRef { source: 1, id: 0 }), None);
    }

    #[test]
    fn identity_is_clean() {
        let output = info(vec![video(0), audio(common(1)), subtitle(2)]);
        let spec = RemuxSpec::keeping_all(&output, "in.mkv", "out.mkv");
        assert_eq!(verify(&spec, &output, &output), Vec::new());
    }

    #[test]
    fn explicit_edits_are_checked() {
        let source = info(vec![video(0), audio(common(1))]);
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.tracks[1].default = Some(true);
        spec.tracks[1].name = Edit::Set("Main".to_owned());
        spec.title = Edit::Set("New Title".to_owned());

        // an output where mkvmerge did everything we asked
        let mut done = common(1);
        done.default = true;
        done.title = Some("Main".to_owned());
        let mut output = info(vec![video(0), audio(done)]);
        output.container.title = Some("New Title".to_owned());
        assert_eq!(verify(&spec, &source, &output), Vec::new());

        // ...and one where nothing was applied
        let untouched = info(vec![video(0), audio(common(1))]);
        let fields: Vec<String> = verify(&spec, &source, &untouched)
            .into_iter()
            .map(|d| d.field)
            .collect();
        assert_eq!(fields, ["title", "default flag", "name"]);
    }

    #[test]
    fn count_and_kind_diverge() {
        let source = info(vec![video(0), audio(common(1))]);
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");

        let short = info(vec![video(0)]);
        let divergences = verify(&spec, &source, &short);
        assert_eq!(divergences.len(), 1);
        assert_eq!(
            divergences[0],
            Divergence {
                track: None,
                field: "track count".to_owned(),
                expected: "2".to_owned(),
                actual: "1".to_owned(),
            }
        );

        let swapped = info(vec![video(0), subtitle(1)]);
        let divergences = verify(&spec, &source, &swapped);
        assert_eq!(divergences.len(), 1);
        assert_eq!(divergences[0].field, "kind");
        assert_eq!(
            divergences[0].to_string(),
            "track 1 kind: expected audio, got subtitle"
        );
    }

    #[test]
    fn swapped_same_class_tracks_diverge_by_uid() {
        let with_uid = |index: u32, uid: u64| {
            let mut c = common(index);
            c.uid = Some(uid);
            c
        };

        let source = info(vec![audio(with_uid(0, 111)), audio(with_uid(1, 222))]);
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");

        // the same tracks in the same order verify clean
        assert_eq!(verify(&spec, &source, &source), Vec::new());

        // ...but swapped within the class, every per-field check would
        // pass; only the UID identity betrays the wrong order
        let swapped = info(vec![audio(with_uid(0, 222)), audio(with_uid(1, 111))]);
        let fields: Vec<String> = verify(&spec, &source, &swapped)
            .into_iter()
            .map(|d| d.field)
            .collect();
        assert_eq!(fields, ["uid", "uid"]);
    }

    #[test]
    fn language_matches_either_form() {
        let source = info(vec![audio(common(0))]);
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.tracks[0].language = Some("en".to_owned());

        // mkvmerge normalized "en" into 639-2 "eng" + BCP-47 "en"
        let mut normalized = common(0);
        normalized.language = Some("eng".to_owned());
        normalized.language_ietf = Some("en".to_owned());
        assert_eq!(
            verify(&spec, &source, &info(vec![audio(normalized)])),
            Vec::new()
        );

        // BCP-47 case normalization ("en-us" comes back as "en-US")
        let mut cased = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        cased.tracks[0].language = Some("en-us".to_owned());
        let mut canonical = common(0);
        canonical.language = Some("eng".to_owned());
        canonical.language_ietf = Some("en-US".to_owned());
        assert_eq!(
            verify(&cased, &source, &info(vec![audio(canonical)])),
            Vec::new()
        );

        // an output carrying only the 639-2 form of the same language
        let mut german = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        german.tracks[0].language = Some("de".to_owned());
        let mut legacy = common(0);
        legacy.language = Some("ger".to_owned());
        assert_eq!(
            verify(&german, &source, &info(vec![audio(legacy)])),
            Vec::new()
        );

        let mut wrong = common(0);
        wrong.language = Some("ger".to_owned());
        wrong.language_ietf = Some("de".to_owned());
        let divergences = verify(&spec, &source, &info(vec![audio(wrong)]));
        assert_eq!(divergences.len(), 1);
        assert_eq!(
            divergences[0].to_string(),
            "track 0 language: expected \"en\", got \"de\""
        );
    }

    #[test]
    fn cleared_values_accept_empty_or_absent() {
        let source = info(vec![audio(common(0))]);
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.tracks[0].name = Edit::Clear;
        spec.title = Edit::Clear;

        let mut empty = common(0);
        empty.title = Some(String::new());
        let output = info(vec![audio(empty)]);
        assert_eq!(verify(&spec, &source, &output), Vec::new());

        let mut kept = common(0);
        kept.title = Some("still here".to_owned());
        let mut output = info(vec![audio(kept)]);
        output.container.title = Some("still titled".to_owned());
        let fields: Vec<String> = verify(&spec, &source, &output)
            .into_iter()
            .map(|d| d.field)
            .collect();
        assert_eq!(fields, ["title", "name"]);
    }

    #[test]
    fn extracted_attachments_match_their_source_byte_for_byte() {
        let check = |expected: Option<u64>, size: Option<u64>| {
            attachment_extraction("cover.jpg", expected, size).map(|d| d.to_string())
        };
        assert_eq!(check(Some(100), Some(100)), None);
        assert_eq!(check(Some(0), Some(0)), None, "an empty one copied whole");
        assert_eq!(
            check(Some(100), Some(99)).as_deref(),
            Some("extracted cover.jpg: expected 100 bytes, got 99 bytes")
        );
        assert_eq!(
            check(Some(100), None).as_deref(),
            Some("extracted cover.jpg: expected 100 bytes, got (missing)")
        );
        assert_eq!(
            check(None, Some(0)).as_deref(),
            Some("extracted cover.jpg: expected a file, got (empty)")
        );
        assert_eq!(check(None, Some(1)), None, "any size when none is known");
    }

    #[test]
    fn attachments_match_by_filename_and_size_not_id() {
        // twins among them: the multiset tells one kept from one dropped
        let mut source = info(vec![video(0)]);
        source.attachments = vec![
            att(1, "cover.jpg", 100),
            att(2, "a.ttf", 50),
            att(3, "a.ttf", 50),
        ];
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");

        // mkvmerge renumbered and reordered them
        let mut output = info(vec![video(0)]);
        output.attachments = vec![
            att(1, "a.ttf", 50),
            att(2, "a.ttf", 50),
            att(3, "cover.jpg", 100),
        ];
        assert_eq!(verify(&spec, &source, &output), Vec::new());

        let mut one_twin = spec.clone();
        one_twin
            .attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(3)));
        assert_eq!(
            lines(&verify(&one_twin, &source, &output)),
            ["dropped attachment: expected (none), got \"a.ttf\" (50 bytes)"]
        );
    }

    #[test]
    fn kept_and_added_attachments_must_be_present() {
        let mut source = info(vec![video(0)]);
        source.attachments = vec![att(1, "cover.jpg", 100), att(2, "a.ttf", 50)];
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.attachments = vec![
            AttachmentSelection::Keep(2),
            AttachmentSelection::Attach {
                path: "art/new.png".into(),
                name: Some("cover.png".to_owned()),
            },
        ];

        // the font came through at a new id, the new cover under its name;
        // no file behind art/new.png, so its size is unknown and uncompared
        let mut output = info(vec![video(0)]);
        output.attachments = vec![att(1, "a.ttf", 50), att(2, "cover.png", 200)];
        assert_eq!(verify(&spec, &source, &output), Vec::new());

        // the font shrank, the cover never arrived
        let mut output = info(vec![video(0)]);
        output.attachments = vec![att(1, "a.ttf", 49)];
        assert_eq!(
            lines(&verify(&spec, &source, &output)),
            [
                "kept attachment: expected \"a.ttf\" (50 bytes), got (missing)",
                "added attachment: expected \"cover.png\", got (missing)",
                "attachment: expected (none), got \"a.ttf\" (49 bytes)",
            ]
        );
    }

    #[test]
    fn dropped_attachments_must_be_gone() {
        let mut source = info(vec![video(0), audio(common(1))]);
        source.attachments.push(att(1, "font.ttf", 50));
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.attachments.clear();

        assert_eq!(
            lines(&verify(&spec, &source, &source)),
            ["dropped attachment: expected (none), got \"font.ttf\" (50 bytes)"]
        );

        let clean = info(vec![video(0), audio(common(1))]);
        assert_eq!(verify(&spec, &source, &clean), Vec::new());
    }
}
