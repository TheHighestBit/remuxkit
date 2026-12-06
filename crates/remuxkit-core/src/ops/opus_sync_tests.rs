use std::fs::File;
use std::path::Path;
use std::time::Duration;

use muxkit::MatroskaFile;

use super::tests::{run_clean, whole_job_tools};
use crate::opus_packet::opus_packet_samples;
use crate::probe;
use crate::spec::{AudioIntents, Intents, RemuxSpec, TrackRef, TrackSync, TrackTransform};
use crate::testing::{ffmpeg_to_file, with_frames_xiph_laced};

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

/// Runs with MKVToolNix in tools/. ffmpeg's Opus tone is laced as mkvmerge
/// laces Opus [measured: mkvmerge v100]: eight frames to a block in Xiph
/// lacing, the block at its first frame's time, with no length stated of a
/// lace. A sync that puts the first frames of a lace before 0 keeps those
/// of its frames that land at 0 or later, each moved by the sync. mkvmerge
/// keeps the same frames [measured: mkvmerge v100]. That holds at each of
/// four shifts
#[tokio::test]
async fn a_synced_opus_lace_keeps_its_frames_that_land_at_0_or_later() {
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
    let laced = dir.path().join("laced.mka");
    with_frames_xiph_laced(&tone, &laced, 8);
    let probe = probe::probe_with(&tools, &laced).await.unwrap();
    let whole = opus_frames(&laced);
    let mut reader = MatroskaFile::open(File::open(&laced).unwrap()).unwrap();
    let first = reader.next_packet().unwrap().unwrap().1;
    assert_eq!(first.frames.count(), 8, "a lace of eight frames");
    assert_eq!(first.duration, None, "the lace states no length");

    for shift_ms in [-100, -200, -500, -1000] {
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

        let back = Duration::from_millis(shift_ms.unsigned_abs());
        let expected: Vec<(Duration, Vec<u8>)> = (whole.iter())
            .filter(|(time, _)| *time >= back)
            .map(|(time, bytes)| (*time - back, bytes.clone()))
            .collect();
        assert!(expected.len() < whole.len(), "{shift_ms}");
        assert_eq!(opus_frames(&output), expected, "{shift_ms}");
    }
}
