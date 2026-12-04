use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hevc_parser::hevc::{NAL_PPS, NAL_SPS, NAL_VPS};
use matroska_demuxer::{Frame, MatroskaFile, TrackType};
use muxkit::FrameBuf;

use super::tests::{run_clean, whole_job_tools};
use crate::dovi::{is_irap, length_prefixed_units, write_real_source};
use crate::fel::compose_track_tests::DualLayerSource;
use crate::probe::{self, DvProfile, HdrFormat, MediaInfo, MkvmergeMislabel};
use crate::spec::{
    ActiveArea, DolbyVision, DvTarget, Intents, RemuxSpec, TrackRef, TrackTransform, VideoIntents,
};
use crate::testing::av1::DynamicHdrAv1Source;
use crate::testing::{self, ffmpeg_to_file, run_mkvmerge, run_tool};
use crate::tools::Tools;

/// A block of a video track
#[derive(Debug, PartialEq)]
struct VideoBlock {
    time: Duration,
    /// Its BlockDuration
    duration: Option<Duration>,
    /// `None` where a comparison leaves it out
    keyframe: Option<bool>,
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
            keyframe: frame.is_keyframe.or(Some(mark)),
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

/// The probe of `path`
async fn probed(tools: &Tools, path: &Path) -> MediaInfo {
    probe::probe_with(tools, path).await.unwrap()
}

/// Runs the job that writes every track of `input` into `output`, with
/// `set` asked of its first track, a video track, and asserts that it
/// verifies clean. Returns the probe of `output`
async fn converted(
    tools: &Tools,
    input: &Path,
    set: Option<&VideoIntents>,
    output: &Path,
) -> MediaInfo {
    let source = probed(tools, input).await;
    let mut spec = RemuxSpec::keeping_all(&source, input, output);
    spec.transforms = (set.into_iter())
        .map(|set| TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(set.clone()),
        })
        .collect();
    run_clean(tools, &spec).await;

    probed(tools, output).await
}

/// ffmpeg's MP4 `name` in `dir` of the tracks of `source`, its Dolby Vision
/// record kept. `options` go before the input, `output_options` after it
fn copied_into_mp4(
    dir: &Path,
    name: &str,
    source: &Path,
    options: &[&str],
    output_options: &[&str],
) -> PathBuf {
    let source = source.to_string_lossy().into_owned();
    let copied = ["-i", &source, "-c", "copy", "-strict", "unofficial"];

    ffmpeg_to_file(dir, name, &[options, &copied[..], output_options].concat())
}

/// How the track that a job writes of mkvmerge's Matroska of an MP4's video
/// differs from the track it writes of the MP4
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Difference {
    None,
    /// The MP4 has no `stss`, so each of its HEVC samples is a sync sample.
    /// mkvmerge marks each block of its Matroska a keyframe, and puts the
    /// record's parameter sets in front of each. The pass puts them in front
    /// of each IRAP alone, and mkvmerge then marks those alone
    EverySampleSync,
}

/// `frames` of a video track as the comparison with mkvmerge's Matroska
/// takes them: without their BlockDurations, and as `difference` lets them
/// differ. That leaves each frame's time, and its units but the parameter
/// sets of a unit that is no IRAP
fn as_compared(frames: Vec<VideoBlock>, difference: Difference) -> Vec<VideoBlock> {
    let compared = frames.into_iter().map(|block| {
        if difference == Difference::None {
            return VideoBlock {
                duration: None,
                ..block
            };
        }

        let (units, _) = length_prefixed_units(&block.frame, 4);
        let irap = is_irap(&units);
        let kept = (units.into_iter())
            .filter(|nal| irap || !matches!(nal[0] >> 1, NAL_VPS | NAL_SPS | NAL_PPS));
        VideoBlock {
            time: block.time,
            duration: None,
            keyframe: None,
            frame: kept.flatten().copied().collect(),
        }
    });

    compared.collect()
}

/// Asserts that the job converting the video of the MP4 `mp4` with `set`
/// writes the track that the same job writes of mkvmerge's Matroska of the
/// video (`-A -S`), frame for frame and time for time, but for
/// `difference`. Each block keeps the BlockDuration of the job's plain
/// remux of the MP4. The muxer's plain remux of an MP4 states BlockDurations
/// on other blocks than mkvmerge's Matroska of it [measured]. Its files are
/// written into `dir`
async fn assert_converts_as_its_matroska(
    tools: &Tools,
    dir: &Path,
    mp4: &Path,
    set: &VideoIntents,
    difference: Difference,
) {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let video = dir.join("video.mkv");
    let video_alone = ["-q", "-A", "-S", "-o", &text(&video), &text(mp4)];
    run_mkvmerge(&tools.mkvmerge, &video_alone);
    let [ours, theirs, plain] =
        ["ours.mkv", "theirs.mkv", "remuxed.mkv"].map(|name| dir.join(name));
    let ours_probe = converted(tools, mp4, Some(set), &ours).await;
    let theirs_probe = converted(tools, &video, Some(set), &theirs).await;
    converted(tools, mp4, None, &plain).await;
    let dolby_vision = |probe: &MediaInfo| {
        let video = probe.video(0).expect("a video track");
        (video.hdr, video.dovi.clone())
    };
    assert_eq!(dolby_vision(&ours_probe), dolby_vision(&theirs_probe));
    let durations = |file: &Path| -> Vec<Option<Duration>> {
        (video_frames(file).into_iter())
            .map(|block| block.duration)
            .collect()
    };
    assert_eq!(durations(&ours), durations(&plain), "{}", mp4.display());

    let ours = as_compared(video_frames(&ours), difference);
    let theirs = as_compared(video_frames(&theirs), difference);
    assert_eq!(ours.len(), theirs.len(), "{}", mp4.display());
    for (n, (ours, theirs)) in ours.iter().zip(&theirs).enumerate() {
        assert!(ours == theirs, "{}: frame {n} differs", mp4.display());
    }
}

/// The active area offsets of `set`, which every track's RPUs take
fn with_offsets() -> VideoIntents {
    VideoIntents {
        dolby_vision: Some(DolbyVision {
            active_area: Some(ActiveArea::Offsets {
                left: 0,
                right: 0,
                top: 8,
                bottom: 8,
            }),
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    }
}

/// Runs with mkvmerge in tools/. The conversion of an MP4 that ffmpeg made
/// of a synthesized source writes the track that the conversion of
/// mkvmerge's Matroska of the same MP4 writes: profile 8 of HEVC, profile 7
/// with its EL in band, and AV1 of profile 10
#[tokio::test]
async fn an_mp4_video_converts_as_mkvmerges_matroska_of_its_video_converts() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let place = |name: &str| {
        let place = dir.path().join(name);
        std::fs::create_dir(&place).unwrap();
        place
    };

    let p8 = place("p8");
    write_real_source(&tools.ffmpeg, &tools.mkvmerge, &p8, &[]);
    let mp4 = copied_into_mp4(&p8, "p8.mp4", &p8.join("source.mkv"), &[], &[]);
    assert_converts_as_its_matroska(&tools, &p8, &mp4, &with_offsets(), Difference::None).await;

    let p7 = place("p7");
    let layers = DualLayerSource::write(&testing::ffmpeg(), &p7);
    let mp4 = copied_into_mp4(&p7, "p7.mp4", &layers.path, &[], &[]);
    let to_81 = VideoIntents {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    let difference = Difference::EverySampleSync;
    assert_converts_as_its_matroska(&tools, &p7, &mp4, &to_81, difference).await;

    let av1 = place("av1");
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), &av1);
    let mp4 = copied_into_mp4(&av1, "av1.mp4", &source.matroska, &[], &[]);
    assert_converts_as_its_matroska(&tools, &av1, &mp4, &with_offsets(), Difference::None).await;
}

/// The turn of `file`'s video as mkvmerge writes it: its yaw and its roll
fn written_pose(tools: &Tools, file: &Path) -> (Option<f64>, Option<f64>) {
    let (json, _) = run_mkvmerge(&tools.mkvmerge, &["-J", &file.to_string_lossy()]);
    let identified: serde_json::Value = serde_json::from_str(&json).unwrap();
    let properties = &identified["tracks"][0]["properties"];
    let value = |key: &str| properties[key].as_f64();

    (value("projection_pose_yaw"), value("projection_pose_roll"))
}

/// Runs with mkvmerge in tools/. A converted MP4 video keeps the turn
/// mkvmerge's plain remux gives it
#[tokio::test]
async fn a_converted_mp4_video_keeps_the_turn_of_its_track() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    write_real_source(&tools.ffmpeg, &tools.mkvmerge, dir.path(), &[]);
    let source = dir.path().join("source.mkv");
    let mp4 = copied_into_mp4(
        dir.path(),
        "turned.mp4",
        &source,
        &["-display_rotation", "90"],
        &[],
    );
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let plain = dir.path().join("plain.mkv");
    run_mkvmerge(&tools.mkvmerge, &["-q", "-o", &text(&plain), &text(&mp4)]);
    let pose = written_pose(&tools, &plain);
    assert!(pose.1.is_some_and(|roll| roll != 0.0), "{pose:?}");

    let ours = dir.path().join("ours.mkv");
    converted(&tools, &mp4, Some(&with_offsets()), &ours).await;
    assert_eq!(written_pose(&tools, &ours), pose);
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

/// Runs with mkvmerge in tools/. mkvmerge writes a copy of Dolby Vision AV1
/// of a `dav1` entry as `V_QUICKTIME`. The job reads it from a Matroska file
/// the reader writes of it, and writes the frames and the record that
/// mkvmerge writes of the same track under `av01`
#[tokio::test]
async fn a_dolby_vision_av1_copy_of_a_dav1_entry_comes_out_av1() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let av01 = copied_into_mp4(dir.path(), "av01.mp4", &source.matroska, &[], &[]);
    let dav1 = dir.path().join("dav1.mp4");
    as_dav1(&av01, &dav1);
    let probe = probed(&tools, &dav1).await;
    let facts = probe.video(0).and_then(|video| video.common.mp4).unwrap();
    assert_eq!(
        facts.mkvmerge_mislabel,
        Some(MkvmergeMislabel::QuickTimeVideo)
    );

    let text = |path: &Path| path.to_string_lossy().into_owned();
    let (passed, plain) = (dir.path().join("passed.mkv"), dir.path().join("plain.mkv"));
    run_mkvmerge(&tools.mkvmerge, &["-q", "-o", &text(&passed), &text(&dav1)]);
    let (json, _) = run_mkvmerge(&tools.mkvmerge, &["-J", &text(&passed)]);
    assert!(json.contains("V_QUICKTIME"), "mkvmerge's own copy");
    run_mkvmerge(&tools.mkvmerge, &["-q", "-o", &text(&plain), &text(&av01)]);

    let ours = dir.path().join("ours.mkv");
    let written = converted(&tools, &dav1, None, &ours).await;
    let video = written.video(0).unwrap();
    assert_eq!(video.common.codec_id.as_deref(), Some("V_AV1"));
    let p10 = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
    assert_eq!(video.hdr, p10);
    assert!(
        video_frames(&ours) == video_frames(&plain),
        "the frames of av01"
    );
    let ours = text(&ours);
    run_tool(
        &testing::ffmpeg(),
        &["-v", "error", "-i", &ours, "-f", "null", "-"],
    );
}

/// ffmpeg's options that give a copied MP4 video a `colr` of BT.2020 and PQ,
/// and a `tkhd` display size of twice its height in width
const WIDE_PQ: [&str; 8] = [
    "-aspect",
    "2",
    "-color_primaries",
    "bt2020",
    "-color_trc",
    "smpte2084",
    "-colorspace",
    "bt2020nc",
];

/// The properties mkvmerge reads of `file`'s first track
fn first_track_properties(tools: &Tools, file: &Path) -> serde_json::Value {
    let (json, _) = run_mkvmerge(&tools.mkvmerge, &["-J", &file.to_string_lossy()]);
    let mut identified: serde_json::Value = serde_json::from_str(&json).unwrap();

    identified["tracks"][0]["properties"].take()
}

/// The colour and the display size mkvmerge reads of `file`'s video: its
/// primaries, its transfer characteristics, its matrix coefficients and its
/// display dimensions
fn written_picture(tools: &Tools, file: &Path) -> [serde_json::Value; 4] {
    let properties = first_track_properties(tools, file);

    [
        "color_primaries",
        "color_transfer_characteristics",
        "color_matrix_coefficients",
        "display_dimensions",
    ]
    .map(|key| properties[key].clone())
}

/// Asserts that the job writing `mp4`'s tracks with `set` asked of its
/// video gives the video the colour and the display size of mkvmerge's
/// plain remux of `plain_of`. Its files are written into `dir`
async fn assert_keeps_the_plain_picture(
    tools: &Tools,
    dir: &Path,
    mp4: &Path,
    set: Option<&VideoIntents>,
    plain_of: &Path,
) {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let (plain, ours) = (dir.join("plain.mkv"), dir.join("ours.mkv"));
    run_mkvmerge(
        &tools.mkvmerge,
        &["-q", "-o", &text(&plain), &text(plain_of)],
    );
    let picture = written_picture(tools, &plain);
    assert!(picture.iter().all(|value| !value.is_null()), "{picture:?}");
    let pixels = &first_track_properties(tools, &plain)["pixel_dimensions"];
    assert_ne!(&picture[3], pixels, "the plain remux shows another size");

    converted(tools, mp4, set, &ours).await;
    assert_eq!(written_picture(tools, &ours), picture, "{}", mp4.display());
}

/// Runs with mkvmerge in tools/. A converted MP4 video keeps the colour and
/// the display size that mkvmerge's plain remux gives it from `colr` and
/// `tkhd`: out of a bare HEVC stream, out of an AV1 track's Matroska file,
/// and in the copy of a `dav1` entry
#[tokio::test]
async fn an_mp4_video_keeps_the_colour_and_the_display_size_of_its_plain_remux() {
    let Some(tools) = whole_job_tools() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let place = |name: &str| {
        let place = dir.path().join(name);
        std::fs::create_dir(&place).unwrap();
        place
    };

    let p8 = place("p8");
    write_real_source(&tools.ffmpeg, &tools.mkvmerge, &p8, &[]);
    let mp4 = copied_into_mp4(&p8, "p8.mp4", &p8.join("source.mkv"), &[], &WIDE_PQ);
    assert_keeps_the_plain_picture(&tools, &p8, &mp4, Some(&with_offsets()), &mp4).await;

    let av1 = place("av1");
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), &av1);
    let av01 = copied_into_mp4(&av1, "av01.mp4", &source.matroska, &[], &WIDE_PQ);
    assert_keeps_the_plain_picture(&tools, &av1, &av01, Some(&with_offsets()), &av01).await;

    let copied = place("dav1");
    let dav1 = copied.join("dav1.mp4");
    as_dav1(&av01, &dav1);
    assert_keeps_the_plain_picture(&tools, &copied, &dav1, None, &av01).await;
}
