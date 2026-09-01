use std::collections::BTreeMap;
use std::ffi::OsString;

use super::args::safe_path;
use super::changes::{Change, changes};
use super::spec::{RemuxSpec, TrackRef};
use crate::probe::MediaInfo;

/// Compile the metadata edits of an in-place [`RemuxSpec`] into the
/// mkvpropedit argument vector applying them to the source file.
pub fn to_mkvpropedit_args(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<OsString> {
    let mut args = vec![safe_path(&spec.input)];
    // each track's `--set`/`--delete` ops, keyed and emitted in source order
    let mut tracks: BTreeMap<TrackRef, Vec<OsString>> = BTreeMap::new();

    for change in changes(spec, probes) {
        match change {
            Change::Title {
                to: Some(title), ..
            } => args.extend([
                "--edit".into(),
                "info".into(),
                "--set".into(),
                format!("title={title}").into(),
            ]),
            Change::Title { to: None, .. } => args.extend([
                "--edit".into(),
                "info".into(),
                "--delete".into(),
                "title".into(),
            ]),
            Change::Flag {
                track, flag, set, ..
            } => tracks.entry(track).or_default().extend([
                "--set".into(),
                format!("{}={}", flag.mkvpropedit_property(), u8::from(set)).into(),
            ]),
            Change::Default { from, to, .. } => {
                for track in from.iter().filter(|t| !to.contains(t)) {
                    tracks
                        .entry(*track)
                        .or_default()
                        .extend(["--set".into(), "flag-default=0".into()]);
                }
                for track in to.iter().filter(|t| !from.contains(t)) {
                    tracks
                        .entry(*track)
                        .or_default()
                        .extend(["--set".into(), "flag-default=1".into()]);
                }
            }
            // mkvpropedit derives the legacy Language element and the
            // BCP-47 LanguageIETF element from this one property
            Change::Language { track, to, .. } => tracks
                .entry(track)
                .or_default()
                .extend(["--set".into(), format!("language={to}").into()]),
            Change::Name {
                track,
                to: Some(name),
                ..
            } => tracks
                .entry(track)
                .or_default()
                .extend(["--set".into(), format!("name={name}").into()]),
            Change::Name {
                track, to: None, ..
            } => tracks
                .entry(track)
                .or_default()
                .extend(["--delete".into(), "name".into()]),
            // structural changes have no mkvpropedit form (attachment
            // edits will get one)
            Change::Drop { .. }
            | Change::Add { .. }
            | Change::Reorder
            | Change::DropChapters
            | Change::DropAttachment { .. }
            | Change::Attach { .. } => {}
        }
    }

    // an extra's edits ride on its add, which has no in-place form either
    for (track, ops) in tracks.into_iter().filter(|(t, _)| t.source == 0) {
        args.extend(["--edit".into(), selector(spec, &probes[0], track).into()]);
        args.extend(ops);
    }

    args
}

/// `track:=UID` pins the exact track; positional `track:N` (1-based file
/// order) when the source carries no UIDs
fn selector(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> String {
    let uid = spec
        .tracks
        .iter()
        .find(|t| t.track_ref() == track)
        .and_then(|t| t.uid)
        .or_else(|| {
            probe.tracks.iter().find_map(|t| {
                let c = t.common()?;
                (u64::from(c.index) == track.id).then_some(c.uid)?
            })
        });

    match uid {
        Some(uid) => format!("track:={uid}"),
        None => format!("track:{}", track.id + 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remux::spec::{AttachmentSelection, Edit, TrackSelection};
    use crate::remux::testutil::{attachment, audio, info, subtitle, video};
    use std::slice::from_ref;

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
        RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv")
    }

    fn strs(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn identity_emits_only_the_input() {
        let probe = sample();
        assert_eq!(
            strs(&to_mkvpropedit_args(&spec(&probe), from_ref(&probe))),
            ["in.mkv"]
        );
    }

    #[test]
    fn edits_that_match_the_source_are_invisible() {
        // the diff is changes()'s: equivalence handling comes along
        let probe = sample();
        let mut s = spec(&probe);
        s.title = Edit::Set("Film".to_owned());
        s.tracks[1].default = Some(true); // already the default
        s.tracks[1].name = Edit::Set("Surround".to_owned());
        s.tracks[1].forced = Some(false); // was not forced
        s.tracks[2].language = Some("de".to_owned()); // `ger` already
        s.tracks[2].name = Edit::Clear; // had no name
        assert_eq!(strs(&to_mkvpropedit_args(&s, from_ref(&probe))), ["in.mkv"]);
    }

    #[test]
    fn title_flags_language_and_name() {
        let probe = sample();
        let mut s = spec(&probe);
        s.title = Edit::Clear;
        s.make_default(TrackRef::input(2)).unwrap(); // demotes 1 (UID), promotes 2 (positional)
        s.tracks[1].name = Edit::Clear;
        s.tracks[2].forced = Some(true);
        s.tracks[2].language = Some("de-AT".to_owned());
        s.tracks[2].name = Edit::Set("German".to_owned());

        assert_eq!(
            strs(&to_mkvpropedit_args(&s, from_ref(&probe))),
            [
                "in.mkv",
                "--edit",
                "info",
                "--delete",
                "title",
                "--edit",
                "track:=71",
                "--delete",
                "name",
                "--set",
                "flag-default=0",
                "--edit",
                "track:3",
                "--set",
                "flag-forced=1",
                "--set",
                "language=de-AT",
                "--set",
                "name=German",
                "--set",
                "flag-default=1",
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
            strs(&to_mkvpropedit_args(&s, from_ref(&probe))),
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
    fn structural_changes_compile_to_nothing() {
        // validation blocks these from running; the compiler must still
        // not emit args for them
        let mut probe = sample();
        probe.attachments.push(attachment(1));
        let mut s = spec(&probe);
        s.select_tracks(&[3, 0].map(TrackRef::input)).unwrap(); // drops both audios, reorders
        s.keep_chapters = false;
        s.attachments = vec![AttachmentSelection::Attach {
            path: "cover.png".into(),
            name: None,
        }]; // drops the kept attachment, adds a file
        assert_eq!(strs(&to_mkvpropedit_args(&s, from_ref(&probe))), ["in.mkv"]);

        // a borrowed track's edits have no in-place form either
        let probes = vec![sample(), info(vec![audio(0)])];
        let mut s = spec(&probes[0]);
        s.extras.push("extra.mkv".into());
        let mut borrowed = TrackSelection::keeping_from(1, &probes[1].tracks[0]).unwrap();
        borrowed.forced = Some(true);
        s.tracks.push(borrowed);
        assert_eq!(strs(&to_mkvpropedit_args(&s, &probes)), ["in.mkv"]);
    }

    #[test]
    fn dangerous_input_prefixes_are_absolutized() {
        let probe = sample();
        let mut s = spec(&probe);
        s.input = "-weird.mkv".into();

        let args = to_mkvpropedit_args(&s, from_ref(&probe));
        let input = std::path::Path::new(&args[0]);
        assert!(
            input.is_absolute() && input.ends_with("-weird.mkv"),
            "got: {input:?}"
        );
    }
}
