use std::fs::File;
use std::path::Path;
use std::time::Duration;

use muxkit::MatroskaFile;

use super::tests::{run_clean, whole_job_tools};
use crate::opus_packet::opus_packet_samples;
use crate::probe;
use crate::spec::{AudioIntents, Intents, RemuxSpec, TrackRef, TrackSync, TrackTransform};
use crate::testing::{ffmpeg_to_file, run_mkvmerge};

/// Each frame of the Opus track of `file`, the only track of a Matroska
/// file, with its time. A frame of a lace that states no length lies
/// after the frames ahead of it by the length their TOC bytes state
fn opus_frames(file: &Path) -> Vec<(Duration, Vec<u8>)> {
    let mut read = MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let mut frames = Vec::new();
    while let Some((_, packet)) = read.next_packet().unwrap() {
        let mut time = packet.time;
        for frame in packet.frames.iter() {
            frames.push((time, frame.to_vec()));
            let samples = opus_packet_samples(frame).unwrap();
            time += Duration::from_nanos(u64::from(samples) * 1_000_000_000 / 48_000);
        }
    }

    frames
}

/// Runs with MKVToolNix in tools/. mkvmerge laces an Opus track, and
/// states no length of a lace. A sync that puts the first frames of a
/// lace before 0 keeps those of its frames that land at 0 or later. The
/// muxer keeps the frames mkvmerge keeps of the same sync, at its times,
/// at each of four shifts
#[tokio::test]
async fn a_synced_opus_lace_keeps_the_frames_mkvmerge_keeps() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let tone = [
        "-f",
        "lavfi",
        "-i",
        "sine=duration=3",
        "-c:a",
        "libopus",
        "-b:a",
        "64k",
    ];
    let tone = ffmpeg_to_file(dir.path(), "tone.mka", &tone);
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let laced = dir.path().join("laced.mka");
    run_mkvmerge(&tools.mkvmerge, &["-q", "-o", &text(&laced), &text(&tone)]);
    let probe = probe::probe_with(&tools, &laced).await.unwrap();
    let whole = opus_frames(&laced);
    let mut reader = MatroskaFile::open(File::open(&laced).unwrap()).unwrap();
    let first = reader.next_packet().unwrap().unwrap().1;
    assert!(first.frames.count() > 1, "mkvmerge laces Opus");
    assert_eq!(first.duration, None, "the lace states no length");

    for shift_ms in [-100, -200, -500, -1000] {
        let model = dir.path().join(format!("mkvmerge{shift_ms}.mka"));
        let sync = format!("0:{shift_ms}");
        let args = ["-q", "-o", &text(&model), "--sync", &sync, &text(&laced)];
        run_mkvmerge(&tools.mkvmerge, &args);
        let output = dir.path().join(format!("out{shift_ms}.mka"));
        let mut spec = RemuxSpec::keeping_all(&probe, &laced, &output);
        spec.transforms = vec![TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Audio(AudioIntents {
                sync: Some(TrackSync {
                    shift_ms,
                    stretch: None,
                }),
                encode: None,
            }),
        }];
        run_clean(&tools, &spec).await;

        let (kept, expected) = (opus_frames(&output), opus_frames(&model));
        assert!(expected.len() < whole.len(), "{shift_ms}");
        let bytes = |frames: &[(Duration, Vec<u8>)]| {
            frames
                .iter()
                .map(|(_, frame)| frame.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(bytes(&kept), bytes(&expected), "{shift_ms}");
        // mkvmerge's file counts its times in whole milliseconds
        let off = (kept.iter().zip(&expected)).map(|((ours, _), (its, _))| ours.abs_diff(*its));
        assert!(off.max() < Some(Duration::from_millis(1)), "{shift_ms}");
    }
}
