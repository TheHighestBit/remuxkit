//! A bulk edit from the files on the disk to the outputs: the files are
//! probed, edited together, remuxed by their real jobs, and read back

use std::path::{Path, PathBuf};
use std::sync::Arc;

use remuxkit_core::job;
use remuxkit_core::probe::{self, MediaInfo, TrackKind};
use remuxkit_core::testing::{ffmpeg, ffmpeg_to_file, ffprobe, run_tool};
use remuxkit_core::tools::Tools;

use super::seasons::{press, session, will_change};
use super::{App, JobUpdate, Message};
use crate::bulk::{self, Group, RowEdit};
use crate::files::{FileId, JobState};

/// What the sound of a language is, so that a track can be told by what it
/// plays and not only by its tag
const SOUNDS: [(&str, &str); 2] = [("eng", "440"), ("ger", "880")];

/// A second of picture and sound in a file whose tracks come in this order:
/// `v` for the video, or the language of an audio track
fn episode(dir: &Path, name: &str, order: &[&str]) -> PathBuf {
    let tones = SOUNDS.map(|(_, hertz)| format!("sine=frequency={hertz}:duration=1"));
    let mut args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=duration=1:size=320x240:rate=25",
    ]
    .to_vec();
    for tone in &tones {
        args.extend(["-f", "lavfi", "-i", tone]);
    }
    let mut tags = Vec::new();
    for (at, track) in order.iter().enumerate() {
        match SOUNDS.iter().position(|(language, _)| language == track) {
            Some(sound) => {
                args.extend(["-map", ["1:a", "2:a"][sound]]);
                tags.push([format!("-metadata:s:{at}"), format!("language={track}")]);
            }
            None => args.extend(["-map", "0:v"]),
        }
    }
    args.extend(["-c:v", "libx265", "-preset", "ultrafast"]);
    args.extend(["-x265-params", "log-level=error", "-c:a", "ac3"]);
    args.extend(tags.iter().flatten().map(String::as_str));

    ffmpeg_to_file(dir, name, &args)
}

/// The hash of what the audio that `track` names in `file` holds
fn heard(file: &Path, track: &str) -> String {
    let file = file.to_string_lossy();
    let args = ["-v", "error", "-i", &file, "-map", track, "-c", "copy"];
    let (hash, _) = run_tool(&ffmpeg(), &[&args[..], &["-f", "hash", "-"]].concat());

    hash
}

/// The language and the name of each track of a kind
fn named(info: &MediaInfo, kind: TrackKind) -> Vec<(Option<&str>, Option<&str>)> {
    let tracks = info
        .tracks
        .iter()
        .filter(|track| track.kind() == Some(kind));

    tracks
        .filter_map(probe::Track::common)
        .map(|common| (common.language.as_deref(), common.title.as_deref()))
        .collect()
}

/// Does the job of `file`, which the queue has come to, and hands the app
/// what came of it
async fn run(app: &mut App, tools: &Tools, file: FileId) {
    let job = &app.files.get(file).unwrap().job;
    assert!(matches!(job, Some(JobState::Running { .. })));
    let spec = session(app, file).edits().spec.clone();
    let done = job::run(tools, &spec).wait().await;
    let update = match done {
        Ok(report) => JobUpdate::Finished(Arc::new(report)),
        Err(error) => panic!("the job runs: {error}"),
    };
    let _ = app.update(Message::Job(file, update));
}

#[tokio::test]
async fn a_season_with_its_tracks_in_other_places_comes_out_alike() {
    let dir = tempfile::tempdir().unwrap();
    let orders: [&[&str]; 3] = [
        &["v", "eng", "ger"],
        &["v", "ger", "eng"],
        &["ger", "v", "eng"],
    ];
    let tools = Tools {
        ffprobe: ffprobe(),
        ffmpeg: ffmpeg(),
        ..Tools::default()
    };
    let mut app = App::new(tools.clone());
    let mut ids = Vec::new();
    for (at, order) in orders.iter().enumerate() {
        let path = episode(dir.path(), &format!("E0{at}.mkv"), order);
        let info = probe::probe_with(&tools, &path).await.unwrap();
        let (id, _) = app.files.open(path);
        let _ = app.update(Message::Probed(id, Ok(info)));
        ids.push(id);
    }
    let _ = app.update(Message::SelectAll);

    // both are pressed on the first file's tracks
    press(&mut app, ids[0], 2, RowEdit::Keep(false));
    press(&mut app, ids[0], 1, RowEdit::Name("English".to_owned()));
    assert_eq!(will_change(&app), ids);
    let _ = app.update(Message::Bulk(bulk::Message::Apply));
    for id in &ids {
        run(&mut app, &tools, *id).await;
    }

    let english = heard(&dir.path().join("E00.mkv"), "0:a:0");
    assert_ne!(english, heard(&dir.path().join("E00.mkv"), "0:a:1"));
    for (id, order) in ids.iter().zip(orders) {
        let output = session(&app, *id).edits().spec.target().to_owned();
        let info = probe::probe_with(&tools, &output).await.unwrap();
        assert_eq!(info.tracks.len(), 2, "{order:?}");
        let audio = named(&info, TrackKind::Audio);
        assert_eq!(audio, [(Some("eng"), Some("English"))], "{order:?}");
        assert_eq!(heard(&output, "0:a"), english, "{order:?}");
    }
    for placed in bulk::place_all(&app.selected_files(), &app.files) {
        assert_eq!((placed.group, placed.reasons), (Group::Done, Vec::new()));
    }
}
