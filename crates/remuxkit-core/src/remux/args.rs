use std::ffi::OsString;

use super::spec::{Edit, RemuxSpec, TrackFlag, TrackKind, TrackSelection};

/// Compile a [`RemuxSpec`] into the mkvmerge argument vector realizing it.
pub fn to_mkvmerge_args(spec: &RemuxSpec) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["--output".into(), safe_path(spec.target())];

    // mkvmerge normally infers WebM mode from the output extension, which
    // would break for the staging paths
    if wants_webm(spec.target()) {
        args.push("--webm".into());
    }

    match &spec.title {
        Edit::Keep => {}
        Edit::Set(title) => args.extend(["--title".into(), title.into()]),
        Edit::Clear => args.extend(["--title".into(), "".into()]),
    }

    let mut emitted: Vec<usize> = Vec::new();
    for (source_id, path) in spec.sources().enumerate() {
        let tracks: Vec<&TrackSelection> = spec
            .tracks
            .iter()
            .filter(|t| t.source == source_id)
            .collect();
        if source_id != 0 && tracks.is_empty() {
            continue;
        }

        file_args(&mut args, spec, source_id, &tracks, path);
        emitted.push(source_id);
    }

    let order: Vec<String> = spec
        .tracks
        .iter()
        .filter_map(|t| {
            let file = emitted.iter().position(|s| *s == t.source)?;
            Some(format!("{file}:{}", t.id))
        })
        .collect();
    if !order.is_empty() {
        args.extend(["--track-order".into(), order.join(",").into()]);
    }

    args
}

/// One file's block: its selected tracks by class
fn file_args(
    args: &mut Vec<OsString>,
    spec: &RemuxSpec,
    source: usize,
    tracks: &[&TrackSelection],
    path: &std::path::Path,
) {
    for (kind, keep_flag, none_flag) in [
        (TrackKind::Video, "--video-tracks", "--no-video"),
        (TrackKind::Audio, "--audio-tracks", "--no-audio"),
        (TrackKind::Subtitle, "--subtitle-tracks", "--no-subtitles"),
    ] {
        let ids: Vec<String> = tracks
            .iter()
            .filter(|t| t.kind == kind)
            .map(|t| t.id.to_string())
            .collect();

        if ids.is_empty() {
            args.push(none_flag.into());
        } else {
            args.extend([keep_flag.into(), ids.join(",").into()]);
        }
    }

    if source == 0 {
        if !spec.keep_chapters {
            args.push("--no-chapters".into());
        }
        // TODO this needs to support per ID selection
        if spec.kept_attachments().next().is_none() {
            args.push("--no-attachments".into());
        }
    } else {
        // we only care about extra's tracks and nothing else
        args.extend([
            "--no-chapters".into(),
            "--no-attachments".into(),
            "--no-global-tags".into(),
        ]);
    }

    for track in tracks {
        track_edit_args(args, track);
    }

    args.push(safe_path(path));
}

/// Whether `output` asks for a WebM file, seen through the staging path
fn wants_webm(output: &std::path::Path) -> bool {
    let name = output.as_os_str().to_string_lossy().to_ascii_lowercase();
    let name = name
        .strip_suffix(super::run::STAGING_SUFFIX)
        .unwrap_or(&name);

    name.ends_with(".webm")
}

/// mkvmerge gives file arguments starting with `+`, `=`, `@`, or `-`
/// special meaning (append, no-scan, options file, option)
pub(super) fn safe_path(path: &std::path::Path) -> OsString {
    let dangerous = path
        .as_os_str()
        .to_string_lossy()
        .starts_with(['+', '=', '@', '-']);

    if dangerous {
        std::path::absolute(path)
            .unwrap_or_else(|_| path.to_owned())
            .into_os_string()
    } else {
        path.as_os_str().to_owned()
    }
}

/// Per-track re-flagging, in mkvmerge's `TID:value` addressing
fn track_edit_args(args: &mut Vec<OsString>, t: &TrackSelection) {
    for flag in TrackFlag::ALL {
        if let Some(set) = t.flag(flag) {
            args.extend([
                flag.mkvmerge_option().into(),
                format!("{}:{}", t.id, u8::from(set)).into(),
            ]);
        }
    }

    if let Some(language) = &t.language {
        args.extend(["--language".into(), format!("{}:{language}", t.id).into()]);
    }

    match &t.name {
        Edit::Keep => {}
        Edit::Set(name) => args.extend(["--track-name".into(), format!("{}:{name}", t.id).into()]),
        Edit::Clear => args.extend(["--track-name".into(), format!("{}:", t.id).into()]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remux::spec::{AttachmentSelection, Destination};

    fn sel(id: u64, kind: TrackKind) -> TrackSelection {
        sel_from(0, id, kind)
    }

    /// Track `id` of extra `source`
    fn sel_from(source: usize, id: u64, kind: TrackKind) -> TrackSelection {
        TrackSelection {
            source,
            id,
            kind,
            uid: None,
            default: None,
            forced: None,
            hearing_impaired: None,
            visual_impaired: None,
            commentary: None,
            original: None,
            text_descriptions: None,
            language: None,
            name: Edit::Keep,
        }
    }

    fn spec(tracks: Vec<TrackSelection>) -> RemuxSpec {
        RemuxSpec {
            input: "in.mkv".into(),
            extras: Vec::new(),
            destination: Destination::new_file("out.mkv"),
            title: Edit::Keep,
            tracks,
            keep_chapters: true,
            // one kept attachment: the args stay flagless (an empty set
            // reads as drop-all)
            attachments: vec![AttachmentSelection::Keep(1)],
        }
    }

    fn strs(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn identity_args() {
        let s = spec(vec![
            sel(0, TrackKind::Video),
            sel(1, TrackKind::Audio),
            sel(2, TrackKind::Audio),
            sel(3, TrackKind::Subtitle),
        ]);

        assert_eq!(
            strs(&to_mkvmerge_args(&s)),
            [
                "--output",
                "out.mkv",
                "--video-tracks",
                "0",
                "--audio-tracks",
                "1,2",
                "--subtitle-tracks",
                "3",
                "in.mkv",
                "--track-order",
                "0:0,0:1,0:2,0:3",
            ]
        );
    }

    #[test]
    fn dropped_classes_are_dropped_explicitly() {
        let s = spec(vec![sel(1, TrackKind::Audio)]);
        assert_eq!(
            strs(&to_mkvmerge_args(&s)),
            [
                "--output",
                "out.mkv",
                "--no-video",
                "--audio-tracks",
                "1",
                "--no-subtitles",
                "in.mkv",
                "--track-order",
                "0:1",
            ]
        );
    }

    #[test]
    fn chapters_and_attachments_can_be_dropped() {
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.keep_chapters = false;
        s.attachments.clear();

        let args = to_mkvmerge_args(&s);
        let args = strs(&args);
        assert!(args.contains(&"--no-chapters"));
        assert!(args.contains(&"--no-attachments"));

        let s = spec(vec![sel(0, TrackKind::Video)]);
        assert!(
            !strs(&to_mkvmerge_args(&s)).contains(&"--no-attachments"),
            "a kept attachment holds the set"
        );
    }

    #[test]
    fn title_edits() {
        let keep = to_mkvmerge_args(&spec(vec![sel(0, TrackKind::Video)]));
        assert!(!strs(&keep).contains(&"--title"));

        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.title = Edit::Set("New Title".to_owned());
        let set = to_mkvmerge_args(&s);
        assert_eq!(strs(&set)[2..4], ["--title", "New Title"]);

        s.title = Edit::Clear;
        let clear = to_mkvmerge_args(&s);
        assert_eq!(strs(&clear)[2..4], ["--title", ""]);
    }

    #[test]
    fn per_track_edits() {
        let mut a = sel(1, TrackKind::Audio);
        a.default = Some(true);
        a.forced = Some(false);
        a.language = Some("en".to_owned());
        a.name = Edit::Set("TrueHD Atmos 7.1".to_owned());

        let mut b = sel(2, TrackKind::Audio);
        b.default = Some(false);
        b.commentary = Some(true);
        b.name = Edit::Clear;

        let s = spec(vec![a, b]);
        assert_eq!(
            strs(&to_mkvmerge_args(&s)),
            [
                "--output",
                "out.mkv",
                "--no-video",
                "--audio-tracks",
                "1,2",
                "--no-subtitles",
                "--default-track-flag",
                "1:1",
                "--forced-display-flag",
                "1:0",
                "--language",
                "1:en",
                "--track-name",
                "1:TrueHD Atmos 7.1",
                "--default-track-flag",
                "2:0",
                "--commentary-flag",
                "2:1",
                "--track-name",
                "2:",
                "in.mkv",
                "--track-order",
                "0:1,0:2",
            ]
        );
    }

    #[test]
    fn track_order_follows_vec_order() {
        let s = spec(vec![
            sel(2, TrackKind::Audio),
            sel(0, TrackKind::Video),
            sel(1, TrackKind::Audio),
        ]);

        let args = to_mkvmerge_args(&s);
        let args = strs(&args);
        let order = args.iter().position(|a| *a == "--track-order").unwrap();
        assert_eq!(args[order + 1], "0:2,0:0,0:1");
        // selection lists follow vec order too; only --track-order reorders
        let audio = args.iter().position(|a| *a == "--audio-tracks").unwrap();
        assert_eq!(args[audio + 1], "2,1");
    }

    #[test]
    fn an_extra_is_its_own_block() {
        let mut s = spec(vec![
            sel(0, TrackKind::Video),
            sel(1, TrackKind::Audio),
            sel_from(1, 0, TrackKind::Subtitle),
        ]);
        s.extras = vec!["subs.srt".into()];

        assert_eq!(
            strs(&to_mkvmerge_args(&s)),
            [
                "--output",
                "out.mkv",
                "--video-tracks",
                "0",
                "--audio-tracks",
                "1",
                "--no-subtitles",
                "in.mkv",
                "--no-video",
                "--no-audio",
                "--subtitle-tracks",
                "0",
                "--no-chapters",
                "--no-attachments",
                "--no-global-tags",
                "subs.srt",
                "--track-order",
                "0:0,0:1,1:0",
            ]
        );
    }

    #[test]
    fn an_extra_lends_only_its_selected_tracks() {
        // extra.mkv's audio 1, edited; its audio 0 stays. The input's
        // chapter and attachment choices are the input's alone
        let mut borrowed = sel_from(1, 1, TrackKind::Audio);
        borrowed.forced = Some(true);
        borrowed.language = Some("en".to_owned());
        let mut s = spec(vec![sel(0, TrackKind::Video), borrowed]);
        s.extras = vec!["extra.mkv".into()];
        s.keep_chapters = false;

        assert_eq!(
            strs(&to_mkvmerge_args(&s)),
            [
                "--output",
                "out.mkv",
                "--video-tracks",
                "0",
                "--no-audio",
                "--no-subtitles",
                "--no-chapters",
                "in.mkv",
                "--no-video",
                "--audio-tracks",
                "1",
                "--no-subtitles",
                "--no-chapters",
                "--no-attachments",
                "--no-global-tags",
                "--forced-display-flag",
                "1:1",
                "--language",
                "1:en",
                "extra.mkv",
                "--track-order",
                "0:0,1:1",
            ]
        );
    }

    #[test]
    fn unreferenced_extras_are_left_out() {
        // only b.srt is used, so it is mkvmerge's file 1; ahead of the
        // input in the vec, its track still follows on the command line
        let mut s = spec(vec![
            sel_from(2, 0, TrackKind::Subtitle),
            sel(0, TrackKind::Video),
        ]);
        s.extras = vec!["a.srt".into(), "b.srt".into()];

        let args = to_mkvmerge_args(&s);
        let args = strs(&args);
        let files: Vec<&str> = args
            .iter()
            .copied()
            .filter(|a| a.ends_with(".mkv") || a.ends_with(".srt"))
            .collect();
        assert_eq!(files, ["out.mkv", "in.mkv", "b.srt"]);
        let order = args.iter().position(|a| *a == "--track-order").unwrap();
        assert_eq!(args[order + 1], "1:0,0:0");
    }

    #[test]
    fn webm_outputs_request_webm_mode() {
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.destination = Destination::new_file("out.webm");
        assert!(strs(&to_mkvmerge_args(&s)).contains(&"--webm"));

        // the staging suffix must not hide the real extension
        s.destination = Destination::new_file("out.WebM.remuxkit-tmp");
        assert!(strs(&to_mkvmerge_args(&s)).contains(&"--webm"));

        s.destination = Destination::new_file("out.mkv");
        assert!(!strs(&to_mkvmerge_args(&s)).contains(&"--webm"));
    }

    #[test]
    fn dangerous_path_prefixes_are_absolutized() {
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.input = "+append.mkv".into();
        s.destination = Destination::new_file("=out.mkv");

        let args = to_mkvmerge_args(&s);
        let output = std::path::Path::new(&args[1]);
        assert!(
            output.is_absolute() && output.ends_with("=out.mkv"),
            "got: {output:?}"
        );

        let input = args
            .iter()
            .map(std::path::Path::new)
            .find(|p| p.ends_with("+append.mkv"))
            .expect("input arg present");
        assert!(input.is_absolute(), "got: {input:?}");

        // plain names stay as given (portable snapshots, no cwd baked in)
        let plain = spec(vec![sel(0, TrackKind::Video)]);
        assert_eq!(to_mkvmerge_args(&plain)[1], "out.mkv");
    }

    #[test]
    fn empty_spec_stays_total() {
        // validation forbids this; the compiler must still not emit a
        // dangling --track-order
        let args = to_mkvmerge_args(&spec(Vec::new()));
        assert_eq!(
            strs(&args),
            [
                "--output",
                "out.mkv",
                "--no-video",
                "--no-audio",
                "--no-subtitles",
                "in.mkv",
            ]
        );

        // a source without a path is validation's catch too; its tracks
        // have no file to ride on
        let s = spec(vec![
            sel(0, TrackKind::Video),
            sel_from(3, 0, TrackKind::Audio),
        ]);
        let args = to_mkvmerge_args(&s);
        assert_eq!(
            strs(&args),
            [
                "--output",
                "out.mkv",
                "--video-tracks",
                "0",
                "--no-audio",
                "--no-subtitles",
                "in.mkv",
                "--track-order",
                "0:0",
            ]
        );
    }
}
