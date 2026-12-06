use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;

use matroska_demuxer::{Frame, MatroskaFile, TrackType};
use muxkit::FrameBuf;

use super::tests::{run_clean, whole_job_tools};
use crate::probe::{self, DvProfile, HdrFormat, MediaInfo};
use crate::spec::RemuxSpec;
use crate::testing::av1::DynamicHdrAv1Source;
use crate::testing::{self, ffmpeg_to_file, run_tool};
use crate::tools::Tools;

/// A block of a video track
#[derive(Debug, PartialEq)]
struct VideoBlock {
    time: Duration,
    /// Its BlockDuration
    duration: Option<Duration>,
    keyframe: bool,
    frame: FrameBuf,
}

/// The blocks of the video track of the Matroska file `file`, in file
/// order. matroska_demuxer reads each block's frame, time, BlockDuration
/// and the keyframe flag of a SimpleBlock. It gives no keyframe mark of a
/// block in a BlockGroup, so muxkit's reader gives those marks
fn video_frames(file: &Path) -> Vec<VideoBlock> {
    let mut demuxer = MatroskaFile::open(BufReader::new(File::open(file).unwrap())).unwrap();
    let video = (demuxer.tracks().iter())
        .find(|track| track.track_type() == TrackType::Video)
        .map(|track| track.track_number().get())
        .expect("a video track");
    let tick = demuxer.info().timestamp_scale().get();
    let mut marks = keyframe_marks(file, video).into_iter();
    let mut frames = Vec::new();
    let mut frame = Frame::default();
    while demuxer.next_frame(&mut frame).unwrap() {
        if frame.track != video {
            continue;
        }
        let mark = marks.next().expect("muxkit's reader gives as many blocks");
        frames.push(VideoBlock {
            time: Duration::from_nanos(frame.timestamp * tick),
            duration: frame
                .duration
                .map(|ticks| Duration::from_nanos(ticks * tick)),
            keyframe: frame.is_keyframe.unwrap_or(mark),
            frame: frame.data.clone(),
        });
    }

    frames
}

/// Whether each block of track `track` of the Matroska file `file` is a
/// keyframe, in file order, as muxkit's reader marks it. A block is a
/// keyframe as RFC 9559 says, whichever its form: a SimpleBlock by its
/// flag, a BlockGroup by naming no other block (10.2)
fn keyframe_marks(file: &Path, track: u64) -> Vec<bool> {
    let mut matroska = muxkit::MatroskaFile::open(File::open(file).unwrap()).unwrap();
    let mut marks = Vec::new();
    while let Some((number, packet)) = matroska.next_packet().unwrap() {
        if number == track {
            marks.push(packet.keyframe);
        }
    }

    marks
}

/// Runs the job that writes every track of `input` into `output`, and
/// asserts that it verifies clean. Returns the probe of `output`
async fn remuxed(tools: &Tools, input: &Path, output: &Path) -> MediaInfo {
    let source = probe::probe_with(tools, input).await.unwrap();
    run_clean(tools, &RemuxSpec::keeping_all(&source, input, output)).await;

    probe::probe_with(tools, output).await.unwrap()
}

/// ffmpeg's MP4 `name` in `dir` of the tracks of `source`, its Dolby Vision
/// record kept
fn copied_into_mp4(dir: &Path, name: &str, source: &Path) -> PathBuf {
    let source = source.to_string_lossy().into_owned();
    let copied = ["-i", &source, "-c", "copy", "-strict", "unofficial"];

    ffmpeg_to_file(dir, name, &copied)
}

/// `mp4` with the type of its video's sample entry, `av01`, made `dav1`
fn as_dav1(mp4: &Path, path: &Path) {
    let mut file = std::fs::read(mp4).unwrap();
    let stsd = file.windows(4).position(|w| w == b"stsd").expect("an stsd");
    let entry = stsd
        + file[stsd..]
            .windows(4)
            .position(|w| w == b"av01")
            .expect("av01");
    file[entry..entry + 4].copy_from_slice(b"dav1");
    std::fs::write(path, file).unwrap();
}

/// A copy of Dolby Vision AV1 of a `dav1` entry comes out `V_AV1`, in its
/// Dolby Vision. It holds the frames of the same track under `av01`
#[tokio::test]
async fn a_dolby_vision_av1_copy_of_a_dav1_entry_comes_out_av1() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let av01 = copied_into_mp4(dir.path(), "av01.mp4", &source.matroska);
    let dav1 = dir.path().join("dav1.mp4");
    as_dav1(&av01, &dav1);

    let (ours, plain) = (dir.path().join("ours.mkv"), dir.path().join("plain.mkv"));
    let written = remuxed(&tools, &dav1, &ours).await;
    remuxed(&tools, &av01, &plain).await;
    let video = written.video(0).unwrap();
    assert_eq!(video.common.codec_id.as_deref(), Some("V_AV1"));
    let p10 = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
    assert_eq!(video.hdr, p10);
    assert!(
        video_frames(&ours) == video_frames(&plain),
        "the frames of av01"
    );
    let ours = ours.to_string_lossy().into_owned();
    run_tool(
        &testing::ffmpeg(),
        &["-v", "error", "-i", &ours, "-f", "null", "-"],
    );
}
