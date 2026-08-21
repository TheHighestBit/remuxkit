use std::ffi::OsString;

use super::args::safe_path;
use super::spec::{Edit, RemuxSpec, TrackFlag, TrackSelection};
use crate::languages;
use crate::probe::{MediaInfo, TrackCommon};

/// Compile the metadata edits of an in-place [`RemuxSpec`] into the
/// mkvpropedit argument vector applying them to the source file.
pub fn to_mkvpropedit_args(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<OsString> {
    let mut args = vec![safe_path(&spec.input)];

    let source_title = present(probe.container.title.as_deref());
    match &spec.title {
        Edit::Keep => {}
        Edit::Set(title) if source_title == Some(title.as_str()) => {}
        Edit::Set(title) => args.extend([
            "--edit".into(),
            "info".into(),
            "--set".into(),
            format!("title={title}").into(),
        ]),
        Edit::Clear => {
            if source_title.is_some() {
                args.extend([
                    "--edit".into(),
                    "info".into(),
                    "--delete".into(),
                    "title".into(),
                ]);
            }
        }
    }

    for selected in &spec.tracks {
        let Some(common) = probe.tracks.iter().find_map(|t| {
            let c = t.common()?;
            (u64::from(c.index) == selected.id).then_some(c)
        }) else {
            continue;
        };

        let ops = track_ops(selected, common);
        if !ops.is_empty() {
            args.extend(["--edit".into(), selector(selected, common).into()]);
            args.extend(ops);
        }
    }

    args
}

/// The kept track's edits that take effect, as `--set`/`--delete` pairs
fn track_ops(selected: &TrackSelection, common: &TrackCommon) -> Vec<OsString> {
    let mut ops: Vec<OsString> = Vec::new();

    for flag in TrackFlag::ALL {
        if let Some(set) = selected.flag(flag)
            && flag.of(common) != set
        {
            ops.extend([
                "--set".into(),
                format!("{}={}", flag.mkvpropedit_property(), u8::from(set)).into(),
            ]);
        }
    }

    if let Some(to) = &selected.language {
        let from = common
            .language_ietf
            .as_deref()
            .or(common.language.as_deref());

        if !from.is_some_and(|from| languages::is_same(from, to)) {
            // mkvpropedit derives the legacy Language element and the
            // BCP-47 LanguageIETF element from this one property
            ops.extend(["--set".into(), format!("language={to}").into()]);
        }
    }

    let source_name = present(common.title.as_deref());
    match &selected.name {
        Edit::Keep => {}
        Edit::Set(name) if source_name == Some(name.as_str()) => {}
        Edit::Set(name) => ops.extend(["--set".into(), format!("name={name}").into()]),
        Edit::Clear => {
            if source_name.is_some() {
                ops.extend(["--delete".into(), "name".into()]);
            }
        }
    }

    ops
}

/// `track:=UID` pins the exact track; positional `track:N` (1-based file
/// order) when the source carries no UIDs
fn selector(selected: &TrackSelection, common: &TrackCommon) -> String {
    match selected.uid.or(common.uid) {
        Some(uid) => format!("track:={uid}"),
        None => format!("track:{}", selected.id + 1),
    }
}

/// An empty string is as good as no value
fn present(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remux::testutil::{audio, info, subtitle, video};

    /// Video 0, audio 1 (default, `eng`/`en-US`, "Surround", UID 71),
    /// audio 2 (`ger`), subtitle 3; titled "Film"
    fn sample() -> MediaInfo {
        let mut a1 = audio(1);
        let mut a2 = audio(2);
        {
            let c1 = a1.common_mut().unwrap();
            c1.default = true;
            c1.language = Some("eng".to_owned());
            c1.language_ietf = Some("en-US".to_owned());
            c1.title = Some("Surround".to_owned());
            c1.uid = Some(71);
            a2.common_mut().unwrap().language = Some("ger".to_owned());
        }
        let mut probe = info(vec![video(0), a1, a2, subtitle(3)]);
        probe.container.title = Some("Film".to_owned());
        probe
    }

    fn spec(probe: &MediaInfo) -> RemuxSpec {
        let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
        spec.in_place = true;
        spec
    }

    fn strs(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn identity_emits_only_the_input() {
        let probe = sample();
        assert_eq!(
            strs(&to_mkvpropedit_args(&spec(&probe), &probe)),
            ["in.mkv"]
        );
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
        assert_eq!(strs(&to_mkvpropedit_args(&s, &probe)), ["in.mkv"]);
    }

    #[test]
    fn title_flags_language_and_name() {
        let probe = sample();
        let mut s = spec(&probe);
        s.title = Edit::Clear;
        s.make_default(2).unwrap(); // demotes 1 (UID), promotes 2 (positional)
        s.tracks[1].name = Edit::Clear;
        s.tracks[2].forced = Some(true);
        s.tracks[2].language = Some("de-AT".to_owned());
        s.tracks[2].name = Edit::Set("German".to_owned());

        assert_eq!(
            strs(&to_mkvpropedit_args(&s, &probe)),
            [
                "in.mkv",
                "--edit",
                "info",
                "--delete",
                "title",
                "--edit",
                "track:=71",
                "--set",
                "flag-default=0",
                "--delete",
                "name",
                "--edit",
                "track:3",
                "--set",
                "flag-default=1",
                "--set",
                "flag-forced=1",
                "--set",
                "language=de-AT",
                "--set",
                "name=German",
            ]
        );
    }

    #[test]
    fn set_title_and_the_remaining_flags() {
        let probe = sample();
        let mut s = spec(&probe);
        s.title = Edit::Set("New".to_owned());
        s.tracks[3].hearing_impaired = Some(true);
        s.tracks[3].visual_impaired = Some(true);
        s.tracks[3].commentary = Some(true);
        s.tracks[3].original = Some(true);
        s.tracks[3].text_descriptions = Some(true);

        assert_eq!(
            strs(&to_mkvpropedit_args(&s, &probe)),
            [
                "in.mkv",
                "--edit",
                "info",
                "--set",
                "title=New",
                "--edit",
                "track:4",
                "--set",
                "flag-hearing-impaired=1",
                "--set",
                "flag-visual-impaired=1",
                "--set",
                "flag-commentary=1",
                "--set",
                "flag-original=1",
                "--set",
                "flag-text-descriptions=1",
            ]
        );
    }

    #[test]
    fn dangerous_input_prefixes_are_absolutized() {
        let probe = sample();
        let mut s = spec(&probe);
        s.input = "-weird.mkv".into();

        let args = to_mkvpropedit_args(&s, &probe);
        let input = std::path::Path::new(&args[0]);
        assert!(
            input.is_absolute() && input.ends_with("-weird.mkv"),
            "got: {input:?}"
        );
    }
}
