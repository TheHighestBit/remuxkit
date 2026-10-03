use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use super::mkvmerge::safe_path;
use super::mkvtoolnix;
use super::{Job, command};
use crate::changes::{Change, changes};
use crate::cover::cover_mime;
use crate::error::Error;
use crate::plan::PlanContext;
use crate::probe::MediaInfo;
use crate::spec::{RemuxSpec, TrackFlag, TrackRef};
use crate::tools::Tools;

/// Spawn mkvpropedit with `args` as a streaming job. Must be called from
/// within a tokio runtime
pub(crate) fn spawn(tools: &Tools, args: &[OsString]) -> Result<Job, Error> {
    let mut cmd = command(&tools.mkvpropedit);
    // leave the process orphaned on drop, otherwise the source might get
    // corrupted
    cmd.kill_on_drop(false);

    mkvtoolnix::spawn(cmd, "mkvpropedit", args)
}

/// Compile the metadata and attachment edits of a [`RemuxSpec`] into the
/// mkvpropedit argument vector applying them to `file`
pub fn args(spec: &RemuxSpec, context: &PlanContext, file: &Path) -> Vec<OsString> {
    let probes = &context.sources;
    let mut args = vec![safe_path(file)];
    // each track's `--set`/`--delete` ops, keyed and emitted in source order
    let mut tracks: BTreeMap<TrackRef, Vec<OsString>> = BTreeMap::new();
    // attachment actions stand on their own, after the `--edit` sections
    let mut attachments: Vec<OsString> = Vec::new();

    for change in changes(spec, context) {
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
                format!("{}={}", flag_property(flag), u8::from(set)).into(),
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
            Change::DropAttachment { id, .. } => attachments.extend([
                "--delete-attachment".into(),
                attachment_selector(&probes[0], id).into(),
            ]),
            Change::Attach { path, name, .. } => {
                attachments.extend(["--attachment-name".into(), name.clone().into()]);
                if let Some(mime) = cover_mime(&name) {
                    attachments.extend(["--attachment-mime-type".into(), mime.into()]);
                }

                attachments.extend(["--add-attachment".into(), safe_path(&path)]);
            }

            // structural changes have no mkvpropedit form
            Change::Drop { .. }
            | Change::Add { .. }
            | Change::Reorder
            | Change::DropChapters
            | Change::Transform { .. }
            | Change::Extract { .. }
            | Change::ExtractAttachment { .. }
            | Change::ExtractRpu { .. }
            | Change::ExtractHdr10Plus { .. } => {}
        }
    }

    // an extra's edits ride on its add, which has no in-place form either
    for (track, ops) in tracks.into_iter().filter(|(t, _)| t.source == 0) {
        args.extend(["--edit".into(), selector(spec, &probes[0], track).into()]);
        args.extend(ops);
    }
    args.extend(attachments);

    args
}

/// The flag as `--set` names it
fn flag_property(flag: TrackFlag) -> &'static str {
    match flag {
        TrackFlag::Default => "flag-default",
        TrackFlag::Forced => "flag-forced",
        TrackFlag::HearingImpaired => "flag-hearing-impaired",
        TrackFlag::VisualImpaired => "flag-visual-impaired",
        TrackFlag::Commentary => "flag-commentary",
        TrackFlag::Original => "flag-original",
        TrackFlag::TextDescriptions => "flag-text-descriptions",
    }
}

/// `track:=UID` pins the exact track; positional `track:N` (1-based file
/// order) when the source carries no UIDs. A derived track is always
/// selected by its position among the output's tracks
fn selector(spec: &RemuxSpec, probe: &MediaInfo, track: TrackRef) -> String {
    // a derived track is in no probe, and the UID of its source track
    // would select that track
    if track.is_derived()
        && let Some(position) = spec.tracks.iter().position(|t| t.track_ref() == track)
    {
        return format!("track:{}", position + 1);
    }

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

/// `=UID` pins the exact attachment; the mkvmerge id when the probe
/// carries no UID in case of malformed MKV files
fn attachment_selector(probe: &MediaInfo, id: u64) -> String {
    let uid = probe
        .attachments
        .iter()
        .find(|a| a.id == id)
        .and_then(|a| a.uid);

    match uid {
        Some(uid) => format!("={uid}"),
        None => id.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use super::*;
    use crate::spec::{AttachmentSelection, Edit, TrackSelection};
    use crate::testing::{attachment, audio, info, plan_context, subtitle, video};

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

    /// The arguments editing the source of `spec`
    fn compile(spec: &RemuxSpec, context: &PlanContext) -> Vec<OsString> {
        args(spec, context, &spec.input)
    }

    fn strs(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn identity_emits_only_the_input() {
        let probe = sample();
        assert_eq!(
            strs(&compile(&spec(&probe), &plan_context(&probe))),
            ["in.mkv"]
        );
    }

    #[test]
    fn a_derived_track_is_selected_by_its_place_in_the_output() {
        let probe = sample();
        let derived = TrackRef::input(1).nth_derived(1);
        let mut s = spec(&probe);
        s.keep_derived(derived, from_ref(&probe)).unwrap();
        s.track_mut(derived).unwrap().name = Edit::Set("Compatibility".to_owned());

        // the third track of the output. The UID 71 would select its
        // source track
        assert_eq!(
            strs(&compile(&s, &plan_context(&probe))),
            ["in.mkv", "--edit", "track:3", "--set", "name=Compatibility"]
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
        assert_eq!(strs(&compile(&s, &plan_context(&probe))), ["in.mkv"]);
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
            strs(&compile(&s, &plan_context(&probe))),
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
            strs(&compile(&s, &plan_context(&probe))),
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
        let probe = sample();
        let mut s = spec(&probe);
        s.select_tracks(&[3, 0].map(TrackRef::input)).unwrap(); // drops both audios, reorders
        s.keep_chapters = false;
        assert_eq!(strs(&compile(&s, &plan_context(&probe))), ["in.mkv"]);

        // a borrowed track's edits have no in-place form either
        let context = PlanContext {
            sources: vec![sample(), info(vec![audio(0)])],
            ..PlanContext::default()
        };
        let mut s = spec(&context.sources[0]);
        s.extras.push("extra.mkv".into());
        let mut borrowed = TrackSelection::keeping_from(1, &context.sources[1].tracks[0]).unwrap();
        borrowed.forced = Some(true);
        s.tracks.push(borrowed);
        assert_eq!(strs(&compile(&s, &context)), ["in.mkv"]);
    }

    #[test]
    fn attachments_delete_by_uid_and_add_by_name() {
        let mut probe = sample();
        let mut cover = attachment(1);
        cover.uid = Some(9001);
        probe.attachments.extend([cover, attachment(2)]);
        let mut s = spec(&probe);
        s.tracks[2].forced = Some(true);
        s.attachments = vec![
            AttachmentSelection::Attach {
                path: "art/new.png".into(),
                name: Some("cover.png".to_owned()),
            },
            AttachmentSelection::Attach {
                path: "font.ttf".into(),
                name: None,
            },
        ]; // drops 1 (pinned by UID) and 2 (by id: the probe knows no UID)

        assert_eq!(
            strs(&compile(&s, &plan_context(&probe))),
            [
                "in.mkv",
                "--edit",
                "track:3",
                "--set",
                "flag-forced=1",
                "--delete-attachment",
                "=9001",
                "--delete-attachment",
                "2",
                "--attachment-name",
                "cover.png",
                "--attachment-mime-type",
                "image/png",
                "--add-attachment",
                "art/new.png",
                "--attachment-name",
                "font.ttf",
                "--add-attachment",
                "font.ttf",
            ]
        );
    }

    #[test]
    fn dangerous_path_prefixes_are_absolutized() {
        let probe = sample();
        let mut s = spec(&probe);
        s.input = "-weird.mkv".into();
        s.attachments.push(AttachmentSelection::Attach {
            path: "=cover.png".into(),
            name: None,
        });

        let args = compile(&s, &plan_context(&probe));
        for (arg, name) in [(&args[0], "-weird.mkv"), (&args[4], "=cover.png")] {
            let path = std::path::Path::new(arg);
            assert!(path.is_absolute() && path.ends_with(name), "got: {path:?}");
        }
    }
}
