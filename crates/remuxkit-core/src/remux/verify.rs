use super::spec::{Edit, RemuxSpec, TrackFlag, TrackKind};
use crate::languages;
use crate::probe::{MediaInfo, Track, TrackCommon};

/// One disagreement between the spec and a probe of the produced output.
/// Despite errors the output might still be usable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Divergence {
    /// Output track position (spec order); `None` = container level
    pub track: Option<usize>,
    pub field: &'static str,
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
/// it: track count, order, kinds, and every explicitly requested edit.
pub(crate) fn verify(spec: &RemuxSpec, output: &MediaInfo) -> Vec<Divergence> {
    let mut out = Vec::new();

    match &spec.title {
        Edit::Keep => {}
        Edit::Set(title) => {
            if output.container.title.as_deref() != Some(title) {
                out.push(Divergence {
                    track: None,
                    field: "title",
                    expected: format!("{title:?}"),
                    actual: show(output.container.title.as_deref()),
                });
            }
        }
        Edit::Clear => {
            if has_value(output.container.title.as_deref()) {
                out.push(Divergence {
                    track: None,
                    field: "title",
                    expected: "(none)".to_owned(),
                    actual: show(output.container.title.as_deref()),
                });
            }
        }
    }

    let actual: Vec<(TrackKind, &TrackCommon)> = output
        .tracks
        .iter()
        .filter_map(|t| match t {
            Track::Video(v) if !v.attached_pic => Some((TrackKind::Video, &v.common)),
            Track::Audio(a) => Some((TrackKind::Audio, &a.common)),
            Track::Subtitle(s) => Some((TrackKind::Subtitle, &s.common)),
            _ => None,
        })
        .collect();

    if actual.len() != spec.tracks.len() {
        out.push(Divergence {
            track: None,
            field: "track count",
            expected: spec.tracks.len().to_string(),
            actual: actual.len().to_string(),
        });
    }

    for (position, (selected, (kind, common))) in spec.tracks.iter().zip(&actual).enumerate() {
        let diverged = |field, expected: String, actual: String| Divergence {
            track: Some(position),
            field,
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

    if !spec.keep_attachments {
        let leftovers = output.tracks.iter().any(|t| {
            matches!(t, Track::Attachment(_)) || matches!(t, Track::Video(v) if v.attached_pic)
        });

        if leftovers {
            out.push(Divergence {
                track: None,
                field: "attachments",
                expected: "(none)".to_owned(),
                actual: "still present".to_owned(),
            });
        }
    }

    out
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
    use crate::probe::{
        AttachmentTrack, AudioTrack, ColorInfo, ContainerInfo, HdrFormat, SpatialAudio,
        SubtitleKind, SubtitleTrack, VideoTrack,
    };

    fn common(index: u32) -> TrackCommon {
        TrackCommon {
            index,
            codec: "test".to_owned(),
            codec_id: None,
            language: None,
            language_ietf: None,
            title: None,
            default: false,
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
        }
    }

    fn video(index: u32) -> Track {
        Track::Video(Box::new(VideoTrack {
            common: common(index),
            width: 1920,
            height: 1080,
            pix_fmt: None,
            bit_depth: None,
            frame_rate: None,
            color: ColorInfo::default(),
            hdr: HdrFormat::Sdr,
            hdr10: None,
            dovi: None,
            bitstream: None,
            attached_pic: false,
        }))
    }

    fn audio(c: TrackCommon) -> Track {
        Track::Audio(AudioTrack {
            common: c,
            channels: None,
            channel_layout: None,
            sample_rate: None,
            profile: None,
            commercial: None,
            spatial: SpatialAudio::None,
        })
    }

    fn subtitle(index: u32) -> Track {
        Track::Subtitle(SubtitleTrack {
            common: common(index),
            kind: SubtitleKind::Text,
        })
    }

    fn info(tracks: Vec<Track>) -> MediaInfo {
        MediaInfo {
            container: ContainerInfo::default(),
            tracks,
        }
    }

    #[test]
    fn identity_is_clean() {
        let output = info(vec![video(0), audio(common(1)), subtitle(2)]);
        let spec = RemuxSpec::keeping_all(&output, "in.mkv", "out.mkv");
        assert_eq!(verify(&spec, &output), Vec::new());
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
        assert_eq!(verify(&spec, &output), Vec::new());

        // ...and one where nothing was applied
        let untouched = info(vec![video(0), audio(common(1))]);
        let fields: Vec<&str> = verify(&spec, &untouched).iter().map(|d| d.field).collect();
        assert_eq!(fields, ["title", "default flag", "name"]);
    }

    #[test]
    fn count_and_kind_diverge() {
        let source = info(vec![video(0), audio(common(1))]);
        let spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");

        let short = info(vec![video(0)]);
        let divergences = verify(&spec, &short);
        assert_eq!(divergences.len(), 1);
        assert_eq!(
            divergences[0],
            Divergence {
                track: None,
                field: "track count",
                expected: "2".to_owned(),
                actual: "1".to_owned(),
            }
        );

        let swapped = info(vec![video(0), subtitle(1)]);
        let divergences = verify(&spec, &swapped);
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
        assert_eq!(verify(&spec, &source), Vec::new());

        // ...but swapped within the class, every per-field check would
        // pass; only the UID identity betrays the wrong order
        let swapped = info(vec![audio(with_uid(0, 222)), audio(with_uid(1, 111))]);
        let fields: Vec<&str> = verify(&spec, &swapped).iter().map(|d| d.field).collect();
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
        assert_eq!(verify(&spec, &info(vec![audio(normalized)])), Vec::new());

        // BCP-47 case normalization ("en-us" comes back as "en-US")
        let mut cased = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        cased.tracks[0].language = Some("en-us".to_owned());
        let mut canonical = common(0);
        canonical.language = Some("eng".to_owned());
        canonical.language_ietf = Some("en-US".to_owned());
        assert_eq!(verify(&cased, &info(vec![audio(canonical)])), Vec::new());

        // an output carrying only the 639-2 form of the same language
        let mut german = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        german.tracks[0].language = Some("de".to_owned());
        let mut legacy = common(0);
        legacy.language = Some("ger".to_owned());
        assert_eq!(verify(&german, &info(vec![audio(legacy)])), Vec::new());

        let mut wrong = common(0);
        wrong.language = Some("ger".to_owned());
        wrong.language_ietf = Some("de".to_owned());
        let divergences = verify(&spec, &info(vec![audio(wrong)]));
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
        assert_eq!(verify(&spec, &output), Vec::new());

        let mut kept = common(0);
        kept.title = Some("still here".to_owned());
        let mut output = info(vec![audio(kept)]);
        output.container.title = Some("still titled".to_owned());
        let fields: Vec<&str> = verify(&spec, &output).iter().map(|d| d.field).collect();
        assert_eq!(fields, ["title", "name"]);
    }

    #[test]
    fn dropped_attachments_must_be_gone() {
        let source = info(vec![video(0), audio(common(1))]);
        let mut spec = RemuxSpec::keeping_all(&source, "in.mkv", "out.mkv");
        spec.keep_attachments = false;

        let with_font = info(vec![
            video(0),
            audio(common(1)),
            Track::Attachment(AttachmentTrack {
                index: 2,
                filename: Some("font.ttf".to_owned()),
                mimetype: None,
            }),
        ]);
        let divergences = verify(&spec, &with_font);
        assert_eq!(divergences.len(), 1);
        assert_eq!(divergences[0].field, "attachments");

        let clean = info(vec![video(0), audio(common(1))]);
        assert_eq!(verify(&spec, &clean), Vec::new());
    }
}
