use std::path::{Path, PathBuf};

use remuxkit_core::error::Error;
use remuxkit_core::job::{JobError, JobEvent, JobOutcome};
use remuxkit_core::probe;
use remuxkit_core::remux::{self, Edit, RemuxSpec, SpecError, TrackRef, Verification};
use remuxkit_core::tools::Tools;

fn tool_path(name: &str) -> PathBuf {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));

    if file.is_file() { file } else { name.into() }
}

/// `None` (skip the test) when the external tools cannot be launched
async fn available() -> Option<(Tools, PathBuf)> {
    let tools = Tools {
        ffprobe: tool_path("ffprobe"),
        mkvmerge: tool_path("mkvmerge"),
        mkvpropedit: tool_path("mkvpropedit"),
        mediainfo: tool_path("mediainfo"),
    };

    if tools.verify().await.is_err() {
        eprintln!("skipping e2e test: probe tools unavailable");
        return None;
    }

    let ffmpeg = tool_path("ffmpeg");
    let ffmpeg_ok = tokio::process::Command::new(&ffmpeg)
        .arg("-version")
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);

    if !ffmpeg_ok {
        eprintln!("skipping e2e test: ffmpeg unavailable");
        return None;
    }

    Some((tools, ffmpeg))
}

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("remuxkit-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    dir
}

/// Two seconds of test pattern with two audio tracks and a title
async fn synthesize(ffmpeg: &Path, dir: &Path) -> PathBuf {
    let input = dir.join("input.mkv");
    let status = tokio::process::Command::new(ffmpeg)
        .args(["-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=320x240:rate=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .args(["-f", "lavfi", "-i", "sine=frequency=880:duration=2"])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "ac3"])
        .args(["-metadata", "title=Synthetic Source"])
        .args(["-metadata:s:a:0", "language=eng"])
        .args(["-metadata:s:a:1", "language=ger"])
        .arg(&input)
        .status()
        .await
        .expect("ffmpeg launches");

    assert!(status.success(), "ffmpeg generates the synthetic input");
    input
}

#[tokio::test]
async fn remux_round_trips_through_verification() {
    let Some((tools, ffmpeg)) = available().await else {
        return;
    };
    let dir = test_dir("round-trip");
    let input = synthesize(&ffmpeg, &dir).await;
    let output = dir.join("out.mkv");

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    // drop the German audio, promote the English one, retitle everything
    spec.tracks.retain(|t| t.id != 2);
    spec.tracks[1].default = Some(true);
    spec.tracks[1].language = Some("en".to_owned());
    spec.tracks[1].name = Edit::Set("Main Audio".to_owned());
    spec.title = Edit::Set("@Round Trip".to_owned());

    let mut running = remux::run(&tools, &spec);
    let mut saw_progress = false;
    while let Some(event) = running.events.recv().await {
        if matches!(event, JobEvent::Progress(_)) {
            saw_progress = true;
        }
    }
    let report = running.wait().await.unwrap();

    assert!(saw_progress, "the --gui-mode protocol streamed progress");
    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));

    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }

    assert!(output.is_file(), "the output landed on its final path");
    assert!(
        !dir.join("out.mkv.remuxkit-tmp").exists(),
        "no temp file left behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn in_place_edit_round_trips_through_verification() {
    let Some((tools, ffmpeg)) = available().await else {
        return;
    };
    let dir = test_dir("in-place");
    let input = synthesize(&ffmpeg, &dir).await;

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all_to(&info, input.clone(), remux::Destination::InPlace);

    // retitle, promote the German audio, and re-tag the English one
    spec.title = Edit::Set("Edited In Place".to_owned());
    spec.make_default(TrackRef::input(2)).unwrap();
    spec.tracks[1].language = Some("de".to_owned());
    spec.tracks[1].name = Edit::Set("Was English".to_owned());

    let mut running = remux::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    let report = running.wait().await.unwrap();

    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));
    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }

    // the source itself carries the edits now; no other file appeared
    let edited = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(edited.container.title.as_deref(), Some("Edited In Place"));
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "an in-place job writes no new files"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn staging_named_input_is_rejected_and_untouched() {
    let Some((tools, ffmpeg)) = available().await else {
        return;
    };
    let dir = test_dir("staging-alias");
    let input = synthesize(&ffmpeg, &dir).await;
    let tmp_named = dir.join("out.mkv.remuxkit-tmp");
    std::fs::rename(&input, &tmp_named).unwrap();

    let info = probe::probe_with(&tools, &tmp_named).await.unwrap();
    let spec = RemuxSpec::keeping_all(&info, tmp_named.clone(), dir.join("out.mkv"));

    match remux::run(&tools, &spec).wait().await {
        Err(Error::InvalidSpec { errors }) => {
            assert!(
                errors.contains(&SpecError::InputIsStaging),
                "got: {errors:?}"
            );
        }
        Err(other) => panic!("expected InvalidSpec, got: {other:?}"),
        Ok(_) => panic!("a self-overwriting remux must not run"),
    }
    assert!(tmp_named.is_file(), "the input must be untouched");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn webm_output_enforces_webm_compliance() {
    let Some((tools, ffmpeg)) = available().await else {
        return;
    };
    let dir = test_dir("webm");
    let input = synthesize(&ffmpeg, &dir).await;

    // H.264/AC-3 are not WebM codecs: mkvmerge must refuse loudly instead
    // of a silently mislabeled matroska file landing on a .webm path
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let spec = RemuxSpec::keeping_all(&info, input.clone(), dir.join("out.webm"));

    let mut running = remux::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    match running.wait().await {
        Err(Error::Job(JobError::Failed { .. })) => {}
        other => panic!("expected a compliance failure, got: {other:?}"),
    }
    assert!(
        !dir.join("out.webm").exists() && !dir.join("out.webm.remuxkit-tmp").exists(),
        "nothing may be left behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stale_spec_is_rejected_at_remux_time() {
    let Some((tools, ffmpeg)) = available().await else {
        return;
    };
    let dir = test_dir("stale");
    let input = synthesize(&ffmpeg, &dir).await;

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), dir.join("out.mkv"));
    let uid = spec.tracks[1].uid.expect("matroska tracks carry UIDs");
    spec.tracks[1].uid = Some(uid ^ 1); // "the file changed since probing"

    match remux::run(&tools, &spec).wait().await {
        Err(Error::InvalidSpec { errors }) => {
            assert!(
                matches!(
                    errors[..],
                    [SpecError::UidMismatch {
                        track: TrackRef { id: 1, .. },
                        ..
                    }]
                ),
                "got: {errors:?}"
            );
        }
        Err(other) => panic!("expected InvalidSpec, got: {other:?}"),
        Ok(_) => panic!("a stale spec must not run a remux"),
    }
    assert!(
        !dir.join("out.mkv").exists() && !dir.join("out.mkv.remuxkit-tmp").exists(),
        "nothing may be written for a rejected spec"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
