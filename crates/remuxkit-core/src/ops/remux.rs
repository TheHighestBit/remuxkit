use std::path::{Path, PathBuf};

use super::{STAGING_SUFFIX, transform};
use crate::backends::mkvmerge;
use crate::job::Divergence;
use crate::languages;
use crate::probe::{Attachment, MediaInfo};
use crate::spec::{Edit, HdrMetadataFiles, RemuxSpec, TrackFlag, attachment_name};

/// `out.mkv` is written as `out.mkv.remuxkit-tmp` until it is complete
pub(crate) fn staging_path(output: &Path) -> PathBuf {
    let mut os = output.as_os_str().to_owned();
    os.push(STAGING_SUFFIX);
    PathBuf::from(os)
}

/// Check a probe of the produced output against the spec that produced
/// it: track count, order, kinds, every explicitly requested edit, and the
/// attachment set item by item. `probes` are the sources as probed
/// before the job ran
pub(crate) fn verify(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    output: &MediaInfo,
    files: &HdrMetadataFiles,
) -> Vec<Divergence> {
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

    let actual: Vec<_> = output.selectable().collect();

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

        // a converted track is new to mkvmerge, so its UID is new too. The
        // lowering resolved its edits from the source track, and the same
        // values are expected back
        let converted = spec.transform(selected.track_ref()).and_then(|intents| {
            let source = probes.get(selected.source)?.video(selected.id)?;
            Some((intents, source))
        });
        let resolved = converted.map(|(_, source)| {
            let mut selection = selected.clone();
            transform::resolve(&mut selection, &source.common);
            selection
        });
        let selected = resolved.as_ref().unwrap_or(selected);

        if converted.is_none()
            && let (Some(expected), Some(actual)) = (selected.uid, common.uid)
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

        if let Some((intents, source)) = converted
            && let Some(video) = output.video(u64::from(common.index))
        {
            // each header element the lowering passed on must be back
            let found = video.header.as_ref().map(mkvmerge::header_elements);
            let found = found.unwrap_or_default();
            let passed = source.header.as_ref().map(mkvmerge::header_elements);
            for (option, expected) in passed.unwrap_or_default() {
                let actual = found
                    .iter()
                    .find(|(o, _)| *o == option)
                    .map(|(_, v)| v.as_str());
                if actual != Some(expected.as_str()) {
                    let actual = actual.map_or_else(|| "(none)".to_owned(), str::to_owned);
                    out.push(diverged(&option.replace('-', " "), expected, actual));
                }
            }

            let short = transform::check(intents, source, video, &output.container, files);
            out.extend(short.into_iter().map(|d| Divergence {
                track: Some(position),
                ..d
            }));
        }
    }

    if let Some(input) = probes.first() {
        out.extend(attachments(spec, input, output));
    }

    out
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
    use std::slice::from_ref;

    use super::*;
    use crate::probe::{
        DoviInfo, DvProfile, Enhancement, HdrFormat, RpuInfo, Track, TrackCommon, TrackHeader,
        VideoTrack,
    };
    use crate::spec::{
        AttachmentSelection, DolbyVision, DvTarget, Intents, TrackRef, TrackTransform, VideoIntents,
    };
    use crate::testing::{common, info, subtitle, video};

    #[test]
    fn staging_path_is_a_sibling() {
        assert_eq!(
            staging_path(Path::new("a/out.mkv")),
            Path::new("a/out.mkv.remuxkit-tmp")
        );
    }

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
    fn identity_is_clean() {
        let output = info(vec![video(0), audio(common(1)), subtitle(2)]);
        let spec = RemuxSpec::keeping_all(&output, "in.mkv", "out.mkv");
        assert_eq!(
            verify(&spec, from_ref(&output), &output, &HdrMetadataFiles::new()),
            Vec::new()
        );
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
        assert_eq!(
            verify(&spec, from_ref(&source), &output, &HdrMetadataFiles::new()),
            Vec::new()
        );

        // ...and one where nothing was applied
        let untouched = info(vec![video(0), audio(common(1))]);
        let fields: Vec<String> = verify(
            &spec,
            from_ref(&source),
            &untouched,
            &HdrMetadataFiles::new(),
        )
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
        let divergences = verify(&spec, from_ref(&source), &short, &HdrMetadataFiles::new());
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
        let divergences = verify(&spec, from_ref(&source), &swapped, &HdrMetadataFiles::new());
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
        assert_eq!(
            verify(&spec, from_ref(&source), &source, &HdrMetadataFiles::new()),
            Vec::new()
        );

        // ...but swapped within the class, every per-field check would
        // pass; only the UID identity betrays the wrong order
        let swapped = info(vec![audio(with_uid(0, 222)), audio(with_uid(1, 111))]);
        let fields: Vec<String> =
            verify(&spec, from_ref(&source), &swapped, &HdrMetadataFiles::new())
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
            verify(
                &spec,
                from_ref(&source),
                &info(vec![audio(normalized)]),
                &HdrMetadataFiles::new()
            ),
            Vec::new()
        );

        // BCP-47 case normalization ("en-us" comes back as "en-US")
        let mut cased = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        cased.tracks[0].language = Some("en-us".to_owned());
        let mut canonical = common(0);
        canonical.language = Some("eng".to_owned());
        canonical.language_ietf = Some("en-US".to_owned());
        assert_eq!(
            verify(
                &cased,
                from_ref(&source),
                &info(vec![audio(canonical)]),
                &HdrMetadataFiles::new()
            ),
            Vec::new()
        );

        // an output carrying only the 639-2 form of the same language
        let mut german = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        german.tracks[0].language = Some("de".to_owned());
        let mut legacy = common(0);
        legacy.language = Some("ger".to_owned());
        assert_eq!(
            verify(
                &german,
                from_ref(&source),
                &info(vec![audio(legacy)]),
                &HdrMetadataFiles::new()
            ),
            Vec::new()
        );

        let mut wrong = common(0);
        wrong.language = Some("ger".to_owned());
        wrong.language_ietf = Some("de".to_owned());
        let divergences = verify(
            &spec,
            from_ref(&source),
            &info(vec![audio(wrong)]),
            &HdrMetadataFiles::new(),
        );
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
        assert_eq!(
            verify(&spec, from_ref(&source), &output, &HdrMetadataFiles::new()),
            Vec::new()
        );

        let mut kept = common(0);
        kept.title = Some("still here".to_owned());
        let mut output = info(vec![audio(kept)]);
        output.container.title = Some("still titled".to_owned());
        let fields: Vec<String> =
            verify(&spec, from_ref(&source), &output, &HdrMetadataFiles::new())
                .into_iter()
                .map(|d| d.field)
                .collect();
        assert_eq!(fields, ["title", "name"]);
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
        assert_eq!(
            verify(&spec, from_ref(&source), &output, &HdrMetadataFiles::new()),
            Vec::new()
        );

        let mut one_twin = spec.clone();
        one_twin
            .attachments
            .retain(|a| !matches!(a, AttachmentSelection::Keep(3)));
        assert_eq!(
            lines(&verify(
                &one_twin,
                from_ref(&source),
                &output,
                &HdrMetadataFiles::new()
            )),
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
        assert_eq!(
            verify(&spec, from_ref(&source), &output, &HdrMetadataFiles::new()),
            Vec::new()
        );

        // the font shrank, the cover never arrived
        let mut output = info(vec![video(0)]);
        output.attachments = vec![att(1, "a.ttf", 49)];
        assert_eq!(
            lines(&verify(
                &spec,
                from_ref(&source),
                &output,
                &HdrMetadataFiles::new()
            )),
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
            lines(&verify(
                &spec,
                from_ref(&source),
                &source,
                &HdrMetadataFiles::new()
            )),
            ["dropped attachment: expected (none), got \"font.ttf\" (50 bytes)"]
        );

        let clean = info(vec![video(0), audio(common(1))]);
        assert_eq!(
            verify(&spec, from_ref(&source), &clean, &HdrMetadataFiles::new()),
            Vec::new()
        );
    }

    #[test]
    fn a_converted_track_is_checked_against_its_source_and_its_intent() {
        let dovi = |profile: u8, el_present: bool| DoviInfo {
            profile,
            level: 6,
            rpu_present: true,
            el_present,
            bl_present: true,
            compat_id: if profile == 8 { 1 } else { 0 },
        };
        let rpu = |profile: u8| RpuInfo {
            profile,
            enhancement: (profile == 7).then_some(Enhancement::Fel),
            dm_version: 1,
            active_area: None,
            level6: None,
            mapped: profile == 7,
        };
        let set = |file: &mut MediaInfo, edit: &dyn Fn(&mut VideoTrack)| {
            let Track::Video(v) = &mut file.tracks[0] else {
                unreachable!()
            };
            edit(v);
        };

        let mut source = info(vec![video(0), audio(common(1))]);
        set(&mut source, &|v| {
            v.common.uid = Some(111);
            v.common.language = Some("eng".to_owned());
            v.hdr = HdrFormat::DolbyVision(DvProfile::P7);
            v.dovi = Some(dovi(7, true));
            v.rpu = Some(rpu(7));
            v.header = Some(TrackHeader {
                color_primaries: Some(9),
                ..TrackHeader::default()
            });
        });
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
            }),
        });

        // the converted stream as mkvmerge wrote it, with a UID of its own
        let mut done = source.clone();
        set(&mut done, &|v| {
            v.common.uid = Some(999);
            v.hdr = HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 });
            v.dovi = Some(dovi(8, false));
            v.rpu = Some(rpu(8));
        });
        assert_eq!(
            verify(&spec, from_ref(&source), &done, &HdrMetadataFiles::new()),
            Vec::new()
        );

        // the stream as it was: the record and the RPU both say so
        assert_eq!(
            lines(&verify(
                &spec,
                from_ref(&source),
                &source,
                &HdrMetadataFiles::new()
            )),
            [
                "track 0 Dolby Vision: expected P8.1, got P7",
                "track 0 RPU profile: expected 8, got 7",
            ]
        );

        let mut layered = done.clone();
        set(&mut layered, &|v| v.dovi = Some(dovi(8, true)));
        assert_eq!(
            lines(&verify(
                &spec,
                from_ref(&source),
                &layered,
                &HdrMetadataFiles::new()
            )),
            ["track 0 Dolby Vision layers: expected BL+RPU, got BL+EL+RPU"]
        );

        let mut no_rpu = done.clone();
        set(&mut no_rpu, &|v| v.rpu = None);
        assert_eq!(
            lines(&verify(
                &spec,
                from_ref(&source),
                &no_rpu,
                &HdrMetadataFiles::new()
            )),
            ["track 0 RPU profile: expected 8, got (none)"]
        );

        // what the lowering should have passed on, and did not
        let mut stripped = done.clone();
        set(&mut stripped, &|v| {
            v.common.language = None;
            v.header = Some(TrackHeader::default());
        });
        assert_eq!(
            lines(&verify(
                &spec,
                from_ref(&source),
                &stripped,
                &HdrMetadataFiles::new()
            )),
            [
                "track 0 language: expected \"eng\", got (none)",
                "track 0 colour primaries: expected 9, got (none)",
            ]
        );
    }
}
