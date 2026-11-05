mod inputs;
#[cfg(test)]
mod inputs_tests;
mod timestamps;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(crate) use inputs::{font_media_type, listed_attachments, mp4_cover_name, reads};
pub(crate) use timestamps::{
    nearest_millis, nearest_signed, nearest_signed_millis, write_timestamps,
};

use super::mkvtoolnix;
use super::{Job, command};
use crate::cover::cover_mime;
use crate::error::Error;
use crate::ops::STAGING_SUFFIX;
use crate::probe::{
    ContainerInfo, HeaderElement, HeaderValue, MediaInfo, ProjectionPose, TrackHeader, TrackKind,
};
use crate::spec::{Edit, Intents, RemuxSpec, TrackFlag, TrackRef, TrackSelection};
use crate::tools::Tools;

/// Spawn mkvmerge with `args` as a streaming job. Must be called from
/// within a tokio runtime
pub(crate) fn spawn(tools: &Tools, args: &[OsString]) -> Result<Job, Error> {
    mkvtoolnix::spawn(command(&tools.mkvmerge), "mkvmerge", args)
}

/// Compile a [`RemuxSpec`] into the mkvmerge argument vector realizing
/// it. `probes` holds one probe per source, the input's first; only the
/// input's attachment set is consulted. `scratch_matroska` names the
/// scratch Matroska files of the job: ffmpeg's encodes, and the copies of a
/// carry or a pass. `moved_ms` holds the milliseconds added to every time of
/// a track, by the track's ref. `timestamps` holds the file a stream's frame
/// times are read from, by the stream's source id. `disabled` holds the
/// tracks written disabled
pub fn args(
    spec: &RemuxSpec,
    probes: &[MediaInfo],
    scratch_matroska: &[usize],
    moved_ms: &[(TrackRef, i64)],
    timestamps: &[(usize, PathBuf)],
    disabled: &[TrackRef],
) -> Vec<OsString> {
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

    for (path, name) in spec.attached_files() {
        if let Some(name) = name {
            args.extend(["--attachment-name".into(), name.into()]);
            if let Some(mime) = cover_mime(name) {
                args.extend(["--attachment-mime-type".into(), mime.into()]);
            }
        }

        args.extend(["--attach-file".into(), safe_path(path)]);
    }

    let mut emitted: Vec<usize> = Vec::new();
    for (source_id, path) in spec.sources().enumerate() {
        let tracks: Vec<&TrackSelection> = spec
            .tracks
            .iter()
            .filter(|t| t.source == source_id)
            .collect();

        // the input carries the chapters and attachments even without
        // tracks; a bare stream left without its track has nothing else
        let bare = probes
            .get(source_id)
            .is_some_and(|p| p.container.is_bare_stream());
        if tracks.is_empty() && (source_id != 0 || bare) {
            continue;
        }

        file_args(
            &mut args,
            spec,
            source_id,
            &tracks,
            &probes[0],
            probes.get(source_id),
            moved_ms,
            disabled,
            scratch_matroska.contains(&source_id),
        );
        // ffmpeg tags each track it writes with its encoder's name. A pass's
        // copy holds its source track's tags. They go, as from a bare stream
        // of the track, which carries none
        if scratch_matroska.contains(&source_id) {
            args.push("--no-track-tags".into());
        }

        let timed = timestamps.iter().find(|(source, _)| *source == source_id);
        if let Some((_, file)) = timed {
            args.extend(timestamps_of_track_0(file));
        }

        args.push(safe_path(path));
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

/// The arguments that mux the bare stream `stream` into the Matroska file
/// `output`. Its frames take their times from the timestamps file
/// `timestamps`
pub(crate) fn timed_stream_args(stream: &Path, timestamps: &Path, output: &Path) -> Vec<OsString> {
    let mut args = vec!["--output".into(), safe_path(output)];
    args.extend(timestamps_of_track_0(timestamps));
    args.push(safe_path(stream));

    args
}

/// The arguments that mux the IVF file `ivf` into the Matroska file
/// `output`. mkvmerge numbers the AV1 frames of IVF at one rate, and leaves
/// out the times the file gives them. That rate is `frame_rate`, the rate
/// those times lie on. The track's DefaultDuration takes it
pub(crate) fn ivf_args(ivf: &Path, frame_rate: Option<(u32, u32)>, output: &Path) -> Vec<OsString> {
    let mut args = vec!["--output".into(), safe_path(output)];
    if let Some((num, den)) = frame_rate {
        args.extend([
            "--default-duration".into(),
            format!("0:{num}/{den}p").into(),
        ]);
    }
    args.push(safe_path(ivf));

    args
}

/// The option that reads the times of a stream's frames from the
/// timestamps file `file`. The stream is its file's only track, numbered 0
fn timestamps_of_track_0(file: &Path) -> [OsString; 2] {
    let mut times_of_track_0 = OsString::from("0:");
    times_of_track_0.push(file);

    ["--timestamps".into(), times_of_track_0]
}

/// One file's block ahead of its path: its selected tracks by class.
/// `moved_ms` holds what is added to every time of a track, by the track's
/// ref. `disabled` holds the tracks written disabled. `scratch_matroska`
/// says whether the file is a scratch Matroska file: an encode ffmpeg
/// wrote, or the copy of a carry or a pass
#[expect(
    clippy::too_many_arguments,
    reason = "one caller hands over all a file has"
)]
fn file_args(
    args: &mut Vec<OsString>,
    spec: &RemuxSpec,
    source: usize,
    tracks: &[&TrackSelection],
    input: &MediaInfo,
    own: Option<&MediaInfo>,
    moved_ms: &[(TrackRef, i64)],
    disabled: &[TrackRef],
    scratch_matroska: bool,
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
        attachment_args(args, spec, input);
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
        if disabled.contains(&track.track_ref()) {
            args.extend([
                "--track-enabled-flag".into(),
                format!("{}:0", track.id).into(),
            ]);
        }
        let moved = moved_ms
            .iter()
            .find(|(moved, _)| *moved == track.track_ref());
        sync_args(args, spec, track, moved.map_or(0, |(_, ms)| *ms));
    }

    // a bare stream declares nothing about itself, so what its probe
    // knows of the header goes on the command line. ffmpeg's entry for
    // an encode holds only what the stream declares, so the source
    // track's header values go on the command line too. A pass's copy
    // holds them too, and they go on the command line equal to its entry's.
    // An MP4 track's pose comes from its `tkhd`, which no scratch file holds.
    // So does its display size, which a bare stream does not hold
    if let Some(probe) = own.filter(|p| p.container.is_bare_stream() || scratch_matroska) {
        for track in tracks.iter().filter(|t| t.kind == TrackKind::Video) {
            let video = probe.video(track.id);
            if let Some(header) = video.and_then(|v| v.header.as_ref()) {
                header_args(args, track.id, header);
            }

            if let Some(pose) = video.and_then(|v| v.pose) {
                pose_args(args, track.id, pose);
            }

            if let Some((width, height)) = video.and_then(|v| v.display_size) {
                let size = format!("{}:{width}x{height}", track.id);
                args.extend(["--display-dimensions".into(), size.into()]);
            }
        }
    }
}

/// A track's projection pose, as mkvmerge writes an MP4 track's: the yaw
/// and the roll both, once either turns the picture (`r_qtmp4.cpp:1732-1738`)
fn pose_args(args: &mut Vec<OsString>, id: u64, pose: ProjectionPose) {
    for (option, degrees) in [("yaw", pose.yaw), ("roll", pose.roll)] {
        args.extend([
            format!("--projection-pose-{option}").into(),
            format!("{id}:{degrees}").into(),
        ]);
    }
}

/// A track's frame rate and colour elements
fn header_args(args: &mut Vec<OsString>, id: u64, h: &TrackHeader) {
    for (option, value) in header_elements(h) {
        args.extend([format!("--{option}").into(), format!("{id}:{value}").into()]);
    }
}

/// Each element the header has, as mkvmerge's option name and the value
/// the option takes
pub(crate) fn header_elements(h: &TrackHeader) -> Vec<(&'static str, String)> {
    let option = |element| match element {
        HeaderElement::DefaultDuration => "default-duration",
        HeaderElement::ColourPrimaries => "colour-primaries",
        HeaderElement::ColourTransferCharacteristics => "colour-transfer-characteristics",
        HeaderElement::ColourMatrixCoefficients => "colour-matrix-coefficients",
        HeaderElement::ColourRange => "colour-range",
        HeaderElement::MaxContentLight => "max-content-light",
        HeaderElement::MaxFrameLight => "max-frame-light",
        HeaderElement::MinLuminance => "min-luminance",
        HeaderElement::MaxLuminance => "max-luminance",
        HeaderElement::ChromaSiting => "chroma-siting",
        HeaderElement::ChromaticityCoordinates => "chromaticity-coordinates",
        HeaderElement::WhiteColourCoordinates => "white-colour-coordinates",
    };
    let value = |element, value: HeaderValue| match element {
        HeaderElement::DefaultDuration => format!("{value}ns"),
        _ => value.to_string(),
    };

    (h.elements().into_iter())
        .map(|(element, v)| (option(element), value(element, v)))
        .collect()
}

/// The input's attachment selection. None kept drops them all, whatever
/// the probe saw. The probe's whole set is mkvmerge's own default. A
/// subset selects by id
fn attachment_args(args: &mut Vec<OsString>, spec: &RemuxSpec, input: &MediaInfo) {
    let kept: Vec<u64> = spec.kept_attachments().collect();
    let whole_set = kept.len() == input.attachments.len()
        && input.attachments.iter().all(|a| kept.contains(&a.id));

    if kept.is_empty() {
        args.push("--no-attachments".into());
    } else if !whole_set {
        let ids = kept
            .iter()
            .map(|&id| attachment_id(&input.container, id).to_string());
        let ids: Vec<String> = ids.collect();
        args.extend(["--attachments".into(), ids.join(",").into()]);
    }
}

/// mkvmerge's id of attachment `id` of a file of `container`. mkvmerge
/// counts an MP4 file's covers from 0, where the probe counts from 1
fn attachment_id(container: &ContainerInfo, id: u64) -> u64 {
    match container.is_mp4() {
        true => id.saturating_sub(1),
        false => id,
    }
}

/// Whether `output` asks for a WebM file, seen through the staging path
pub(crate) fn wants_webm(output: &std::path::Path) -> bool {
    let name = output.as_os_str().to_string_lossy().to_ascii_lowercase();
    let name = name.strip_suffix(STAGING_SUFFIX).unwrap_or(&name);

    name.ends_with(".webm")
}

/// mkvmerge gives file arguments starting with `+`, `=`, `@`, or `-`
/// special meaning (append, no-scan, options file, option)
pub(crate) fn safe_path(path: &Path) -> OsString {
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

/// The option setting a flag, in `TID:value` addressing
fn flag_option(flag: TrackFlag) -> &'static str {
    match flag {
        TrackFlag::Default => "--default-track-flag",
        TrackFlag::Forced => "--forced-display-flag",
        TrackFlag::HearingImpaired => "--hearing-impaired-flag",
        TrackFlag::VisualImpaired => "--visual-impaired-flag",
        TrackFlag::Commentary => "--commentary-flag",
        TrackFlag::Original => "--original-flag",
        TrackFlag::TextDescriptions => "--text-descriptions-flag",
    }
}

/// The track's timestamp correction, as `--sync TID:d[,o/p]`: mkvmerge
/// multiplies by `o/p`, then adds `d` milliseconds. `moved_ms` is added to
/// `d`
fn sync_args(args: &mut Vec<OsString>, spec: &RemuxSpec, t: &TrackSelection, moved_ms: i64) {
    let sync = spec.transform(t.track_ref()).and_then(Intents::sync);
    if sync.is_none() && moved_ms == 0 {
        return;
    }

    let shift_ms = sync.as_ref().map_or(0, |sync| sync.shift_ms) + moved_ms;
    let mut value = format!("{}:{shift_ms}", t.id);
    if let Some(stretch) = sync.and_then(|sync| sync.stretch) {
        value.push_str(&format!(",{stretch}"));
    }
    args.extend(["--sync".into(), value.into()]);
}

/// Per-track re-flagging, in mkvmerge's `TID:value` addressing
fn track_edit_args(args: &mut Vec<OsString>, t: &TrackSelection) {
    for flag in TrackFlag::ALL {
        if let Some(set) = t.flag(flag) {
            args.extend([
                flag_option(flag).into(),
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
    use crate::spec::{
        AttachmentSelection, Destination, SubtitleIntents, TrackRef, TrackSync, TrackTransform,
    };
    use crate::testing::{attachment, info};
    use std::slice::from_ref;

    /// The input's probe: no tracks to consult, one attachment (id 1),
    /// matching the spec helper's `Keep(1)`
    fn probe() -> MediaInfo {
        let mut p = info(Vec::new());
        p.attachments.push(attachment(1));
        p
    }

    fn sel(id: u64, kind: TrackKind) -> TrackSelection {
        sel_from(0, id, kind)
    }

    /// Track `id` of extra `source`
    fn sel_from(source: usize, id: u64, kind: TrackKind) -> TrackSelection {
        TrackSelection {
            source,
            id,
            derived: 0,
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
            overwrite: false,
            replace: Vec::new(),
            title: Edit::Keep,
            tracks,
            keep_chapters: true,
            // the probe's whole set: the args stay flagless
            attachments: vec![AttachmentSelection::Keep(1)],
            extracts: Vec::new(),
            transforms: Vec::new(),
        }
    }

    fn strs(args: &[OsString]) -> Vec<&str> {
        args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    /// The arguments of a job that encodes nothing
    fn compile(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<OsString> {
        args(spec, probes, &[], &[], &[], &[])
    }

    #[tokio::test]
    async fn spawn_failure_is_reported() {
        let tools = Tools {
            mkvmerge: "definitely-not-a-real-mkvmerge".into(),
            ..Default::default()
        };

        match spawn(&tools, &[]) {
            Err(Error::JobSpawn { tool, .. }) => assert_eq!(tool, "mkvmerge"),
            Ok(_) => panic!("expected JobSpawn error, got a running job"),
            Err(other) => panic!("expected JobSpawn, got: {other:?}"),
        }
    }

    #[test]
    fn a_bare_stream_is_muxed_with_its_times() {
        let args = timed_stream_args(
            Path::new("baked.hevc"),
            Path::new("times.txt"),
            Path::new("baked.mkv"),
        );
        assert_eq!(
            strs(&args),
            [
                "--output",
                "baked.mkv",
                "--timestamps",
                "0:times.txt",
                "baked.hevc"
            ]
        );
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
            strs(&compile(&s, from_ref(&probe()))),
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
            strs(&compile(&s, from_ref(&probe()))),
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

        let args = compile(&s, from_ref(&probe()));
        let args = strs(&args);
        assert!(args.contains(&"--no-chapters"));
        assert!(args.contains(&"--no-attachments"));

        let s = spec(vec![sel(0, TrackKind::Video)]);
        assert!(
            !strs(&compile(&s, from_ref(&probe()))).contains(&"--no-attachments"),
            "a kept attachment holds the set"
        );
    }

    #[test]
    fn attachment_subsets_select_by_id() {
        // the probe carries 1, 2, 3; the spec keeps 1 and 3
        let mut p = probe();
        p.attachments.extend([attachment(2), attachment(3)]);
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.attachments = [1, 3].map(AttachmentSelection::Keep).to_vec();

        let args = compile(&s, from_ref(&p));
        let args = strs(&args);
        let at = args.iter().position(|a| *a == "--attachments").unwrap();
        assert_eq!(args[at + 1], "1,3");

        // the whole set is mkvmerge's own default: no flag at all
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.attachments = [1, 2, 3].map(AttachmentSelection::Keep).to_vec();
        let args = compile(&s, from_ref(&p));
        let args = strs(&args);
        assert!(!args.contains(&"--attachments"));
        assert!(!args.contains(&"--no-attachments"));

        // mkvmerge counts an MP4 file's covers from 0
        p.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.attachments = [1, 3].map(AttachmentSelection::Keep).to_vec();
        let args = compile(&s, from_ref(&p));
        let args = strs(&args);
        let at = args.iter().position(|a| *a == "--attachments").unwrap();
        assert_eq!(args[at + 1], "0,2");
    }

    #[test]
    fn attached_files_ride_the_output_section() {
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.attachments.extend([
            AttachmentSelection::Attach {
                path: "new-cover.png".into(),
                name: Some("cover.png".to_owned()),
            },
            AttachmentSelection::Attach {
                path: "extra/font.ttf".into(),
                name: None,
            },
        ]);

        assert_eq!(
            strs(&compile(&s, from_ref(&probe()))),
            [
                "--output",
                "out.mkv",
                "--attachment-name",
                "cover.png",
                "--attachment-mime-type",
                "image/png",
                "--attach-file",
                "new-cover.png",
                "--attach-file",
                "extra/font.ttf",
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

    #[test]
    fn title_edits() {
        let keep = compile(&spec(vec![sel(0, TrackKind::Video)]), from_ref(&probe()));
        assert!(!strs(&keep).contains(&"--title"));

        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.title = Edit::Set("New Title".to_owned());
        let set = compile(&s, from_ref(&probe()));
        assert_eq!(strs(&set)[2..4], ["--title", "New Title"]);

        s.title = Edit::Clear;
        let clear = compile(&s, from_ref(&probe()));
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
            strs(&compile(&s, from_ref(&probe()))),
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

        let args = compile(&s, from_ref(&probe()));
        let args = strs(&args);
        let order = args.iter().position(|a| *a == "--track-order").unwrap();
        assert_eq!(args[order + 1], "0:2,0:0,0:1");
        // selection lists follow vec order too; only --track-order reorders
        let audio = args.iter().position(|a| *a == "--audio-tracks").unwrap();
        assert_eq!(args[audio + 1], "2,1");
    }

    fn synced(track: TrackRef, shift_ms: i64, stretch: Option<&str>) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Subtitle(SubtitleIntents {
                sync: Some(TrackSync {
                    shift_ms,
                    stretch: stretch.map(|r| r.parse().unwrap()),
                }),
            }),
        }
    }

    #[test]
    fn a_sync_rides_its_track_in_its_own_files_block() {
        // the input's audio and subtitle shifted; the extra's subtitle
        // stretched and shifted, addressed by its id in the extra
        let mut s = spec(vec![
            sel(0, TrackKind::Video),
            sel(1, TrackKind::Audio),
            sel(2, TrackKind::Subtitle),
            sel_from(1, 0, TrackKind::Subtitle),
        ]);
        s.extras = vec!["subs.srt".into()];
        s.transforms = vec![
            TrackTransform {
                track: TrackRef::input(1),
                intents: Intents::of(TrackKind::Audio).with_sync(Some(TrackSync {
                    shift_ms: -80,
                    stretch: None,
                })),
            },
            synced(TrackRef::input(2), 250, None),
            synced(TrackRef::new(1, 0), -1500, Some("25/23.976")),
        ];

        assert_eq!(
            strs(&compile(&s, from_ref(&probe()))),
            [
                "--output",
                "out.mkv",
                "--video-tracks",
                "0",
                "--audio-tracks",
                "1",
                "--subtitle-tracks",
                "2",
                "--sync",
                "1:-80",
                "--sync",
                "2:250",
                "in.mkv",
                "--no-video",
                "--no-audio",
                "--subtitle-tracks",
                "0",
                "--no-chapters",
                "--no-attachments",
                "--no-global-tags",
                "--sync",
                "0:-1500,25000/23976",
                "subs.srt",
                "--track-order",
                "0:0,0:1,0:2,1:0",
            ]
        );
    }

    #[test]
    fn only_a_kept_track_is_synced() {
        // the subtitle is left out, so nothing carries its sync; validate
        // reports it, and the command line stays as it would be
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.transforms = vec![synced(TrackRef::input(2), 250, Some("25/24"))];
        assert!(!strs(&compile(&s, from_ref(&probe()))).contains(&"--sync"));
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
            strs(&compile(&s, from_ref(&probe()))),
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
            strs(&compile(&s, from_ref(&probe()))),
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
    fn a_file_ffmpeg_wrote_loses_its_track_tags() {
        let mut s = spec(vec![
            sel(0, TrackKind::Video),
            sel_from(1, 0, TrackKind::Audio),
        ]);
        s.extras = vec!["scratch.mka".into()];

        let scratch = args(&s, from_ref(&probe()), &[1], &[], &[], &[]);
        let block = [
            "--no-chapters",
            "--no-attachments",
            "--no-global-tags",
            "--no-track-tags",
            "scratch.mka",
        ];
        assert!(strs(&scratch).windows(5).any(|w| w == block));
        assert!(!strs(&compile(&s, from_ref(&probe()))).contains(&"--no-track-tags"));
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

        let args = compile(&s, from_ref(&probe()));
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
    fn a_bare_input_left_without_tracks_is_left_out() {
        // lowering moved the only track to its converted stream
        for (format, input) in [("hevc", "in.hevc"), ("ivf", "in.ivf")] {
            let mut bare = info(Vec::new());
            bare.container.format = Some(format.to_owned());
            let mut s = spec(vec![sel_from(1, 0, TrackKind::Video)]);
            s.input = input.into();
            s.extras = vec!["conv.mkv".into()];
            s.attachments = Vec::new();

            let args = compile(&s, from_ref(&bare));
            let args = strs(&args);
            assert!(!args.contains(&input), "got: {args:?}");
            let order = args.iter().position(|a| *a == "--track-order").unwrap();
            assert_eq!(args[order + 1], "0:0");
        }
    }

    #[test]
    fn webm_outputs_request_webm_mode() {
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.destination = Destination::new_file("out.webm");
        assert!(strs(&compile(&s, from_ref(&probe()))).contains(&"--webm"));

        // the staging suffix must not hide the real extension
        s.destination = Destination::new_file("out.WebM.remuxkit-tmp");
        assert!(strs(&compile(&s, from_ref(&probe()))).contains(&"--webm"));

        s.destination = Destination::new_file("out.mkv");
        assert!(!strs(&compile(&s, from_ref(&probe()))).contains(&"--webm"));
    }

    #[test]
    fn dangerous_path_prefixes_are_absolutized() {
        let mut s = spec(vec![sel(0, TrackKind::Video)]);
        s.input = "+append.mkv".into();
        s.destination = Destination::new_file("=out.mkv");

        let args = compile(&s, from_ref(&probe()));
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
        assert_eq!(compile(&plain, from_ref(&probe()))[1], "out.mkv");
    }

    #[test]
    fn empty_spec_stays_total() {
        // validation forbids this; the compiler must still not emit a
        // dangling --track-order
        let args = compile(&spec(Vec::new()), from_ref(&probe()));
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
        let args = compile(&s, from_ref(&probe()));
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
