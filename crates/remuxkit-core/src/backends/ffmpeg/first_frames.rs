use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::time::Instant;

use super::{GLOBAL, file};
use crate::backends::spawn_child;
use crate::tools::Tools;

/// The audio frames each output takes from the start of its track
const FRAMES: &str = "32";

/// The first run reads no more of the input than this, in seconds of its
/// time. A track whose first frame comes later gets a second run
const INPUT_SECS: &str = "10";

/// Bounds both runs together. A Matroska track without blocks keeps ffmpeg
/// reading to the end of the file
const TIMEOUT: Duration = Duration::from_secs(5);

/// ffmpeg's raw muxer of each of these codecs. Each but WavPack's and AAC's
/// bears ffprobe's name of the codec. The ADTS muxer writes the packets of
/// AAC in ADTS as they are [measured]
fn raw_muxer_of(codec: &str) -> Option<&'static str> {
    match codec {
        "ac3" => Some("ac3"),
        "eac3" => Some("eac3"),
        "truehd" => Some("truehd"),
        "dts" => Some("dts"),
        "wavpack" => Some("wv"),
        "aac" => Some("adts"),
        _ => None,
    }
}

/// The first frames of each audio track, bare. `tracks[n]` holds the `n`th
/// audio track's index in `input` and its codec name. A `None` track is
/// passed over.
///
/// The first run reads the start of the input. A second run reads on for
/// the tracks that gave no bytes. Each output keeps what ffmpeg wrote to
/// it, whatever the run's exit status. A run still going when the time is
/// up is stopped, and its outputs keep each packet written before then. A
/// track that gives no bytes is `None`
pub(crate) async fn first_audio_frames(
    tools: &Tools,
    input: &Path,
    tracks: &[Option<(u32, &str)>],
) -> Vec<Option<Vec<u8>>> {
    let mut frames = vec![None; tracks.len()];
    let Ok(scratch) = tempfile::tempdir() else {
        return frames;
    };

    let deadline = Instant::now() + TIMEOUT;
    for (run, input_secs) in [Some(INPUT_SECS), None].into_iter().enumerate() {
        let outputs: Vec<Output> = (tracks.iter().enumerate())
            .filter(|(nth, _)| frames[*nth].is_none())
            .filter_map(|(nth, track)| {
                let (index, codec) = (*track)?;
                Some(Output {
                    nth,
                    index,
                    muxer: raw_muxer_of(codec)?,
                    path: scratch.path().join(format!("{run}-{nth}.bin")),
                })
            })
            .collect();
        if outputs.is_empty() || Instant::now() >= deadline {
            break;
        }

        run_until(
            tools,
            first_frames_args(input, input_secs, &outputs),
            deadline,
        )
        .await;
        for output in &outputs {
            let read = std::fs::read(&output.path).ok();
            frames[output.nth] = read.filter(|bytes| !bytes.is_empty());
        }
    }

    frames
}

/// One output of a run: the `nth` audio track, which is stream `index` of
/// the input
struct Output {
    nth: usize,
    index: u32,
    muxer: &'static str,
    path: PathBuf,
}

/// ffmpeg's arguments after the global ones. `input_secs` bounds the input
/// time read. Each output writes each packet as it comes, so a stopped run
/// keeps them
fn first_frames_args(input: &Path, input_secs: Option<&str>, outputs: &[Output]) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    if let Some(secs) = input_secs {
        args.extend(["-t", secs].map(OsString::from));
    }

    args.extend(["-i".into(), file(input)]);
    for output in outputs {
        let map = format!("0:{}", output.index);
        let copy = ["-map", &map, "-c", "copy", "-frames:a", FRAMES];
        args.extend(copy.map(OsString::from));
        let written = ["-flush_packets", "1", "-f", output.muxer];
        args.extend(written.map(OsString::from));
        args.push(file(&output.path));
    }

    args
}

/// Runs ffmpeg with `args` after the global ones. A run still going at
/// `deadline` is killed. It has ended when this returns, so its outputs
/// can be read and removed
async fn run_until(tools: &Tools, args: Vec<OsString>, deadline: Instant) {
    let mut cmd = tools.ffmpeg.command();
    cmd.args(GLOBAL).args(args);
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let Ok(mut child) = spawn_child(&mut cmd) else {
        return;
    };

    tokio::select! {
        _ = child.wait() => {}
        () = tokio::time::sleep_until(deadline) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    /// One run writes each track's frames to its own file. A track the
    /// input lacks fails the run before any packet. Then no track gives
    /// frames
    #[tokio::test]
    async fn writes_the_first_frames_of_each_track() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("two.mka");
        let tone = "sine=frequency=440:duration=3:sample_rate=48000";
        let args = [
            &["-v", "error", "-f", "lavfi", "-i", tone][..],
            &[
                "-map", "0:a", "-map", "0:a", "-c:a:0", "ac3", "-b:a:0", "192k",
            ],
            &["-c:a:1", "eac3", input.to_str().unwrap()],
        ]
        .concat();
        testing::run_tool(&testing::ffmpeg(), &args);
        let tools = testing::dev_tools();

        let tracks = [Some((0, "ac3")), None, Some((1, "eac3"))];
        let frames = first_audio_frames(&tools, &input, &tracks).await;
        let starts: Vec<_> = (frames.iter())
            .map(|bytes| bytes.as_deref().map(|bytes| &bytes[..2]))
            .collect();
        let sync = Some(&[0x0B, 0x77][..]);
        assert_eq!(starts, [sync, None, sync]);
        assert_eq!(frames[0].as_ref().unwrap().len(), 32 * 768);

        let missing = [Some((0, "ac3")), Some((5, "eac3"))];
        let frames = first_audio_frames(&tools, &input, &missing).await;
        assert_eq!(frames, [None, None]);
    }

    /// A track whose first frame comes after the first run's bound gets
    /// its frames from the second run
    #[tokio::test]
    async fn reads_on_for_a_track_that_starts_late() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("late.mkv");
        let picture = "testsrc=size=64x64:rate=25:duration=14";
        let tone = "sine=frequency=440:duration=2:sample_rate=48000";
        let args = [
            &["-v", "error", "-f", "lavfi", "-i", picture][..],
            &["-itsoffset", "12", "-f", "lavfi", "-i", tone],
            &["-c:v", "mpeg4", "-c:a", "ac3", input.to_str().unwrap()],
        ]
        .concat();
        testing::run_tool(&testing::ffmpeg(), &args);

        let frames = first_audio_frames(&testing::dev_tools(), &input, &[Some((1, "ac3"))]).await;
        assert!(
            frames[0]
                .as_ref()
                .is_some_and(|bytes| bytes.starts_with(&[0x0B, 0x77]))
        );
    }
}
